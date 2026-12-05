//! `/listeners`: the read-only listener, credential and TLS summary.
//!
//! Editing and credential rotation wait for M6 with the HTTPS and SOCKS5
//! listeners, so this page renders no edit control at all: every value is
//! text, and the note says that changes need a restart.
//!
//! There is no empty state: `GET /api/settings` always returns one summary for
//! the running daemon (a singleton, never a list), so the page has loading and
//! error states only.

use dioxus::prelude::*;
use proxy_pool_core::api::SettingsSummary;

use crate::{
    api::ApiClient,
    components::{ErrorState, LoadingState, PageHeader},
};

/// The note shown on the page: nothing here is live.
pub const RESTART_NOTE: &str = "Changes apply after restart. Listener settings and credentials are read-only here; edit the config file, then restart proxy-pool.";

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

/// A listener toggle as text. The page never renders a checkbox.
pub fn toggle_text(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

/// A credential or TLS file as text.
pub fn presence_text(present: bool) -> &'static str {
    if present { "Set" } else { "Not set" }
}

/// A username or optional value as text, never an empty cell.
fn name_text(value: &str) -> String {
    if value.is_empty() {
        "None".to_string()
    } else {
        value.to_string()
    }
}

/// The display model of the page, grouped like the config file.
pub fn listener_groups(settings: &SettingsSummary) -> Vec<ListenerGroup> {
    vec![
        ListenerGroup {
            title: "Web console",
            lines: vec![
                ListenerLine {
                    label: "Web console bind",
                    value: settings.web.bind.clone(),
                },
                ListenerLine {
                    label: "Web console user",
                    value: name_text(&settings.web.username),
                },
                ListenerLine {
                    label: "Web console login",
                    value: if settings.web.has_password {
                        "Configured".to_string()
                    } else {
                        "No login configured".to_string()
                    },
                },
            ],
        },
        ListenerGroup {
            title: "Proxy listener",
            lines: vec![
                ListenerLine {
                    label: "Proxy bind",
                    value: settings.proxy.bind.clone(),
                },
                ListenerLine {
                    label: "HTTP listener",
                    value: toggle_text(settings.proxy.http).to_string(),
                },
                ListenerLine {
                    label: "HTTPS listener",
                    value: toggle_text(settings.proxy.https).to_string(),
                },
                ListenerLine {
                    label: "SOCKS5 listener",
                    value: toggle_text(settings.proxy.socks5).to_string(),
                },
                ListenerLine {
                    label: "Proxy user",
                    value: name_text(&settings.proxy.username),
                },
                ListenerLine {
                    label: "Proxy login",
                    value: if settings.proxy.has_password {
                        "Configured".to_string()
                    } else {
                        "No login configured".to_string()
                    },
                },
                ListenerLine {
                    label: "TLS certificate",
                    value: presence_text(settings.proxy.has_tls_cert).to_string(),
                },
                ListenerLine {
                    label: "TLS key",
                    value: presence_text(settings.proxy.has_tls_key).to_string(),
                },
                ListenerLine {
                    label: "Max connections",
                    value: settings.proxy.max_connections.to_string(),
                },
            ],
        },
        ListenerGroup {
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
        },
    ]
}

/// `/listeners`.
#[component]
pub fn Listeners() -> Element {
    let api = use_context::<ApiClient>();
    let api_for_settings = api.clone();
    let mut settings = use_resource(move || {
        let api = api_for_settings.clone();
        async move { api.get::<SettingsSummary>("/settings").await }
    });
    rsx! {
        section { class: "page",
            PageHeader {
                title: "Listeners".to_string(),
                subtitle: Some("Proxy and web listeners, credentials and TLS.".to_string()),
            }
            p { class: "note", "{RESTART_NOTE}" }
            match settings.value()() {
                None => rsx! { LoadingState { label: "Loading the listener summary".to_string() } },
                Some(Err(error)) => rsx! {
                    ErrorState {
                        message: error.to_string(),
                        on_retry: Some(EventHandler::new(move |_| settings.restart())),
                    }
                },
                Some(Ok(summary)) => rsx! {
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
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_pool_core::api::{ProxyListenerSummary, RelaySummary, WebListenerSummary};

    fn settings() -> SettingsSummary {
        SettingsSummary {
            version: "0.1.0".into(),
            log_level: "info".into(),
            web: WebListenerSummary {
                bind: "127.0.0.1:8787".into(),
                username: "operator".into(),
                has_password: true,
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
    fn listeners_page_shows_no_edit_control() {
        let groups = listener_groups(&settings());
        let labels: Vec<&str> = groups
            .iter()
            .flat_map(|group| group.lines.iter().map(|line| line.label))
            .collect();
        for expected in [
            "Web console bind",
            "Web console login",
            "Proxy bind",
            "HTTP listener",
            "HTTPS listener",
            "SOCKS5 listener",
            "Proxy login",
            "TLS certificate",
            "TLS key",
            "Relay token",
            "Relay password",
        ] {
            assert!(
                labels.contains(&expected),
                "the summary shows {expected}: {labels:?}"
            );
        }

        // Toggles and credentials are text, never a checkbox or an input.
        assert_eq!(toggle_text(true), "On");
        assert_eq!(toggle_text(false), "Off");
        assert_eq!(presence_text(true), "Set");
        assert_eq!(presence_text(false), "Not set");

        // Every line is a label and a text value, so there is nothing to edit.
        for line in groups.iter().flat_map(|group| &group.lines) {
            assert!(!line.label.is_empty());
            assert!(!line.value.is_empty(), "{} has a value", line.label);
        }

        // The page states that changes are not live.
        assert!(RESTART_NOTE.contains("restart"), "{RESTART_NOTE}");

        // A source-level guard on the RSX: the rendered part of the page opens
        // no form control and makes no mutating API call at all.
        let source = include_str!("listeners.rs");
        let ui = source
            .split("#[cfg(test)]")
            .next()
            .expect("the page has a test module");
        for opening in [
            "button {",
            "input {",
            "select {",
            "textarea {",
            "onsubmit",
            "onchange",
            "onclick",
        ] {
            assert!(
                !ui.contains(opening),
                "the listeners page stays read-only: found the RSX opening {opening}"
            );
        }
        // The only API call is the read; cloning the client is not a call.
        assert_eq!(
            ui.matches("api.get").count(),
            1,
            "the page makes exactly one API call, the read"
        );
        for call in ["api.post", "api.patch", "api.put", "api.delete"] {
            assert!(
                !ui.contains(call),
                "the listeners page makes no mutating call: found {call}"
            );
        }
    }
}
