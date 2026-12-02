//! Credentials that the client sends in the `Authorization` header.

use std::fmt;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::HeaderValue;

use crate::ConfigError;

/// How dicomfs proves its identity to the service. `Debug` hides the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Auth(HeaderValue);

impl Auth {
    /// A bearer token. Whitespace around it is removed.
    pub fn bearer(token: &str) -> Result<Self, ConfigError> {
        sensitive(format!("Bearer {}", token.trim())).ok_or(ConfigError::Token)
    }

    /// HTTP Basic authentication (RFC 7617), in UTF-8. The user name must not contain a
    /// colon, and neither value may contain control characters.
    pub fn basic(user: &str, password: &str) -> Result<Self, ConfigError> {
        if user.is_empty() || user.contains(':') || user.chars().any(char::is_control) {
            return Err(ConfigError::User);
        }
        if password.chars().any(char::is_control) {
            return Err(ConfigError::Password);
        }
        let pair = STANDARD.encode(format!("{user}:{password}"));
        sensitive(format!("Basic {pair}")).ok_or(ConfigError::Password)
    }

    pub(crate) fn header(&self) -> HeaderValue {
        self.0.clone()
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Auth(<hidden>)")
    }
}

fn sensitive(value: String) -> Option<Auth> {
    let mut v = HeaderValue::try_from(value).ok()?;
    v.set_sensitive(true);
    Some(Auth(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_tokens_are_trimmed_and_hidden() {
        let a = Auth::bearer(" s3cret\n").expect("valid");
        assert_eq!(a.header(), "Bearer s3cret");
        assert!(a.header().is_sensitive());
        assert!(!format!("{a:?}").contains("s3cret"));
        assert!(matches!(Auth::bearer("a\u{7f}b"), Err(ConfigError::Token)));
    }

    #[test]
    fn basic_credentials_follow_rfc_7617() {
        let a = Auth::basic("Aladdin", "open sesame").expect("valid");
        assert_eq!(a.header(), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert!(a.header().is_sensitive());
        assert!(!format!("{a:?}").contains("QWxh"));
        let utf8 = Auth::basic("test", "123£").expect("valid");
        assert_eq!(utf8.header(), "Basic dGVzdDoxMjPCow==");
        assert!(Auth::basic("u", "").is_ok());
        for user in ["", "a:b", "a\nb"] {
            assert!(
                matches!(Auth::basic(user, "p"), Err(ConfigError::User)),
                "{user:?}"
            );
        }
        assert!(matches!(
            Auth::basic("u", "p\r\n"),
            Err(ConfigError::Password)
        ));
    }
}
