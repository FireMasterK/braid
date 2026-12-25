//! Device id and name validation.
//!
//! Peers apply these same rules before trusting an id or showing a name, so the
//! checks here are deliberately strict.

/// Returns `true` when `id` is a syntactically valid KDE Connect device id.
///
/// The grammar is 32 to 38 characters drawn from `[A-Za-z0-9_-]`. Real devices
/// send either a 32 character hex/`-` uuid-ish string or a longer
/// `<platform>:<hex>` / hostname-flavoured id.
pub fn validate_device_id(id: &str) -> bool {
    let len = id.len();
    (32..=38).contains(&len)
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Strip every character KDE Connect forbids in a device name.
///
/// The forbidden set is `"',;:.!?()[]<>`; everything else is kept.
pub fn sanitize_device_name(name: &str) -> String {
    name.chars()
        .filter(|c| {
            !matches!(
                c,
                '"' | '\'' | ',' | ';' | ':' | '.' | '!' | '?' | '(' | ')' | '[' | ']' | '<' | '>'
            )
        })
        .collect()
}

/// Returns `true` when `name` is acceptable as-is.
///
/// A name must be 1-32 characters (after trimming), contain at least one
/// non-whitespace character, and contain no forbidden punctuation.
pub fn validate_device_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().count() > 32 {
        return false;
    }
    !name.chars().any(|c| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ':' | '.' | '!' | '?' | '(' | ')' | '[' | ']' | '<' | '>'
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_typical_peer_ids() {
        assert!(validate_device_id("9d5b2f1338c94a95ac5eefc0ad2b9d91"));
        assert!(validate_device_id("a1b2c3d4e5f60718293a4b5c6d7e8f90"));
        assert!(validate_device_id("9d5b2f13_38c9-4a95ac5eefc0ad2b9d91"));
        assert!(validate_device_id("ABCDEF0123456789abcdef0123456789abcd"));
    }

    #[test]
    fn rejects_bad_ids() {
        assert!(!validate_device_id(""));
        assert!(!validate_device_id("too-short"));
        assert!(!validate_device_id("9d5b2f1338c94a95ac5eefc0ad2b9d9!"));
        assert!(!validate_device_id(&"a".repeat(39)));
    }

    #[test]
    fn name_rules_are_enforced() {
        assert!(validate_device_name("workstation"));
        assert!(!validate_device_name("workstation,pc"));
        assert!(!validate_device_name("   "));
        assert!(!validate_device_name(&"a".repeat(33)));
        assert_eq!(sanitize_device_name("workstation, p.c!"), "workstation pc");
    }
}
