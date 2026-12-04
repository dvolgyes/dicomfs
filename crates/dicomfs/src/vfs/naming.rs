//! The single sink that turns untrusted server strings into file names.

use sha2::{Digest, Sha256};

/// Longest file name, in bytes, that Linux file systems accept.
pub const MAX: usize = 255;

/// Makes one safe name part from a server value.
///
/// Path separators, NUL and control characters become `_`, and whitespace runs become one
/// `_`. The result is never empty, `.` or `..`, and never longer than [`MAX`] bytes.
pub fn component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut gap = false;
    for c in raw.trim().chars() {
        if c.is_whitespace() {
            gap = true;
            continue;
        }
        if gap {
            out.push('_');
            gap = false;
        }
        out.push(if c == '/' || c == '\\' || c.is_control() {
            '_'
        } else {
            c
        });
    }
    if out.is_empty() || out == "." || out == ".." {
        return "_".into();
    }
    truncate(&mut out, MAX);
    out
}

/// A DICOM person name (`FAMILY^GIVEN^...`) as a name part, or `UNKNOWN`.
pub fn person(raw: Option<&str>) -> String {
    let joined = raw
        .unwrap_or_default()
        .split('^')
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let joined: Vec<&str> = joined.collect();
    if joined.is_empty() {
        "UNKNOWN".into()
    } else {
        component(&joined.join("_"))
    }
}

/// Joins name parts with `_` and appends `_<tag>`, truncating the parts so that the tag
/// survives within [`MAX`] bytes. Empty parts are skipped.
///
/// A leading `.` becomes `_`, so no entry is hidden.
pub fn join(parts: &[&str], tag: &str) -> String {
    let mut head = parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("_");
    truncate(&mut head, MAX.saturating_sub(tag.len() + 1));
    let mut name = if head.is_empty() {
        tag.to_owned()
    } else {
        format!("{head}_{tag}")
    };
    if name.starts_with('.') {
        name.replace_range(..1, "_");
    }
    name
}

/// First 8 hex digits of the SHA-256 of `parts`, each part terminated by NUL.
pub fn tag(parts: &[&str]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    let mut out = String::with_capacity(8);
    for b in &h.finalize()[..4] {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0xf)]));
    }
    out
}

fn truncate(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn safe(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && name.len() <= MAX
            && !name.contains(['/', '\0'])
    }

    #[test]
    fn replaces_separators_and_collapses_whitespace() {
        assert_eq!(component("  CHEST \t CT/ABD\\x\n"), "CHEST_CT_ABD_x");
        assert_eq!(component("../../etc"), ".._.._etc");
        assert_eq!(component(".."), "_");
        assert_eq!(component("   "), "_");
    }

    #[test]
    fn person_names_use_underscores() {
        assert_eq!(person(Some("O/BRIEN^PAT")), "O_BRIEN_PAT");
        assert_eq!(person(Some("山田^太郎")), "山田_太郎");
        assert_eq!(person(Some("^^")), "UNKNOWN");
        assert_eq!(person(None), "UNKNOWN");
    }

    #[test]
    fn join_keeps_the_tag_and_hides_nothing() {
        let long = "é".repeat(200);
        let name = join(&[&long, "x"], "0123abcd");
        assert!(name.len() <= MAX);
        assert!(name.ends_with("_0123abcd"));
        assert_eq!(join(&[".hidden", ""], "t"), "_hidden_t");
    }

    #[test]
    fn tag_separates_parts() {
        assert_eq!(tag(&["P001", ""]).len(), 8);
        assert_ne!(tag(&["AB", "C"]), tag(&["A", "BC"]));
        assert_eq!(tag(&["x"]), tag(&["x"]));
    }

    proptest! {
        #[test]
        fn component_is_always_a_safe_name(raw in any::<String>()) {
            prop_assert!(safe(&component(&raw)));
        }

        #[test]
        fn joined_names_are_safe(a in any::<String>(), b in any::<String>(), t in "[0-9a-f]{8}") {
            let name = join(&[&component(&a), &component(&b)], &t);
            prop_assert!(safe(&name));
            prop_assert!(!name.starts_with('.'));
            prop_assert!(name.ends_with(&t));
        }
    }
}
