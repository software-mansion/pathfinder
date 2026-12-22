use std::time::{Duration, Instant};

use anyhow::Context;
use rayon::prelude::*;
use rusqlite::params;

use crate::connection::transaction::{compression, BlockPayload};

/// Number of blocks held in memory at once.
const BATCH_SIZE: usize = 1024;

const LOG_RATE: Duration = Duration::from_secs(10);

/// Moves the events of each block into the same compressed blob as its
/// transactions, and switches to a dictionary trained on such blobs.
///
/// Rows are updated in place, because copying them to a new table would leave
/// the database file permanently larger until it is vacuumed. For the same
/// reason the `events` column is kept, but is always `NULL` from now on:
/// dropping it would make SQLite rewrite the entire table once more.
pub(crate) fn migrate(tx: &rusqlite::Transaction<'_>) -> anyhow::Result<()> {
    let last_block: Option<i64> = tx
        .query_row("SELECT MAX(block_number) FROM transactions", [], |row| {
            row.get(0)
        })
        .context("Querying last block")?;
    let Some(last_block) = last_block else {
        return Ok(());
    };

    tracing::info!("Compressing transactions and events together, this may take several hours");

    let mut select_stmt = tx
        .prepare(
            r"
            SELECT block_number, transactions, events
            FROM transactions
            WHERE block_number > ?
            ORDER BY block_number
            LIMIT ?
            ",
        )
        .context("Preparing select statement")?;
    let mut update_stmt = tx
        .prepare("UPDATE transactions SET transactions = ?, events = NULL WHERE block_number = ?")
        .context("Preparing update statement")?;

    let mut previous_block = -1i64;
    let mut last_log = Instant::now();

    loop {
        let batch = select_stmt
            .query_map(params![previous_block, BATCH_SIZE as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .context("Querying blocks")?
            .collect::<Result<Vec<(i64, Vec<u8>, Option<Vec<u8>>)>, _>>()
            .context("Reading blocks")?;
        let Some((batch_end, ..)) = batch.last() else {
            break;
        };
        previous_block = *batch_end;

        let batch = batch
            .into_par_iter()
            .map_init(
                compression::new_block_compressor,
                |compressor, (block_number, transactions, events)| {
                    let compressor = compressor
                        .as_mut()
                        .map_err(|e| anyhow::anyhow!("Creating zstd compressor: {e}"))?;
                    let payload = recompress(compressor, &transactions, events.as_deref())
                        .with_context(|| format!("Recompressing block {block_number}"))?;
                    Ok((block_number, payload))
                },
            )
            .collect::<anyhow::Result<Vec<_>>>()?;

        for (block_number, payload) in batch {
            update_stmt
                .execute(params![payload, block_number])
                .with_context(|| format!("Updating block {block_number}"))?;
        }

        if last_log.elapsed() > LOG_RATE {
            tracing::info!(
                "Migrated blocks up to {previous_block}/{last_block} ({:.2}%)",
                previous_block as f64 / last_block as f64 * 100.0
            );
            last_log = Instant::now();
        }
    }

    tracing::info!("Run VACUUM on the database to return the freed space to the file system");

    Ok(())
}

fn recompress(
    compressor: &mut zstd::bulk::Compressor<'_>,
    transactions: &[u8],
    events: Option<&[u8]>,
) -> anyhow::Result<Vec<u8>> {
    let transactions = compression::decompress_legacy_transactions(transactions)
        .context("Decompressing transactions")?;
    let events = events
        .map(compression::decompress_legacy_events)
        .transpose()
        .context("Decompressing events")?;

    BlockPayload::new(&transactions, events.as_deref())?.compress(compressor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recompresses_all_blocks() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            r"
            CREATE TABLE transactions (
                block_number INTEGER PRIMARY KEY,
                transactions BLOB NOT NULL,
                events BLOB
            );
            ",
        )
        .unwrap();

        // Spans multiple batches, with gaps because empty blocks have no row.
        let blocks: Vec<_> = (0..BATCH_SIZE as i64 * 2 + 1)
            .map(|i| {
                let transactions = format!("transactions {i}").into_bytes();
                let events = (i % 3 != 0).then(|| format!("events {i}").into_bytes());
                (i * 2, transactions, events)
            })
            .collect();
        let mut txs_compressor = compression::new_legacy_txs_compressor().unwrap();
        let mut events_compressor = compression::new_legacy_events_compressor().unwrap();
        for (block_number, transactions, events) in &blocks {
            tx.execute(
                "INSERT INTO transactions VALUES (?, ?, ?)",
                params![
                    block_number,
                    txs_compressor.compress(transactions).unwrap(),
                    events
                        .as_ref()
                        .map(|events| events_compressor.compress(events).unwrap()),
                ],
            )
            .unwrap();
        }

        migrate(&tx).unwrap();

        let migrated: Vec<_> = tx
            .prepare("SELECT block_number, transactions, events FROM transactions")
            .unwrap()
            .query_map([], |row| {
                let payload: Vec<u8> = row.get(1)?;
                assert_eq!(row.get::<_, Option<Vec<u8>>>(2)?, None);
                Ok((row.get(0)?, BlockPayload::decompress(&payload).unwrap()))
            })
            .unwrap()
            .map(|row| {
                let (block_number, payload): (i64, _) = row.unwrap();
                let (transactions, events) = payload.parts().unwrap();
                (
                    block_number,
                    transactions.to_vec(),
                    events.map(<[u8]>::to_vec),
                )
            })
            .collect();
        assert_eq!(migrated, blocks);
    }

    #[test]
    fn empty_database() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "CREATE TABLE transactions (block_number INTEGER PRIMARY KEY, transactions BLOB NOT \
             NULL, events BLOB);",
        )
        .unwrap();
        migrate(&tx).unwrap();
    }
}
