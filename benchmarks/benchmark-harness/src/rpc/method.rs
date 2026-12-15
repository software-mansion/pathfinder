use serde::{Deserialize, Deserializer, Serialize, Serializer};
use strum::{Display, EnumIter, IntoEnumIterator, IntoStaticStr};

/// A JSON-RPC method the load is measured on. `starknet_getEvents` is
/// measured with two kinds of filter.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, EnumIter, IntoStaticStr,
)]
#[strum(prefix = "starknet_", serialize_all = "camelCase")]
pub enum Method {
    GetBlockWithTxHashes,
    GetBlockWithReceipts,
    GetStateUpdate,
    GetTransactionByHash,
    GetTransactionByBlockIdAndIndex,
    GetTransactionReceipt,
    GetStorageAt,
    GetNonce,
    GetClassAt,
    GetClassHashAt,
    // TODO: Measure `starknet_getClass`. The sampled blocks rarely declare or
    // deploy a class, so too few class hashes are found to request.
    /// One contract's events with a key, over 100 blocks.
    #[strum(serialize = "getEvents (address + key)")]
    GetEventsAddressAndKey,
    /// Events with a key from any contract, over 1000 blocks.
    #[strum(serialize = "getEvents (key only)")]
    GetEventsKeyOnly,
    /// `balanceOf` on the fee token.
    Call,
    EstimateFee,
    TraceTransaction,
    TraceBlockTransactions,
    GetStorageProof,
}

impl Method {
    /// The name sent in the request.
    pub fn rpc_name(self) -> &'static str {
        match self {
            Self::GetEventsAddressAndKey | Self::GetEventsKeyOnly => "starknet_getEvents",
            _ => self.into(),
        }
    }
}

impl Serialize for Method {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.into())
    }
}

impl<'de> Deserialize<'de> for Method {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        // Not strum's `EnumString`, which leaves out the prefix.
        Self::iter()
            .find(|&method| <&str>::from(method) == name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown method {name}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_methods_like_the_spec() {
        assert_eq!(
            Method::GetTransactionByBlockIdAndIndex.rpc_name(),
            "starknet_getTransactionByBlockIdAndIndex"
        );
        assert_eq!(Method::GetClassHashAt.rpc_name(), "starknet_getClassHashAt");
        assert_eq!(Method::GetEventsKeyOnly.rpc_name(), "starknet_getEvents");
    }
}
