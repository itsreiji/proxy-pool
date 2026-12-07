//! The deploy relay dialog: choose a provider, then deploy and register a relay.
//!
//! The provider token is sent once with the request and is never stored in the
//! config or shown again; the result panel names the registered endpoint. Each
//! provider keeps its own draft, so switching the choice never moves values
//! from one form into the other.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::{DeployCloudflareRequest, DeployVercelRequest, DeployVercelResponse},
    fetch::OriginPolicy,
};

use crate::{
    api::ApiClient,
    dialogs::{Dialog, Field, FieldError, error_id, field_error},
};

/// The provider the operator deploys to.
///
/// Cloudflare is the default: it can deploy both a tunnel and a fetch relay,
/// while Vercel is fetch-only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeployProvider {
    #[default]
    Cloudflare,
    Vercel,
}

impl DeployProvider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cloudflare => "Cloudflare",
            Self::Vercel => "Vercel",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflare",
            Self::Vercel => "vercel",
        }
    }
}

/// The relay kind a Cloudflare Worker is deployed as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelayKind {
    #[default]
    Tunnel,
    Fetch,
}

impl RelayKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tunnel => "Tunnel",
            Self::Fetch => "Fetch",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tunnel => "tunnel",
            Self::Fetch => "fetch",
        }
    }
}

/// The Vercel form's raw values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployForm {
    pub project: String,
    pub origins: String,
    pub endpoint_name: String,
    pub token: String,
}

/// The Cloudflare form's raw values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudflareForm {
    pub account_id: String,
    pub worker_name: String,
    pub kind: RelayKind,
    pub origins: String,
    pub endpoint_name: String,
    pub token: String,
}

impl CloudflareForm {
    /// Selects the relay kind. Tunnel takes no approved origins, so the
    /// fetch-only draft is cleared when tunnel is chosen.
    pub fn set_kind(&mut self, kind: RelayKind) {
        self.kind = kind;
        if kind == RelayKind::Tunnel {
            self.origins.clear();
        }
    }
}

/// Everything the dialog holds while a deploy form is open.
///
/// There is one draft per provider: switching the provider shows that
/// provider's form with its own values again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployDialogForm {
    pub provider: DeployProvider,
    pub vercel: DeployForm,
    pub cloudflare: CloudflareForm,
}

impl DeployDialogForm {
    /// Shows another provider's form, keeping both drafts.
    pub fn switch(&mut self, provider: DeployProvider) {
        self.provider = provider;
    }
}

fn origin_error(origin: &str) -> Option<String> {
    let Some(rest) = origin.strip_prefix("https://") else {
        return Some(format!("Origin '{origin}' must start with https://."));
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains('*')
        || rest.chars().any(char::is_whitespace)
    {
        return Some(format!(
            "Origin '{origin}' must be a bare HTTPS origin such as https://api.example."
        ));
    }
    None
}

pub fn validate_deploy(form: &DeployForm) -> Result<DeployVercelRequest, Vec<FieldError>> {
    let mut errors = Vec::new();
    let project = form.project.trim();
    if project.is_empty() {
        errors.push(FieldError::new("project", "A project name is required."));
    }
    let origins: Vec<String> = form
        .origins
        .split([',', '\n'])
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect();
    if origins.is_empty() {
        errors.push(FieldError::new(
            "origins",
            "At least one approved origin is required.",
        ));
    }
    for origin in &origins {
        if let Some(message) = origin_error(origin) {
            errors.push(FieldError::new("origins", message));
            break;
        }
    }
    let endpoint_name = form.endpoint_name.trim();
    let token = form.token.trim();
    if token.is_empty() {
        errors.push(FieldError::new(
            "token",
            "A Vercel provider token is required.",
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(DeployVercelRequest {
        project: project.to_string(),
        origins,
        endpoint_name: (!endpoint_name.is_empty()).then(|| endpoint_name.to_string()),
        token: token.to_string(),
    })
}

/// Splits an origins field on commas, whitespace or newlines.
fn parse_cloudflare_origins(text: &str) -> Vec<String> {
    text.split([',', '\n', '\r', ' ', '\t'])
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect()
}

fn account_id_error(account_id: &str) -> Option<String> {
    let valid = account_id.len() == 32 && account_id.bytes().all(|byte| byte.is_ascii_hexdigit());
    (!valid).then(|| "An account id is 32 hexadecimal characters.".to_string())
}

fn worker_name_error(worker_name: &str) -> Option<String> {
    if worker_name.is_empty() {
        return Some("A Worker name is required.".into());
    }
    if worker_name.len() > 63 {
        return Some("A Worker name is at most 63 characters.".into());
    }
    if worker_name.starts_with('-') || worker_name.ends_with('-') {
        return Some("A Worker name cannot start or end with '-'.".into());
    }
    if !worker_name
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Some("A Worker name is a lowercase DNS label: a-z, 0-9 and '-'.".into());
    }
    None
}

/// Mirrors the server's `OriginPolicy`: a canonical HTTPS origin, so no path,
/// query, fragment, user info, wildcard, uppercase host or explicit default
/// port.
fn cloudflare_origin_error(origin: &str) -> Option<String> {
    if let Some(message) = origin_error(origin) {
        return Some(message);
    }
    OriginPolicy::new(&[origin.to_string()]).err().map(|_| {
        format!("Origin '{origin}' must be a canonical HTTPS origin such as https://api.example.")
    })
}

pub fn validate_cloudflare(
    form: &CloudflareForm,
) -> Result<DeployCloudflareRequest, Vec<FieldError>> {
    let mut errors = Vec::new();
    let account_id = form.account_id.trim();
    if let Some(message) = account_id_error(account_id) {
        errors.push(FieldError::new("account_id", message));
    }
    let worker_name = form.worker_name.trim();
    if let Some(message) = worker_name_error(worker_name) {
        errors.push(FieldError::new("worker_name", message));
    }
    let origins = parse_cloudflare_origins(&form.origins);
    match form.kind {
        RelayKind::Fetch => {
            if origins.is_empty() {
                errors.push(FieldError::new(
                    "origins",
                    "A fetch relay needs at least one approved origin.",
                ));
            }
            for origin in &origins {
                if let Some(message) = cloudflare_origin_error(origin) {
                    errors.push(FieldError::new("origins", message));
                    break;
                }
            }
        }
        RelayKind::Tunnel => {
            if !origins.is_empty() {
                errors.push(FieldError::new(
                    "origins",
                    "A tunnel relay does not take approved origins.",
                ));
            }
        }
    }
    let endpoint_name = form.endpoint_name.trim();
    if !form.endpoint_name.is_empty() && endpoint_name.is_empty() {
        errors.push(FieldError::new(
            "endpoint_name",
            "The endpoint name must not be blank.",
        ));
    }
    let token = form.token.trim();
    if token.is_empty() {
        errors.push(FieldError::new(
            "token",
            "A Cloudflare API token is required.",
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(DeployCloudflareRequest {
        account_id: account_id.to_string(),
        worker_name: worker_name.to_string(),
        kind: form.kind.as_str().to_string(),
        origins,
        endpoint_name: (!endpoint_name.is_empty()).then(|| endpoint_name.to_string()),
        token: token.to_string(),
    })
}

fn provider_hint(provider: DeployProvider) -> &'static str {
    match provider {
        DeployProvider::Cloudflare => "Deploy a tunnel or fetch Worker to Cloudflare.",
        DeployProvider::Vercel => "Deploy the fetch relay to Vercel.",
    }
}

fn result_note(provider: DeployProvider, kind: RelayKind) -> &'static str {
    match (provider, kind) {
        (DeployProvider::Cloudflare, RelayKind::Tunnel) => {
            "The endpoint is registered as a tunnel relay. The provider token was used once and is not stored."
        }
        _ => {
            "The endpoint is registered as fetch-only. The provider token was used once and is not stored."
        }
    }
}

/// The deploy dialog. `on_deployed` reports the registered endpoint to the
/// page so it can refresh and show the restart banner.
#[component]
pub fn DeployDialog(on_close: EventHandler<()>, on_deployed: EventHandler<()>) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(DeployDialogForm::default);
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut server_error = use_signal(|| None::<String>);
    let mut submitting = use_signal(|| false);
    let mut result = use_signal(|| None::<DeployVercelResponse>);

    let submit = {
        let api = api.clone();
        move |event: FormEvent| {
            event.prevent_default();
            if submitting() {
                return;
            }
            let current = form();
            let (path, request) = match current.provider {
                DeployProvider::Cloudflare => match validate_cloudflare(&current.cloudflare) {
                    Ok(request) => ("/deploy/cloudflare", serde_json::to_value(request)),
                    Err(found) => {
                        errors.set(found);
                        return;
                    }
                },
                DeployProvider::Vercel => match validate_deploy(&current.vercel) {
                    Ok(request) => ("/deploy/vercel", serde_json::to_value(request)),
                    Err(found) => {
                        errors.set(found);
                        return;
                    }
                },
            };
            let payload = match request {
                Ok(payload) => payload,
                Err(_) => {
                    server_error.set(Some("The console could not build the request.".into()));
                    return;
                }
            };
            errors.set(Vec::new());
            server_error.set(None);
            submitting.set(true);
            let api = api.clone();
            spawn(async move {
                let outcome = api.post::<DeployVercelResponse, _>(path, &payload).await;
                submitting.set(false);
                match outcome {
                    Ok(response) => {
                        result.set(Some(response));
                        on_deployed.call(());
                    }
                    Err(error) => server_error.set(Some(error.to_string())),
                }
            });
        }
    };

    let current = form();
    let current_errors = errors();
    let show_cloudflare_origins = current.cloudflare.kind == RelayKind::Fetch
        || field_error(&current_errors, "origins").is_some();
    rsx! {
        Dialog { title: "Deploy relay".to_string(), on_close,
            if let Some(deployed) = result() {
                div { class: "deploy-result",
                    p { class: "deploy-result__title",
                        if deployed.updated { "Updated the registered relay." } else { "The relay is deployed and registered." }
                    }
                    dl { class: "deploy-result__list",
                        div { dt { "Endpoint" } dd { "{deployed.endpoint_name}" } }
                        div { dt { "URL" } dd { class: "mono", "{deployed.endpoint_url}" } }
                        div { dt { "Id" } dd { class: "mono", "{deployed.endpoint_id}" } }
                    }
                    p { class: "field__hint",
                        "{result_note(current.provider, current.cloudflare.kind)}"
                    }
                    div { class: "dialog__footer",
                        button {
                            r#type: "button",
                            class: "button button--primary",
                            onclick: move |_| on_close.call(()),
                            "Close"
                        }
                    }
                }
            } else {
                form { class: "form", onsubmit: submit,
                    div { class: "field",
                        span { class: "field__label", id: "deploy-provider-label", "Provider" }
                        div { class: "check-row",
                            div { class: "segmented", role: "group", aria_labelledby: "deploy-provider-label",
                                for provider in [DeployProvider::Cloudflare, DeployProvider::Vercel] {
                                    button {
                                        key: "{provider.as_str()}",
                                        id: "deploy-provider-{provider.as_str()}",
                                        r#type: "button",
                                        class: if current.provider == provider { "segment segment--active" } else { "segment" },
                                        aria_pressed: if current.provider == provider { "true" } else { "false" },
                                        onclick: move |_| {
                                            errors.set(Vec::new());
                                            server_error.set(None);
                                            form.with_mut(|draft| draft.switch(provider));
                                        },
                                        "{provider.label()}"
                                    }
                                }
                            }
                        }
                        p { class: "field__hint", "{provider_hint(current.provider)}" }
                    }
                    match current.provider {
                        DeployProvider::Cloudflare => rsx! {
                            Field {
                                label: "Account id",
                                html_for: "deploy-cf-account",
                                hint: Some("The 32-character hexadecimal account id from the Cloudflare dashboard.".into()),
                                error: field_error(&current_errors, "account_id").map(str::to_string),
                                input {
                                    id: "deploy-cf-account",
                                    aria_describedby: error_id(&current_errors, "account_id", "deploy-cf-account"),
                                    class: "input mono",
                                    r#type: "text",
                                    autocomplete: "off",
                                    required: true,
                                    value: "{current.cloudflare.account_id}",
                                    oninput: move |event| form.with_mut(|draft| draft.cloudflare.account_id = event.value()),
                                }
                            }
                            Field {
                                label: "Worker name",
                                html_for: "deploy-cf-worker",
                                hint: Some("A lowercase DNS label, at most 63 characters.".into()),
                                error: field_error(&current_errors, "worker_name").map(str::to_string),
                                input {
                                    id: "deploy-cf-worker",
                                    aria_describedby: error_id(&current_errors, "worker_name", "deploy-cf-worker"),
                                    class: "input mono",
                                    r#type: "text",
                                    autocomplete: "off",
                                    required: true,
                                    value: "{current.cloudflare.worker_name}",
                                    oninput: move |event| form.with_mut(|draft| draft.cloudflare.worker_name = event.value()),
                                }
                            }
                            div { class: "field",
                                span { class: "field__label", id: "deploy-cf-kind-label", "Relay type" }
                                div { class: "check-row",
                                    div { class: "segmented", role: "group", aria_labelledby: "deploy-cf-kind-label",
                                        for kind in [RelayKind::Tunnel, RelayKind::Fetch] {
                                            button {
                                                key: "{kind.as_str()}",
                                                id: "deploy-cf-kind-{kind.as_str()}",
                                                r#type: "button",
                                                class: if current.cloudflare.kind == kind { "segment segment--active" } else { "segment" },
                                                aria_pressed: if current.cloudflare.kind == kind { "true" } else { "false" },
                                                onclick: move |_| {
                                                    errors.set(Vec::new());
                                                    server_error.set(None);
                                                    form.with_mut(|draft| draft.cloudflare.set_kind(kind));
                                                },
                                                "{kind.label()}"
                                            }
                                        }
                                    }
                                }
                                p { class: "field__hint",
                                    "Tunnel relays proxied traffic; fetch relays allow only the approved origins."
                                }
                            }
                            if show_cloudflare_origins {
                                Field {
                                    label: "Approved origins",
                                    html_for: "deploy-cf-origins",
                                    hint: Some("One HTTPS origin per line, or comma or space separated; these may call the fetch relay.".into()),
                                    error: field_error(&current_errors, "origins").map(str::to_string),
                                    textarea {
                                        id: "deploy-cf-origins",
                                        aria_describedby: error_id(&current_errors, "origins", "deploy-cf-origins"),
                                        class: "input",
                                        rows: "2",
                                        placeholder: "https://api.example",
                                        value: "{current.cloudflare.origins}",
                                        oninput: move |event| form.with_mut(|draft| draft.cloudflare.origins = event.value()),
                                    }
                                }
                            }
                            Field {
                                label: "Endpoint name (optional)",
                                html_for: "deploy-cf-name",
                                hint: Some("Blank uses cloudflare-<worker name>.".into()),
                                error: field_error(&current_errors, "endpoint_name").map(str::to_string),
                                input {
                                    id: "deploy-cf-name",
                                    aria_describedby: error_id(&current_errors, "endpoint_name", "deploy-cf-name"),
                                    class: "input",
                                    r#type: "text",
                                    value: "{current.cloudflare.endpoint_name}",
                                    oninput: move |event| form.with_mut(|draft| draft.cloudflare.endpoint_name = event.value()),
                                }
                            }
                            Field {
                                label: "Cloudflare API token",
                                html_for: "deploy-cf-token",
                                hint: Some("Used once for this deployment; it is not saved.".into()),
                                error: field_error(&current_errors, "token").map(str::to_string),
                                input {
                                    id: "deploy-cf-token",
                                    aria_describedby: error_id(&current_errors, "token", "deploy-cf-token"),
                                    class: "input",
                                    r#type: "password",
                                    autocomplete: "off",
                                    value: "{current.cloudflare.token}",
                                    oninput: move |event| form.with_mut(|draft| draft.cloudflare.token = event.value()),
                                }
                            }
                        },
                        DeployProvider::Vercel => rsx! {
                            Field {
                                label: "Vercel project",
                                html_for: "deploy-project",
                                hint: Some("An existing project name, or a new one the token may create.".into()),
                                error: field_error(&current_errors, "project").map(str::to_string),
                                input {
                                    id: "deploy-project",
                                    aria_describedby: error_id(&current_errors, "project", "deploy-project"),
                                    class: "input",
                                    r#type: "text",
                                    required: true,
                                    value: "{current.vercel.project}",
                                    oninput: move |event| form.with_mut(|draft| draft.vercel.project = event.value()),
                                }
                            }
                            Field {
                                label: "Approved origins",
                                html_for: "deploy-origins",
                                hint: Some("One HTTPS origin per line or comma separated; these may call the relay.".into()),
                                error: field_error(&current_errors, "origins").map(str::to_string),
                                textarea {
                                    id: "deploy-origins",
                                    aria_describedby: error_id(&current_errors, "origins", "deploy-origins"),
                                    class: "input",
                                    rows: "2",
                                    placeholder: "https://api.example",
                                    value: "{current.vercel.origins}",
                                    oninput: move |event| form.with_mut(|draft| draft.vercel.origins = event.value()),
                                }
                            }
                            Field {
                                label: "Endpoint name (optional)",
                                html_for: "deploy-name",
                                hint: Some("Blank uses the project name.".into()),
                                error: None,
                                input {
                                    id: "deploy-name",
                                    class: "input",
                                    r#type: "text",
                                    value: "{current.vercel.endpoint_name}",
                                    oninput: move |event| form.with_mut(|draft| draft.vercel.endpoint_name = event.value()),
                                }
                            }
                            Field {
                                label: "Vercel token",
                                html_for: "deploy-token",
                                hint: Some("Used once for this deployment; it is not saved.".into()),
                                error: field_error(&current_errors, "token").map(str::to_string),
                                input {
                                    id: "deploy-token",
                                    aria_describedby: error_id(&current_errors, "token", "deploy-token"),
                                    class: "input",
                                    r#type: "password",
                                    autocomplete: "off",
                                    value: "{current.vercel.token}",
                                    oninput: move |event| form.with_mut(|draft| draft.vercel.token = event.value()),
                                }
                            }
                        },
                    }
                    if let Some(message) = server_error() {
                        p { class: "field-error", role: "alert", "{message}" }
                    }
                    div { class: "dialog__footer",
                        button {
                            r#type: "button",
                            class: "button",
                            onclick: move |_| on_close.call(()),
                            "Cancel"
                        }
                        button {
                            r#type: "submit",
                            class: "button button--primary",
                            disabled: submitting(),
                            if submitting() { "Deploying..." } else { "Deploy relay" }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloudflare_form() -> CloudflareForm {
        CloudflareForm {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            worker_name: "relay".into(),
            kind: RelayKind::Tunnel,
            origins: String::new(),
            endpoint_name: String::new(),
            token: "dummy-cloudflare-token".into(),
        }
    }

    fn cloudflare_errors(form: &CloudflareForm) -> Vec<FieldError> {
        validate_cloudflare(form).expect_err("the form is rejected")
    }

    fn has_error(errors: &[FieldError], field: &str) -> bool {
        errors.iter().any(|error| error.field == field)
    }

    #[test]
    fn a_deploy_requires_a_project_token_and_canonical_origin() {
        let form = DeployForm {
            project: "demo".into(),
            origins: "https://api.example/path".into(),
            token: "dummy-provider-token".into(),
            ..DeployForm::default()
        };
        let errors = validate_deploy(&form).expect_err("a path in an origin is rejected");
        assert!(
            errors.iter().any(|error| error.field == "origins"),
            "{errors:?}"
        );

        let form = DeployForm {
            origins: "https://api.example".into(),
            ..form
        };
        let request = validate_deploy(&form).expect("a valid deploy");
        assert_eq!(request.project, "demo");
        assert_eq!(request.origins, vec!["https://api.example"]);
        assert_eq!(request.endpoint_name, None);
    }

    #[test]
    fn the_provider_defaults_to_cloudflare() {
        assert_eq!(DeployProvider::default(), DeployProvider::Cloudflare);
        assert_eq!(
            DeployDialogForm::default().provider,
            DeployProvider::Cloudflare
        );
    }

    #[test]
    fn switching_provider_keeps_each_draft() {
        let mut form = DeployDialogForm::default();
        form.cloudflare.worker_name = "relay".into();
        form.cloudflare.origins = "https://api.example".into();

        form.switch(DeployProvider::Vercel);
        assert_eq!(form.provider, DeployProvider::Vercel);
        assert_eq!(
            form.cloudflare.worker_name, "relay",
            "the Cloudflare draft is kept"
        );
        form.vercel.project = "demo".into();

        form.switch(DeployProvider::Cloudflare);
        assert_eq!(form.cloudflare.origins, "https://api.example");
        assert_eq!(form.vercel.project, "demo", "the Vercel draft is kept");
    }

    #[test]
    fn a_cloudflare_account_id_is_32_hexadecimal_characters() {
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdeg",
        ] {
            let form = CloudflareForm {
                account_id: bad.into(),
                ..cloudflare_form()
            };
            assert!(
                has_error(&cloudflare_errors(&form), "account_id"),
                "{bad:?} is rejected"
            );
        }

        let form = CloudflareForm {
            account_id: "0123456789ABCDEF0123456789abcdef".into(),
            ..cloudflare_form()
        };
        assert!(
            validate_cloudflare(&form).is_ok(),
            "hex is case-insensitive like the server"
        );
    }

    #[test]
    fn a_cloudflare_worker_name_is_a_lowercase_dns_label() {
        let too_long = "a".repeat(64);
        for bad in ["", "Relay", "re_lay", "-relay", "relay-", too_long.as_str()] {
            let form = CloudflareForm {
                worker_name: bad.into(),
                ..cloudflare_form()
            };
            assert!(
                has_error(&cloudflare_errors(&form), "worker_name"),
                "{bad:?} is rejected"
            );
        }

        let form = CloudflareForm {
            worker_name: "a".repeat(63),
            ..cloudflare_form()
        };
        assert!(validate_cloudflare(&form).is_ok(), "63 characters fit");
    }

    #[test]
    fn a_fetch_relay_needs_at_least_one_origin() {
        let form = CloudflareForm {
            kind: RelayKind::Fetch,
            ..cloudflare_form()
        };
        assert!(has_error(&cloudflare_errors(&form), "origins"));
    }

    #[test]
    fn a_tunnel_relay_rejects_origins() {
        let form = CloudflareForm {
            origins: "https://api.example".into(),
            ..cloudflare_form()
        };
        assert_eq!(form.kind, RelayKind::Tunnel);
        assert!(has_error(&cloudflare_errors(&form), "origins"));
    }

    #[test]
    fn a_cloudflare_origin_is_a_canonical_https_origin() {
        for bad in [
            "http://api.example",
            "https://api.example/path",
            "https://api.example?query=1",
            "https://api.example#fragment",
            "https://user@api.example",
            "https://API.example",
            "https://api.example:443",
        ] {
            let form = CloudflareForm {
                kind: RelayKind::Fetch,
                origins: bad.into(),
                ..cloudflare_form()
            };
            assert!(
                has_error(&cloudflare_errors(&form), "origins"),
                "{bad:?} is rejected"
            );
        }

        let form = CloudflareForm {
            kind: RelayKind::Fetch,
            origins: "https://api.example:8443".into(),
            ..cloudflare_form()
        };
        assert!(
            validate_cloudflare(&form).is_ok(),
            "a non-default port is canonical"
        );
    }

    #[test]
    fn a_cloudflare_deploy_requires_a_token() {
        for blank in ["", "   "] {
            let form = CloudflareForm {
                token: blank.into(),
                ..cloudflare_form()
            };
            assert!(
                has_error(&cloudflare_errors(&form), "token"),
                "{blank:?} is rejected"
            );
        }
    }

    #[test]
    fn a_cloudflare_endpoint_name_is_optional_but_never_blank() {
        let form = CloudflareForm {
            endpoint_name: "   ".into(),
            ..cloudflare_form()
        };
        assert!(has_error(&cloudflare_errors(&form), "endpoint_name"));

        let form = CloudflareForm {
            endpoint_name: "  relay-primary  ".into(),
            ..cloudflare_form()
        };
        let request = validate_cloudflare(&form).expect("a valid deploy");
        assert_eq!(request.endpoint_name.as_deref(), Some("relay-primary"));

        let request = validate_cloudflare(&cloudflare_form()).expect("a valid deploy");
        assert_eq!(request.endpoint_name, None);
    }

    #[test]
    fn a_valid_cloudflare_fetch_deploy_maps_to_the_request() {
        let form = CloudflareForm {
            kind: RelayKind::Fetch,
            origins: "https://api.example, https://second.example\nhttps://third.example https://fourth.example".into(),
            endpoint_name: "relay-primary".into(),
            ..cloudflare_form()
        };
        let request = validate_cloudflare(&form).expect("a valid deploy");
        assert_eq!(request.account_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(request.worker_name, "relay");
        assert_eq!(request.kind, "fetch");
        assert_eq!(
            request.origins,
            vec![
                "https://api.example",
                "https://second.example",
                "https://third.example",
                "https://fourth.example",
            ]
        );
        assert_eq!(request.endpoint_name.as_deref(), Some("relay-primary"));
        assert_eq!(request.token, "dummy-cloudflare-token");
    }

    #[test]
    fn choosing_tunnel_clears_the_fetch_only_origins() {
        let mut form = CloudflareForm {
            kind: RelayKind::Fetch,
            origins: "https://api.example".into(),
            ..cloudflare_form()
        };
        form.set_kind(RelayKind::Tunnel);
        assert!(form.origins.is_empty());

        form.origins = "https://api.example".into();
        form.set_kind(RelayKind::Fetch);
        assert_eq!(
            form.origins, "https://api.example",
            "fetch keeps the origins"
        );
    }
}
