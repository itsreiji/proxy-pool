//! Cloudflare provider API contracts and the injectable provider client.
//!
//! Endpoints follow the documented Workers API:
//! `PUT /accounts/{id}/workers/scripts/{name}` (multipart module upload),
//! `POST /accounts/{id}/workers/scripts/{name}/subdomain` and
//! `GET /accounts/{id}/workers/subdomain`.

use rand::{RngExt, distr::Alphanumeric};
use serde_json::json;

use crate::{DeployError, Secret};

use super::{
    orchestrate::RelayKind,
    template,
    transport::{Method, ProviderRequest, Transport},
};

/// The Workers runtime date the packaged sources are reviewed against.
pub const COMPATIBILITY_DATE: &str = "2026-12-04";

pub struct CloudflareApi<T> {
    transport: T,
    token: Secret,
}

impl<T> CloudflareApi<T> {
    pub fn new(transport: T, token: Secret) -> Self {
        Self { transport, token }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: Transport> CloudflareApi<T> {
    async fn send(
        &mut self,
        method: Method,
        path: String,
        body: Option<Vec<u8>>,
        content_type: Option<String>,
    ) -> Result<(u16, Vec<u8>), DeployError> {
        let response = self
            .transport
            .execute(
                &self.token,
                ProviderRequest {
                    method,
                    path,
                    body,
                    content_type,
                },
            )
            .await?;
        Ok((response.status, response.body))
    }

    /// Uploads the packaged Worker as an ES module, with the relay credential
    /// as a secret binding and, for fetch, the approved origins as plain text.
    pub async fn upload(
        &mut self,
        account_id: &str,
        worker_name: &str,
        kind: RelayKind,
        origins: &[String],
        relay_token: &str,
    ) -> Result<(), DeployError> {
        let mut bindings = vec![json!({
            "type": "secret_text",
            "name": crate::RELAY_TOKEN_ENV,
            "text": relay_token,
        })];
        if kind == RelayKind::Fetch && !origins.is_empty() {
            let origins = serde_json::to_string(origins).map_err(|_| DeployError::InvalidOrigin)?;
            bindings.push(json!({
                "type": "plain_text",
                "name": crate::ALLOWED_ORIGINS_ENV,
                "text": origins,
            }));
        }
        let metadata = json!({
            "main_module": template::main_module(),
            "compatibility_date": COMPATIBILITY_DATE,
            "bindings": bindings,
        });
        let metadata =
            serde_json::to_vec(&metadata).map_err(|_| DeployError::CloudflareResponse)?;
        let modules = template::files(kind == RelayKind::Tunnel);
        let boundary = boundary(&metadata, &modules);
        let body = multipart_body(&boundary, &metadata, &modules);
        let (status, _) = self
            .send(
                Method::Put,
                format!(
                    "/accounts/{}/workers/scripts/{}",
                    segment(account_id),
                    segment(worker_name)
                ),
                Some(body),
                Some(format!("multipart/form-data; boundary={boundary}")),
            )
            .await
            .map_err(|_| DeployError::AmbiguousProvider)?;
        match status {
            200 | 201 => Ok(()),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::CloudflareResponse),
        }
    }

    /// Enables the workers.dev subdomain route. Best effort: the caller
    /// ignores a failure and relies on the resolved endpoint.
    pub async fn enable_subdomain(
        &mut self,
        account_id: &str,
        worker_name: &str,
    ) -> Result<(), DeployError> {
        let body = serde_json::to_vec(&json!({ "enabled": true }))
            .map_err(|_| DeployError::CloudflareResponse)?;
        let (status, _) = self
            .send(
                Method::Post,
                format!(
                    "/accounts/{}/workers/scripts/{}/subdomain",
                    segment(account_id),
                    segment(worker_name)
                ),
                Some(body),
                None,
            )
            .await?;
        match status {
            200 | 201 => Ok(()),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::CloudflareResponse),
        }
    }

    /// Resolves the account's workers.dev subdomain.
    pub async fn resolve_subdomain(&mut self, account_id: &str) -> Result<String, DeployError> {
        let (status, body) = self
            .send(
                Method::Get,
                format!("/accounts/{}/workers/subdomain", segment(account_id)),
                None,
                None,
            )
            .await?;
        match status {
            200 => subdomain_from_json(&body),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::CloudflareResponse),
        }
    }
}

/// The public endpoint of a Worker on the account subdomain.
pub fn endpoint_url(worker_name: &str, subdomain: &str) -> String {
    format!("https://{worker_name}.{subdomain}.workers.dev")
}

fn multipart_body(boundary: &str, metadata: &[u8], modules: &[template::TemplateFile]) -> Vec<u8> {
    let mut body = Vec::new();
    part(
        &mut body,
        boundary,
        "metadata",
        "application/json",
        metadata,
    );
    for module in modules {
        debug_assert!(!module.contents.contains(boundary));
        part(
            &mut body,
            boundary,
            module.path,
            "application/javascript+module",
            module.contents.as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

fn part(body: &mut Vec<u8>, boundary: &str, name: &str, content_type: &str, contents: &[u8]) {
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(contents);
    body.extend_from_slice(b"\r\n");
}

/// A per-upload boundary that cannot occur in the metadata or the sources.
fn boundary(metadata: &[u8], modules: &[template::TemplateFile]) -> String {
    loop {
        let candidate: String = rand::rng()
            .sample_iter(Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        let collides = metadata
            .windows(candidate.len())
            .any(|window| window == candidate.as_bytes())
            || modules
                .iter()
                .any(|module| module.contents.contains(candidate.as_str()));
        if !collides {
            return candidate;
        }
    }
}

fn subdomain_from_json(body: &[u8]) -> Result<String, DeployError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| DeployError::CloudflareResponse)?;
    let subdomain = value
        .get("result")
        .and_then(|result| result.get("subdomain"))
        .and_then(|subdomain| subdomain.as_str())
        .ok_or(DeployError::CloudflareResponse)?;
    if !is_dns_label(subdomain) {
        return Err(DeployError::CloudflareResponse);
    }
    Ok(subdomain.to_ascii_lowercase())
}

fn is_dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.is_ascii()
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Percent-encodes one path segment, leaving only RFC 3986 unreserved bytes.
fn segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_and_worker_names_are_encoded_as_one_segment() {
        assert_eq!(segment("0123456789abcdef"), "0123456789abcdef");
        assert_eq!(segment("a/b?c"), "a%2Fb%3Fc");
    }

    #[test]
    fn the_endpoint_is_the_worker_on_the_account_subdomain() {
        assert_eq!(
            endpoint_url("relay", "team-name"),
            "https://relay.team-name.workers.dev"
        );
    }

    #[test]
    fn a_subdomain_response_must_carry_a_dns_label() {
        assert_eq!(
            subdomain_from_json(br#"{"result":{"subdomain":"team-name"}}"#).unwrap(),
            "team-name"
        );
        for body in [
            &br#"{}"#[..],
            &br#"{"result":{}}"#[..],
            &br#"{"result":{"subdomain":""}}"#[..],
            &br#"{"result":{"subdomain":"team/name"}}"#[..],
            &br#"not json"#[..],
        ] {
            assert!(matches!(
                subdomain_from_json(body),
                Err(DeployError::CloudflareResponse)
            ));
        }
    }
}
