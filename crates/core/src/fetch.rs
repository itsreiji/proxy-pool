//! Fetch wire syntax and exact operator approvals, without DNS or I/O.
//!
//! Approval here is necessary but not sufficient for egress: the provider must
//! independently enforce public destinations at connection time and TLS identity.
//! Origins are canonical ASCII HTTPS origins (default port 443 omitted), with
//! no trailing slash. Paths remain escaped; they are never decoded or joined.

use std::fmt;

use crate::config::{Capability, EndpointAuth, EndpointConfig};

/// Maximum bytes in a single `x-relay-target` value, also applied to approvals.
pub const MAX_ORIGIN_BYTES: usize = 2048;
/// Maximum bytes in a single `x-relay-path`, including its optional query.
pub const MAX_PATH_BYTES: usize = 8192;
pub const FETCH_PATH: &str = "/fetch";

#[derive(Debug, thiserror::Error)]
#[error("invalid fetch destination")]
pub struct FetchError;

#[derive(Clone, PartialEq, Eq)]
pub struct FetchTarget {
    origin: String,
    path: String,
}

impl fmt::Debug for FetchTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FetchTarget(<redacted>)")
    }
}

impl FetchTarget {
    /// Pass every occurrence of each header, without comma merging duplicates.
    pub fn from_wire(targets: &[&str], paths: &[&str]) -> Result<Self, FetchError> {
        let ([origin], [path]) = (targets, paths) else {
            return Err(FetchError);
        };
        validate_origin(origin)?;
        validate_path(path)?;
        let composed = format!("{origin}{path}");
        let parsed = url::Url::parse(&composed).map_err(|_| FetchError)?;
        // Reject normalization (including escaped dot segments), not just an
        // authority change. Signing and forwarding must see the same bytes.
        if parsed.as_str() != composed || parsed.origin().ascii_serialization() != *origin {
            return Err(FetchError);
        }
        Ok(Self {
            origin: (*origin).into(),
            path: (*path).into(),
        })
    }
    pub fn url(&self) -> String {
        format!("{}{}", self.origin, self.path)
    }
    pub fn origin(&self) -> &str {
        &self.origin
    }
    pub fn path(&self) -> &str {
        &self.path
    }
}

pub struct OriginPolicy {
    origins: Vec<String>,
}

impl OriginPolicy {
    /// Validate operator configuration separately; one invalid entry rejects
    /// the entire policy. An empty policy authorizes no fetch destinations.
    pub fn new(origins: &[String]) -> Result<Self, FetchError> {
        for origin in origins {
            validate_origin(origin)?;
        }
        Ok(Self {
            origins: origins.to_vec(),
        })
    }
    pub fn allows(&self, target: &FetchTarget) -> bool {
        self.origins.contains(&target.origin)
    }
}

fn validate_origin(origin: &str) -> Result<(), FetchError> {
    if origin.len() > MAX_ORIGIN_BYTES || !origin.is_ascii() || origin.contains('*') {
        return Err(FetchError);
    }
    let parsed = url::Url::parse(origin).map_err(|_| FetchError)?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || parsed.port_or_known_default() == Some(0)
        || parsed.origin().ascii_serialization() != origin
    {
        return Err(FetchError);
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<(), FetchError> {
    if path.len() > MAX_PATH_BYTES || !path.starts_with('/') || path.starts_with("//") {
        return Err(FetchError);
    }
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(FetchError);
            }
            // Inspect escape octets only for ambiguity; never decode and
            // reparse the path. Escaped slashes inside a segment stay intact.
            let octet = u8::from_str_radix(&path[i + 1..i + 3], 16).map_err(|_| FetchError)?;
            if octet <= 0x1f || octet == 0x7f || octet == b'\\' || (i == 1 && octet == b'/') {
                return Err(FetchError);
            }
            i += 3;
        } else if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&b) {
            i += 1;
        } else {
            return Err(FetchError);
        }
    }
    Ok(())
}

/// `upgrade` must include any Upgrade header or Connection upgrade token.
/// HEAD is an ordinary target method here, never a health probe.
pub fn validate_method(method: &str, upgrade: bool) -> Result<(), FetchError> {
    if !upgrade
        && matches!(
            method,
            "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
        )
    {
        Ok(())
    } else {
        Err(FetchError)
    }
}

/// Append `/fetch` under the configured base, alongside `/health`.
/// This checks transport prerequisites, not provider egress feasibility.
pub fn relay_url(endpoint: &EndpointConfig) -> Result<String, FetchError> {
    if !endpoint.capabilities.contains(&Capability::Fetch) {
        return Err(FetchError);
    }
    match &endpoint.auth {
        EndpointAuth::Token { token } if !token.is_empty() => {}
        EndpointAuth::Basic { user, pass } if !user.is_empty() && !pass.is_empty() => {}
        _ => return Err(FetchError),
    }
    let base = url::Url::parse(&endpoint.endpoint).map_err(|_| FetchError)?;
    if base.as_str() != endpoint.endpoint && base.as_str() != format!("{}/", endpoint.endpoint) {
        return Err(FetchError);
    }
    let origin = base.origin().ascii_serialization();
    validate_origin(&origin)?;
    if base.query().is_some()
        || base.fragment().is_some()
        || !base.username().is_empty()
        || base.password().is_some()
        || endpoint.endpoint.contains('@')
    {
        return Err(FetchError);
    }
    let path = format!("{}{FETCH_PATH}", base.path().trim_end_matches('/'));
    Ok(FetchTarget::from_wire(&[&origin], &[&path])?.url())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Capability, EndpointAuth, EndpointConfig};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Contract {
        version: u32,
        origin_max_bytes: usize,
        path_max_bytes: usize,
        allowed_origins: Vec<String>,
        cases: Vec<Case>,
        methods: Vec<MethodCase>,
    }
    #[derive(Deserialize)]
    struct Case {
        id: String,
        /// Omitted for syntax-negative fixtures; independent of authorization.
        #[serde(default)]
        parses: bool,
        targets: Vec<String>,
        paths: Vec<String>,
        url: Option<String>,
    }
    #[derive(Deserialize)]
    struct MethodCase {
        method: String,
        upgrade: bool,
        allowed: bool,
    }
    fn contract() -> Contract {
        serde_json::from_str(include_str!("../../../tests/fixtures/fetch-contract.json")).unwrap()
    }

    #[test]
    fn shared_wire_contract_preserves_approved_origin_and_escaped_path() {
        let contract = contract();
        assert_eq!(contract.version, 1);
        let policy = OriginPolicy::new(&contract.allowed_origins).unwrap();
        for case in contract.cases {
            let targets: Vec<_> = case.targets.iter().map(String::as_str).collect();
            let paths: Vec<_> = case.paths.iter().map(String::as_str).collect();
            let result = FetchTarget::from_wire(&targets, &paths);
            assert_eq!(result.is_ok(), case.parses, "parsing: {}", case.id);
            let accepted = result.as_ref().is_ok_and(|target| policy.allows(target));
            assert_eq!(accepted, case.url.is_some(), "authorization: {}", case.id);
            if let Some(expected) = case.url {
                let target = result.unwrap();
                assert!(target.url() == expected, "URL preservation: {}", case.id);
                assert!(target.path() == paths[0], "path preservation: {}", case.id);
                let parsed = url::Url::parse(&target.url()).unwrap();
                assert!(parsed.origin().ascii_serialization() == targets[0]);
                assert_eq!(
                    parsed.port_or_known_default(),
                    Some(if case.id == "nondefault-port" {
                        8443
                    } else {
                        443
                    })
                );
            }
        }
    }

    #[test]
    fn empty_or_invalid_policy_never_authorizes_fetch() {
        let target = FetchTarget::from_wire(&["https://api.example"], &["/"]).unwrap();
        assert!(!OriginPolicy::new(&[]).unwrap().allows(&target));
        assert!(OriginPolicy::new(&["https://api.example".into(), "*".into()]).is_err());
    }

    #[test]
    fn wire_header_bounds_match_fixture_and_enforce_exact_boundaries() {
        let contract = contract();
        assert_eq!(contract.origin_max_bytes, MAX_ORIGIN_BYTES);
        assert_eq!(contract.path_max_bytes, MAX_PATH_BYTES);
        let path = format!("/{}", "a".repeat(contract.path_max_bytes - 1));
        assert_eq!(path.len(), MAX_PATH_BYTES);
        assert!(FetchTarget::from_wire(&["https://api.example"], &[&path]).is_ok());
        assert!(FetchTarget::from_wire(&["https://api.example"], &[&(path + "a")]).is_err());

        // These are canonical URL-parser inputs, not resolvable DNS names.
        // Check parser acceptance at both lengths so the rejection isolates
        // our wire limit rather than an unrelated URL syntax error.
        let origin = format!("https://{}example", "a.".repeat(1016));
        assert_eq!(origin.len(), MAX_ORIGIN_BYTES - 1);
        let origin = format!("{origin}a");
        for (input, expected_len, accepted) in [
            (origin.clone(), MAX_ORIGIN_BYTES, true),
            (format!("{origin}a"), MAX_ORIGIN_BYTES + 1, false),
        ] {
            assert_eq!(input.len(), expected_len);
            let parsed = url::Url::parse(&input).expect("boundary input must parse as a URL");
            assert!(parsed.origin().ascii_serialization() == input);
            assert!(parsed.as_str() == format!("{input}/"));
            assert_eq!(FetchTarget::from_wire(&[&input], &["/"]).is_ok(), accepted);
            assert_eq!(OriginPolicy::new(&[input]).is_ok(), accepted);
        }
    }

    #[test]
    fn fetch_methods_reject_control_and_upgrade_requests() {
        for case in contract().methods {
            assert_eq!(
                validate_method(&case.method, case.upgrade).is_ok(),
                case.allowed
            );
        }
    }

    #[test]
    fn fetch_route_is_under_authenticated_https_endpoint_base() {
        let mut endpoint = EndpointConfig {
            capabilities: vec![Capability::Fetch],
            auth: EndpointAuth::Token {
                token: "synthetic".into(),
            },
            ..EndpointConfig::default()
        };
        for (base, expected) in [
            ("https://relay.example", "https://relay.example/fetch"),
            ("https://relay.example/", "https://relay.example/fetch"),
            (
                "https://relay.example/base/",
                "https://relay.example/base/fetch",
            ),
            (
                "https://relay.example/base",
                "https://relay.example/base/fetch",
            ),
        ] {
            endpoint.endpoint = base.into();
            assert!(relay_url(&endpoint).unwrap() == expected);
            assert!(validate_method("HEAD", false).is_ok());
        }
        for base in [
            "http://127.0.0.1:8787",
            "https://@relay.example",
            "https://relay.example?q=1",
            "https://relay.example#x",
            "https:///relay.example",
            "https://relay.example/a/../base",
            "https://relay.example\\base",
        ] {
            endpoint.endpoint = base.into();
            assert!(relay_url(&endpoint).is_err());
        }
        endpoint.endpoint = "https://relay.example".into();
        endpoint.auth = EndpointAuth::default();
        assert!(relay_url(&endpoint).is_err());
        endpoint.auth = EndpointAuth::Basic {
            user: "fixture".into(),
            pass: String::new(),
        };
        assert!(relay_url(&endpoint).is_err());
        endpoint.auth = EndpointAuth::Basic {
            user: "fixture".into(),
            pass: "synthetic".into(),
        };
        assert!(relay_url(&endpoint).is_ok());
        endpoint.capabilities = vec![Capability::Tunnel];
        assert!(relay_url(&endpoint).is_err());
    }

    #[test]
    fn target_debug_and_errors_do_not_disclose_path_or_query() {
        let path = "/private?credential=synthetic";
        let target = FetchTarget::from_wire(&["https://api.example"], &[path]).unwrap();
        assert!(!format!("{target:?}").contains(path));
        let error = FetchTarget::from_wire(&["https://api.example"], &[&(path.to_owned() + "#x")])
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("synthetic"));
    }
}
