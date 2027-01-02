use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde::Deserialize;
use std::fmt;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8080";
pub const DEFAULT_DATA_DIR: &str = "./data";
pub const DEFAULT_ACCESS_TTL_SECS: u64 = 900;
pub const DEFAULT_REFRESH_TTL_DAYS: i64 = 30;
pub const DEFAULT_EVENT_LOG_RETENTION_ROWS: i64 = 50_000;
pub const DEFAULT_UPLOAD_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_UPLOAD_SESSION_TTL_SECS: u64 = 86_400;
pub const DEFAULT_MAX_UPLOAD_BYTES_DEFAULT: i64 = 100 * 1024 * 1024;
pub const DEFAULT_THUMB_MAX_DIM: u32 = 320;
pub const DEFAULT_JOB_INTERVAL_SECS: u64 = 300;

#[derive(Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub database_url: String,
    pub jwt_secret: String,
    pub master_key: [u8; 32],
    pub data_dir: PathBuf,
    pub access_ttl_secs: u64,
    pub refresh_ttl_days: i64,
    pub event_log_retention_rows: i64,
    pub e2ee_enabled: bool,
    pub admin_bootstrap_username: Option<String>,
    pub admin_bootstrap_password: Option<String>,
    pub admin_bootstrap_display_name: Option<String>,
    pub upload_chunk_bytes: u64,
    pub upload_session_ttl_secs: u64,
    pub max_upload_bytes_default: i64,
    pub thumb_max_dim: u32,
    pub rate_limit_enabled: bool,
    pub tls_enabled: bool,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub tls_ca_cert_path: Option<PathBuf>,
    pub mdns_enabled: bool,
    pub mdns_hostname: Option<String>,
    pub cors_allowed_origins: Vec<String>,
    pub trusted_proxies: Vec<IpAddr>,
    pub metrics_enabled: bool,
    pub job_interval_secs: u64,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bind_addr", &self.bind_addr)
            .field("database_url", &"[REDACTED]")
            .field("jwt_secret", &"[REDACTED]")
            .field("master_key", &"[REDACTED]")
            .field("data_dir", &self.data_dir)
            .field("access_ttl_secs", &self.access_ttl_secs)
            .field("refresh_ttl_days", &self.refresh_ttl_days)
            .field("event_log_retention_rows", &self.event_log_retention_rows)
            .field("e2ee_enabled", &self.e2ee_enabled)
            .field("admin_bootstrap_username", &self.admin_bootstrap_username)
            .field(
                "admin_bootstrap_password",
                &self.admin_bootstrap_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "admin_bootstrap_display_name",
                &self.admin_bootstrap_display_name,
            )
            .field("upload_chunk_bytes", &self.upload_chunk_bytes)
            .field("upload_session_ttl_secs", &self.upload_session_ttl_secs)
            .field("max_upload_bytes_default", &self.max_upload_bytes_default)
            .field("thumb_max_dim", &self.thumb_max_dim)
            .field("rate_limit_enabled", &self.rate_limit_enabled)
            .field("tls_enabled", &self.tls_enabled)
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("tls_ca_cert_path", &self.tls_ca_cert_path)
            .field("mdns_enabled", &self.mdns_enabled)
            .field("mdns_hostname", &self.mdns_hostname)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("metrics_enabled", &self.metrics_enabled)
            .field("job_interval_secs", &self.job_interval_secs)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config file {path}: {source}")]
    ParseFile {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("failed to read secret file for {var} ({path}): {source}")]
    ReadSecretFile {
        var: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("missing required configuration value: {0}")]
    MissingRequired(&'static str),
    #[error("invalid value for {name}: {reason}")]
    InvalidValue { name: &'static str, reason: String },
    #[error("invalid master key: expected 64-character hex or base64 encoding of 32 bytes")]
    InvalidMasterKey,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFileConfig {
    bind_addr: Option<String>,
    database_url: Option<String>,
    jwt_secret: Option<String>,
    master_key: Option<String>,
    data_dir: Option<PathBuf>,
    access_ttl_secs: Option<u64>,
    refresh_ttl_days: Option<i64>,
    event_log_retention_rows: Option<i64>,
    e2ee_enabled: Option<bool>,
    admin_bootstrap_username: Option<String>,
    admin_bootstrap_password: Option<String>,
    admin_bootstrap_display_name: Option<String>,
    upload_chunk_bytes: Option<u64>,
    upload_session_ttl_secs: Option<u64>,
    max_upload_bytes_default: Option<i64>,
    thumb_max_dim: Option<u32>,
    rate_limit_enabled: Option<bool>,
    tls_enabled: Option<bool>,
    tls_cert_path: Option<PathBuf>,
    tls_key_path: Option<PathBuf>,
    tls_ca_cert_path: Option<PathBuf>,
    mdns_enabled: Option<bool>,
    mdns_hostname: Option<String>,
    cors_allowed_origins: Option<Vec<String>>,
    trusted_proxies: Option<Vec<String>>,
    metrics_enabled: Option<bool>,
    job_interval_secs: Option<u64>,
}

impl Config {
    pub fn storage_env_and_file(path: Option<&Path>) -> Result<(String, PathBuf), ConfigError> {
        Self::storage_env_and_file_with(path, |key| std::env::var(key).ok())
    }

    pub fn storage_env_and_file_with<F>(
        path: Option<&Path>,
        get_env: F,
    ) -> Result<(String, PathBuf), ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let file_cfg = load_raw_file_config(path)?;
        let database_url = resolve_secret(
            "GRID_DATABASE_URL",
            "GRID_DATABASE_URL_FILE",
            file_cfg.database_url,
            &get_env,
        )?
        .filter(|s| !s.is_empty())
        .ok_or(ConfigError::MissingRequired("GRID_DATABASE_URL"))?;
        let data_dir = get_env("GRID_DATA_DIR")
            .map(PathBuf::from)
            .or(file_cfg.data_dir)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
        Ok((database_url, data_dir))
    }

    pub fn from_env_and_file(path: Option<&Path>) -> Result<Self, ConfigError> {
        Self::from_env_and_file_with(path, |key| std::env::var(key).ok())
    }

    pub fn from_env_and_file_with<F>(path: Option<&Path>, get_env: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let file_cfg = load_raw_file_config(path)?;

        let bind_addr = match get_env("GRID_BIND_ADDR").or(file_cfg.bind_addr) {
            Some(raw) => raw
                .parse::<SocketAddr>()
                .map_err(|err| ConfigError::InvalidValue {
                    name: "GRID_BIND_ADDR",
                    reason: err.to_string(),
                })?,
            None => DEFAULT_BIND_ADDR
                .parse::<SocketAddr>()
                .expect("valid default bind address"),
        };

        let database_url = resolve_secret(
            "GRID_DATABASE_URL",
            "GRID_DATABASE_URL_FILE",
            file_cfg.database_url,
            &get_env,
        )?
        .filter(|s| !s.is_empty())
        .ok_or(ConfigError::MissingRequired("GRID_DATABASE_URL"))?;

        let jwt_secret = resolve_secret(
            "GRID_JWT_SECRET",
            "GRID_JWT_SECRET_FILE",
            file_cfg.jwt_secret,
            &get_env,
        )?
        .filter(|s| !s.is_empty())
        .ok_or(ConfigError::MissingRequired("GRID_JWT_SECRET"))?;

        let master_key_raw = resolve_secret(
            "GRID_MASTER_KEY",
            "GRID_MASTER_KEY_FILE",
            file_cfg.master_key,
            &get_env,
        )?
        .filter(|s| !s.is_empty())
        .ok_or(ConfigError::MissingRequired("GRID_MASTER_KEY"))?;
        let master_key = parse_master_key(&master_key_raw)?;

        let data_dir = get_env("GRID_DATA_DIR")
            .map(PathBuf::from)
            .or(file_cfg.data_dir)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));

        let access_ttl_secs = parse_env_or_file(
            "GRID_ACCESS_TTL_SECS",
            file_cfg.access_ttl_secs,
            DEFAULT_ACCESS_TTL_SECS,
            &get_env,
        )?;
        if access_ttl_secs == 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_ACCESS_TTL_SECS",
                reason: "must be greater than 0".to_string(),
            });
        }

        let refresh_ttl_days = parse_env_or_file(
            "GRID_REFRESH_TTL_DAYS",
            file_cfg.refresh_ttl_days,
            DEFAULT_REFRESH_TTL_DAYS,
            &get_env,
        )?;
        if refresh_ttl_days <= 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_REFRESH_TTL_DAYS",
                reason: "must be greater than 0".to_string(),
            });
        }

        let event_log_retention_rows = parse_env_or_file(
            "GRID_EVENT_LOG_RETENTION_ROWS",
            file_cfg.event_log_retention_rows,
            DEFAULT_EVENT_LOG_RETENTION_ROWS,
            &get_env,
        )?;
        if event_log_retention_rows <= 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_EVENT_LOG_RETENTION_ROWS",
                reason: "must be greater than 0".to_string(),
            });
        }

        let e2ee_enabled = match get_env("GRID_E2EE_ENABLED") {
            Some(raw) => parse_bool("GRID_E2EE_ENABLED", &raw)?,
            None => file_cfg.e2ee_enabled.unwrap_or(false),
        };

        let admin_bootstrap_username = normalize_optional(
            get_env("GRID_ADMIN_USERNAME").or(file_cfg.admin_bootstrap_username),
        );
        let admin_bootstrap_password = resolve_secret(
            "GRID_ADMIN_PASSWORD",
            "GRID_ADMIN_PASSWORD_FILE",
            file_cfg.admin_bootstrap_password,
            &get_env,
        )?
        .filter(|s| !s.is_empty());
        let admin_bootstrap_display_name = normalize_optional(
            get_env("GRID_ADMIN_DISPLAY_NAME").or(file_cfg.admin_bootstrap_display_name),
        );

        let upload_chunk_bytes = parse_env_or_file(
            "GRID_UPLOAD_CHUNK_BYTES",
            file_cfg.upload_chunk_bytes,
            DEFAULT_UPLOAD_CHUNK_BYTES,
            &get_env,
        )?;
        if upload_chunk_bytes == 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_UPLOAD_CHUNK_BYTES",
                reason: "must be greater than 0".to_string(),
            });
        }

        let upload_session_ttl_secs = parse_env_or_file(
            "GRID_UPLOAD_SESSION_TTL_SECS",
            file_cfg.upload_session_ttl_secs,
            DEFAULT_UPLOAD_SESSION_TTL_SECS,
            &get_env,
        )?;
        if upload_session_ttl_secs == 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_UPLOAD_SESSION_TTL_SECS",
                reason: "must be greater than 0".to_string(),
            });
        }

        let max_upload_bytes_default = parse_env_or_file(
            "GRID_MAX_UPLOAD_BYTES_DEFAULT",
            file_cfg.max_upload_bytes_default,
            DEFAULT_MAX_UPLOAD_BYTES_DEFAULT,
            &get_env,
        )?;
        if max_upload_bytes_default <= 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_MAX_UPLOAD_BYTES_DEFAULT",
                reason: "must be greater than 0".to_string(),
            });
        }

        let thumb_max_dim = parse_env_or_file(
            "GRID_THUMB_MAX_DIM",
            file_cfg.thumb_max_dim,
            DEFAULT_THUMB_MAX_DIM,
            &get_env,
        )?;
        if thumb_max_dim == 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_THUMB_MAX_DIM",
                reason: "must be greater than 0".to_string(),
            });
        }

        let rate_limit_enabled = match get_env("GRID_RATE_LIMIT_ENABLED") {
            Some(raw) => parse_bool("GRID_RATE_LIMIT_ENABLED", &raw)?,
            None => file_cfg.rate_limit_enabled.unwrap_or(true),
        };

        let tls_enabled = match get_env("GRID_TLS_ENABLED") {
            Some(raw) => parse_bool("GRID_TLS_ENABLED", &raw)?,
            None => file_cfg.tls_enabled.unwrap_or(false),
        };

        let tls_cert_path =
            normalize_optional(get_env("GRID_TLS_CERT_PATH"))
                .map(PathBuf::from)
                .or(file_cfg.tls_cert_path);
        let tls_key_path =
            normalize_optional(get_env("GRID_TLS_KEY_PATH"))
                .map(PathBuf::from)
                .or(file_cfg.tls_key_path);
        let tls_ca_cert_path =
            normalize_optional(get_env("GRID_TLS_CA_CERT_PATH"))
                .map(PathBuf::from)
                .or(file_cfg.tls_ca_cert_path);

        let mdns_enabled = match get_env("GRID_MDNS_ENABLED") {
            Some(raw) => parse_bool("GRID_MDNS_ENABLED", &raw)?,
            None => file_cfg.mdns_enabled.unwrap_or(false),
        };
        let mdns_hostname =
            normalize_optional(get_env("GRID_MDNS_HOSTNAME").or(file_cfg.mdns_hostname));

        let cors_allowed_origins = parse_string_list(
            get_env("GRID_CORS_ALLOWED_ORIGINS"),
            file_cfg.cors_allowed_origins,
        );
        let trusted_proxies = parse_ip_list(
            "GRID_TRUSTED_PROXIES",
            get_env("GRID_TRUSTED_PROXIES"),
            file_cfg.trusted_proxies,
        )?;

        let metrics_enabled = match get_env("GRID_METRICS_ENABLED") {
            Some(raw) => parse_bool("GRID_METRICS_ENABLED", &raw)?,
            None => file_cfg.metrics_enabled.unwrap_or(true),
        };

        let job_interval_secs = parse_env_or_file(
            "GRID_JOB_INTERVAL_SECS",
            file_cfg.job_interval_secs,
            DEFAULT_JOB_INTERVAL_SECS,
            &get_env,
        )?;
        if job_interval_secs == 0 {
            return Err(ConfigError::InvalidValue {
                name: "GRID_JOB_INTERVAL_SECS",
                reason: "must be greater than 0".to_string(),
            });
        }

        Ok(Self {
            bind_addr,
            database_url,
            jwt_secret,
            master_key,
            data_dir,
            access_ttl_secs,
            refresh_ttl_days,
            event_log_retention_rows,
            e2ee_enabled,
            admin_bootstrap_username,
            admin_bootstrap_password,
            admin_bootstrap_display_name,
            upload_chunk_bytes,
            upload_session_ttl_secs,
            max_upload_bytes_default,
            thumb_max_dim,
            rate_limit_enabled,
            tls_enabled,
            tls_cert_path,
            tls_key_path,
            tls_ca_cert_path,
            mdns_enabled,
            mdns_hostname,
            cors_allowed_origins,
            trusted_proxies,
            metrics_enabled,
            job_interval_secs,
        })
    }
}

fn load_raw_file_config(path: Option<&Path>) -> Result<RawFileConfig, ConfigError> {
    match path {
        Some(p) => {
            let raw = fs::read_to_string(p).map_err(|source| ConfigError::ReadFile {
                path: p.to_path_buf(),
                source,
            })?;
            toml::from_str::<RawFileConfig>(&raw).map_err(|source| ConfigError::ParseFile {
                path: p.to_path_buf(),
                source,
            })
        }
        None => Ok(RawFileConfig::default()),
    }
}

fn resolve_secret<F>(
    var: &'static str,
    file_var: &'static str,
    from_file: Option<String>,
    get_env: &F,
) -> Result<Option<String>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(secret_path) = get_env(file_var).filter(|s| !s.trim().is_empty()) {
        let path = PathBuf::from(secret_path.trim());
        let contents =
            fs::read_to_string(&path).map_err(|source| ConfigError::ReadSecretFile {
                var: file_var,
                path,
                source,
            })?;
        return Ok(Some(trim_trailing_newlines(&contents)));
    }
    Ok(get_env(var).or(from_file))
}

fn trim_trailing_newlines(s: &str) -> String {
    s.trim_end_matches(&['\r', '\n'][..]).to_string()
}

fn normalize_optional(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_env_or_file<T, F>(
    name: &'static str,
    from_file: Option<T>,
    default: T,
    get_env: &F,
) -> Result<T, ConfigError>
where
    T: std::str::FromStr,
    T::Err: fmt::Display,
    F: Fn(&str) -> Option<String>,
{
    match get_env(name) {
        Some(raw) => raw.parse::<T>().map_err(|err| ConfigError::InvalidValue {
            name,
            reason: err.to_string(),
        }),
        None => Ok(from_file.unwrap_or(default)),
    }
}

fn parse_bool(name: &'static str, raw: &str) -> Result<bool, ConfigError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            name,
            reason: format!("expected true/false/1/0, got '{raw}'"),
        }),
    }
}

fn parse_string_list(from_env: Option<String>, from_file: Option<Vec<String>>) -> Vec<String> {
    let items: Vec<String> = match from_env {
        Some(raw) => raw.split(',').map(|s| s.to_string()).collect(),
        None => from_file.unwrap_or_default(),
    };
    items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_ip_list(
    name: &'static str,
    from_env: Option<String>,
    from_file: Option<Vec<String>>,
) -> Result<Vec<IpAddr>, ConfigError> {
    let raw_items = parse_string_list(from_env, from_file);
    let mut ips = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        let ip = item
            .parse::<IpAddr>()
            .map_err(|err| ConfigError::InvalidValue {
                name,
                reason: format!("invalid IP '{item}': {err}"),
            })?;
        ips.push(ip);
    }
    Ok(ips)
}

pub fn parse_master_key(raw: &str) -> Result<[u8; 32], ConfigError> {
    let trimmed = raw.trim();
    let decoded = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex::decode(trimmed).map_err(|_| ConfigError::InvalidMasterKey)?
    } else {
        BASE64_STANDARD
            .decode(trimmed)
            .map_err(|_| ConfigError::InvalidMasterKey)?
    };

    decoded
        .try_into()
        .map_err(|_| ConfigError::InvalidMasterKey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use uuid::Uuid;

    fn base_env() -> HashMap<String, String> {
        HashMap::from([
            (
                "GRID_DATABASE_URL".to_string(),
                "postgres://grid:pass@127.0.0.1:5432/grid".to_string(),
            ),
            ("GRID_JWT_SECRET".to_string(), "jwt-secret".to_string()),
            ("GRID_MASTER_KEY".to_string(), "ab".repeat(32)),
        ])
    }

    #[test]
    fn admin_password_file_trims_trailing_newlines() {
        let dir = std::env::temp_dir().join(format!("grid_unit_cfg_{}", Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let pw_file = dir.join("pw");
        fs::write(&pw_file, "correct-horse\r\n").unwrap();

        let mut env = base_env();
        env.insert(
            "GRID_ADMIN_PASSWORD".to_string(),
            "should-be-overridden".to_string(),
        );
        env.insert(
            "GRID_ADMIN_PASSWORD_FILE".to_string(),
            pw_file.to_string_lossy().into_owned(),
        );

        let cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned()).unwrap();
        assert_eq!(cfg.admin_bootstrap_password.as_deref(), Some("correct-horse"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn master_key_accepts_hex_and_base64_and_rejects_wrong_length() {
        let key = [0x42_u8; 32];
        assert_eq!(parse_master_key(&hex::encode(key)).unwrap(), key);
        assert_eq!(parse_master_key(&BASE64_STANDARD.encode(key)).unwrap(), key);

        assert!(matches!(
            parse_master_key(&hex::encode([0x42_u8; 16])),
            Err(ConfigError::InvalidMasterKey)
        ));
        assert!(matches!(
            parse_master_key(&BASE64_STANDARD.encode([0x42_u8; 31])),
            Err(ConfigError::InvalidMasterKey)
        ));
        assert!(matches!(
            parse_master_key("not-a-valid-key"),
            Err(ConfigError::InvalidMasterKey)
        ));
    }

    #[test]
    fn toml_file_loaded_and_overridden_by_env() {
        let dir = std::env::temp_dir().join(format!("grid_unit_toml_{}", Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("grid.toml");
        fs::write(
            &cfg_file,
            format!(
                r#"
bind_addr = "0.0.0.0:9090"
database_url = "postgres://file:pass@127.0.0.1:5432/grid"
jwt_secret = "file-secret"
master_key = "{}"
data_dir = "/var/lib/grid"
access_ttl_secs = 600
refresh_ttl_days = 14
event_log_retention_rows = 10000
e2ee_enabled = true
admin_bootstrap_username = "fileadmin"
admin_bootstrap_display_name = "File Admin"
"#,
                "11".repeat(32)
            ),
        )
        .unwrap();

        let env = HashMap::from([
            ("GRID_ACCESS_TTL_SECS".to_string(), "1200".to_string()),
            ("GRID_E2EE_ENABLED".to_string(), "0".to_string()),
        ]);

        let cfg =
            Config::from_env_and_file_with(Some(&cfg_file), |k| env.get(k).cloned()).unwrap();
        assert_eq!(cfg.bind_addr, "0.0.0.0:9090".parse().unwrap());
        assert_eq!(cfg.database_url, "postgres://file:pass@127.0.0.1:5432/grid");
        assert_eq!(cfg.jwt_secret, "file-secret");
        assert_eq!(cfg.master_key, [0x11_u8; 32]);
        assert_eq!(cfg.data_dir, PathBuf::from("/var/lib/grid"));
        assert_eq!(cfg.access_ttl_secs, 1200);
        assert_eq!(cfg.refresh_ttl_days, 14);
        assert_eq!(cfg.event_log_retention_rows, 10_000);
        assert!(!cfg.e2ee_enabled);
        assert_eq!(cfg.admin_bootstrap_username.as_deref(), Some("fileadmin"));
        assert_eq!(
            cfg.admin_bootstrap_display_name.as_deref(),
            Some("File Admin")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_redacts_secrets() {
        let env = base_env();
        let cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned()).unwrap();
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("jwt-secret"));
        assert!(!rendered.contains("postgres://grid:pass"));
        assert!(!rendered.contains(&"ab".repeat(32)));
    }

    #[test]
    fn plan2_defaults_and_parsing() {
        let env = base_env();
        let cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned()).unwrap();
        assert_eq!(cfg.upload_chunk_bytes, 2 * 1024 * 1024);
        assert_eq!(cfg.upload_session_ttl_secs, 86_400);
        assert_eq!(cfg.max_upload_bytes_default, 100 * 1024 * 1024);
        assert_eq!(cfg.thumb_max_dim, 320);
        assert!(cfg.rate_limit_enabled);
        assert!(!cfg.tls_enabled);
        assert_eq!(cfg.tls_cert_path, None);
        assert_eq!(cfg.tls_key_path, None);
        assert_eq!(cfg.tls_ca_cert_path, None);
        assert!(!cfg.mdns_enabled);
        assert_eq!(cfg.mdns_hostname, None);
        assert!(cfg.cors_allowed_origins.is_empty());
        assert!(cfg.trusted_proxies.is_empty());
        assert!(cfg.metrics_enabled);
        assert_eq!(cfg.job_interval_secs, 300);

        let dir =
            std::env::temp_dir().join(format!("grid_unit_plan2_cfg_{}", Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("grid.toml");
        fs::write(
            &cfg_file,
            format!(
                r#"
database_url = "postgres://file:pass@127.0.0.1:5432/grid"
jwt_secret = "file-secret"
master_key = "{}"
upload_chunk_bytes = 524288
upload_session_ttl_secs = 3600
max_upload_bytes_default = 52428800
thumb_max_dim = 256
rate_limit_enabled = false
tls_enabled = true
tls_cert_path = "/etc/grid/server.crt"
tls_key_path = "/etc/grid/server.key"
tls_ca_cert_path = "/etc/grid/ca.crt"
mdns_enabled = true
mdns_hostname = "grid-lab.local"
cors_allowed_origins = ["http://192.168.1.10:3000", " https://lab.local "]
trusted_proxies = ["127.0.0.1", "10.0.0.1"]
metrics_enabled = false
job_interval_secs = 60
"#,
                "22".repeat(32)
            ),
        )
        .unwrap();

        let env = HashMap::from([
            (
                "GRID_CORS_ALLOWED_ORIGINS".to_string(),
                "https://a.local, , https://b.local".to_string(),
            ),
            (
                "GRID_TRUSTED_PROXIES".to_string(),
                "127.0.0.1, ::1".to_string(),
            ),
            ("GRID_METRICS_ENABLED".to_string(), "1".to_string()),
        ]);

        let parsed =
            Config::from_env_and_file_with(Some(&cfg_file), |k| env.get(k).cloned()).unwrap();
        assert_eq!(parsed.upload_chunk_bytes, 524_288);
        assert_eq!(parsed.upload_session_ttl_secs, 3_600);
        assert_eq!(parsed.max_upload_bytes_default, 52_428_800);
        assert_eq!(parsed.thumb_max_dim, 256);
        assert!(!parsed.rate_limit_enabled);
        assert!(parsed.tls_enabled);
        assert_eq!(
            parsed.tls_cert_path,
            Some(PathBuf::from("/etc/grid/server.crt"))
        );
        assert_eq!(
            parsed.tls_key_path,
            Some(PathBuf::from("/etc/grid/server.key"))
        );
        assert_eq!(
            parsed.tls_ca_cert_path,
            Some(PathBuf::from("/etc/grid/ca.crt"))
        );
        assert!(parsed.mdns_enabled);
        assert_eq!(parsed.mdns_hostname.as_deref(), Some("grid-lab.local"));
        assert_eq!(
            parsed.cors_allowed_origins,
            vec!["https://a.local".to_string(), "https://b.local".to_string()]
        );
        assert_eq!(
            parsed.trusted_proxies,
            vec![
                "127.0.0.1".parse::<IpAddr>().unwrap(),
                "::1".parse::<IpAddr>().unwrap()
            ]
        );
        assert!(parsed.metrics_enabled);
        assert_eq!(parsed.job_interval_secs, 60);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan2_validation_rejects_invalid_values() {
        for (key, val) in [
            ("GRID_UPLOAD_CHUNK_BYTES", "0"),
            ("GRID_UPLOAD_SESSION_TTL_SECS", "0"),
            ("GRID_MAX_UPLOAD_BYTES_DEFAULT", "0"),
            ("GRID_MAX_UPLOAD_BYTES_DEFAULT", "-1"),
            ("GRID_THUMB_MAX_DIM", "0"),
            ("GRID_JOB_INTERVAL_SECS", "0"),
            ("GRID_TRUSTED_PROXIES", "not-an-ip"),
        ] {
            let mut env = base_env();
            env.insert(key.to_string(), val.to_string());
            let err = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
                .expect_err("invalid value must fail");
            assert!(
                matches!(err, ConfigError::InvalidValue { name, .. } if name == key),
                "expected InvalidValue for {key}={val}, got {err:?}"
            );
        }
    }
}
