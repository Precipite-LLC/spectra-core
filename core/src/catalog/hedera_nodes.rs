//! Hedera's consensus nodes, embedded from `hedera-nodes.toml`.
//!
//! A signed transfer goes to a node whose TLS certificate is one of these,
//! so they are reviewed here rather than taken from the mirror node that
//! serves the network's address book.

use serde::Deserialize;
use std::sync::LazyLock;

use crate::api::hedera_mirror::HederaNode;
use crate::derivation::hedera::HederaAccountId;
use crate::registry::Chain;

static HEDERA_NODES_TOML: &str = include_str!("../../data/hedera-nodes.toml");

/// The port a consensus node takes gRPC over TLS on.
const NODE_TLS_PORT: u16 = 50212;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlFile {
    nodes: Vec<TomlNode>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlNode {
    chain_id: Chain,
    account: String,
    cert_hash: String,
    hosts: Vec<std::net::Ipv4Addr>,
}

static NODES: LazyLock<Vec<(Chain, HederaNode)>> = LazyLock::new(|| {
    load(HEDERA_NODES_TOML).unwrap_or_else(|error| panic!("hedera-nodes.toml: {error}"))
});

fn load(text: &str) -> Result<Vec<(Chain, HederaNode)>, String> {
    let mut nodes: Vec<(Chain, HederaNode)> = Vec::new();
    for node in toml::from_str::<TomlFile>(text)
        .map_err(|e| e.to_string())?
        .nodes
    {
        let (chain, account) = (node.chain_id, &node.account);
        chain.hedera_network().map_err(|e| e.to_string())?;
        let id = HederaAccountId::parse(chain, account).map_err(|e| e.to_string())?;
        if nodes
            .iter()
            .any(|(other, listed)| *other == chain && listed.account == id)
        {
            return Err(format!("{chain}: {account} is listed twice"));
        }
        let cert_hash = hex::decode(&node.cert_hash)
            .ok()
            .and_then(|hash| <[u8; 48]>::try_from(hash).ok())
            .ok_or_else(|| format!("{chain}: {account} has no SHA-384 certificate hash"))?;
        if node.hosts.is_empty() {
            return Err(format!("{chain}: {account} has no host"));
        }
        nodes.push((
            chain,
            HederaNode {
                account: id,
                tls_endpoints: node
                    .hosts
                    .iter()
                    .map(|host| (host.to_string(), NODE_TLS_PORT))
                    .collect(),
                cert_hash,
            },
        ));
    }
    Ok(nodes)
}

/// `chain`'s consensus nodes, in file order; none outside Hedera.
pub(crate) fn hedera_nodes(chain: Chain) -> impl Iterator<Item = &'static HederaNode> {
    NODES
        .iter()
        .filter(move |(network, _)| *network == chain)
        .map(|(_, node)| node)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every Hedera network has more reviewed nodes than a transfer is
    /// signed for, so one whose certificate moved leaves others.
    #[test]
    fn each_hedera_network_ships_its_consensus_nodes() {
        for chain in Chain::all().filter(|chain| chain.is_hedera()) {
            assert!(
                hedera_nodes(chain).count() > crate::registry::HEDERA_SUBMISSION_NODES,
                "{chain}"
            );
        }
    }
}
