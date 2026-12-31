use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::time::Duration;
use thiserror::Error;

pub const SERVICE_TYPE: &str = "_grid._tcp.local.";
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum MdnsError {
    #[error("service name must not be empty")]
    InvalidServiceName,
    #[error("mDNS hostname must not be empty or dot-only")]
    InvalidHostname,
    #[error("mDNS error: {0}")]
    Daemon(#[from] mdns_sd::Error),
}

/// Builds the TXT record key/value properties advertised for `_grid._tcp.local.`.
pub fn build_service_properties(tls_fingerprint: Option<&str>) -> Vec<(String, String)> {
    let tls_value = tls_fingerprint
        .filter(|s| !s.is_empty())
        .unwrap_or("none")
        .to_string();
    vec![
        ("v".to_string(), "1".to_string()),
        ("tls".to_string(), tls_value),
    ]
}

/// Normalizes a hostname for mDNS and TLS SANs, returning the lowercase dot-less `.local` DNS name.
pub fn normalize_dns_hostname(raw: &str) -> Result<String, MdnsError> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
        return Err(MdnsError::InvalidHostname);
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(prefix) = lowered.strip_suffix(".local") {
        if prefix.trim_end_matches('.').is_empty() {
            return Err(MdnsError::InvalidHostname);
        }
        Ok(lowered)
    } else {
        Ok(format!("{lowered}.local"))
    }
}

fn normalize_hostname(hostname: Option<&str>, service_name: &str) -> Result<String, MdnsError> {
    let dns_name = match hostname.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => normalize_dns_hostname(raw)?,
        None => format!("{}.local", sanitize_dns_label(service_name)),
    };
    Ok(format!("{dns_name}."))
}

fn sanitize_dns_label(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "grid".to_string()
    } else {
        trimmed.to_string()
    }
}

pub struct MdnsResponder {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsResponder {
    /// Starts advertising `_grid._tcp.local.` on the local LAN.
    pub fn start(
        service_name: &str,
        port: u16,
        tls_fingerprint: Option<&str>,
        hostname: Option<&str>,
    ) -> Result<Self, MdnsError> {
        let name = service_name.trim();
        if name.is_empty() {
            return Err(MdnsError::InvalidServiceName);
        }

        let daemon = ServiceDaemon::new()?;
        let host_name = normalize_hostname(hostname, name)?;
        let properties = build_service_properties(tls_fingerprint);
        let info = ServiceInfo::new(SERVICE_TYPE, name, &host_name, "", port, properties.as_slice())?
            .enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        daemon.register(info)?;
        tracing::info!(service = %fullname, host = %host_name, port, "mDNS responder started");

        Ok(Self { daemon, fullname })
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    /// Gracefully unregisters the service and shuts down the mDNS daemon.
    pub fn shutdown(self) {
        match self.daemon.unregister(&self.fullname) {
            Ok(rx) => {
                let _ = rx.recv_timeout(SHUTDOWN_WAIT);
            }
            Err(err) => {
                tracing::warn!(service = %self.fullname, error = %err, "mDNS unregister failed");
            }
        }
        match self.daemon.shutdown() {
            Ok(rx) => {
                let _ = rx.recv_timeout(SHUTDOWN_WAIT);
            }
            Err(err) => {
                tracing::warn!(error = %err, "mDNS daemon shutdown failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_dns_hostname_handles_bare_trailing_dot_and_local_names() {
        assert_eq!(normalize_dns_hostname("mybox").unwrap(), "mybox.local");
        assert_eq!(
            normalize_dns_hostname("grid.local.").unwrap(),
            "grid.local"
        );
        assert_eq!(
            normalize_dns_hostname("lab.local").unwrap(),
            "lab.local"
        );
        assert_eq!(
            normalize_dns_hostname("  MyBox.LOCAL.. ").unwrap(),
            "mybox.local"
        );
        assert_eq!(
            normalize_hostname(Some("mybox"), "Grid").unwrap(),
            "mybox.local."
        );
        assert_eq!(
            normalize_hostname(Some("grid.local."), "Grid").unwrap(),
            "grid.local."
        );
        assert_eq!(
            normalize_hostname(None, "Chem Lab").unwrap(),
            "chem-lab.local."
        );

        for invalid in ["", "   ", ".", "...", ".local", ".local.", "local", "LOCAL."] {
            assert!(
                matches!(
                    normalize_dns_hostname(invalid),
                    Err(MdnsError::InvalidHostname)
                ),
                "expected InvalidHostname for {invalid:?}"
            );
        }
    }
}
