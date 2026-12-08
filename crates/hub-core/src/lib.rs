pub mod action_bus;
pub mod contracts;
pub mod handover;

mod error;
mod models;
pub use error::*;
pub use models::*;

/// Accepts only canonical paths on the Flipper's two storage volumes.
pub fn sanitize_flipper_path(path: &str) -> Result<String, HubError> {
    let invalid = || HubError::InvalidInput("Expected a canonical /ext or /int device path".into());
    if path.len() > 255
        || path
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'\\' | b':' | b'%'))
    {
        return Err(invalid());
    }
    let mut parts = path.split('/');
    if parts.next() != Some("")
        || !matches!(parts.next(), Some("ext" | "int"))
        || parts.any(|p| p.is_empty() || matches!(p, "." | "..") || p.ends_with([' ', '.']))
    {
        return Err(invalid());
    }
    Ok(path.to_owned())
}

#[cfg(test)]
mod path_tests {
    #[test]
    fn bounds_and_roots() {
        for path in ["/ext", "/int", "/ext/apps/my tools/Игра.fap"] {
            assert!(super::sanitize_flipper_path(path).is_ok());
        }
        for path in [
            "/",
            "ext/a",
            "/ext2/a",
            "/ext/a/..",
            "/ext/a/../int",
            "/ext/.. /a",
            "/ext/%2e%2e/a",
            "/ext//a",
            "/ext/a\\b",
            "/int/a\0b",
        ] {
            assert!(super::sanitize_flipper_path(path).is_err(), "{path:?}");
        }
    }
}

pub mod ipc;
