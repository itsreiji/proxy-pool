use crate::error::Error;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash};
use base64::{Engine, engine::general_purpose::STANDARD};

/// Credentials decoded from a `Proxy-Authorization: Basic ...` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasicCredentials {
    pub user: String,
    pub password: String,
}

/// Hash a password with Argon2id and a random salt, returning a PHC string.
pub fn hash_password(password: &str) -> Result<String, Error> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| Error::PasswordHash)
}

/// Check `password` against an Argon2id PHC hash.
///
/// Returns `Ok(false)` for a well-formed hash that does not match, and
/// `Err(Error::PasswordHash)` when the hash itself is malformed.
pub fn verify_password(hash: &str, password: &str) -> Result<bool, Error> {
    let parsed = PasswordHash::new(hash).map_err(|_| Error::PasswordHash)?;
    match Argon2::default().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(password_hash::Error::PasswordInvalid) => Ok(false),
        Err(_) => Err(Error::PasswordHash),
    }
}

/// Parse a `Basic` proxy authorization header into credentials.
///
/// The scheme is case-insensitive. The user is everything before the first
/// `:`; the password is the rest, so it may contain colons. Returns `None` for
/// any malformed header, invalid base64, non-UTF-8 payload or empty user.
pub fn parse_basic_auth(header: &str) -> Option<BasicCredentials> {
    let (scheme, encoded) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") || encoded.is_empty() {
        return None;
    }
    let decoded = STANDARD
        .decode(encoded)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    if user.is_empty() {
        return None;
    }
    Some(BasicCredentials {
        user: user.to_string(),
        password: password.to_string(),
    })
}

/// Compare two byte slices in constant time with respect to their contents.
///
/// The length is not secret: differing lengths are mixed into the result but
/// do not cause an early return.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() != b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn hash_then_verify() {
        let h = hash_password("s3cret").unwrap();
        assert!(verify_password(&h, "s3cret").unwrap());
        assert!(!verify_password(&h, "wrong").unwrap());
    }

    #[test]
    fn malformed_hash_is_an_error() {
        assert!(matches!(
            verify_password("not-a-hash", "x"),
            Err(Error::PasswordHash)
        ));
    }

    #[test]
    fn basic_auth_parses_password_with_colon() {
        let h = format!("Basic {}", STANDARD.encode("user:pa:ss"));
        assert_eq!(
            parse_basic_auth(&h),
            Some(BasicCredentials {
                user: "user".into(),
                password: "pa:ss".into()
            })
        );
    }

    #[test]
    fn basic_auth_rejects_bad_headers() {
        assert_eq!(parse_basic_auth("Bearer abc"), None);
        assert_eq!(parse_basic_auth("Basic !!!"), None);
        assert_eq!(
            parse_basic_auth(&format!("Basic {}", STANDARD.encode("nocolon"))),
            None
        );
        assert_eq!(
            parse_basic_auth(&format!("Basic {}", STANDARD.encode(":empty-user"))),
            None
        );
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn constant_time_compare_rejects_lengths_differing_by_a_multiple_of_256() {
        assert!(!constant_time_eq(&[], &[0u8; 256]));
        assert!(!constant_time_eq(&[0u8], &[0u8; 257]));
    }
}
