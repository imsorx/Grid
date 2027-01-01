use crate::error::{ClientError, Result};
use crate::store::{project_dirs, write_private_file_atomic};
use grid_proto::UserId;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use uuid::Uuid;

const SNAPSHOT_VERSION: u32 = 1;

fn default_snapshot_version() -> u32 {
    SNAPSHOT_VERSION
}

fn default_true() -> bool {
    true
}

/// UI color theme preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

/// Persisted client UI preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default = "default_true")]
    pub notifications_enabled: bool,
    #[serde(default)]
    pub compact_mode: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            notifications_enabled: true,
            compact_mode: false,
        }
    }
}

/// Saved LAN server profile with optional pinned TLS fingerprint or local CA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerProfile {
    pub id: Uuid,
    pub name: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_fingerprint_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ca_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_user_id: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_connected_at: Option<OffsetDateTime>,
}

impl ServerProfile {
    /// Creates a new unpinned profile with a fresh UUIDv7 identifier.
    pub fn new(name: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            id: Uuid::now_v7(),
            name: name.into(),
            base_url: base_url.into(),
            pinned_fingerprint_sha256: None,
            local_ca_pem: None,
            last_username: None,
            last_user_id: None,
            created_at: OffsetDateTime::now_utc(),
            last_connected_at: None,
        }
    }

    /// Parses and validates `base_url` as an `http` or `https` URL with a host.
    pub fn parse_base_url(&self) -> Result<url::Url> {
        let parsed = url::Url::parse(&self.base_url)
            .map_err(|e| ClientError::Storage(format!("invalid server base_url: {e}")))?;
        match parsed.scheme() {
            "https" | "http" if parsed.host_str().is_some() => Ok(parsed),
            _ => Err(ClientError::Storage(
                "server base_url must use http or https with a valid host".into(),
            )),
        }
    }
}

/// Serializable snapshot of all saved server profiles and UI preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesSnapshot {
    #[serde(default = "default_snapshot_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<Uuid>,
    #[serde(default)]
    pub profiles: Vec<ServerProfile>,
    #[serde(default)]
    pub ui_prefs: UiPrefs,
}

impl Default for ProfilesSnapshot {
    fn default() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            active_profile_id: None,
            profiles: Vec::new(),
            ui_prefs: UiPrefs::default(),
        }
    }
}

/// Persistent store for server profiles and client UI preferences.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    path: PathBuf,
    snapshot: ProfilesSnapshot,
}

impl ProfileStore {
    /// Returns the default platform config path for `profiles.json`.
    pub fn default_path() -> Result<PathBuf> {
        Ok(project_dirs()?.config_dir().join("profiles.json"))
    }

    /// Loads `profiles.json` from `path`, returning an empty store if the file does not exist yet.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        match std::fs::read(&path) {
            Ok(bytes) => {
                let snapshot: ProfilesSnapshot = serde_json::from_slice(&bytes).map_err(|e| {
                    ClientError::Storage(format!("parse profiles {}: {e}", path.display()))
                })?;
                Ok(Self { path, snapshot })
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self {
                path,
                snapshot: ProfilesSnapshot::default(),
            }),
            Err(err) => Err(ClientError::Storage(format!(
                "read profiles {}: {err}",
                path.display()
            ))),
        }
    }

    /// Atomically writes the current snapshot to disk with `0600` permissions on Unix.
    pub fn save(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.snapshot)
            .map_err(|e| ClientError::Storage(format!("serialize profiles: {e}")))?;
        write_private_file_atomic(&self.path, &bytes)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot(&self) -> &ProfilesSnapshot {
        &self.snapshot
    }

    pub fn profiles(&self) -> &[ServerProfile] {
        &self.snapshot.profiles
    }

    pub fn active_profile_id(&self) -> Option<Uuid> {
        self.snapshot.active_profile_id
    }

    pub fn active_profile(&self) -> Option<&ServerProfile> {
        let id = self.snapshot.active_profile_id?;
        self.get(id)
    }

    pub fn get(&self, id: Uuid) -> Option<&ServerProfile> {
        self.snapshot.profiles.iter().find(|p| p.id == id)
    }

    pub fn get_mut(&mut self, id: Uuid) -> Option<&mut ServerProfile> {
        self.snapshot.profiles.iter_mut().find(|p| p.id == id)
    }

    pub fn ui_prefs(&self) -> &UiPrefs {
        &self.snapshot.ui_prefs
    }

    pub fn ui_prefs_mut(&mut self) -> &mut UiPrefs {
        &mut self.snapshot.ui_prefs
    }

    /// Adds a profile or replaces an existing entry with the same `id`.
    pub fn add_profile(&mut self, profile: ServerProfile) -> Uuid {
        let id = profile.id;
        if let Some(existing) = self.get_mut(id) {
            *existing = profile;
        } else {
            self.snapshot.profiles.push(profile);
        }
        id
    }

    /// Removes a profile by `id`, clearing `active_profile_id` if it was active.
    pub fn remove_profile(&mut self, id: Uuid) -> bool {
        let before = self.snapshot.profiles.len();
        self.snapshot.profiles.retain(|p| p.id != id);
        let removed = self.snapshot.profiles.len() < before;
        if removed && self.snapshot.active_profile_id == Some(id) {
            self.snapshot.active_profile_id = None;
        }
        removed
    }

    /// Sets the single active server profile (or clears it when `None`).
    pub fn set_active_profile(&mut self, id: Option<Uuid>) -> Result<()> {
        if let Some(target) = id {
            if self.get(target).is_none() {
                return Err(ClientError::Storage(format!("unknown profile {target}")));
            }
        }
        self.snapshot.active_profile_id = id;
        Ok(())
    }

    /// Explicitly updates the pinned SHA-256 certificate fingerprint for a profile.
    pub fn pin_fingerprint(&mut self, id: Uuid, fingerprint_sha256: &str) -> Result<()> {
        let normalized = normalize_sha256_hex(fingerprint_sha256)?;
        let profile = self
            .get_mut(id)
            .ok_or_else(|| ClientError::Storage(format!("unknown profile {id}")))?;
        profile.pinned_fingerprint_sha256 = Some(normalized);
        Ok(())
    }

    /// Clears the pinned SHA-256 certificate fingerprint for a profile.
    pub fn clear_pinned_fingerprint(&mut self, id: Uuid) -> Result<()> {
        let profile = self
            .get_mut(id)
            .ok_or_else(|| ClientError::Storage(format!("unknown profile {id}")))?;
        profile.pinned_fingerprint_sha256 = None;
        Ok(())
    }

    /// Updates the local CA PEM bundle for a profile.
    pub fn set_local_ca_pem(&mut self, id: Uuid, pem: Option<String>) -> Result<()> {
        let profile = self
            .get_mut(id)
            .ok_or_else(|| ClientError::Storage(format!("unknown profile {id}")))?;
        profile.local_ca_pem = pem;
        Ok(())
    }

    /// Records a successful connection timestamp and optional account metadata on a profile.
    pub fn touch_connected(
        &mut self,
        id: Uuid,
        username: Option<String>,
        user_id: Option<UserId>,
    ) -> Result<()> {
        let profile = self
            .get_mut(id)
            .ok_or_else(|| ClientError::Storage(format!("unknown profile {id}")))?;
        profile.last_connected_at = Some(OffsetDateTime::now_utc());
        if let Some(name) = username {
            profile.last_username = Some(name);
        }
        if let Some(uid) = user_id {
            profile.last_user_id = Some(uid);
        }
        Ok(())
    }
}

fn normalize_sha256_hex(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 64 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ClientError::Storage(
            "SHA-256 fingerprint must be 64 hex characters".into(),
        ));
    }
    Ok(cleaned)
}
