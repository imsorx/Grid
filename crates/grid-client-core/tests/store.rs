use grid_client_core::store::profiles::{ProfileStore, ServerProfile, ThemeMode};
use grid_client_core::store::secrets::{
    keyring_account_key, FileSecretStore, KeyringSecretStore, SecretStore, StoredSessionTokens,
    KEYRING_SERVICE,
};
use grid_proto::{AuthTokens, DeviceId, SessionId, UserId};
use tempfile::TempDir;
use uuid::Uuid;

#[cfg(unix)]
fn assert_mode_0600(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "expected 0600 permissions on {path:?}, got {mode:o}");
}

#[test]
fn profile_store_roundtrip_and_single_active_selection() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("nested").join("profiles.json");

    let mut store = ProfileStore::load(&path).unwrap();
    assert!(store.profiles().is_empty());
    assert_eq!(store.active_profile_id(), None);

    let p1 = ServerProfile::new("lab-1", "https://192.168.1.10:8443");
    assert_eq!(p1.parse_base_url().unwrap().host_str(), Some("192.168.1.10"));
    let p2 = ServerProfile::new("lab-2", "https://192.168.1.20:8443");
    let id1 = p1.id;
    let id2 = p2.id;

    store.add_profile(p1);
    store.add_profile(p2);
    store.set_active_profile(Some(id2)).unwrap();
    store.ui_prefs_mut().theme = ThemeMode::Light;
    store.save().unwrap();

    #[cfg(unix)]
    assert_mode_0600(&path);

    let reloaded = ProfileStore::load(&path).unwrap();
    assert_eq!(reloaded.profiles().len(), 2);
    assert_eq!(reloaded.active_profile_id(), Some(id2));
    assert_eq!(reloaded.active_profile().unwrap().name, "lab-2");
    assert_eq!(reloaded.get(id1).unwrap().name, "lab-1");
    assert_eq!(reloaded.ui_prefs().theme, ThemeMode::Light);

    // Reject selecting unknown profile id.
    let mut reloaded = reloaded;
    assert!(reloaded.set_active_profile(Some(Uuid::now_v7())).is_err());
    assert_eq!(reloaded.active_profile_id(), Some(id2));

    // Removing active profile clears active_profile_id.
    assert!(reloaded.remove_profile(id2));
    assert_eq!(reloaded.active_profile_id(), None);
}

#[test]
fn profile_store_updates_pinned_fingerprint_only_explicitly() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("profiles.json");

    let mut store = ProfileStore::load(&path).unwrap();
    let profile = ServerProfile::new("lab-1", "https://10.0.0.5:8443");
    let id = profile.id;
    store.add_profile(profile);

    assert_eq!(store.get(id).unwrap().pinned_fingerprint_sha256, None);

    let fp = "AB:CD:".repeat(10) + "EF:01:23:45:67:89:AB:CD:EF:01:23:45";
    // 64 hex chars with colons and uppercase -> normalized lowercase colon-less.
    let expected = fp.replace(':', "").to_ascii_lowercase();
    assert_eq!(expected.len(), 64);

    store.pin_fingerprint(id, &fp).unwrap();
    store.save().unwrap();

    let reloaded = ProfileStore::load(&path).unwrap();
    assert_eq!(
        reloaded.get(id).unwrap().pinned_fingerprint_sha256.as_deref(),
        Some(expected.as_str())
    );

    // Reject invalid fingerprint lengths/characters.
    let mut reloaded = reloaded;
    assert!(reloaded.pin_fingerprint(id, "not-a-sha256").is_err());
}

#[test]
fn file_secret_store_fallback_roundtrip_and_delete() {
    let dir = TempDir::new().unwrap();
    let secrets_path = dir.path().join("secrets.json");
    let store = FileSecretStore::new(&secrets_path);

    let profile_id = Uuid::now_v7();
    assert_eq!(store.load_tokens(profile_id).unwrap(), None);

    let tokens = StoredSessionTokens {
        access_token: "access-abc".to_string(),
        refresh_token: "refresh-xyz".to_string(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        user_id: Some(UserId::new()),
        access_expires_at: None,
    };

    store.save_tokens(profile_id, &tokens).unwrap();

    #[cfg(unix)]
    assert_mode_0600(&secrets_path);

    assert_eq!(store.load_tokens(profile_id).unwrap().as_ref(), Some(&tokens));

    // Deleting is idempotent.
    store.delete_tokens(profile_id).unwrap();
    assert_eq!(store.load_tokens(profile_id).unwrap(), None);
    store.delete_tokens(profile_id).unwrap();

    // KeyringSecretStore with fallback works cleanly even when OS keyring has no backend.
    let fallback_path = dir.path().join("keyring-fallback.json");
    let keyring_store = KeyringSecretStore::with_fallback(FileSecretStore::new(&fallback_path));
    keyring_store.save_tokens(profile_id, &tokens).unwrap();
    assert_eq!(
        keyring_store.load_tokens(profile_id).unwrap().as_ref(),
        Some(&tokens)
    );
    keyring_store.delete_tokens(profile_id).unwrap();
    assert_eq!(keyring_store.load_tokens(profile_id).unwrap(), None);

    // Keyring metadata and token redaction checks.
    assert_eq!(KEYRING_SERVICE, "grid-desktop");
    assert_eq!(keyring_account_key(profile_id), format!("profile:{profile_id}"));

    let debug_str = format!("{tokens:?}");
    assert!(!debug_str.contains("access-abc"));
    assert!(!debug_str.contains("refresh-xyz"));

    let auth_tokens = AuthTokens {
        access_token: "secret-a".into(),
        refresh_token: "secret-r".into(),
        expires_in_secs: 900,
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
    };
    let converted = StoredSessionTokens::from_auth_tokens(&auth_tokens, tokens.user_id);
    assert_eq!(converted.access_token, "secret-a");
    assert_eq!(converted.refresh_token, "secret-r");
    assert!(converted.access_expires_at.is_some());
}
