//! Vercel provider API contracts and the injectable provider client.
//!
//! Endpoints follow the current official REST documentation:
//! `GET /v9/projects/{idOrName}`, `POST /v11/projects`,
//! `POST /v10/projects/{idOrName}/env?upsert=true`,
//! `POST /v13/deployments` and `GET /v13/deployments/{idOrUrl}`.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::json;

use crate::{DeployError, Secret};

use super::template;
use super::transport::{Method, ProviderRequest, Transport};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyState {
    Queued,
    Initializing,
    Building,
    Ready,
    Error,
    Blocked,
    Canceled,
}

impl ReadyState {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "QUEUED" => Some(Self::Queued),
            "INITIALIZING" => Some(Self::Initializing),
            "BUILDING" => Some(Self::Building),
            "READY" => Some(Self::Ready),
            "ERROR" => Some(Self::Error),
            "BLOCKED" => Some(Self::Blocked),
            "CANCELED" => Some(Self::Canceled),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "QUEUED",
            Self::Initializing => "INITIALIZING",
            Self::Building => "BUILDING",
            Self::Ready => "READY",
            Self::Error => "ERROR",
            Self::Blocked => "BLOCKED",
            Self::Canceled => "CANCELED",
        }
    }

    pub fn is_terminal_failure(self) -> bool {
        matches!(self, Self::Error | Self::Blocked | Self::Canceled)
    }
}

#[derive(Debug, Clone)]
pub struct Deployment {
    pub id: String,
    /// The deployment hostname, with or without a scheme.
    pub url: Option<String>,
    pub project_id: Option<String>,
    /// The project name the provider reports for this deployment, when the
    /// response includes it.
    pub project_name: Option<String>,
    pub ready_state: ReadyState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvType {
    Encrypted,
    Plain,
}

impl EnvType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Encrypted => "encrypted",
            Self::Plain => "plain",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvTarget {
    Production,
}

impl EnvTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeploymentRequest {
    pub project: String,
    pub files: Vec<template::TemplateFile>,
    pub target: EnvTarget,
}

/// Provider operations used by the deployment flow.
///
/// The trait is injectable so tests record interactions without a provider.
#[allow(async_fn_in_trait)]
pub trait Provider {
    async fn get_project(&mut self, name: &str) -> Result<Option<Project>, DeployError>;
    async fn create_project(&mut self, name: &str) -> Result<Project, DeployError>;
    async fn upsert_env(
        &mut self,
        project: &str,
        key: &str,
        value: &str,
        kind: EnvType,
        targets: &[EnvTarget],
    ) -> Result<(), DeployError>;
    async fn create_deployment(
        &mut self,
        request: DeploymentRequest,
    ) -> Result<Deployment, DeployError>;
    async fn get_deployment(&mut self, id: &str) -> Result<Deployment, DeployError>;
}

pub struct VercelApi<T> {
    transport: T,
    token: Secret,
}

impl<T> VercelApi<T> {
    pub fn new(transport: T, token: Secret) -> Self {
        Self { transport, token }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: Transport> VercelApi<T> {
    async fn send(
        &mut self,
        method: Method,
        path: String,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>), DeployError> {
        let response = self
            .transport
            .execute(
                &self.token,
                ProviderRequest {
                    method,
                    path,
                    body,
                    content_type: None,
                },
            )
            .await?;
        Ok((response.status, response.body))
    }

    async fn get(&mut self, path: String) -> Result<(u16, Vec<u8>), DeployError> {
        self.send(Method::Get, path, None)
            .await
            .map_err(|_| DeployError::Provider)
    }

    async fn post(
        &mut self,
        path: String,
        body: serde_json::Value,
    ) -> Result<(u16, Vec<u8>), DeployError> {
        let bytes = serde_json::to_vec(&body).map_err(|_| DeployError::Provider)?;
        self.send(Method::Post, path, Some(bytes))
            .await
            .map_err(|_| DeployError::AmbiguousProvider)
    }

    pub async fn get_project(&mut self, name: &str) -> Result<Option<Project>, DeployError> {
        let (status, body) = self.get(format!("/v9/projects/{}", segment(name))).await?;
        match status {
            200 => Ok(Some(project_from_json(&body)?)),
            404 => Ok(None),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::ProviderResponse),
        }
    }

    pub async fn create_project(&mut self, name: &str) -> Result<Project, DeployError> {
        let (status, body) = self
            .post("/v11/projects".into(), json!({ "name": name }))
            .await?;
        match status {
            200 | 201 => project_from_json(&body),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::AmbiguousProvider),
        }
    }

    pub async fn upsert_env(
        &mut self,
        project: &str,
        key: &str,
        value: &str,
        kind: EnvType,
        targets: &[EnvTarget],
    ) -> Result<(), DeployError> {
        let targets: Vec<&str> = targets.iter().map(|target| target.as_str()).collect();
        let body = json!([{
            "key": key,
            "value": value,
            "type": kind.as_str(),
            "target": targets,
        }]);
        let (status, _) = self
            .post(
                format!("/v10/projects/{}/env?upsert=true", segment(project)),
                body,
            )
            .await?;
        match status {
            200 | 201 => Ok(()),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::AmbiguousProvider),
        }
    }

    pub async fn create_deployment(
        &mut self,
        request: DeploymentRequest,
    ) -> Result<Deployment, DeployError> {
        let files: Vec<serde_json::Value> = request
            .files
            .iter()
            .map(|file| {
                json!({
                    "file": file.path,
                    "data": BASE64.encode(file.contents.as_bytes()),
                    "encoding": "base64",
                })
            })
            .collect();
        let body = json!({
            "name": request.project,
            "target": request.target.as_str(),
            "files": files,
        });
        let (status, body) = self
            .post(
                "/v13/deployments?skipAutoDetectionConfirmation=1".into(),
                body,
            )
            .await?;
        match status {
            200 | 201 => deployment_from_json(&body),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::AmbiguousProvider),
        }
    }

    pub async fn get_deployment(&mut self, id: &str) -> Result<Deployment, DeployError> {
        let (status, body) = self
            .get(format!("/v13/deployments/{}", segment(id)))
            .await?;
        match status {
            200 => deployment_from_json(&body),
            401 | 403 => Err(DeployError::AccessDenied),
            _ => Err(DeployError::ProviderResponse),
        }
    }
}

impl<T: Transport> Provider for VercelApi<T> {
    async fn get_project(&mut self, name: &str) -> Result<Option<Project>, DeployError> {
        VercelApi::get_project(self, name).await
    }

    async fn create_project(&mut self, name: &str) -> Result<Project, DeployError> {
        VercelApi::create_project(self, name).await
    }

    async fn upsert_env(
        &mut self,
        project: &str,
        key: &str,
        value: &str,
        kind: EnvType,
        targets: &[EnvTarget],
    ) -> Result<(), DeployError> {
        VercelApi::upsert_env(self, project, key, value, kind, targets).await
    }

    async fn create_deployment(
        &mut self,
        request: DeploymentRequest,
    ) -> Result<Deployment, DeployError> {
        VercelApi::create_deployment(self, request).await
    }

    async fn get_deployment(&mut self, id: &str) -> Result<Deployment, DeployError> {
        VercelApi::get_deployment(self, id).await
    }
}

fn project_from_json(body: &[u8]) -> Result<Project, DeployError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| DeployError::ProviderResponse)?;
    let id = value
        .get("id")
        .and_then(|value| value.as_str())
        .ok_or(DeployError::ProviderResponse)?;
    let name = value
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or(DeployError::ProviderResponse)?;
    Ok(Project {
        id: id.into(),
        name: name.into(),
    })
}

fn deployment_from_json(body: &[u8]) -> Result<Deployment, DeployError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| DeployError::ProviderResponse)?;
    let id = value
        .get("id")
        .and_then(|value| value.as_str())
        .ok_or(DeployError::ProviderResponse)?;
    let ready_state = value
        .get("readyState")
        .and_then(|value| value.as_str())
        .and_then(ReadyState::parse)
        .ok_or(DeployError::ProviderResponse)?;
    Ok(Deployment {
        id: id.into(),
        url: value
            .get("url")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        project_id: value
            .get("projectId")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        project_name: value
            .get("project")
            .and_then(|project| project.get("name"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .or_else(|| {
                value
                    .get("name")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            }),
        ready_state,
    })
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
    fn project_names_are_encoded_as_one_segment() {
        assert_eq!(segment("demo"), "demo");
        assert_eq!(segment("a/b?c"), "a%2Fb%3Fc");
    }

    #[test]
    fn ready_states_parse_from_the_documented_values() {
        assert_eq!(ReadyState::parse("READY"), Some(ReadyState::Ready));
        assert_eq!(ReadyState::parse("ERROR"), Some(ReadyState::Error));
        assert_eq!(ReadyState::parse("UNKNOWN"), None);
    }
}
