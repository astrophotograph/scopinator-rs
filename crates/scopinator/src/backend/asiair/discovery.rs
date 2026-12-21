//! Finding ASIAIRs on the local network.
//!
//! An ASIAIR has no discovery protocol of its own that is known. It does
//! answer the ASCOM Alpaca discovery broadcast, because it serves its
//! cameras over Alpaca too. So the search is the Alpaca one, and each host
//! that answers is then asked on the ASIAIR's mount service port whether
//! it is an ASIAIR ([`is_asiair`]).

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::discovery::{Discovered, Discoverer};
use crate::error::ScopinatorError;

/// What an ASIAIR's services answer to `test_connection`.
const SERVER_CONNECTED: &str = "server connected!";

/// The longest reply line read from a host that may be anything.
const LONGEST_REPLY: u64 = 4096;

/// Whether an ASIAIR's mount service is at `address` (port 4400 on a real
/// one): it accepts a connection and answers `test_connection` the way an
/// ASIAIR does, within `timeout`. The mount service needs no key, and
/// `test_connection` changes nothing.
///
/// `false` for a port that is closed, one that stays silent, and one that
/// answers anything else.
pub async fn is_asiair(address: SocketAddr, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, probe(address))
        .await
        .unwrap_or(false)
}

async fn probe(address: SocketAddr) -> bool {
    let Ok(stream) = TcpStream::connect(address).await else {
        return false;
    };
    let (reader, mut writer) = stream.into_split();
    let request = format!("{}\r\n", json!({"id": 1, "method": "test_connection"}));
    if writer.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    // Events may come before the reply: read lines until it does.
    let mut lines = BufReader::new(tokio::io::AsyncReadExt::take(reader, LONGEST_REPLY)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            return false;
        };
        if message.get("Event").is_some() {
            continue;
        }
        return message.get("result").and_then(Value::as_str) == Some(SERVER_CONNECTED);
    }
    false
}

/// Finds ASIAIRs: the hosts that answer Alpaca discovery and are ASIAIRs.
///
/// What is found has the ASIAIR's address with its main service's port
/// (4700) and no name: nothing the ASIAIR says without a key names it. The
/// same host is also found, as an Alpaca server, by the Alpaca discoverer:
/// both backends can reach it.
///
/// **Without the `alpaca` feature this finds nothing.** It does not sweep
/// the network. An ASIAIR whose address is known needs no discovery:
/// [`DeviceManager::add_asiair`](crate::DeviceManager::add_asiair).
pub struct AsiairDiscoverer;

#[async_trait::async_trait]
impl Discoverer for AsiairDiscoverer {
    fn kind(&self) -> &'static str {
        "asiair"
    }

    #[cfg(feature = "alpaca")]
    async fn discover(&self, timeout: Duration) -> Result<Vec<Discovered>, ScopinatorError> {
        use std::net::{IpAddr, Ipv4Addr};

        use super::AsiairConfig;

        // Most of the time is for the broadcast's answers, the rest for
        // asking those hosts.
        let asking = (timeout / 4).min(Duration::from_secs(2));
        let servers = scopinator_alpaca::discovery::discover(timeout.saturating_sub(asking))
            .await
            .map_err(crate::backend::alpaca::neutral)?;
        let mut hosts: Vec<Ipv4Addr> = servers.iter().map(|server| server.address).collect();
        hosts.sort();
        hosts.dedup();

        let mut probes = tokio::task::JoinSet::new();
        for host in hosts {
            probes.spawn(async move {
                let mount = SocketAddr::new(IpAddr::V4(host), AsiairConfig::MOUNT_PORT);
                is_asiair(mount, asking).await.then_some(host)
            });
        }
        let mut found = Vec::new();
        while let Some(probe) = probes.join_next().await {
            if let Ok(Some(host)) = probe {
                found.push(Discovered::new(
                    "asiair",
                    SocketAddr::new(IpAddr::V4(host), AsiairConfig::MAIN_PORT),
                ));
            }
        }
        found.sort_by_key(|found| found.address);
        Ok(found)
    }

    #[cfg(not(feature = "alpaca"))]
    async fn discover(&self, _timeout: Duration) -> Result<Vec<Discovered>, ScopinatorError> {
        Ok(Vec::new())
    }
}
