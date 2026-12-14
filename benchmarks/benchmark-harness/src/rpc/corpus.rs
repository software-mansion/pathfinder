//! The requests each method gets, built from blocks of the database.
//!
//! The same seed and block range give the same requests on any database that
//! holds that range, since old blocks never change.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::{json, Value};
use strum::IntoEnumIterator;

use super::{BlockRange, Method, RPC_PATH};

/// Blocks sampled from the range, which most requests come from.
const RANGE_BLOCKS: usize = 160;
/// Blocks sampled from all history before the range, for the read methods, so
/// that old data on disk gets read too.
const HISTORY_BLOCKS: usize = 40;
/// Share of read requests built from the history blocks.
const HISTORY_SHARE: f64 = 0.2;

/// STRK, the fee token, at the same address on every network.
const STRK: &str = "0x04718f5a0fc34cc1af16a1cdee98ffb20c31f5cd61d6ab07201858f4287c938d";
const BALANCE_OF: &str = "0x2e4263afad30923c891518314c3c95dbe830a16874e8abc5777a9a20b54c76e";

/// Request bodies per method, in the order they are sent.
pub type Corpus = BTreeMap<Method, Arc<[String]>>;

/// Build the requests of every method from the node at `url`. Each one is
/// sent once and kept only if it gets a result, so none of them fail on this
/// database.
pub fn generate(base_url: &str, seed: u64, range: BlockRange) -> Result<Corpus> {
    let client = Client::new(base_url);
    let head: u64 = serde_json::from_value(client.call("starknet_blockNumber", json!([]))?)?;
    ensure!(
        range.to <= head,
        "the database ends at block {head}, before the end of --rpc-blocks {range}"
    );

    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let range_blocks = client.blocks(sample(&mut rng, range.from..=range.to, RANGE_BLOCKS))?;
    let history_blocks = client.blocks(sample(&mut rng, 1..=range.from - 1, HISTORY_BLOCKS))?;

    let mut corpus = Corpus::new();
    for method in Method::iter() {
        eprintln!("Building the {method} requests");
        // Its own generator, so adding a method doesn't change the others.
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let bodies = build(&client, &mut rng, method, &range_blocks, &history_blocks)?;
        corpus.insert(method, bodies.into());
    }
    Ok(corpus)
}

/// Send every request once. Fails on the first one without a result, since a
/// build that can't answer the corpus can't be compared on it.
pub fn check(base_url: &str, corpus: &Corpus) -> Result<()> {
    let client = Client::new(base_url);
    for (method, bodies) in corpus {
        for body in bodies.iter() {
            let reply = client.send(body)?;
            ensure!(
                reply.get("result").is_some(),
                "{method}: {body} failed: {reply}"
            );
        }
    }
    Ok(())
}

/// One file per method with the request bodies.
pub fn write(corpus: &Corpus, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (method, bodies) in corpus {
        let bodies: Vec<Value> = bodies
            .iter()
            .map(|body| serde_json::from_str(body))
            .collect::<Result<_, _>>()?;
        let path = dir.join(format!("{method}.json"));
        std::fs::write(&path, serde_json::to_string_pretty(&bodies)?)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

fn build(
    client: &Client,
    rng: &mut ChaCha8Rng,
    method: Method,
    range_blocks: &[Block],
    history_blocks: &[Block],
) -> Result<Vec<String>> {
    let wanted = corpus_size(method);
    let mut bodies = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..wanted * 20 {
        if bodies.len() == wanted {
            return Ok(bodies);
        }
        let from_history = reads_history(method) && rng.random_bool(HISTORY_SHARE);
        let blocks = if from_history {
            history_blocks
        } else {
            range_blocks
        };
        let Some(block) = blocks.choose(rng) else {
            continue;
        };
        // State updates list storage and nonces in a different order on each
        // start of the node, so the pick goes by a fixed order.
        let mut candidates = params(method, block);
        candidates.sort_by_cached_key(Value::to_string);
        let Some(params) = candidates.choose(rng).cloned() else {
            continue;
        };
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": method.rpc_name(), "params": params})
                .to_string();
        if !seen.insert(body.clone()) {
            continue;
        }
        // Some fail on a sound database too, e.g. a transaction that reverts
        // on the state before its block. Those are left out.
        if client.send(&body)?.get("result").is_some() {
            bodies.push(body);
        }
    }
    ensure!(!bodies.is_empty(), "{method}: found no working requests");
    eprintln!(
        "warning: {method}: found only {} of {wanted} working requests",
        bodies.len()
    );
    Ok(bodies)
}

/// How many requests a method gets. Fewer for the slow ones, to keep building
/// the corpus short, and for those with one request per block, as only so
/// many blocks are sampled.
fn corpus_size(method: Method) -> usize {
    match method {
        Method::GetBlockWithTxHashes
        | Method::GetBlockWithReceipts
        | Method::GetStateUpdate
        | Method::GetClass
        | Method::EstimateFee
        | Method::TraceTransaction
        | Method::GetStorageProof => 100,
        Method::TraceBlockTransactions => 30,
        _ => 500,
    }
}

/// Whether some requests target old blocks. Only reads do, since executing
/// on old state is slow and often fails.
fn reads_history(method: Method) -> bool {
    !matches!(
        method,
        Method::Call
            | Method::EstimateFee
            | Method::TraceTransaction
            | Method::TraceBlockTransactions
            | Method::GetStorageProof
    )
}

/// All requests of `method` that can be built from `block`.
fn params(method: Method, block: &Block) -> Vec<Value> {
    let number = block.number;
    let at = json!({"block_number": number});
    let before = json!({"block_number": number - 1});
    match method {
        Method::GetBlockWithTxHashes
        | Method::GetBlockWithReceipts
        | Method::GetStateUpdate
        | Method::TraceBlockTransactions => vec![json!({"block_id": at})],
        Method::GetTransactionByHash | Method::GetTransactionReceipt | Method::TraceTransaction => block
            .transaction_hashes()
            .map(|hash| json!({"transaction_hash": hash}))
            .collect(),
        Method::GetTransactionByBlockIdAndIndex => (0..block.transactions().count())
            .map(|index| json!({"block_id": at, "index": index}))
            .collect(),
        Method::GetStorageAt => block
            .storage_keys()
            .map(|(address, key)| json!({"contract_address": address, "key": key, "block_id": at}))
            .collect(),
        Method::GetNonce => block
            .nonce_updates()
            .map(|address| json!({"contract_address": address, "block_id": at}))
            .collect(),
        Method::GetClassAt | Method::GetClassHashAt => block
            .storage_keys()
            .map(|(address, _)| json!({"contract_address": address, "block_id": at}))
            .collect(),
        Method::GetClass => block
            .class_hashes()
            .map(|class_hash| json!({"block_id": at, "class_hash": class_hash}))
            .collect(),
        Method::GetEventsAddressAndKey => block
            .events()
            .map(|(address, key)| {
                json!({"filter": {
                    "from_block": {"block_number": number.saturating_sub(99)},
                    "to_block": at,
                    "address": address,
                    "keys": [[key]],
                    "chunk_size": 100,
                }})
            })
            .collect(),
        Method::GetEventsKeyOnly => block
            .events()
            .map(|(_, key)| {
                json!({"filter": {
                    "from_block": {"block_number": number.saturating_sub(999)},
                    "to_block": at,
                    "keys": [[key]],
                    "chunk_size": 1000,
                }})
            })
            .collect(),
        Method::Call => block
            .senders()
            .map(|sender| {
                json!({
                    "request": {
                        "contract_address": STRK,
                        "entry_point_selector": BALANCE_OF,
                        "calldata": [sender],
                    },
                    "block_id": at,
                })
            })
            .collect(),
        // A transaction of this block, on the state before it.
        Method::EstimateFee => block
            .first_invokes()
            .map(|tx| json!({"request": [tx], "simulation_flags": [], "block_id": before}))
            .collect(),
        // The snapshots keep only the latest tries.
        Method::GetStorageProof => block
            .storage_keys()
            .map(|(address, key)| {
                json!({
                    "block_id": "latest",
                    "contracts_storage_keys": [{"contract_address": address, "storage_keys": [key]}],
                })
            })
            .collect(),
    }
}

/// `count` distinct numbers from `range`, or all of them if there are fewer,
/// in order.
fn sample(rng: &mut ChaCha8Rng, range: std::ops::RangeInclusive<u64>, count: usize) -> Vec<u64> {
    let (from, to) = (*range.start(), *range.end());
    if from > to {
        return Vec::new();
    }
    let length = (to - from + 1) as usize;
    let mut numbers: Vec<u64> = rand::seq::index::sample(rng, length, count.min(length))
        .into_iter()
        .map(|i| from + i as u64)
        .collect();
    numbers.sort_unstable();
    numbers
}

/// A sampled block, with the data the requests are built from.
struct Block {
    number: u64,
    /// The reply to `starknet_getBlockWithReceipts`.
    block: Value,
    /// The reply to `starknet_getStateUpdate`.
    state_update: Value,
}

impl Block {
    fn transactions(&self) -> impl Iterator<Item = &Value> {
        array(&self.block["transactions"])
    }

    fn transaction_hashes(&self) -> impl Iterator<Item = &Value> {
        self.transactions()
            .map(|tx| &tx["receipt"]["transaction_hash"])
    }

    fn senders(&self) -> impl Iterator<Item = &Value> {
        self.transactions()
            .map(|tx| &tx["transaction"]["sender_address"])
            .filter(|sender| !sender.is_null())
    }

    /// V3 invokes whose sender has no earlier transaction in the block, so
    /// their nonce matches the state before the block.
    fn first_invokes(&self) -> impl Iterator<Item = Value> + '_ {
        let mut senders = HashSet::new();
        self.transactions().filter_map(move |tx| {
            let tx = &tx["transaction"];
            let first = senders.insert(tx["sender_address"].to_string());
            if !first || tx["type"] != "INVOKE" || tx["version"] != "0x3" {
                return None;
            }
            let mut tx = tx.clone();
            tx.as_object_mut()?.remove("transaction_hash");
            Some(tx)
        })
    }

    fn events(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.transactions()
            .flat_map(|tx| array(&tx["receipt"]["events"]))
            .filter_map(|event| Some((&event["from_address"], event["keys"].get(0)?)))
    }

    fn storage_keys(&self) -> impl Iterator<Item = (&Value, &Value)> {
        array(&self.state_update["state_diff"]["storage_diffs"]).flat_map(|diff| {
            array(&diff["storage_entries"]).map(move |entry| (&diff["address"], &entry["key"]))
        })
    }

    /// Classes declared, deployed or replaced in the block.
    fn class_hashes(&self) -> impl Iterator<Item = &Value> {
        let diff = &self.state_update["state_diff"];
        array(&diff["declared_classes"])
            .chain(array(&diff["deployed_contracts"]))
            .chain(array(&diff["replaced_classes"]))
            .map(|entry| &entry["class_hash"])
            .chain(array(&diff["deprecated_declared_classes"]))
    }

    fn nonce_updates(&self) -> impl Iterator<Item = &Value> {
        array(&self.state_update["state_diff"]["nonces"]).map(|nonce| &nonce["contract_address"])
    }
}

fn array(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// A plain JSON-RPC client for building the corpus. The measurements use
/// goose.
struct Client {
    agent: ureq::Agent,
    url: String,
}

impl Client {
    fn new(base_url: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(300)))
            // An error reply can come with any status, and its body is still
            // JSON-RPC.
            .http_status_as_error(false)
            .build();
        Self {
            agent: config.into(),
            url: format!("{base_url}{RPC_PATH}"),
        }
    }

    /// The whole reply, `result` or `error`.
    fn send(&self, body: &str) -> Result<Value> {
        let mut response = self
            .agent
            .post(&self.url)
            .header("content-type", "application/json")
            .send(body)
            .with_context(|| format!("sending {body}"))?;
        let text = response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_string()?;
        serde_json::from_str(&text).with_context(|| format!("parsing the reply to {body}"))
    }

    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut reply = self.send(&body.to_string())?;
        match reply.get_mut("result") {
            Some(result) => Ok(result.take()),
            None => bail!("{method} failed: {reply}"),
        }
    }

    fn blocks(&self, numbers: Vec<u64>) -> Result<Vec<Block>> {
        numbers
            .into_iter()
            .map(|number| {
                let at = json!({"block_id": {"block_number": number}});
                Ok(Block {
                    number,
                    block: self.call("starknet_getBlockWithReceipts", at.clone())?,
                    state_update: self.call("starknet_getStateUpdate", at)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_blocks() {
        let draw = || sample(&mut ChaCha8Rng::seed_from_u64(1), 10..=1000, 50);
        let numbers = draw();
        assert_eq!(numbers, draw());
        assert!(numbers.is_sorted() && numbers.iter().all(|n| (10..=1000).contains(n)));
        assert_eq!(
            sample(&mut ChaCha8Rng::seed_from_u64(1), 5..=7, 50),
            [5, 6, 7]
        );
        // The history before a range that starts at block 1.
        let from = 1;
        assert!(sample(&mut ChaCha8Rng::seed_from_u64(1), 1..=from - 1, 5).is_empty());
    }

    fn block() -> Block {
        let invoke = |sender: &str| {
            json!({
                "transaction": {"type": "INVOKE", "version": "0x3", "sender_address": sender, "transaction_hash": "0xh"},
                "receipt": {"transaction_hash": format!("0x{sender}"), "events": [{"from_address": "0xe", "keys": ["0xk"]}]},
            })
        };
        Block {
            number: 10,
            block: json!({"transactions": [invoke("a"), invoke("a"), invoke("b")]}),
            state_update: json!({"state_diff": {
                "storage_diffs": [{"address": "0xc", "storage_entries": [{"key": "0x1", "value": "0x2"}]}],
                "nonces": [{"contract_address": "0xa", "nonce": "0x1"}],
                "declared_classes": [{"class_hash": "0xd", "compiled_class_hash": "0x1"}],
                "deployed_contracts": [{"address": "0xc", "class_hash": "0xe"}],
                "deprecated_declared_classes": ["0xf"],
            }}),
        }
    }

    #[test]
    fn builds_requests_from_a_block() {
        let block = block();
        assert_eq!(
            params(Method::TraceTransaction, &block),
            [
                json!({"transaction_hash": "0xa"}),
                json!({"transaction_hash": "0xa"}),
                json!({"transaction_hash": "0xb"})
            ]
        );
        assert_eq!(
            params(Method::GetStorageAt, &block),
            [json!({"contract_address": "0xc", "key": "0x1", "block_id": {"block_number": 10}})]
        );
        assert_eq!(
            params(Method::GetTransactionByBlockIdAndIndex, &block)[2],
            json!({"block_id": {"block_number": 10}, "index": 2})
        );
        let class_hashes: Vec<_> = params(Method::GetClass, &block)
            .into_iter()
            .map(|params| params["class_hash"].clone())
            .collect();
        assert_eq!(class_hashes, ["0xd", "0xe", "0xf"]);
        assert_eq!(
            params(Method::GetEventsAddressAndKey, &block)[0]["filter"]["from_block"],
            json!({"block_number": 0})
        );

        // Only the first transaction of each sender, without its hash, on the
        // block before.
        let estimates = params(Method::EstimateFee, &block);
        assert_eq!(estimates.len(), 2);
        assert_eq!(
            estimates[0],
            json!({
                "request": [{"type": "INVOKE", "version": "0x3", "sender_address": "a"}],
                "simulation_flags": [],
                "block_id": {"block_number": 9},
            })
        );
    }
}
