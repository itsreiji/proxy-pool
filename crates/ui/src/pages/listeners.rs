//! Restart-only listener edits. Each form owns its draft and applies only its
//! own part of a PATCH response, so sibling edits and late responses stay isolated.

use std::future::Future;

use dioxus::{core::spawn_forever, prelude::*};
use futures_util::FutureExt;
use proxy_pool_core::{
    api::{
        ProxyListenerSummary, ProxySettingsUpdate, SettingsSummary, WebListenerSummary,
        WebSettingsUpdate,
    },
    config::{MAX_CONNECTIONS, MAX_JWT_TTL_MINUTES, MIN_JWT_TTL_MINUTES},
};

use crate::{
    api::{ApiClient, ApiError},
    components::{ErrorState, LoadingState, PageHeader, mark_restart_needed},
    dialogs::{FieldError, field_error},
};

#[derive(Clone, PartialEq, Eq)]
struct ProxyForm {
    bind: String,
    http: bool,
    https: bool,
    socks5: bool,
    username: String,
    password: String,
    has_password: bool,
    tls_cert: String,
    tls_key: String,
    has_tls_cert: bool,
    has_tls_key: bool,
    clear_tls_cert: bool,
    clear_tls_key: bool,
    connect_timeout_ms: String,
    max_connections: String,
}

impl ProxyForm {
    fn from_summary(summary: &ProxyListenerSummary) -> Self {
        Self {
            bind: summary.bind.clone(),
            http: summary.http,
            https: summary.https,
            socks5: summary.socks5,
            username: summary.username.clone(),
            password: String::new(),
            has_password: summary.has_password,
            tls_cert: String::new(),
            tls_key: String::new(),
            has_tls_cert: summary.has_tls_cert,
            has_tls_key: summary.has_tls_key,
            clear_tls_cert: false,
            clear_tls_key: false,
            connect_timeout_ms: summary.connect_timeout_ms.to_string(),
            max_connections: summary.max_connections.to_string(),
        }
    }

    fn update(&self) -> Result<ProxySettingsUpdate, Vec<FieldError>> {
        let mut errors = Vec::new();
        for (id, path, saved, clear) in [
            (
                "proxy-tls-cert",
                &self.tls_cert,
                self.has_tls_cert,
                self.clear_tls_cert,
            ),
            (
                "proxy-tls-key",
                &self.tls_key,
                self.has_tls_key,
                self.clear_tls_key,
            ),
        ] {
            if self.https && (clear || (path.is_empty() && !saved)) {
                errors.push(FieldError::new(
                    id,
                    "HTTPS needs both a certificate and a key",
                ));
            }
        }
        if !self.http && !self.https && !self.socks5 {
            errors.push(FieldError::new(
                "proxy-protocols",
                "Enable at least one proxy protocol.",
            ));
        }
        required(
            &mut errors,
            "proxy-bind",
            &self.bind,
            "A proxy bind address is required.",
        );
        required(
            &mut errors,
            "proxy-username",
            &self.username,
            "A proxy username is required.",
        );
        if !errors.is_empty() {
            return Err(errors);
        }
        let timeout = integer("proxy-timeout", &self.connect_timeout_ms, 1000, u64::MAX)?;
        let max = integer(
            "proxy-max",
            &self.max_connections,
            1,
            MAX_CONNECTIONS as u64,
        )?;
        Ok(ProxySettingsUpdate {
            bind: Some(self.bind.clone()),
            http: Some(self.http),
            https: Some(self.https),
            socks5: Some(self.socks5),
            username: Some(self.username.clone()),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            tls_cert: tls_update(&self.tls_cert, self.clear_tls_cert),
            tls_key: tls_update(&self.tls_key, self.clear_tls_key),
            connect_timeout_ms: Some(timeout),
            max_connections: Some(max as usize),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WebForm {
    bind: String,
    username: String,
    password: String,
    has_password: bool,
    jwt_ttl_minutes: String,
}

impl WebForm {
    fn from_summary(summary: &WebListenerSummary) -> Self {
        Self {
            bind: summary.bind.clone(),
            username: summary.username.clone(),
            password: String::new(),
            has_password: summary.has_password,
            jwt_ttl_minutes: summary.jwt_ttl_minutes.to_string(),
        }
    }

    fn update(&self) -> Result<WebSettingsUpdate, Vec<FieldError>> {
        let mut errors = Vec::new();
        required(
            &mut errors,
            "web-bind",
            &self.bind,
            "A web bind address is required.",
        );
        required(
            &mut errors,
            "web-username",
            &self.username,
            "A web username is required.",
        );
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(WebSettingsUpdate {
            bind: Some(self.bind.clone()),
            username: Some(self.username.clone()),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            jwt_ttl_minutes: Some(integer(
                "web-ttl",
                &self.jwt_ttl_minutes,
                MIN_JWT_TTL_MINUTES,
                MAX_JWT_TTL_MINUTES,
            )?),
        })
    }
}

fn required(errors: &mut Vec<FieldError>, id: &'static str, text: &str, message: &str) {
    if text.trim().is_empty() {
        errors.push(FieldError::new(id, message));
    }
}

fn integer(id: &'static str, text: &str, min: u64, max: u64) -> Result<u64, Vec<FieldError>> {
    let text = text.trim();
    match text.parse::<u64>() {
        Ok(value)
            if !text.is_empty()
                && text.bytes().all(|b| b.is_ascii_digit())
                && value >= min
                && value <= max =>
        {
            Ok(value)
        }
        _ => Err(vec![FieldError::new(
            id,
            format!("Enter a whole number from {min} to {max}."),
        )]),
    }
}

fn tls_update(path: &str, clear: bool) -> Option<String> {
    if clear {
        Some(String::new())
    } else {
        (!path.is_empty()).then(|| path.to_string())
    }
}

pub const RESTART_NOTE: &str = "All saved changes apply after restart, including web credentials and session TTL. The current listeners, login and session stay unchanged until proxy-pool restarts.";
const SAVED_NOTE: &str = "Saved. Restart proxy-pool to apply listener settings and credentials. The current login and session are unchanged.";

/// One read-only line: a label and its text value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerLine {
    pub label: &'static str,
    pub value: String,
}

/// One titled group of read-only lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerGroup {
    pub title: &'static str,
    pub lines: Vec<ListenerLine>,
}

/// Read-only relay state, not a live listener indicator.
pub fn toggle_text(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

/// A credential or TLS file as text.
pub fn presence_text(present: bool) -> &'static str {
    if present { "Set" } else { "Not set" }
}

/// Relay configuration remains outside the two listener forms.
pub fn listener_groups(settings: &SettingsSummary) -> Vec<ListenerGroup> {
    vec![ListenerGroup {
        title: "Relay",
        lines: vec![
            ListenerLine {
                label: "Relay enabled",
                value: toggle_text(settings.relay.enabled).to_string(),
            },
            ListenerLine {
                label: "Relay token",
                value: presence_text(settings.relay.has_token).to_string(),
            },
            ListenerLine {
                label: "Relay password",
                value: presence_text(settings.relay.has_pass).to_string(),
            },
            ListenerLine {
                label: "Relay timeout",
                value: format!("{} ms", settings.relay.timeout_ms),
            },
        ],
    }]
}

fn track_save(
    request: impl Future<Output = Result<SettingsSummary, ApiError>> + 'static,
) -> impl Future<Output = Result<SettingsSummary, ApiError>> {
    let completion = request.shared();
    let notice = completion.clone();
    // The root owns notification; only the original form task owns form signals.
    spawn_forever(async move {
        if notice.await.is_ok() {
            mark_restart_needed(SAVED_NOTE);
        }
    });
    completion
}

#[component]
pub fn Listeners() -> Element {
    let api = use_context::<ApiClient>();
    let api_for_settings = api.clone();
    let mut settings = use_resource(move || {
        let api = api_for_settings.clone();
        async move { api.get::<SettingsSummary>("/settings").await }
    });
    let loading = settings.state()() == UseResourceState::Pending;
    rsx! {
        section { class: "page",
            PageHeader {
                title: "Listeners and credentials".to_string(),
                subtitle: Some("Proxy and web listeners, credentials and TLS.".to_string()),
            }
            p { class: "note", "{RESTART_NOTE}" }
            if loading {
                LoadingState { label: "Loading saved listener settings".to_string() }
            } else { match settings.value()() {
                None => rsx! { LoadingState { label: "Loading the listener summary".to_string() } },
                Some(Err(error)) => rsx! {
                    ErrorState {
                        message: error.to_string(),
                        on_retry: Some(EventHandler::new(move |_| settings.restart())),
                    }
                },
                Some(Ok(summary)) => rsx! {
                    ProxySettingsForm { initial: summary.proxy.clone() }
                    WebSettingsForm { initial: summary.web.clone() }
                    for group in listener_groups(&summary) {
                        section { key: "{group.title}", class: "card section", aria_label: "{group.title}",
                            header { class: "section__header",
                                h2 { class: "section__title", "{group.title}" }
                            }
                            dl { class: "kv-grid",
                                for line in group.lines {
                                    div { key: "{line.label}", class: "kv",
                                        dt { class: "kv__label", "{line.label}" }
                                        dd { class: "kv__value mono-wrap", "{line.value}" }
                                    }
                                }
                            }
                        }
                    }
                },
            } }
        }
    }
}

#[derive(Clone, Default, PartialEq)]
enum SaveState {
    #[default]
    Idle,
    Saving,
    Saved,
    Failed(String),
}

#[component]
fn SaveFeedback(id: &'static str, state: ReadSignal<SaveState>) -> Element {
    let mut mounted = use_signal(|| None::<MountedEvent>);
    use_effect(move || {
        let state = state();
        if !matches!(state, SaveState::Idle) && mounted().is_some() {
            // A late response must not interrupt typing in the sibling form.
            let _ = document::eval(&format!(
                "const feedback = document.getElementById('{id}'); const active = document.activeElement; if (feedback && (!active || active === document.body || feedback.closest('form')?.contains(active))) feedback.focus();"
            ));
        }
    });
    let (role, message) = match state() {
        SaveState::Idle => return rsx! {},
        SaveState::Saving => (
            "status",
            "Saving settings. Changes take effect only after restart.".to_string(),
        ),
        SaveState::Saved => ("status", SAVED_NOTE.to_string()),
        SaveState::Failed(message) => ("alert", message),
    };
    rsx! {
        p {
            id,
            class: if role == "alert" { "field-error save-feedback" } else { "save-feedback" },
            role,
            tabindex: "-1",
            onmounted: move |event| mounted.set(Some(event)),
            "{message}"
        }
    }
}

fn focus_error(errors: &[FieldError]) {
    if let Some(error) = errors.first() {
        let id = if error.field == "proxy-protocols" {
            "proxy-http"
        } else {
            error.field
        };
        let clear_id = match id {
            "proxy-tls-cert" => "proxy-clear-cert",
            "proxy-tls-key" => "proxy-clear-key",
            _ => id,
        };
        // Clearing disables the path input, but its clear checkbox stays editable.
        let _ = document::eval(&format!(
            "const field = document.getElementById('{id}'); (field?.disabled ? document.getElementById('{clear_id}') : field)?.focus();"
        ));
    }
}

#[component]
fn ListenerInput(
    id: &'static str,
    label: &'static str,
    value: String,
    oninput: EventHandler<String>,
    errors: Vec<FieldError>,
    #[props(default)] hint: Option<String>,
    #[props(default)] password: bool,
    #[props(default)] numeric: bool,
    #[props(default)] disabled: bool,
) -> Element {
    let error = field_error(&errors, id);
    let description = match (hint.is_some(), error.is_some()) {
        (true, true) => Some(format!("{id}-hint {id}-error")),
        (true, false) => Some(format!("{id}-hint")),
        (false, true) => Some(format!("{id}-error")),
        (false, false) => None,
    };
    rsx! {
        div { class: "field",
            label { class: "field__label", r#for: id, "{label}" }
            input {
                id,
                class: if numeric || id.ends_with("bind") || id.contains("tls-") { "input mono" } else { "input" },
                r#type: if password { "password" } else { "text" },
                inputmode: if numeric { "numeric" } else { "text" },
                autocomplete: if password { "new-password" } else { "off" },
                spellcheck: "false",
                value,
                disabled,
                aria_invalid: if error.is_some() { "true" } else { "false" },
                aria_describedby: description,
                oninput: move |event| oninput.call(event.value()),
            }
            if let Some(hint) = hint {
                p { id: "{id}-hint", class: "field__hint", "{hint}" }
            }
            if let Some(error) = error {
                p { id: "{id}-error", class: "field-error", role: "alert", "{error}" }
            }
        }
    }
}

fn password_hint(saved: bool) -> String {
    if saved {
        "Password saved; blank keeps it."
    } else {
        "No password saved; blank leaves it unset."
    }
    .into()
}

fn tls_hint(saved: bool) -> String {
    if saved {
        "A path is saved but not returned by the API. Blank keeps it; enter a replacement or choose Clear saved path."
    } else {
        "No path saved. Enter a path on the daemon's machine, not this browser."
    }.into()
}

#[component]
fn ProxySettingsForm(initial: ProxyListenerSummary) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(|| ProxyForm::from_summary(&initial));
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut state = use_signal(SaveState::default);
    let submit = move |event: FormEvent| {
        event.prevent_default();
        if matches!(*state.peek(), SaveState::Saving) {
            return;
        }
        let update = match form.peek().update() {
            Ok(update) => update,
            Err(invalid) => {
                focus_error(&invalid);
                errors.set(invalid);
                state.set(SaveState::Idle);
                return;
            }
        };
        errors.set(Vec::new());
        state.set(SaveState::Saving);
        let completion = track_save(api.update_proxy(update));
        spawn(async move {
            match completion.await {
                Ok(summary) => {
                    form.set(ProxyForm::from_summary(&summary.proxy));
                    state.set(SaveState::Saved);
                }
                Err(error) => state.set(SaveState::Failed(error.to_string())),
            }
        });
    };
    let busy = matches!(state(), SaveState::Saving);
    rsx! {
        section { class: "card listener-settings", aria_label: "Proxy listener",
            header { class: "section__header",
                h2 { class: "section__title", "Proxy listener" }
                span { class: "section__meta", "Saved configuration, not live state" }
            }
            form { class: "listener-form", aria_label: "Proxy settings", aria_busy: busy, onsubmit: submit,
                oninput: move |_| {
                    if !matches!(*state.peek(), SaveState::Saving) {
                        state.set(SaveState::Idle);
                        errors.set(Vec::new());
                    }
                },
                fieldset { class: "listener-fields", disabled: busy,
                    legend { class: "sr-only", "Proxy listener settings" }
                    ListenerInput { id: "proxy-bind", label: "Proxy bind", value: form.read().bind.clone(), errors: errors(),
                        hint: "IP socket address, for example 127.0.0.1:3333 or [::1]:3333. Validated by the server.".to_string(),
                        oninput: move |value| form.write().bind = value,
                    }
                    fieldset { class: "field-group", aria_describedby: "proxy-protocols-hint",
                        legend { "Enabled protocols" }
                        div { class: "check-row",
                            label { class: "check", r#for: "proxy-http",
                                input { id: "proxy-http", r#type: "checkbox", checked: form.read().http,
                                    aria_invalid: field_error(&errors(), "proxy-protocols").is_some(),
                                    aria_describedby: if field_error(&errors(), "proxy-protocols").is_some() { Some("proxy-protocols-error") } else { None },
                                    onchange: move |event| form.write().http = event.checked(),
                                }
                                "HTTP"
                            }
                            label { class: "check", r#for: "proxy-https",
                                input { id: "proxy-https", r#type: "checkbox", checked: form.read().https, onchange: move |event| form.write().https = event.checked() }
                                "HTTPS"
                            }
                            label { class: "check", r#for: "proxy-socks5",
                                input { id: "proxy-socks5", r#type: "checkbox", checked: form.read().socks5, onchange: move |event| form.write().socks5 = event.checked() }
                                "SOCKS5"
                            }
                        }
                        p { id: "proxy-protocols-hint", class: "field__hint", "Protocols share the proxy bind address. HTTPS needs a saved or new certificate and key." }
                        if let Some(error) = field_error(&errors(), "proxy-protocols") {
                            p { id: "proxy-protocols-error", class: "field-error", role: "alert", "{error}" }
                        }
                    }
                    div { class: "listener-grid",
                        ListenerInput { id: "proxy-username", label: "Proxy username", value: form.read().username.clone(), errors: errors(), oninput: move |value| form.write().username = value }
                        ListenerInput { id: "proxy-password", label: "Proxy password", value: form.read().password.clone(), errors: errors(), password: true,
                            hint: password_hint(form.read().has_password), oninput: move |value| form.write().password = value,
                        }
                        div { class: "listener-path",
                            ListenerInput { id: "proxy-tls-cert", label: "TLS certificate path", value: form.read().tls_cert.clone(), errors: errors(),
                                hint: tls_hint(form.read().has_tls_cert), disabled: form.read().clear_tls_cert,
                                oninput: move |value| form.write().tls_cert = value,
                            }
                            label { class: "check", r#for: "proxy-clear-cert",
                                input { id: "proxy-clear-cert", r#type: "checkbox", checked: form.read().clear_tls_cert, onchange: move |event| form.write().clear_tls_cert = event.checked() }
                                "Clear saved certificate path"
                            }
                        }
                        div { class: "listener-path",
                            ListenerInput { id: "proxy-tls-key", label: "TLS key path", value: form.read().tls_key.clone(), errors: errors(),
                                hint: tls_hint(form.read().has_tls_key), disabled: form.read().clear_tls_key,
                                oninput: move |value| form.write().tls_key = value,
                            }
                            label { class: "check", r#for: "proxy-clear-key",
                                input { id: "proxy-clear-key", r#type: "checkbox", checked: form.read().clear_tls_key, onchange: move |event| form.write().clear_tls_key = event.checked() }
                                "Clear saved key path"
                            }
                        }
                        ListenerInput { id: "proxy-timeout", label: "Connect timeout (ms)", value: form.read().connect_timeout_ms.clone(), errors: errors(), numeric: true,
                            hint: "At least 1000 milliseconds.".to_string(), oninput: move |value| form.write().connect_timeout_ms = value,
                        }
                        ListenerInput { id: "proxy-max", label: "Max connections", value: form.read().max_connections.clone(), errors: errors(), numeric: true,
                            hint: "1 to 1,000,000 connections.".to_string(), oninput: move |value| form.write().max_connections = value,
                        }
                    }
                }
                div { class: "listener-actions",
                    button { r#type: "submit", class: "button button--primary", disabled: busy,
                        if busy { "Save proxy settings (saving...)" } else { "Save proxy settings" }
                    }
                    if matches!(state(), SaveState::Failed(_)) {
                        button { r#type: "submit", class: "button", "Retry proxy settings" }
                    }
                    span { class: "field__hint", "Applies after restart" }
                }
                SaveFeedback { id: "proxy-save-feedback", state }
            }
        }
    }
}

#[component]
fn WebSettingsForm(initial: WebListenerSummary) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(|| WebForm::from_summary(&initial));
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut state = use_signal(SaveState::default);
    let submit = move |event: FormEvent| {
        event.prevent_default();
        if matches!(*state.peek(), SaveState::Saving) {
            return;
        }
        let update = match form.peek().update() {
            Ok(update) => update,
            Err(invalid) => {
                focus_error(&invalid);
                errors.set(invalid);
                state.set(SaveState::Idle);
                return;
            }
        };
        errors.set(Vec::new());
        state.set(SaveState::Saving);
        let completion = track_save(api.update_web(update));
        spawn(async move {
            match completion.await {
                Ok(summary) => {
                    form.set(WebForm::from_summary(&summary.web));
                    state.set(SaveState::Saved);
                }
                Err(error) => state.set(SaveState::Failed(error.to_string())),
            }
        });
    };
    let busy = matches!(state(), SaveState::Saving);
    rsx! {
        section { class: "card listener-settings", aria_label: "Web console",
            header { class: "section__header",
                h2 { class: "section__title", "Web console" }
                span { class: "section__meta", "Saved configuration, not live state" }
            }
            form { class: "listener-form", aria_label: "Web settings", aria_busy: busy, onsubmit: submit,
                oninput: move |_| {
                    if !matches!(*state.peek(), SaveState::Saving) {
                        state.set(SaveState::Idle);
                        errors.set(Vec::new());
                    }
                },
                fieldset { class: "listener-fields", disabled: busy,
                    legend { class: "sr-only", "Web console settings" }
                    ListenerInput { id: "web-bind", label: "Web bind", value: form.read().bind.clone(), errors: errors(),
                        hint: "IP socket address. Changing it does not move this console until restart.".to_string(),
                        oninput: move |value| form.write().bind = value,
                    }
                    div { class: "listener-grid",
                        ListenerInput { id: "web-username", label: "Web username", value: form.read().username.clone(), errors: errors(), oninput: move |value| form.write().username = value }
                        ListenerInput { id: "web-password", label: "Web password", value: form.read().password.clone(), errors: errors(), password: true,
                            hint: password_hint(form.read().has_password), oninput: move |value| form.write().password = value,
                        }
                        ListenerInput { id: "web-ttl", label: "JWT session TTL (minutes)", value: form.read().jwt_ttl_minutes.clone(), errors: errors(), numeric: true,
                            hint: "1 to 10,080 minutes. Saved for sessions created after restart; the current session is unchanged.".to_string(),
                            oninput: move |value| form.write().jwt_ttl_minutes = value,
                        }
                    }
                }
                div { class: "listener-actions",
                    button { r#type: "submit", class: "button button--primary", disabled: busy,
                        if busy { "Save web settings (saving...)" } else { "Save web settings" }
                    }
                    if matches!(state(), SaveState::Failed(_)) {
                        button { r#type: "submit", class: "button", "Retry web settings" }
                    }
                    span { class: "field__hint", "Applies after restart" }
                }
                SaveFeedback { id: "web-save-feedback", state }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_pool_core::api::{ProxyListenerSummary, RelaySummary, WebListenerSummary};

    #[test]
    fn https_requires_both_tls_paths_before_submit() {
        let mut form = ProxyForm::from_summary(&settings().proxy);
        form.https = true;
        form.tls_key = "/tmp/key.pem".into();
        let errors = form.update().unwrap_err();
        assert_eq!(
            field_error(&errors, "proxy-tls-cert"),
            Some("HTTPS needs both a certificate and a key")
        );
    }

    #[test]
    fn tls_keep_clear_set_validate_the_effective_pair() {
        let mut summary = settings().proxy;
        summary.has_tls_cert = true;
        summary.has_tls_key = true;
        summary.https = true;
        let mut form = ProxyForm::from_summary(&summary);
        let kept = form.update().unwrap();
        assert_eq!(kept.tls_cert, None);
        assert_eq!(kept.tls_key, None);
        assert!(form.tls_cert.is_empty() && form.tls_key.is_empty());
        form.clear_tls_cert = true;
        assert!(form.update().is_err());
        form.https = false;
        assert_eq!(form.update().unwrap().tls_cert.as_deref(), Some(""));
        form.clear_tls_cert = false;
        form.tls_cert = "/tmp/next.pem".into();
        form.https = true;
        let set = form.update().unwrap();
        assert_eq!(set.tls_cert.as_deref(), Some("/tmp/next.pem"));
        assert_eq!(set.tls_key, None);
        form.clear_tls_key = true;
        assert!(form.update().is_err());
        form.https = false;
        assert_eq!(form.update().unwrap().tls_key.as_deref(), Some(""));
    }

    #[test]
    fn listener_numbers_are_checked_without_overflow() {
        let mut proxy = ProxyForm::from_summary(&settings().proxy);
        for text in ["", "-1", "1.5", "1e3", "999", "18446744073709551616"] {
            proxy.connect_timeout_ms = text.into();
            assert!(proxy.update().is_err(), "invalid timeout accepted");
        }
        proxy.connect_timeout_ms = u64::MAX.to_string();
        assert_eq!(proxy.update().unwrap().connect_timeout_ms, Some(u64::MAX));
        for text in ["", "0", "-1", "1000001", "18446744073709551616"] {
            proxy.max_connections = text.into();
            assert!(proxy.update().is_err(), "invalid connection limit accepted");
        }
        proxy.max_connections = "1000000".into();
        assert_eq!(proxy.update().unwrap().max_connections, Some(1_000_000));
        let mut web = WebForm::from_summary(&settings().web);
        for text in ["", "0", "-1", "1.5", "10081", "18446744073709551616"] {
            web.jwt_ttl_minutes = text.into();
            assert!(web.update().is_err(), "invalid TTL accepted");
        }
        for value in [1, 10_080] {
            web.jwt_ttl_minutes = value.to_string();
            assert_eq!(web.update().unwrap().jwt_ttl_minutes, Some(value));
        }
    }

    #[test]
    fn listener_dtos_preserve_exact_bind_and_username_values() {
        let mut proxy = ProxyForm::from_summary(&settings().proxy);
        let mut web = WebForm::from_summary(&settings().web);
        proxy.username = "  fixture proxy  ".into();
        proxy.bind = " 127.0.0.1:3333 ".into();
        web.username = "  fixture web  ".into();
        web.bind = " [::1]:8787 ".into();
        let proxy_update = proxy.update().unwrap();
        let web_update = web.update().unwrap();
        assert_eq!(
            proxy_update.username.as_deref(),
            Some(proxy.username.as_str())
        );
        assert_eq!(proxy_update.bind.as_deref(), Some(proxy.bind.as_str()));
        assert_eq!(web_update.username.as_deref(), Some(web.username.as_str()));
        assert_eq!(web_update.bind.as_deref(), Some(web.bind.as_str()));
    }

    #[test]
    fn listener_updates_keep_blank_passwords_and_use_no_jwt_secret() {
        let mut proxy = ProxyForm::from_summary(&settings().proxy);
        let mut web = WebForm::from_summary(&settings().web);
        assert!(proxy.password.is_empty() && web.password.is_empty());
        assert_eq!(proxy.update().unwrap().password, None);
        assert_eq!(web.update().unwrap().password, None);
        let credential = "dummy-listener-rotation-input";
        proxy.password = credential.into();
        web.password = credential.into();
        assert!(proxy.update().unwrap().password.as_deref() == Some(credential));
        assert!(web.update().unwrap().password.as_deref() == Some(credential));
        let body = serde_json::to_value(web.update().unwrap()).unwrap();
        assert!(body.get("jwt_secret").is_none() && body.get("password_hash").is_none());
        proxy.bind = "not-an-address".into();
        web.bind = "not-an-address".into();
        assert!(
            proxy.update().is_ok() && web.update().is_ok(),
            "bind parsing belongs to the server"
        );
        proxy.http = false;
        proxy.socks5 = false;
        assert!(proxy.update().is_err());
        web.username.clear();
        assert!(web.update().is_err());
    }

    fn settings() -> SettingsSummary {
        SettingsSummary {
            version: "0.1.0".into(),
            log_level: "info".into(),
            web: WebListenerSummary {
                bind: "127.0.0.1:8787".into(),
                username: "operator".into(),
                has_password: true,
                jwt_ttl_minutes: 720,
            },
            proxy: ProxyListenerSummary {
                bind: "127.0.0.1:8080".into(),
                http: true,
                https: false,
                socks5: false,
                username: "proxy-user".into(),
                has_password: true,
                has_tls_cert: false,
                has_tls_key: false,
                connect_timeout_ms: 10_000,
                max_connections: 512,
            },
            relay: RelaySummary {
                enabled: true,
                has_token: true,
                has_pass: false,
                timeout_ms: 30_000,
            },
        }
    }

    #[test]
    fn relay_summary_remains_presence_only() {
        let groups = listener_groups(&settings());
        let labels: Vec<&str> = groups
            .iter()
            .flat_map(|group| group.lines.iter().map(|line| line.label))
            .collect();
        for expected in ["Relay token", "Relay password"] {
            assert!(
                labels.contains(&expected),
                "the summary shows {expected}: {labels:?}"
            );
        }

        assert_eq!(toggle_text(true), "On");
        assert_eq!(toggle_text(false), "Off");
        assert_eq!(presence_text(true), "Set");
        assert_eq!(presence_text(false), "Not set");

        for line in groups.iter().flat_map(|group| &group.lines) {
            assert!(!line.label.is_empty());
            assert!(!line.value.is_empty(), "{} has a value", line.label);
        }
    }
}
