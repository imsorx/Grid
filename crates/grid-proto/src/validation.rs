use thiserror::Error;

pub const MAX_MESSAGE_BODY_CHARS: usize = 4000;
pub const MIN_PASSWORD_CHARS: usize = 8;
pub const MAX_PASSWORD_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("username must be 3-32 lowercase alphanumeric, '_' or '-' characters, starting with alphanumeric")]
    InvalidUsername,
    #[error("channel slug must be 2-64 lowercase alphanumeric or '-' characters, without leading/trailing '-'")]
    InvalidChannelSlug,
    #[error("message body must be non-empty and at most {MAX_MESSAGE_BODY_CHARS} characters")]
    InvalidMessageBody,
    #[error("password must be at least {MIN_PASSWORD_CHARS} characters and at most {MAX_PASSWORD_BYTES} bytes")]
    InvalidPassword,
}

pub fn validate_username(username: &str) -> Result<(), ValidationError> {
    let bytes = username.as_bytes();
    if !(3..=32).contains(&bytes.len()) {
        return Err(ValidationError::InvalidUsername);
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(ValidationError::InvalidUsername);
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    {
        return Err(ValidationError::InvalidUsername);
    }
    Ok(())
}

pub fn validate_channel_slug(slug: &str) -> Result<(), ValidationError> {
    let bytes = slug.as_bytes();
    if !(2..=64).contains(&bytes.len()) {
        return Err(ValidationError::InvalidChannelSlug);
    }
    if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
        return Err(ValidationError::InvalidChannelSlug);
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(ValidationError::InvalidChannelSlug);
    }
    Ok(())
}

pub fn validate_message_body(body: &str) -> Result<(), ValidationError> {
    if body.trim().is_empty() || body.chars().count() > MAX_MESSAGE_BODY_CHARS {
        return Err(ValidationError::InvalidMessageBody);
    }
    Ok(())
}

pub fn validate_password(password: &str) -> Result<(), ValidationError> {
    if password.chars().count() < MIN_PASSWORD_CHARS || password.len() > MAX_PASSWORD_BYTES {
        return Err(ValidationError::InvalidPassword);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_usernames() {
        assert!(validate_username("alice_01").is_ok());
        assert!(validate_username("bob-2").is_ok());

        assert!(validate_username("ab").is_err());
        assert!(validate_username("alice 01").is_err());
        assert!(validate_username("Alice").is_err());
        assert!(validate_username("alice!").is_err());
        assert!(validate_username("-alice").is_err());
    }

    #[test]
    fn rejects_invalid_channel_slugs() {
        assert!(validate_channel_slug("lab-general").is_ok());
        assert!(validate_channel_slug("general").is_ok());

        assert!(validate_channel_slug("lab general").is_err());
        assert!(validate_channel_slug("-general").is_err());
        assert!(validate_channel_slug("general-").is_err());
        assert!(validate_channel_slug("Lab-General").is_err());
        assert!(validate_channel_slug("").is_err());
    }

    #[test]
    fn rejects_empty_and_overlong_message_body() {
        assert!(validate_message_body("").is_err());
        assert!(validate_message_body("   ").is_err());
        assert!(validate_message_body(&"a".repeat(4001)).is_err());
        assert!(validate_message_body(&"a".repeat(4000)).is_ok());
        assert!(validate_message_body("hello world").is_ok());
    }

    #[test]
    fn rejects_invalid_passwords() {
        assert!(validate_password("1234567").is_err());
        assert!(validate_password(&"a".repeat(129)).is_err());
        assert!(validate_password("correct-horse-battery").is_ok());
    }
}
