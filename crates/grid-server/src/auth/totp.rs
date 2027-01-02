use crate::auth::crypto::hash_token_sha256;
use crate::error::ServerError;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use totp_rs::{Algorithm, Secret, TOTP};

pub const TOTP_ISSUER: &str = "Grid";
pub const TOTP_DIGITS: usize = 6;
pub const TOTP_SKEW: u8 = 1;
pub const TOTP_STEP_SECS: u64 = 30;
pub const RECOVERY_CODE_COUNT: usize = 10;
const NONCE_LEN: usize = 12;
const AUTH_TAG_LEN: usize = 16;

pub fn encrypt_totp_secret(secret_bytes: &[u8], master_key: &[u8; 32]) -> Result<Vec<u8>, ServerError> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(master_key));
    let mut nonce_bytes = [0_u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, secret_bytes)
        .map_err(|_| ServerError::Internal("failed to encrypt TOTP secret".to_string()))?;

    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn decrypt_totp_secret(blob: &[u8], master_key: &[u8; 32]) -> Result<Vec<u8>, ServerError> {
    if blob.len() < NONCE_LEN + AUTH_TAG_LEN {
        return Err(ServerError::Internal(
            "stored TOTP secret is truncated".to_string(),
        ));
    }
    let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(master_key));
    cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| ServerError::Internal("failed to decrypt TOTP secret".to_string()))
}

pub fn generate_totp_secret() -> Result<(Vec<u8>, String), ServerError> {
    let secret = Secret::generate_secret();
    let base32 = secret.to_encoded().to_string();
    let bytes = secret
        .to_bytes()
        .map_err(|err| ServerError::Internal(format!("failed to generate TOTP secret: {err}")))?;
    Ok((bytes, base32))
}

fn build_totp(secret_bytes: &[u8], account_name: &str) -> Result<TOTP, ServerError> {
    TOTP::new(
        Algorithm::SHA1,
        TOTP_DIGITS,
        TOTP_SKEW,
        TOTP_STEP_SECS,
        secret_bytes.to_vec(),
        Some(TOTP_ISSUER.to_string()),
        account_name.to_string(),
    )
    .map_err(|err| ServerError::Internal(format!("failed to initialize TOTP: {err}")))
}

pub fn build_otpauth_uri(secret_bytes: &[u8], account_name: &str) -> Result<String, ServerError> {
    Ok(build_totp(secret_bytes, account_name)?.get_url())
}

pub fn verify_totp_code(
    secret_bytes: &[u8],
    account_name: &str,
    code: &str,
) -> Result<bool, ServerError> {
    let trimmed = code.trim();
    if trimmed.len() != TOTP_DIGITS || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(false);
    }
    let totp = build_totp(secret_bytes, account_name)?;
    totp.check_current(trimmed)
        .map_err(|err| ServerError::Internal(format!("TOTP clock error: {err}")))
}

pub fn normalize_recovery_code(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn hash_recovery_code(code: &str) -> String {
    hash_token_sha256(&normalize_recovery_code(code))
}

/// Generates single-use recovery codes returning `(plaintext, sha256_hash)` pairs.
pub fn generate_recovery_codes() -> Vec<(String, String)> {
    let mut codes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    for _ in 0..RECOVERY_CODE_COUNT {
        let mut raw = [0_u8; 8];
        OsRng.fill_bytes(&mut raw);
        let hex_code = hex::encode(raw);
        let formatted = format!(
            "{}-{}-{}-{}",
            &hex_code[0..4],
            &hex_code[4..8],
            &hex_code[8..12],
            &hex_code[12..16]
        );
        let hashed = hash_recovery_code(&formatted);
        codes.push((formatted, hashed));
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_totp_secret_roundtrip_and_tamper_check() {
        let key = [0x55_u8; 32];
        let wrong_key = [0x66_u8; 32];
        let (secret, _) = generate_totp_secret().expect("generate secret");

        let enc1 = encrypt_totp_secret(&secret, &key).expect("encrypt 1");
        let enc2 = encrypt_totp_secret(&secret, &key).expect("encrypt 2");
        assert_ne!(enc1, enc2, "random nonce must produce distinct ciphertexts");
        assert_eq!(enc1.len(), NONCE_LEN + secret.len() + AUTH_TAG_LEN);

        assert_eq!(decrypt_totp_secret(&enc1, &key).expect("decrypt"), secret);
        assert!(decrypt_totp_secret(&enc1, &wrong_key).is_err());

        let mut tampered = enc1.clone();
        tampered[NONCE_LEN] ^= 0xff;
        assert!(decrypt_totp_secret(&tampered, &key).is_err());
    }

    #[test]
    fn totp_uri_and_code_verification() {
        let (secret, base32) = generate_totp_secret().expect("generate secret");
        assert!(!base32.is_empty());
        let uri = build_otpauth_uri(&secret, "alice").expect("build uri");
        assert!(uri.starts_with("otpauth://totp/"));

        let totp = build_totp(&secret, "alice").expect("build totp");
        let valid_code = totp.generate_current().expect("generate current code");
        assert!(verify_totp_code(&secret, "alice", &valid_code).expect("verify valid"));
        assert!(!verify_totp_code(&secret, "alice", "not-a-code").expect("reject malformed"));
    }

    #[test]
    fn recovery_codes_normalize_case_whitespace_and_dashes() {
        let codes = generate_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        let (plain, hashed) = &codes[0];
        let variant = format!("  {}  ", plain.to_uppercase().replace('-', " "));
        assert_eq!(hash_recovery_code(&variant), *hashed);
    }
}
