//! `/settings`: about, theme, config export and import.
//!
//! Export is redacted by default. Including secrets takes two explicit
//! choices (include, then confirm) because the exported TOML carries every
//! token, password and the JWT secret in plain text.

use dioxus::prelude::*;
use proxy_pool_core::api::ImportReport;
use serde::Deserialize;

use crate::{
    api::ApiClient,
    components::{ErrorState, LoadingState, PageHeader, ThemeToggle, mark_restart_needed},
};

/// The `/api/settings` response, mirrored for the console.
///
/// The server's summary is not a `core` DTO yet, so the console mirrors its
/// wire shape here. Every field is a display value or a presence flag: no
/// secret value is ever part of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct SettingsSummary {
    pub version: String,
    pub log_level: String,
    pub web: WebListenerSummary,
    pub proxy: ProxyListenerSummary,
    pub relay: RelaySummary,
}

/// The web console listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct WebListenerSummary {
    pub bind: String,
    pub username: String,
    /// A login is configured; the hash is never sent.
    pub has_password: bool,
}

/// The proxy listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ProxyListenerSummary {
    pub bind: String,
    pub http: bool,
    pub https: bool,
    pub socks5: bool,
    pub username: String,
    /// Proxy auth is configured; the hash is never sent.
    pub has_password: bool,
    pub has_tls_cert: bool,
    pub has_tls_key: bool,
    pub max_connections: usize,
}

/// The relay connection settings, credentials as presence flags only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RelaySummary {
    pub enabled: bool,
    pub has_token: bool,
    pub has_pass: bool,
    pub timeout_ms: u64,
}

/// What one export will do with the current choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportPlan {
    /// No secrets: the default export.
    Redacted,
    /// Secrets asked for but not confirmed: warn and export nothing.
    Warn,
    /// Secrets asked for and confirmed.
    WithSecrets,
}

impl ExportPlan {
    /// Whether the export request asks the server for secrets.
    pub fn include_secrets(self) -> bool {
        matches!(self, Self::WithSecrets)
    }

    /// Whether the export button may run.
    pub fn ready(self) -> bool {
        !matches!(self, Self::Warn)
    }

    /// The export button's label.
    pub fn button_label(self) -> &'static str {
        match self {
            Self::Redacted => "Export config",
            Self::Warn | Self::WithSecrets => "Export with secrets",
        }
    }
}

/// Decides one export from the two operator choices.
pub fn export_plan(include_secrets: bool, confirmed: bool) -> ExportPlan {
    match (include_secrets, confirmed) {
        (false, _) => ExportPlan::Redacted,
        (true, false) => ExportPlan::Warn,
        (true, true) => ExportPlan::WithSecrets,
    }
}

/// The warning shown before an export can include secrets.
pub const EXPORT_SECRETS_WARNING: &str = "This export includes every token, password and the JWT secret in plain text. Anyone who reads the file can use them. Confirm only if you will store it safely.";

/// The import hint: what is merged and what is never imported.
pub const IMPORT_HINT: &str = "Paste a proxy-pool TOML export. Endpoints, pools and bindings are merged by id and a conflicting id is refused. Secrets are never imported implicitly; re-enter credentials after the import.";

/// `/settings`.
#[component]
pub fn Settings() -> Element {
    let api = use_context::<ApiClient>();
    let api_for_settings = api.clone();
    let mut settings = use_resource(move || {
        let api = api_for_settings.clone();
        async move { api.get::<SettingsSummary>("/settings").await }
    });

    let mut include_secrets = use_signal(|| false);
    let mut confirmed = use_signal(|| false);
    let mut exporting = use_signal(|| false);
    let mut export_error = use_signal(|| None::<String>);
    let mut export_text = use_signal(|| None::<String>);

    let mut import_body = use_signal(String::new);
    let mut importing = use_signal(|| false);
    let mut import_error = use_signal(|| None::<String>);
    let mut import_report = use_signal(|| None::<ImportReport>);

    let api_for_export = api.clone();
    let export = move |_| {
        let plan = export_plan(include_secrets(), confirmed());
        if !plan.ready() || exporting() {
            return;
        }
        exporting.set(true);
        export_error.set(None);
        let api = api_for_export.clone();
        spawn(async move {
            match api.export(plan.include_secrets()).await {
                Ok(text) => export_text.set(Some(text)),
                Err(error) => export_error.set(Some(error.to_string())),
            }
            exporting.set(false);
        });
    };

    let api_for_import = api.clone();
    let import = move |_| {
        let body = import_body();
        if body.trim().is_empty() || importing() {
            return;
        }
        importing.set(true);
        import_error.set(None);
        import_report.set(None);
        let api = api_for_import.clone();
        spawn(async move {
            match api
                .post_text::<ImportReport>("/import", &body, "application/toml")
                .await
            {
                Ok(report) => {
                    import_report.set(Some(report));
                    // The body can carry credentials: do not keep it around
                    // after a successful import.
                    import_body.set(String::new());
                    mark_restart_needed(
                        "Imported. Restart proxy-pool to apply the imported config.",
                    );
                }
                Err(error) => import_error.set(Some(error.to_string())),
            }
            importing.set(false);
        });
    };

    let plan = export_plan(include_secrets(), confirmed());
    rsx! {
        section { class: "page",
            PageHeader {
                title: "Settings".to_string(),
                subtitle: Some("Version, listeners, theme and config transfer.".to_string()),
            }

            match settings.value()() {
                None => rsx! { LoadingState { label: "Loading the settings".to_string() } },
                Some(Err(error)) => rsx! {
                    ErrorState {
                        message: error.to_string(),
                        on_retry: Some(EventHandler::new(move |_| settings.restart())),
                    }
                },
                Some(Ok(summary)) => rsx! {
                    section { class: "card section", aria_label: "About",
                        header { class: "section__header",
                            h2 { class: "section__title", "About" }
                        }
                        dl { class: "kv-grid",
                            div { class: "kv",
                                dt { class: "kv__label", "Version" }
                                dd { class: "kv__value mono", "{summary.version}" }
                            }
                            div { class: "kv",
                                dt { class: "kv__label", "Log level" }
                                dd { class: "kv__value mono", "{summary.log_level}" }
                            }
                            div { class: "kv",
                                dt { class: "kv__label", "Web console bind" }
                                dd { class: "kv__value mono", "{summary.web.bind}" }
                            }
                            div { class: "kv",
                                dt { class: "kv__label", "Proxy bind" }
                                dd { class: "kv__value mono", "{summary.proxy.bind}" }
                            }
                        }
                    }
                },
            }

            section { class: "card section", aria_label: "Theme",
                header { class: "section__header",
                    h2 { class: "section__title", "Theme" }
                }
                div { class: "settings-section",
                    p { class: "field__hint", "The choice is stored in this browser and applies to every page." }
                    ThemeToggle {}
                }
            }

            section { class: "card section", aria_label: "Export",
                header { class: "section__header",
                    h2 { class: "section__title", "Export" }
                }
                div { class: "settings-section",
                    p { class: "field__hint", "The config as TOML. Secrets are left out unless you ask for them." }
                    label { class: "check",
                        input {
                            r#type: "checkbox",
                            checked: include_secrets(),
                            onchange: move |event| {
                                include_secrets.set(event.checked());
                                confirmed.set(false);
                                export_text.set(None);
                                export_error.set(None);
                            },
                        }
                        span { "Include secrets" }
                    }
                    if include_secrets() {
                        p { class: "field-error", role: "alert", "{EXPORT_SECRETS_WARNING}" }
                        label { class: "check",
                            input {
                                r#type: "checkbox",
                                checked: confirmed(),
                                onchange: move |event| {
                                    confirmed.set(event.checked());
                                    export_text.set(None);
                                },
                            }
                            span { "I understand this export contains credentials" }
                        }
                    }
                    div { class: "row-actions",
                        button {
                            r#type: "button",
                            class: "button",
                            disabled: exporting() || !plan.ready(),
                            onclick: export,
                            if exporting() { "Exporting..." } else { "{plan.button_label()}" }
                        }
                    }
                    if let Some(error) = export_error() {
                        p { class: "field-error", role: "alert", "{error}" }
                    }
                    if let Some(text) = export_text() {
                        label { class: "field__label", r#for: "export-output", "Exported config" }
                        textarea {
                            id: "export-output",
                            class: "input mono export-output",
                            readonly: true,
                            rows: "10",
                            value: "{text}",
                        }
                        p { class: "field__hint", "Copy it now. The console does not store it." }
                    }
                }
            }

            section { class: "card section", aria_label: "Import",
                header { class: "section__header",
                    h2 { class: "section__title", "Import" }
                }
                div { class: "settings-section",
                    p { class: "field__hint", "{IMPORT_HINT}" }
                    label { class: "field__label", r#for: "import-body", "Config TOML" }
                    textarea {
                        id: "import-body",
                        class: "input mono export-output",
                        rows: "10",
                        placeholder: "# Paste a proxy-pool TOML export here",
                        value: import_body(),
                        oninput: move |event| import_body.set(event.value()),
                    }
                    div { class: "row-actions",
                        button {
                            r#type: "button",
                            class: "button",
                            disabled: importing() || import_body().trim().is_empty(),
                            onclick: import,
                            if importing() { "Importing..." } else { "Import config" }
                        }
                    }
                    if let Some(error) = import_error() {
                        p { class: "field-error", role: "alert", "{error}" }
                    }
                    if let Some(report) = import_report() {
                        p { class: "field__hint", role: "status",
                            "Imported {report.imported_endpoints} endpoints, {report.imported_pools} pools, {report.imported_bindings} bindings."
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

    #[test]
    fn the_settings_mirror_reads_the_server_shape() {
        // The exact wire shape of `GET /api/settings`: snake_case keys and
        // presence flags only.
        let json = r#"{
            "version": "0.1.0",
            "log_level": "info",
            "web": {"bind": "127.0.0.1:8787", "username": "operator", "has_password": true},
            "proxy": {"bind": "127.0.0.1:8080", "http": true, "https": false, "socks5": false,
                      "username": "proxy-user", "has_password": true, "has_tls_cert": true,
                      "has_tls_key": false, "max_connections": 512},
            "relay": {"enabled": true, "has_token": true, "has_pass": false, "timeout_ms": 30000}
        }"#;
        let summary: SettingsSummary = serde_json::from_str(json).expect("the server shape parses");
        assert_eq!(summary.version, "0.1.0");
        assert_eq!(summary.log_level, "info");
        assert_eq!(summary.web.bind, "127.0.0.1:8787");
        assert!(summary.web.has_password);
        assert!(summary.proxy.http);
        assert!(!summary.proxy.https);
        assert!(summary.proxy.has_tls_cert);
        assert!(!summary.proxy.has_tls_key);
        assert_eq!(summary.proxy.max_connections, 512);
        assert!(summary.relay.has_token);
        assert_eq!(summary.relay.timeout_ms, 30_000);
    }

    #[test]
    fn settings_export_warns_before_including_secrets() {
        // The default export is redacted, with or without a stray confirmation.
        assert_eq!(export_plan(false, false), ExportPlan::Redacted);
        assert_eq!(export_plan(false, true), ExportPlan::Redacted);

        // Asking for secrets without confirming only warns: no request runs.
        assert_eq!(export_plan(true, false), ExportPlan::Warn);
        assert!(
            !ExportPlan::Warn.ready(),
            "the export button stays disabled until the warning is confirmed"
        );
        assert!(
            !ExportPlan::Warn.include_secrets(),
            "an unconfirmed plan never asks the server for secrets"
        );

        // The warning names what is at stake.
        let warning = EXPORT_SECRETS_WARNING.to_lowercase();
        assert!(warning.contains("token"), "{EXPORT_SECRETS_WARNING}");
        assert!(warning.contains("password"), "{EXPORT_SECRETS_WARNING}");
        assert!(warning.contains("secret"), "{EXPORT_SECRETS_WARNING}");

        // Only both choices together export secrets.
        assert_eq!(export_plan(true, true), ExportPlan::WithSecrets);
        assert!(ExportPlan::WithSecrets.ready());
        assert!(ExportPlan::WithSecrets.include_secrets());
        assert!(ExportPlan::Redacted.ready());
        assert!(!ExportPlan::Redacted.include_secrets());
        assert_eq!(ExportPlan::Redacted.button_label(), "Export config");
        assert_eq!(
            ExportPlan::WithSecrets.button_label(),
            "Export with secrets"
        );
    }
}
