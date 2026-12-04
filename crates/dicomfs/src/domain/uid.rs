use std::{fmt, str::FromStr, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// A validated DICOM unique identifier.
///
/// A `Uid` contains only ASCII digits and dots, has 1 to 64 characters, and has no empty
/// component. These rules make a `Uid` safe to use as a path component.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uid(Arc<str>);

/// Reason why a value is not a valid [`Uid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UidError {
    #[error("UID is empty")]
    Empty,
    #[error("UID is longer than {} characters", Uid::MAX_LEN)]
    TooLong,
    #[error("UID contains a character other than a digit or '.'")]
    Character,
    #[error("UID contains an empty component")]
    EmptyComponent,
}

impl Uid {
    pub const MAX_LEN: usize = 64;

    /// Parses a UID value. Trailing NUL and space padding is removed first.
    pub fn parse(raw: &str) -> Result<Self, UidError> {
        let s = raw.trim_end_matches(['\0', ' ']);
        if s.is_empty() {
            return Err(UidError::Empty);
        }
        if s.len() > Self::MAX_LEN {
            return Err(UidError::TooLong);
        }
        if !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(UidError::Character);
        }
        if s.split('.').any(str::is_empty) {
            return Err(UidError::EmptyComponent);
        }
        Ok(Self(s.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Uid {
    type Err = UidError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl AsRef<str> for Uid {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uid({})", self.0)
    }
}

impl Serialize for Uid {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

/// Decoding validates, so stored or received data cannot bring an invalid UID in.
impl<'de> Deserialize<'de> for Uid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Uid::parse(&s).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn accepts_typical_uids() {
        for s in ["1", "1.2.840.10008.5.1.4.1.1.2", "0.0"] {
            assert_eq!(Uid::parse(s).map(|u| u.to_string()), Ok(s.to_owned()));
        }
    }

    #[test]
    fn removes_trailing_padding() {
        assert_eq!(
            Uid::parse("1.2.3\0").map(|u| u.to_string()),
            Ok("1.2.3".to_owned())
        );
        assert_eq!(
            Uid::parse("1.2.3 ").map(|u| u.to_string()),
            Ok("1.2.3".to_owned())
        );
    }

    #[test]
    fn rejects_invalid_values() {
        let cases = [
            ("", UidError::Empty),
            ("\0", UidError::Empty),
            ("../../x", UidError::Character),
            ("1/2", UidError::Character),
            (" 1.2", UidError::Character),
            ("1.2a", UidError::Character),
            ("1..2", UidError::EmptyComponent),
            (".1", UidError::EmptyComponent),
            ("1.", UidError::EmptyComponent),
            (".", UidError::EmptyComponent),
            ("..", UidError::EmptyComponent),
        ];
        for (s, e) in cases {
            assert_eq!(Uid::parse(s), Err(e), "{s:?}");
        }
        assert_eq!(Uid::parse(&"1".repeat(65)), Err(UidError::TooLong));
        assert!(Uid::parse(&"1".repeat(64)).is_ok());
    }

    #[test]
    fn decoding_validates() {
        let u: Uid = serde_json::from_str(r#""1.2.3""#).expect("valid");
        assert_eq!(serde_json::to_string(&u).expect("encodes"), r#""1.2.3""#);
        assert!(serde_json::from_str::<Uid>(r#""../x""#).is_err());
        assert!(serde_json::from_str::<Uid>(r#""""#).is_err());
    }

    proptest! {
        #[test]
        fn accepted_values_are_path_safe(s in "\\PC{0,80}") {
            if let Ok(u) = Uid::parse(&s) {
                let v = u.as_str();
                prop_assert!(!v.is_empty() && v.len() <= Uid::MAX_LEN);
                prop_assert!(v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
                prop_assert!(v.split('.').all(|c| !c.is_empty()));
                prop_assert_eq!(Uid::parse(v), Ok(u.clone()));
            }
        }

        #[test]
        fn well_formed_values_are_accepted(parts in prop::collection::vec("[0-9]{1,6}", 1..9)) {
            let s = parts.join(".");
            prop_assert_eq!(Uid::parse(&s).map(|u| u.to_string()), Ok(s));
        }
    }
}
