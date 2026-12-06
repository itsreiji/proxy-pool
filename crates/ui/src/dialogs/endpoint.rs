//! The endpoint create/edit dialog and its form validation.
//!
//! Validation mirrors the server's config checks so an invalid form is
//! rejected before the request. Credentials are write-only: in an edit a
//! blank token or password keeps the saved secret, and the hint says so.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::{AuthInput, EndpointCreate, EndpointSummary, EndpointUpdate},
    config::{Capability, EndpointKind, MAX_ENDPOINT_CONCURRENT},
};

use crate::{
    api::ApiClient,
    components::Badge,
    components::Tone,
    dialogs::{Dialog, Field, FieldError, error_id, field_error},
};

/// The endpoint form's raw values, as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointForm {
    pub name: String,
    pub endpoint: String,
    pub kind: EndpointKind,
    pub tunnel: bool,
    pub fetch: bool,
    pub token: String,
    pub user: String,
    pub pass: String,
    pub origins: String,
    pub enabled: bool,
    pub timeout_ms: String,
    pub max_retries: String,
    pub max_concurrent: String,
    pub health_interval_s: String,
    /// True when the dialog edits an existing endpoint.
    pub edit: bool,
    pub has_token: bool,
    pub has_pass: bool,
}

impl Default for EndpointForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            endpoint: String::new(),
            kind: EndpointKind::Cloudflare,
            tunnel: true,
            fetch: false,
            token: String::new(),
            user: String::new(),
            pass: String::new(),
            origins: String::new(),
            enabled: true,
            timeout_ms: "20000".into(),
            max_retries: "1".into(),
            max_concurrent: "32".into(),
            health_interval_s: "60".into(),
            edit: false,
            has_token: false,
            has_pass: false,
        }
    }
}

impl EndpointForm {
    pub fn from_summary(endpoint: &EndpointSummary) -> Self {
        Self {
            name: endpoint.name.clone(),
            endpoint: endpoint.endpoint.clone(),
            kind: endpoint.kind,
            tunnel: endpoint.capabilities.contains(&Capability::Tunnel),
            fetch: endpoint.capabilities.contains(&Capability::Fetch),
            origins: endpoint.allowed_origins.join("\n"),
            token: String::new(),
            user: String::new(),
            pass: String::new(),
            enabled: endpoint.enabled,
            edit: true,
            has_token: endpoint.has_token,
            has_pass: endpoint.has_pass,
            timeout_ms: String::new(),
            max_retries: String::new(),
            max_concurrent: String::new(),
            health_interval_s: String::new(),
        }
    }

    fn capabilities(&self) -> Vec<Capability> {
        let mut capabilities = Vec::new();
        if self.tunnel {
            capabilities.push(Capability::Tunnel);
        }
        if self.fetch {
            capabilities.push(Capability::Fetch);
        }
        capabilities
    }
}

/// The select value for an endpoint kind.
pub fn kind_name(kind: EndpointKind) -> &'static str {
    match kind {
        EndpointKind::Cloudflare => "cloudflare",
        EndpointKind::Vercel => "vercel",
    }
}

/// Parses the kind select's value.
pub fn kind_from_str(value: &str) -> EndpointKind {
    match value {
        "vercel" => EndpointKind::Vercel,
        _ => EndpointKind::Cloudflare,
    }
}

/// Splits a comma or newline separated origins field.
pub fn parse_origins(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect()
}

/// The credential hint: in an edit, blank keeps the saved secret.
pub fn auth_hint(form: &EndpointForm) -> String {
    if form.edit {
        if form.has_token {
            "A token is saved. Leave the token blank to keep it.".into()
        } else if form.has_pass {
            "A password is saved. Leave the password blank to keep it.".into()
        } else {
            "No credential is saved. Enter a token, or a user and password.".into()
        }
    } else {
        "Required: a token, or a user and password.".into()
    }
}

fn validate_name(form: &EndpointForm) -> Option<String> {
    if form.name.trim().is_empty() {
        Some("A name is required.".into())
    } else {
        None
    }
}

/// Validates the endpoint URL the way the config does: https, a host, no
/// embedded credentials, no query or fragment.
fn validate_url(form: &EndpointForm) -> Option<String> {
    let url = form.endpoint.trim();
    let Some(rest) = url.strip_prefix("https://") else {
        return Some("The endpoint URL must start with https://.".into());
    };
    if rest.is_empty() || rest.starts_with('/') || rest.chars().any(char::is_whitespace) {
        return Some("The endpoint URL needs a host, for example https://relay.example.".into());
    }
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.contains('@') {
        return Some("The endpoint URL must not embed credentials; use the auth fields.".into());
    }
    if url.contains('?') || url.contains('#') {
        return Some("The endpoint URL must not have a query or fragment.".into());
    }
    None
}

fn validate_capabilities(form: &EndpointForm) -> Option<String> {
    if !form.tunnel && !form.fetch {
        return Some("Choose at least one capability.".into());
    }
    if form.kind == EndpointKind::Vercel && form.tunnel {
        return Some("A Vercel endpoint is fetch-only; choose Fetch and not Tunnel.".into());
    }
    None
}

fn validate_origins_field(form: &EndpointForm) -> Option<String> {
    let origins = parse_origins(&form.origins);
    for origin in &origins {
        let Some(rest) = origin.strip_prefix("https://") else {
            return Some(format!("Origin '{origin}' must start with https://."));
        };
        if rest.is_empty()
            || rest.contains('/')
            || rest.contains('?')
            || rest.contains('#')
            || rest.contains('@')
            || rest.chars().any(char::is_whitespace)
        {
            return Some(format!(
                "Origin '{origin}' must be a bare HTTPS origin such as https://api.example."
            ));
        }
    }
    None
}

/// Parses a numeric field. Blank keeps the default on create and keeps the
/// stored value on edit; a non-blank value must be a number in range.
fn parse_number(
    field: &'static str,
    label: &str,
    text: &str,
    fallback: u64,
    min: u64,
    max: u64,
    edit: bool,
) -> Result<Option<u64>, FieldError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(if edit { None } else { Some(fallback) });
    }
    match text.parse::<u64>() {
        Ok(value) if value >= min && value <= max => Ok(Some(value)),
        Ok(_) => Err(FieldError::new(
            field,
            format!("{label} must be between {min} and {max}."),
        )),
        Err(_) => Err(FieldError::new(
            field,
            format!("{label} must be a whole number."),
        )),
    }
}

/// The credential part of a create request.
fn create_auth(form: &EndpointForm, errors: &mut Vec<FieldError>) -> AuthInput {
    let token = form.token.trim();
    let pass = form.pass.trim();
    let user = form.user.trim();
    if !token.is_empty() && !pass.is_empty() {
        errors.push(FieldError::new(
            "token",
            "Use a token or a user and password, not both.",
        ));
    } else if !token.is_empty() {
        return AuthInput {
            token: Some(token.to_string()),
            user: None,
            pass: None,
        };
    } else if !pass.is_empty() {
        if user.is_empty() {
            errors.push(FieldError::new(
                "user",
                "A user is required with a password.",
            ));
        }
        return AuthInput {
            token: None,
            user: Some(user.to_string()),
            pass: Some(pass.to_string()),
        };
    } else {
        errors.push(FieldError::new(
            "token",
            "A token, or a user and password, is required.",
        ));
    }
    AuthInput {
        token: None,
        user: None,
        pass: None,
    }
}

/// The credential part of an update: blank fields are omitted so the server
/// keeps the stored secret.
fn update_auth(form: &EndpointForm, errors: &mut Vec<FieldError>) -> Option<AuthInput> {
    let token = form.token.trim();
    let pass = form.pass.trim();
    let user = form.user.trim();
    if !token.is_empty() && !pass.is_empty() {
        errors.push(FieldError::new(
            "token",
            "Use a token or a user and password, not both.",
        ));
        return None;
    }
    if !token.is_empty() {
        return Some(AuthInput {
            token: Some(token.to_string()),
            user: None,
            pass: None,
        });
    }
    if pass.is_empty() && user.is_empty() {
        return None;
    }
    Some(AuthInput {
        token: None,
        user: (!user.is_empty()).then(|| user.to_string()),
        pass: (!pass.is_empty()).then(|| pass.to_string()),
    })
}

/// Validates the form for a create request.
pub fn validate_create(form: &EndpointForm) -> Result<EndpointCreate, Vec<FieldError>> {
    let mut errors = Vec::new();
    if let Some(message) = validate_name(form) {
        errors.push(FieldError::new("name", message));
    }
    if let Some(message) = validate_url(form) {
        errors.push(FieldError::new("endpoint", message));
    }
    if let Some(message) = validate_capabilities(form) {
        errors.push(FieldError::new("capabilities", message));
    }
    if let Some(message) = validate_origins_field(form) {
        errors.push(FieldError::new("origins", message));
    }
    let auth = create_auth(form, &mut errors);
    let mut numbers = |field, label, text: &str, fallback, min, max| match parse_number(
        field, label, text, fallback, min, max, false,
    ) {
        Ok(Some(value)) => value,
        Ok(None) => fallback,
        Err(error) => {
            errors.push(error);
            fallback
        }
    };
    let timeout_ms = numbers(
        "timeout_ms",
        "Timeout",
        &form.timeout_ms,
        20_000,
        1_000,
        600_000,
    );
    let max_retries = numbers("max_retries", "Retries", &form.max_retries, 1, 0, 8);
    let max_concurrent = numbers(
        "max_concurrent",
        "Max concurrent",
        &form.max_concurrent,
        32,
        1,
        MAX_ENDPOINT_CONCURRENT as u64,
    );
    let health_interval_s = numbers(
        "health_interval_s",
        "Health interval",
        &form.health_interval_s,
        60,
        1,
        86_400,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(EndpointCreate {
        name: form.name.trim().to_string(),
        endpoint: form.endpoint.trim().to_string(),
        kind: form.kind,
        capabilities: form.capabilities(),
        auth,
        allowed_origins: parse_origins(&form.origins),
        enabled: form.enabled,
        timeout_ms,
        max_retries: u32::try_from(max_retries).unwrap_or(8),
        max_concurrent: usize::try_from(max_concurrent).unwrap_or(32),
        health_interval_s,
    })
}

/// Validates the form for a partial update; blank fields keep their value.
pub fn validate_update(form: &EndpointForm, _id: &str) -> Result<EndpointUpdate, Vec<FieldError>> {
    let mut errors = Vec::new();
    if let Some(message) = validate_name(form) {
        errors.push(FieldError::new("name", message));
    }
    if let Some(message) = validate_url(form) {
        errors.push(FieldError::new("endpoint", message));
    }
    if let Some(message) = validate_capabilities(form) {
        errors.push(FieldError::new("capabilities", message));
    }
    if let Some(message) = validate_origins_field(form) {
        errors.push(FieldError::new("origins", message));
    }
    let auth = update_auth(form, &mut errors);
    let mut number = |field, label, text: &str, min, max| match parse_number(
        field, label, text, 0, min, max, true,
    ) {
        Ok(value) => value,
        Err(error) => {
            errors.push(error);
            None
        }
    };
    let timeout_ms = number("timeout_ms", "Timeout", &form.timeout_ms, 1_000, 600_000);
    let max_retries = number("max_retries", "Retries", &form.max_retries, 0, 8);
    let max_concurrent = number(
        "max_concurrent",
        "Max concurrent",
        &form.max_concurrent,
        1,
        MAX_ENDPOINT_CONCURRENT as u64,
    );
    let health_interval_s = number(
        "health_interval_s",
        "Health interval",
        &form.health_interval_s,
        1,
        86_400,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(EndpointUpdate {
        name: Some(form.name.trim().to_string()),
        endpoint: Some(form.endpoint.trim().to_string()),
        capabilities: Some(form.capabilities()),
        // The field is prefilled from the summary, so saving replaces the
        // list; clearing it removes every origin.
        allowed_origins: Some(parse_origins(&form.origins)),
        enabled: Some(form.enabled),
        timeout_ms,
        max_retries: max_retries.map(|value| u32::try_from(value).unwrap_or(8)),
        max_concurrent: max_concurrent.map(|value| usize::try_from(value).unwrap_or(32)),
        health_interval_s,
        auth,
    })
}

/// The endpoint create/edit dialog. `endpoint` is the row being edited.
#[component]
pub fn EndpointDialog(
    endpoint: Option<EndpointSummary>,
    on_close: EventHandler<()>,
    on_saved: EventHandler<()>,
) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(|| match &endpoint {
        Some(found) => EndpointForm::from_summary(found),
        None => EndpointForm::default(),
    });
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut server_error = use_signal(|| None::<String>);
    let mut submitting = use_signal(|| false);
    let endpoint_id = endpoint.as_ref().map(|found| found.id.clone());
    let editing = endpoint_id.is_some();
    let title = if editing {
        "Edit endpoint"
    } else {
        "Add endpoint"
    };

    let submit = {
        let api = api.clone();
        let endpoint_id = endpoint_id.clone();
        move |event: FormEvent| {
            event.prevent_default();
            if submitting() {
                return;
            }
            let current = form();
            let (create, update) = match &endpoint_id {
                Some(id) => match validate_update(&current, id) {
                    Ok(update) => (None, Some(update)),
                    Err(found) => {
                        errors.set(found);
                        server_error.set(None);
                        return;
                    }
                },
                None => match validate_create(&current) {
                    Ok(create) => (Some(create), None),
                    Err(found) => {
                        errors.set(found);
                        server_error.set(None);
                        return;
                    }
                },
            };
            errors.set(Vec::new());
            server_error.set(None);
            submitting.set(true);
            let api = api.clone();
            let id = endpoint_id.clone();
            spawn(async move {
                let result = match (create, update) {
                    (Some(body), _) => api
                        .post::<EndpointSummary, _>("/endpoints", &body)
                        .await
                        .map(|_| ()),
                    (None, Some(body)) => {
                        let path = format!("/endpoints/{}", id.unwrap_or_default());
                        api.patch::<EndpointSummary, _>(&path, &body)
                            .await
                            .map(|_| ())
                    }
                    (None, None) => Ok(()),
                };
                submitting.set(false);
                match result {
                    Ok(()) => on_saved.call(()),
                    Err(error) => server_error.set(Some(error.to_string())),
                }
            });
        }
    };

    let current = form();
    let current_errors = errors();
    let vercel = current.kind == EndpointKind::Vercel;
    rsx! {
        Dialog { title, on_close,
            form { class: "form", onsubmit: submit,
                div { class: "form-grid",
                    Field {
                        label: "Name",
                        html_for: "endpoint-name",
                        hint: None,
                        error: field_error(&current_errors, "name").map(str::to_string),
                        input {
                            id: "endpoint-name",
                        aria_describedby: error_id(&current_errors, "name", "endpoint-name"),
                            class: "input",
                            r#type: "text",
                            required: true,
                            value: "{current.name}",
                            oninput: move |event| form.set(EndpointForm { name: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Kind",
                        html_for: "endpoint-kind",
                        hint: if editing { Some("The kind cannot change after creation; delete and re-add instead.".into()) } else { None },
                        error: None,
                        select {
                            id: "endpoint-kind",
                            class: "input",
                            value: kind_name(current.kind),
                            disabled: editing,
                            onchange: move |event| {
                                let kind = kind_from_str(&event.value());
                                let mut next = form();
                                next.kind = kind;
                                if kind == EndpointKind::Vercel {
                                    next.tunnel = false;
                                    next.fetch = true;
                                }
                                form.set(next);
                            },
                            option { value: "cloudflare", "Cloudflare" }
                            option { value: "vercel", "Vercel" }
                        }
                    }
                }
                Field {
                    label: "Endpoint URL",
                    html_for: "endpoint-url",
                    hint: Some("https://relay.example, the relay's root URL.".into()),
                    error: field_error(&current_errors, "endpoint").map(str::to_string),
                    input {
                        id: "endpoint-url",
                        aria_describedby: error_id(&current_errors, "endpoint", "endpoint-url"),
                        class: "input",
                        r#type: "url",
                        required: true,
                        placeholder: "https://relay.example",
                        value: "{current.endpoint}",
                        oninput: move |event| form.set(EndpointForm { endpoint: event.value(), ..form() }),
                    }
                }
                div { class: "field",
                    span { class: "field__label", "Capabilities" }
                    div {
                        class: "check-row",
                        aria_describedby: error_id(&current_errors, "capabilities", "endpoint-capabilities"),
                        label { class: "check",
                            input {
                                r#type: "checkbox",
                                checked: current.tunnel,
                                disabled: vercel,
                                onchange: move |event| form.set(EndpointForm { tunnel: event.checked(), ..form() }),
                            }
                            span { "Tunnel" }
                        }
                        label { class: "check",
                            input {
                                r#type: "checkbox",
                                checked: current.fetch,
                                onchange: move |event| form.set(EndpointForm { fetch: event.checked(), ..form() }),
                            }
                            span { "Fetch" }
                        }
                        if vercel {
                            Badge { label: "Vercel is fetch-only".to_string(), tone: Tone::Warn }
                        }
                    }
                    if let Some(error) = field_error(&current_errors, "capabilities") {
                        p { id: "endpoint-capabilities-error", class: "field-error", role: "alert", "{error}" }
                    }
                }
                fieldset { class: "field-group",
                    legend { class: "field__label", "Credentials" }
                    p { class: "field__hint", "{auth_hint(&current)}" }
                    div { class: "form-grid",
                        Field {
                            label: "Token",
                            html_for: "endpoint-token",
                            hint: None,
                            error: field_error(&current_errors, "token").map(str::to_string),
                            input {
                                id: "endpoint-token",
                        aria_describedby: error_id(&current_errors, "token", "endpoint-token"),
                                class: "input",
                                r#type: "password",
                                autocomplete: "off",
                                value: "{current.token}",
                                oninput: move |event| form.set(EndpointForm { token: event.value(), ..form() }),
                            }
                        }
                        Field {
                            label: "User",
                            html_for: "endpoint-user",
                            hint: None,
                            error: field_error(&current_errors, "user").map(str::to_string),
                            input {
                                id: "endpoint-user",
                        aria_describedby: error_id(&current_errors, "user", "endpoint-user"),
                                class: "input",
                                r#type: "text",
                                autocomplete: "off",
                                value: "{current.user}",
                                oninput: move |event| form.set(EndpointForm { user: event.value(), ..form() }),
                            }
                        }
                        Field {
                            label: "Password",
                            html_for: "endpoint-pass",
                            hint: None,
                            error: field_error(&current_errors, "pass").map(str::to_string),
                            input {
                                id: "endpoint-pass",
                        aria_describedby: error_id(&current_errors, "pass", "endpoint-pass"),
                                class: "input",
                                r#type: "password",
                                autocomplete: "off",
                                value: "{current.pass}",
                                oninput: move |event| form.set(EndpointForm { pass: event.value(), ..form() }),
                            }
                        }
                    }
                }
                Field {
                    label: "Allowed origins",
                    html_for: "endpoint-origins",
                    hint: Some(if editing {
                        "One HTTPS origin per line or comma separated. Saving replaces the list; empty removes every origin.".into()
                    } else {
                        "One HTTPS origin per line or comma separated; empty authorizes no fetch.".into()
                    }),
                    error: field_error(&current_errors, "origins").map(str::to_string),
                    textarea {
                        id: "endpoint-origins",
                        aria_describedby: error_id(&current_errors, "origins", "endpoint-origins"),
                        class: "input",
                        rows: "2",
                        placeholder: "https://api.example",
                        value: "{current.origins}",
                        oninput: move |event| form.set(EndpointForm { origins: event.value(), ..form() }),
                    }
                }
                div { class: "form-grid form-grid--numbers",
                    Field {
                        label: "Timeout (ms)",
                        html_for: "endpoint-timeout",
                        hint: editing.then(|| "Blank keeps the saved value.".into()),
                        error: field_error(&current_errors, "timeout_ms").map(str::to_string),
                        input {
                            id: "endpoint-timeout",
                        aria_describedby: error_id(&current_errors, "timeout_ms", "endpoint-timeout"),
                            class: "input mono",
                            r#type: "number",
                            min: "1000",
                            value: "{current.timeout_ms}",
                            oninput: move |event| form.set(EndpointForm { timeout_ms: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Max retries",
                        html_for: "endpoint-retries",
                        hint: editing.then(|| "Blank keeps the saved value.".into()),
                        error: field_error(&current_errors, "max_retries").map(str::to_string),
                        input {
                            id: "endpoint-retries",
                        aria_describedby: error_id(&current_errors, "max_retries", "endpoint-retries"),
                            class: "input mono",
                            r#type: "number",
                            min: "0",
                            max: "8",
                            value: "{current.max_retries}",
                            oninput: move |event| form.set(EndpointForm { max_retries: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Max concurrent",
                        html_for: "endpoint-concurrent",
                        hint: editing.then(|| "Blank keeps the saved value.".into()),
                        error: field_error(&current_errors, "max_concurrent").map(str::to_string),
                        input {
                            id: "endpoint-concurrent",
                        aria_describedby: error_id(&current_errors, "max_concurrent", "endpoint-concurrent"),
                            class: "input mono",
                            r#type: "number",
                            min: "1",
                            max: "{MAX_ENDPOINT_CONCURRENT}",
                            value: "{current.max_concurrent}",
                            oninput: move |event| form.set(EndpointForm { max_concurrent: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Health interval (s)",
                        html_for: "endpoint-health",
                        hint: editing.then(|| "Blank keeps the saved value.".into()),
                        error: field_error(&current_errors, "health_interval_s").map(str::to_string),
                        input {
                            id: "endpoint-health",
                        aria_describedby: error_id(&current_errors, "health_interval_s", "endpoint-health"),
                            class: "input mono",
                            r#type: "number",
                            min: "1",
                            value: "{current.health_interval_s}",
                            oninput: move |event| form.set(EndpointForm { health_interval_s: event.value(), ..form() }),
                        }
                    }
                }
                label { class: "check",
                    input {
                        r#type: "checkbox",
                        checked: current.enabled,
                        onchange: move |event| form.set(EndpointForm { enabled: event.checked(), ..form() }),
                    }
                    span { "Enabled" }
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
                        if submitting() { "Saving..." } else if editing { "Save endpoint" } else { "Add endpoint" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_form_rejects_a_non_https_url_before_submit() {
        let form = EndpointForm {
            name: "primary".into(),
            endpoint: "http://relay.example".into(),
            token: "dummy-token-value".into(),
            ..EndpointForm::default()
        };
        let errors = validate_create(&form).expect_err("a plain http url is rejected");
        assert!(
            errors
                .iter()
                .any(|error| error.field == "endpoint" && error.message.contains("https")),
            "the endpoint field says https is required: {errors:?}"
        );

        let form = EndpointForm {
            endpoint: "https://relay.example".into(),
            ..form
        };
        assert!(
            validate_create(&form).is_ok(),
            "the same form with https passes"
        );
    }

    #[test]
    fn blank_token_keeps_the_existing_secret_hint() {
        let form = EndpointForm {
            edit: true,
            has_token: true,
            name: "primary".into(),
            endpoint: "https://relay.example".into(),
            token: "   ".into(),
            ..EndpointForm::default()
        };
        let hint = auth_hint(&form);
        assert!(
            hint.contains("saved") && hint.contains("blank"),
            "the hint says a blank field keeps the saved token: {hint}"
        );
        let update = validate_update(&form, "ep_0123456789abcdef")
            .expect("a blank token is not an error in an edit");
        assert_eq!(
            update.auth, None,
            "a blank token sends no credential, so the server keeps the stored one"
        );

        let form = EndpointForm {
            token: "new-token-value".into(),
            ..form
        };
        let update = validate_update(&form, "ep_0123456789abcdef").expect("a new token is valid");
        assert_eq!(
            update.auth,
            Some(AuthInput {
                token: Some("new-token-value".into()),
                user: None,
                pass: None,
            })
        );
    }

    fn summary(origins: Vec<String>) -> EndpointSummary {
        EndpointSummary {
            id: "ep_0123456789abcdef".into(),
            name: "primary".into(),
            kind: EndpointKind::Cloudflare,
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            allowed_origins: origins,
            enabled: true,
            health: "unknown".into(),
            in_flight: 0,
            attempts: 0,
            successes: 0,
            failures: 0,
            latency_ms: None,
            has_token: true,
            has_pass: false,
        }
    }

    #[test]
    fn an_endpoint_edit_shows_and_saves_the_stored_origins() {
        let form = EndpointForm::from_summary(&summary(vec!["https://api.example".into()]));
        assert_eq!(
            form.origins, "https://api.example",
            "the stored origins are prefilled, not hidden"
        );
        let update = validate_update(&form, "ep_0123456789abcdef").expect("a valid update");
        assert_eq!(
            update.allowed_origins,
            Some(vec!["https://api.example".to_string()])
        );

        let cleared = EndpointForm {
            origins: String::new(),
            ..form
        };
        assert_eq!(
            validate_update(&cleared, "ep_0123456789abcdef")
                .expect("an empty list is valid")
                .allowed_origins,
            Some(Vec::new()),
            "clearing the field removes every origin"
        );
    }

    #[test]
    fn concurrency_above_the_cap_is_rejected_before_submit() {
        let form = EndpointForm {
            name: "relay".into(),
            endpoint: "https://relay.example".into(),
            token: "dummy-token-value".into(),
            max_concurrent: (MAX_ENDPOINT_CONCURRENT + 1).to_string(),
            ..EndpointForm::default()
        };
        let errors = validate_create(&form).expect_err("over the cap is rejected");
        assert!(
            errors.iter().any(|error| error.field == "max_concurrent"),
            "the max_concurrent field is named: {errors:?}"
        );

        let form = EndpointForm {
            max_concurrent: MAX_ENDPOINT_CONCURRENT.to_string(),
            ..form
        };
        assert!(validate_create(&form).is_ok(), "the cap itself is accepted");
    }

    #[test]
    fn a_vercel_endpoint_cannot_claim_the_tunnel_capability() {
        let form = EndpointForm {
            name: "relay".into(),
            endpoint: "https://relay.example".into(),
            kind: EndpointKind::Vercel,
            tunnel: true,
            fetch: true,
            token: "dummy-token-value".into(),
            ..EndpointForm::default()
        };
        let errors = validate_create(&form).expect_err("vercel is fetch-only");
        assert!(
            errors.iter().any(|error| error.field == "capabilities"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_create_needs_a_credential() {
        let form = EndpointForm {
            name: "relay".into(),
            endpoint: "https://relay.example".into(),
            ..EndpointForm::default()
        };
        let errors = validate_create(&form).expect_err("a credential is required");
        assert!(
            errors.iter().any(|error| error.field == "token"),
            "{errors:?}"
        );
    }
}
