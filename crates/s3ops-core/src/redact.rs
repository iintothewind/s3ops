//! Secret handling for logs and debug output (NFR-5).

use std::fmt;

use zeroize::Zeroizing;

/// A secret string that is zeroized on drop and never printed by `Debug`.
/// It deliberately implements no `Display`; use [`SecretString::expose`] at the call site
/// that needs the plaintext.
#[derive(Clone, Default)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

/// Access key as it may appear in logs: first 4 characters followed by `****`.
pub fn redact_access_key(access_key: &str) -> String {
    let prefix: String = access_key.chars().take(4).collect();
    format!("{prefix}****")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_keeps_only_first_four_chars() {
        assert_eq!(redact_access_key("AKIAEXAMPLEKEY"), "AKIA****");
        assert_eq!(redact_access_key("ab"), "ab****");
        assert_eq!(redact_access_key("密钥密钥密钥"), "密钥密钥****");
    }

    #[test]
    fn secret_debug_hides_value() {
        let s = SecretString::from("super-secret-value");
        assert!(!format!("{s:?}").contains("super-secret-value"));
        assert_eq!(s.expose(), "super-secret-value");
    }
}
