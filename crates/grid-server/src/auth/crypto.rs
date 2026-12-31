use crate::error::ServerError;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

/// OWASP-recommended Argon2id baseline tuned for ARM64 responsiveness (19 MiB, 2 iterations, 1 lane).
pub const ARGON2_MEMORY_KIB: u32 = 19_456;
pub const ARGON2_ITERATIONS: u32 = 2;
pub const ARGON2_PARALLELISM: u32 = 1;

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
}
