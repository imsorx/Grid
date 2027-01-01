use crate::error::{ClientError, Result};
use crate::store::{project_dirs, write_private_file_atomic};
use grid_proto::{AuthTokens, DeviceId, SessionId, UserId};
use keyring::credential::CredentialPersistence;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// Keyring service name used for per-profile session credentials.
pub const KEYRING_SERVICE: &str = "grid-desktop";

/// Returns the keyring account key (`profile:<uuid>`) for a server profile.
pub fn keyring_account_key(profile_id: Uuid) -> String {
    format!("profile:{profile_id}")
}

/// Session tokens persisted per server profile in the secret store.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSessionTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub session_id: SessionId,
    pub device_id: DeviceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<UserId>,
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub access_expires_at: Option<OffsetDateTime>,
}

impl fmt::Debug for StoredSessionTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSessionTokens")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("session_id", &self.session_id)
            .field("device_id", &self.device_id)
            .field("user_id", &self.user_id)
            .field("access_expires_at", &self.access_expires_at)
            .finish()
    }
}

impl StoredSessionTokens {
    /// Converts a protocol `AuthTokens` payload into persisted session tokens.
    pub fn from_auth_tokens(tokens: &AuthTokens, user_id: Option<UserId>) -> Self {
        let ttl = i64::try_from(tokens.expires_in_secs).unwrap_or(i64::MAX);
        Self {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            session_id: tokens.session_id,
            device_id: tokens.device_id,
            user_id,
            access_expires_at: Some(OffsetDateTime::now_utc() + Duration::seconds(ttl)),
        }
    }
}

/// Abstraction over OS keyring and local `0600` file credential storage.
pub trait SecretStore: Send + Sync {
    fn save_tokens(&self, profile_id: Uuid, tokens: &StoredSessionTokens) -> Result<()>;
    fn load_tokens(&self, profile_id: Uuid) -> Result<Option<StoredSessionTokens>>;
    fn delete_tokens(&self, profile_id: Uuid) -> Result<()>;
}

/// Local `0600`-permissioned JSON file fallback for session credentials.
#[derive(Debug)]
pub struct FileSecretStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileSecretStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    /// Returns the default platform local data path for `secrets.json`.
    pub fn default_path() -> Result<PathBuf> {
        Ok(project_dirs()?.data_local_dir().join("secrets.json"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_map(&self) -> Result<BTreeMap<Uuid, StoredSessionTokens>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                ClientError::Storage(format!("parse secrets {}: {e}", self.path.display()))
            }),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(ClientError::Storage(format!(
                "read secrets {}: {err}",
                self.path.display()
            ))),
        }
    }

    fn write_map(&self, map: &BTreeMap<Uuid, StoredSessionTokens>) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(map)
            .map_err(|e| ClientError::Storage(format!("serialize secrets: {e}")))?;
        write_private_file_atomic(&self.path, &bytes)
    }
}

impl SecretStore for FileSecretStore {
    fn save_tokens(&self, profile_id: Uuid, tokens: &StoredSessionTokens) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| ClientError::Storage("secret store mutex poisoned".into()))?;
        let mut map = self.read_map()?;
        map.insert(profile_id, tokens.clone());
        self.write_map(&map)
    }

    fn load_tokens(&self, profile_id: Uuid) -> Result<Option<StoredSessionTokens>> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| ClientError::Storage("secret store mutex poisoned".into()))?;
        let map = self.read_map()?;
        Ok(map.get(&profile_id).cloned())
    }

    fn delete_tokens(&self, profile_id: Uuid) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| ClientError::Storage("secret store mutex poisoned".into()))?;
        let mut map = self.read_map()?;
        if map.remove(&profile_id).is_some() {
            self.write_map(&map)?;
        }
        Ok(())
    }
}

/// OS keyring credential store with optional `FileSecretStore` fallback.
#[derive(Debug)]
pub struct KeyringSecretStore {
    service: String,
    fallback: Option<FileSecretStore>,
}

impl Default for KeyringSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyringSecretStore {
    /// Creates a `KeyringSecretStore` targeting service `"grid-desktop"` without a file fallback.
    pub fn new() -> Self {
        Self {
            service: KEYRING_SERVICE.to_string(),
            fallback: None,
        }
    }

    /// Creates a `KeyringSecretStore` that falls back to `fallback` when the OS keyring is unavailable.
    pub fn with_fallback(fallback: FileSecretStore) -> Self {
        Self {
            service: KEYRING_SERVICE.to_string(),
            fallback: Some(fallback),
        }
    }

    /// Creates a `KeyringSecretStore` using the default platform `secrets.json` fallback path.
    pub fn with_default_fallback() -> Result<Self> {
        let fallback_path = FileSecretStore::default_path()?;
        Ok(Self::with_fallback(FileSecretStore::new(fallback_path)))
    }

    fn entry(&self, profile_id: Uuid) -> Result<keyring::Entry> {
        let account = keyring_account_key(profile_id);
        keyring::Entry::new(&self.service, &account)
            .map_err(|e| ClientError::Storage(format!("keyring entry init: {e}")))
    }

    fn keyring_is_persistent() -> bool {
        matches!(
            keyring::default::default_credential_builder().persistence(),
            CredentialPersistence::UntilDelete | CredentialPersistence::UntilReboot
        )
    }

    fn non_persistent_err() -> ClientError {
        ClientError::Storage("OS keyring backend is not persistent".into())
    }

    fn with_fallback_or<T>(
        &self,
        err: ClientError,
        op: impl FnOnce(&FileSecretStore) -> Result<T>,
    ) -> Result<T> {
        match self.fallback {
            Some(ref fallback) => op(fallback),
            None => Err(err),
        }
    }
}

impl SecretStore for KeyringSecretStore {
    fn save_tokens(&self, profile_id: Uuid, tokens: &StoredSessionTokens) -> Result<()> {
        if !Self::keyring_is_persistent() {
            return self.with_fallback_or(Self::non_persistent_err(), |f| {
                f.save_tokens(profile_id, tokens)
            });
        }

        let json = serde_json::to_string(tokens)
            .map_err(|e| ClientError::Storage(format!("serialize tokens: {e}")))?;

        match self.entry(profile_id).and_then(|e| {
            e.set_password(&json)
                .map_err(|err| ClientError::Storage(format!("keyring save: {err}")))
        }) {
            Ok(()) => {
                // Keep fallback clear of stale copies when keyring succeeds.
                if let Some(ref fallback) = self.fallback {
                    let _ = fallback.delete_tokens(profile_id);
                }
                Ok(())
            }
            Err(err) => self.with_fallback_or(err, |f| f.save_tokens(profile_id, tokens)),
        }
    }

    fn load_tokens(&self, profile_id: Uuid) -> Result<Option<StoredSessionTokens>> {
        if !Self::keyring_is_persistent() {
            return self.with_fallback_or(Self::non_persistent_err(), |f| {
                f.load_tokens(profile_id)
            });
        }

        let entry = match self.entry(profile_id) {
            Ok(entry) => entry,
            Err(err) => return self.with_fallback_or(err, |f| f.load_tokens(profile_id)),
        };

        match entry.get_password() {
            Ok(raw) => {
                let parsed = serde_json::from_str(&raw).map_err(|e| {
                    ClientError::Storage(format!("parse keyring tokens: {e}"))
                })?;
                Ok(Some(parsed))
            }
            Err(keyring::Error::NoEntry) => match self.fallback {
                Some(ref fallback) => fallback.load_tokens(profile_id),
                None => Ok(None),
            },
            Err(err) => self.with_fallback_or(
                ClientError::Storage(format!("keyring load: {err}")),
                |f| f.load_tokens(profile_id),
            ),
        }
    }

    fn delete_tokens(&self, profile_id: Uuid) -> Result<()> {
        let keyring_res = if !Self::keyring_is_persistent() {
            Err(Self::non_persistent_err())
        } else {
            match self.entry(profile_id) {
                Ok(entry) => match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(err) => Err(ClientError::Storage(format!("keyring delete: {err}"))),
                },
                Err(err) => Err(err),
            }
        };

        if let Some(ref fallback) = self.fallback {
            fallback.delete_tokens(profile_id)?;
            Ok(())
        } else {
            keyring_res
        }
    }
}
