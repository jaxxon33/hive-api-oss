//! Identifier validation shared by every route (`hex.ts`).

use crate::error::{Error, Res};

fn is_hex_of_len(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// True for 64 hex characters (any case).
pub fn is_hex64(value: &str) -> bool {
    is_hex_of_len(value, 64)
}

/// Trim, lowercase and require 64 hex characters.
pub fn assert_hex64(value: &str, label: &str) -> Res<String> {
    let normalized = value.trim().to_lowercase();
    if !is_hex_of_len(&normalized, 64) {
        return Err(Error::new(format!("{label} must be 64 hex characters")));
    }
    Ok(normalized)
}

/// Trim, lowercase and require 128 hex characters.
pub fn assert_hex128(value: &str, label: &str) -> Res<String> {
    let normalized = value.trim().to_lowercase();
    if !is_hex_of_len(&normalized, 128) {
        return Err(Error::new(format!("{label} must be 128 hex characters")));
    }
    Ok(normalized)
}

/// A 64-hex pubkey.
pub fn assert_hex_pubkey(value: &str) -> Res<String> {
    assert_hex64(value, "pubkey")
}

/// Trim, lowercase and require the 8-4-4-4-12 UUID layout.
pub fn assert_uuid(value: &str) -> Res<String> {
    let normalized = value.trim().to_lowercase();
    let groups: Vec<&str> = normalized.split('-').collect();
    let lens = [8usize, 4, 4, 4, 12];
    let ok = groups.len() == 5 && groups.iter().zip(lens).all(|(g, len)| is_hex_of_len(g, len));
    if !ok {
        return Err(Error::new("invalid uuid"));
    }
    Ok(normalized)
}

/// First `size` characters followed by an ellipsis, or the whole value.
pub fn short_hex(value: &str, size: usize) -> String {
    if value.chars().count() <= size {
        return value.to_string();
    }
    let head: String = value.chars().take(size).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex64_normalizes_and_rejects() {
        let upper = "AB".repeat(32);
        assert_eq!(assert_hex64(&format!(" {upper} "), "x").ok(), Some("ab".repeat(32)));
        assert_eq!(assert_hex64("zz", "root id").unwrap_err().0, "root id must be 64 hex characters");
    }

    #[test]
    fn uuid_layout() {
        assert!(assert_uuid("11111111-1111-4111-8111-111111111111").is_ok());
        assert_eq!(assert_uuid("nope").unwrap_err().0, "invalid uuid");
        assert!(assert_uuid("11111111-1111-4111-8111-11111111111").is_err());
    }
}
