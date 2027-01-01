use crate::error::{ClientError, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::BTreeMap;
use std::net::IpAddr;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// mDNS service type advertised by Grid servers.
pub const SERVICE_TYPE: &str = "_grid._tcp.local.";

/// Supported Grid mDNS TXT protocol version.
const SUPPORTED_PROTOCOL_VERSION: &str = "1";

/// A Grid server discovered on the local LAN via mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredServer {
    pub fullname: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    pub tls_fingerprint: Option<String>,
    pub protocol_version: String,
}

/// Parses an `mdns_sd::ServiceInfo` record for `_grid._tcp.local.` into a [`DiscoveredServer`].
///
/// Returns `None` if the service type or protocol version (`v`) does not match.
pub fn parse_mdns_service_info(info: &ServiceInfo) -> Option<DiscoveredServer> {
    if info.get_type() != SERVICE_TYPE {
        return None;
    }

    let version = info.get_property_val_str("v")?.trim();
    if version != SUPPORTED_PROTOCOL_VERSION {
        return None;
    }

    let raw_fp = info
        .get_property_val_str("tls")
        .or_else(|| info.get_property_val_str("fp"));
    let tls_fingerprint = raw_fp
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .map(str::to_string);

    let fullname = info.get_fullname().to_string();
    let instance_name = fullname
        .strip_suffix(&format!(".{SERVICE_TYPE}"))
        .unwrap_or(&fullname)
        .to_string();
    let name = info
        .get_property_val_str("name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(instance_name);

    let host = info.get_hostname().trim_end_matches('.').to_string();
    let mut addresses: Vec<IpAddr> = info.get_addresses().iter().copied().collect();
    addresses.sort();

    Some(DiscoveredServer {
        fullname,
        name,
        host,
        port: info.get_port(),
        addresses,
        tls_fingerprint,
        protocol_version: version.to_string(),
    })
}

/// Background LAN mDNS browser publishing [`DiscoveredServer`] snapshots to a `watch` channel.
pub struct MdnsBrowser {
    daemon: Option<ServiceDaemon>,
    rx: watch::Receiver<Vec<DiscoveredServer>>,
    task: JoinHandle<()>,
}

impl MdnsBrowser {
    /// Starts browsing `_grid._tcp.local.` on the local network.
    pub fn start() -> Result<Self> {
        let daemon = ServiceDaemon::new()
            .map_err(|e| ClientError::Network(format!("mDNS daemon start failed: {e}")))?;
        let events = daemon
            .browse(SERVICE_TYPE)
            .map_err(|e| ClientError::Network(format!("mDNS browse failed: {e}")))?;

        let (tx, rx) = watch::channel(Vec::new());
        let task = tokio::spawn(async move {
            let mut servers: BTreeMap<String, DiscoveredServer> = BTreeMap::new();
            while let Ok(event) = events.recv_async().await {
                let changed = match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let key = info.get_fullname().to_string();
                        if let Some(parsed) = parse_mdns_service_info(&info) {
                            servers.insert(key, parsed);
                            true
                        } else {
                            servers.remove(&key).is_some()
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => servers.remove(&fullname).is_some(),
                    ServiceEvent::SearchStopped(_) => break,
                    _ => false,
                };
                if changed {
                    let snapshot: Vec<DiscoveredServer> = servers.values().cloned().collect();
                    if tx.send(snapshot).is_err() {
                        break;
                    }
                }
            }
        });

        Ok(Self {
            daemon: Some(daemon),
            rx,
            task,
        })
    }

    /// Returns a `watch::Receiver` that yields updated snapshots of discovered LAN servers.
    pub fn subscribe(&self) -> watch::Receiver<Vec<DiscoveredServer>> {
        self.rx.clone()
    }

    /// Returns the latest snapshot of discovered LAN servers.
    pub fn snapshot(&self) -> Vec<DiscoveredServer> {
        self.rx.borrow().clone()
    }

    /// Stops browsing and shuts down the underlying mDNS daemon.
    pub fn shutdown(mut self) {
        self.task.abort();
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.stop_browse(SERVICE_TYPE);
            let _ = daemon.shutdown();
        }
    }
}

impl Drop for MdnsBrowser {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.stop_browse(SERVICE_TYPE);
            let _ = daemon.shutdown();
        }
    }
}
