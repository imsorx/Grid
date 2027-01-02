use crate::error::ServerError;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use grid_proto::{DeviceId, SessionId, UserId};
use jsonwebtoken::{
    decode, encode, Algorithm as JwtAlgorithm, DecodingKey, EncodingKey, Header, Validation,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use time::OffsetDateTime;
use uuid::Uuid;

/// OWASP-recommended Argon2id baseline tuned for ARM64 responsiveness (19 MiB, 2 iterations, 1 lane).
pub const ARGON2_MEMORY_KIB: u32 = 19_456;
pub const ARGON2_ITERATIONS: u32 = 2;
pub const ARGON2_PARALLELISM: u32 = 1;

pub const ACCESS_TOKEN_TYP: &str = "access";
pub const TOTP_PENDING_TOKEN_TYP: &str = "totp_pending";
pub const TOTP_CHALLENGE_TTL_SECS: u64 = 300;
pub const TOTP_CHALLENGE_LEEWAY_SECS: u64 = 5;
const REFRESH_TOKEN_BYTES: usize = 32;

static DUMMY_PASSWORD_HASH: OnceLock<String> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AccessClaims {
    sub: String,
    sid: String,
    did: String,
    typ: String,
    iat: i64,
    exp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TotpPendingClaims {
    sub: String,
    jti: String,
    device_name: String,
    device_platform: String,
    typ: String,
    iat: i64,
    exp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessTokenClaims {
    pub user_id: UserId,
    pub session_id: SessionId,
    pub device_id: DeviceId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TotpChallengeClaims {
    pub user_id: UserId,
    pub jti: Uuid,
    pub expires_at: OffsetDateTime,
    pub device_name: String,
    pub device_platform: String,
}

fn build_argon2() -> Result<Argon2<'static>, ServerError> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_ITERATIONS,
        ARGON2_PARALLELISM,
        None,
    )
    .map_err(|err| ServerError::Internal(format!("invalid argon2 parameters: {err}")))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

pub async fn hash_password(password: String) -> Result<String, ServerError> {
    tokio::task::spawn_blocking(move || {
        let argon2 = build_argon2()?;
        let salt = SaltString::generate(&mut OsRng);
        argon2
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|err| ServerError::Internal(format!("password hashing failed: {err}")))
    })
    .await
    .map_err(|err| ServerError::Internal(format!("password hashing task failed: {err}")))?
}

pub async fn verify_password(password: String, password_hash: String) -> Result<bool, ServerError> {
    tokio::task::spawn_blocking(move || {
        let parsed = PasswordHash::new(&password_hash)
            .map_err(|err| ServerError::Internal(format!("invalid password hash format: {err}")))?;
        let argon2 = build_argon2()?;
        match argon2.verify_password(password.as_bytes(), &parsed) {
            Ok(()) => Ok(true),
            Err(argon2::password_hash::Error::Password) => Ok(false),
            Err(err) => Err(ServerError::Internal(format!(
                "password verification failed: {err}"
            ))),
        }
    })
    .await
    .map_err(|err| ServerError::Internal(format!("password verification task failed: {err}")))?
}

pub async fn dummy_password_hash() -> Result<&'static str, ServerError> {
    if let Some(existing) = DUMMY_PASSWORD_HASH.get() {
        return Ok(existing.as_str());
    }
    let computed = hash_password("grid-dummy-password-for-timing-equalization".to_string()).await?;
    let _ = DUMMY_PASSWORD_HASH.set(computed);
    Ok(DUMMY_PASSWORD_HASH
        .get()
        .expect("dummy password hash initialized")
        .as_str())
}

pub fn encode_access_token(
    user_id: UserId,
    session_id: SessionId,
    device_id: DeviceId,
    jwt_secret: &str,
    ttl_secs: u64,
) -> Result<String, ServerError> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let ttl = i64::try_from(ttl_secs)
        .map_err(|_| ServerError::Internal("access token TTL overflow".to_string()))?;
    let claims = AccessClaims {
        sub: user_id.to_string(),
        sid: session_id.to_string(),
        did: device_id.to_string(),
        typ: ACCESS_TOKEN_TYP.to_string(),
        iat: now,
        exp: now.saturating_add(ttl),
    };
    encode(
        &Header::new(JwtAlgorithm::HS256),
        &claims,
        &EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .map_err(|err| ServerError::Internal(format!("failed to encode access token: {err}")))
}

pub fn decode_access_token(
    token: &str,
    jwt_secret: &str,
) -> Result<AccessTokenClaims, ServerError> {
    let mut validation = Validation::new(JwtAlgorithm::HS256);
    validation.validate_exp = true;

    let data = decode::<AccessClaims>(
        token,
        &DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .map_err(|_| ServerError::Unauthorized("invalid or expired access token".to_string()))?;

    if data.claims.typ != ACCESS_TOKEN_TYP {
        return Err(ServerError::Unauthorized("invalid token type".to_string()));
    }

    let user_id = Uuid::parse_str(&data.claims.sub)
        .map(UserId::from_uuid)
        .map_err(|_| ServerError::Unauthorized("invalid token subject".to_string()))?;
    let session_id = Uuid::parse_str(&data.claims.sid)
        .map(SessionId::from_uuid)
        .map_err(|_| ServerError::Unauthorized("invalid token session".to_string()))?;
    let device_id = Uuid::parse_str(&data.claims.did)
        .map(DeviceId::from_uuid)
        .map_err(|_| ServerError::Unauthorized("invalid token device".to_string()))?;

    Ok(AccessTokenClaims {
        user_id,
        session_id,
        device_id,
    })
}

pub fn encode_totp_challenge_token(
    user_id: UserId,
    device_name: &str,
    device_platform: &str,
    jwt_secret: &str,
) -> Result<String, ServerError> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let claims = TotpPendingClaims {
        sub: user_id.to_string(),
        jti: Uuid::now_v7().to_string(),
        device_name: device_name.to_string(),
        device_platform: device_platform.to_string(),
        typ: TOTP_PENDING_TOKEN_TYP.to_string(),
        iat: now,
        exp: now.saturating_add(TOTP_CHALLENGE_TTL_SECS as i64),
    };
    encode(
        &Header::new(JwtAlgorithm::HS256),
        &claims,
        &EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .map_err(|err| ServerError::Internal(format!("failed to encode totp challenge token: {err}")))
}

pub fn decode_totp_challenge_token(
    token: &str,
    jwt_secret: &str,
) -> Result<TotpChallengeClaims, ServerError> {
    let mut validation = Validation::new(JwtAlgorithm::HS256);
    validation.validate_exp = true;
    validation.leeway = TOTP_CHALLENGE_LEEWAY_SECS;

    let data = decode::<TotpPendingClaims>(
        token,
        &DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .map_err(|_| ServerError::Unauthorized("invalid or expired 2FA challenge".to_string()))?;

    if data.claims.typ != TOTP_PENDING_TOKEN_TYP {
        return Err(ServerError::Unauthorized(
            "invalid challenge token type".to_string(),
        ));
    }

    let user_id = Uuid::parse_str(&data.claims.sub)
        .map(UserId::from_uuid)
        .map_err(|_| ServerError::Unauthorized("invalid challenge subject".to_string()))?;
    let jti = Uuid::parse_str(&data.claims.jti)
        .map_err(|_| ServerError::Unauthorized("invalid challenge id".to_string()))?;
    let expires_at = OffsetDateTime::from_unix_timestamp(data.claims.exp)
        .map_err(|_| ServerError::Unauthorized("invalid challenge expiry".to_string()))?;

    Ok(TotpChallengeClaims {
        user_id,
        jti,
        expires_at,
        device_name: data.claims.device_name,
        device_platform: data.claims.device_platform,
    })
}

pub fn generate_refresh_token() -> String {
    let mut bytes = [0_u8; REFRESH_TOKEN_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn hash_token_sha256(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hash_and_verify_argon2id_roundtrip() {
        let hash = hash_password("correct-horse-battery".to_string())
            .await
            .expect("hash password");
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));

        assert!(verify_password("correct-horse-battery".to_string(), hash.clone())
            .await
            .expect("verify matching password"));
        assert!(!verify_password("wrong-password".to_string(), hash)
            .await
            .expect("verify non-matching password"));
    }

    #[tokio::test]
    async fn verify_rejects_malformed_hash() {
        let err = verify_password("password".to_string(), "not-a-phc-hash".to_string())
            .await
            .expect_err("malformed hash must error");
        assert!(matches!(err, ServerError::Internal(_)));
    }

    #[test]
    fn jwt_enforces_distinct_typ_claims() {
        let secret = "unit-test-secret";
        let uid = UserId::new();
        let sid = SessionId::new();
        let did = DeviceId::new();

        let access = encode_access_token(uid, sid, did, secret, 900).expect("encode access");
        let parsed = decode_access_token(&access, secret).expect("decode access");
        assert_eq!(parsed.user_id, uid);
        assert_eq!(parsed.session_id, sid);
        assert_eq!(parsed.device_id, did);

        let challenge = encode_totp_challenge_token(uid, "Phone", "ios", secret)
            .expect("encode totp challenge");
        let challenge2 = encode_totp_challenge_token(uid, "Phone", "ios", secret)
            .expect("encode second totp challenge");
        let parsed_challenge =
            decode_totp_challenge_token(&challenge, secret).expect("decode totp challenge");
        let parsed_challenge2 =
            decode_totp_challenge_token(&challenge2, secret).expect("decode second challenge");
        assert_eq!(parsed_challenge.user_id, uid);
        assert_eq!(parsed_challenge.device_name, "Phone");
        assert_eq!(parsed_challenge.device_platform, "ios");
        assert_ne!(parsed_challenge.jti, parsed_challenge2.jti);

        assert!(decode_access_token(&challenge, secret).is_err());
        assert!(decode_totp_challenge_token(&access, secret).is_err());
        assert!(decode_access_token(&access, "wrong-secret").is_err());
    }

    #[test]
    fn totp_challenge_uses_5s_leeway() {
        let secret = "unit-test-secret";
        let now = OffsetDateTime::now_utc().unix_timestamp();

        let within_leeway = TotpPendingClaims {
            sub: UserId::new().to_string(),
            jti: Uuid::now_v7().to_string(),
            device_name: "Phone".to_string(),
            device_platform: "ios".to_string(),
            typ: TOTP_PENDING_TOKEN_TYP.to_string(),
            iat: now - 302,
            exp: now - 2,
        };
        let tok_ok = encode(
            &Header::new(JwtAlgorithm::HS256),
            &within_leeway,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("encode within leeway");
        assert!(decode_totp_challenge_token(&tok_ok, secret).is_ok());

        let past_leeway = TotpPendingClaims {
            exp: now - 10,
            ..within_leeway
        };
        let tok_expired = encode(
            &Header::new(JwtAlgorithm::HS256),
            &past_leeway,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("encode past leeway");
        assert!(decode_totp_challenge_token(&tok_expired, secret).is_err());
    }

    #[tokio::test]
    async fn dummy_password_hash_is_cached_argon2id() {
        let h1 = dummy_password_hash().await.expect("first dummy hash");
        let h2 = dummy_password_hash().await.expect("second dummy hash");
        assert_eq!(h1, h2);
        assert!(h1.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(!verify_password("wrong-password".to_string(), h1.to_string())
            .await
            .expect("verify dummy hash"));
    }

    #[test]
    fn refresh_token_is_random_and_sha256_hashed() {
        let t1 = generate_refresh_token();
        let t2 = generate_refresh_token();
        assert_ne!(t1, t2);
        assert_eq!(hash_token_sha256(&t1).len(), 64);
        assert_eq!(hash_token_sha256(&t1), hash_token_sha256(&t1));
        assert_ne!(hash_token_sha256(&t1), hash_token_sha256(&t2));
    }
}
