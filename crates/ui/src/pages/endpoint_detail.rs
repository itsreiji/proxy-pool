//! `/endpoints/:id`: one endpoint's overview and traffic views.
//!
//! Logs are deferred to M6: there is no in-memory log buffer yet. The page
//! reads the registry list and finds its row, because the API has no single
//! endpoint read; every view has an empty, loading and error state.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::EndpointSummary,
    config::{Capability, EndpointKind},
};

use crate::{
    api::ApiClient,
    app::Route,
    components::{
        Badge, EmptyState, EnabledBadge, ErrorState, HealthBadge, LoadingState, PageHeader, Tone,
    },
};

/// The two views M5 ships.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailTab {
    #[default]
    Overview,
    Traffic,
}

impl DetailTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Traffic => "Traffic",
        }
    }
}

/// The successes as a percentage of attempts.
///
/// `None` before the first attempt: there is no rate to report, and a made-up
/// zero would read as "everything failed".
pub fn success_rate(successes: u64, attempts: u64) -> Option<u64> {
    if attempts == 0 {
        return None;
    }
    Some((successes.saturating_mul(100) / attempts).min(100))
}

fn latency_label(latency: Option<u64>) -> String {
    match latency {
        Some(ms) => format!("{ms} ms"),
        None => "no sample".to_string(),
    }
}

fn kind_label(kind: EndpointKind) -> &'static str {
    match kind {
        EndpointKind::Cloudflare => "Cloudflare",
        EndpointKind::Vercel => "Vercel",
    }
}

fn capability_labels(capabilities: &[Capability]) -> Vec<&'static str> {
    capabilities
        .iter()
        .map(|capability| match capability {
            Capability::Tunnel => "Tunnel",
            Capability::Fetch => "Fetch",
        })
        .collect()
}

fn credential_label(has_token: bool, has_pass: bool) -> &'static str {
    match (has_token, has_pass) {
        (true, _) => "Token saved",
        (_, true) => "Password saved",
        _ => "None saved",
    }
}

fn origins_text(origins: &[String]) -> String {
    if origins.is_empty() {
        "None".to_string()
    } else {
        origins.join(", ")
    }
}

/// One definition-list entry of the overview.
#[component]
fn DetailItem(label: &'static str, children: Element) -> Element {
    rsx! {
        div { class: "kv",
            dt { class: "kv__label", "{label}" }
            dd { class: "kv__value", {children} }
        }
    }
}

/// The overview tab: the registry facts of one endpoint.
#[component]
fn OverviewPanel(endpoint: EndpointSummary) -> Element {
    let capabilities = capability_labels(&endpoint.capabilities);
    let capabilities_text = if capabilities.is_empty() {
        "None".to_string()
    } else {
        capabilities.join(", ")
    };
    let credentials = credential_label(endpoint.has_token, endpoint.has_pass);
    let origins = origins_text(&endpoint.allowed_origins);
    let fetch_only = endpoint.capabilities == [Capability::Fetch];
    rsx! {
        div { class: "tab-panel",
            div { class: "badge-row",
                EnabledBadge { enabled: endpoint.enabled }
                HealthBadge { health: endpoint.health.clone() }
                if fetch_only {
                    Badge { label: "Fetch only".to_string(), tone: Tone::Warn }
                }
                for capability in capabilities {
                    Badge { label: capability.to_string(), tone: Tone::Neutral }
                }
            }
            dl { class: "kv-grid",
                DetailItem { label: "Name", span { "{endpoint.name}" } }
                DetailItem { label: "Id", span { class: "mono", "{endpoint.id}" } }
                DetailItem { label: "Kind", span { "{kind_label(endpoint.kind)}" } }
                DetailItem { label: "Endpoint URL", span { class: "mono mono-wrap", "{endpoint.endpoint}" } }
                DetailItem { label: "Capabilities", span { "{capabilities_text}" } }
                DetailItem { label: "Credentials", span { "{credentials}" } }
                DetailItem { label: "Allowed origins", span { class: "mono-wrap", "{origins}" } }
            }
        }
    }
}

/// The traffic tab: the counters the server merged into this row.
#[component]
fn TrafficPanel(endpoint: EndpointSummary) -> Element {
    let rate = match success_rate(endpoint.successes, endpoint.attempts) {
        Some(rate) => format!("{rate}%"),
        None => "no attempts".to_string(),
    };
    let latency = latency_label(endpoint.latency_ms);
    let quiet = endpoint.attempts == 0 && endpoint.in_flight == 0;
    rsx! {
        div { class: "tab-panel",
            dl { class: "kv-grid",
                DetailItem { label: "Attempts", span { class: "mono", "{endpoint.attempts}" } }
                DetailItem { label: "Successes", span { class: "mono", "{endpoint.successes}" } }
                DetailItem { label: "Failures", span { class: "mono", "{endpoint.failures}" } }
                DetailItem { label: "In flight", span { class: "mono", "{endpoint.in_flight}" } }
                DetailItem { label: "Success rate", span { class: "mono", "{rate}" } }
                DetailItem { label: "Latency", span { class: "mono", "{latency}" } }
            }
            if quiet {
                p { class: "traffic-note", "No traffic recorded yet. Requests through this endpoint appear here." }
            }
        }
    }
}

/// `/endpoints/:id`.
#[component]
pub fn EndpointDetail(id: String) -> Element {
    let api = use_context::<ApiClient>();
    let mut tab = use_signal(DetailTab::default);
    // `use_reactive` re-runs the fetch when the route id changes: props are not
    // reactive on their own, and the router reuses this component for another
    // `/endpoints/:id` URL.
    let mut endpoint = use_resource(use_reactive((&id,), move |(id,)| {
        let api = api.clone();
        async move {
            let rows = api.get::<Vec<EndpointSummary>>("/endpoints").await?;
            Ok::<Option<EndpointSummary>, crate::api::ApiError>(
                rows.into_iter().find(|row| row.id == id),
            )
        }
    }));

    let active = tab();
    rsx! {
        section { class: "page",
            match endpoint.value()() {
                None => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    LoadingState { label: "Loading the endpoint".to_string() }
                },
                Some(Err(error)) => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    ErrorState {
                        message: error.to_string(),
                        on_retry: Some(EventHandler::new(move |_| endpoint.restart())),
                    }
                },
                Some(Ok(None)) => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    EmptyState { message: format!("No endpoint with id '{id}'. It may have been deleted.") }
                    Link { class: "button", to: Route::Home {}, "Back to pools" }
                },
                Some(Ok(Some(row))) => rsx! {
                    PageHeader { title: row.name.clone(), subtitle: Some(row.endpoint.clone()) }
                    div { class: "tabs", role: "tablist", aria_label: "Endpoint views",
                        for candidate in [DetailTab::Overview, DetailTab::Traffic] {
                            button {
                                key: "{candidate.label()}",
                                r#type: "button",
                                role: "tab",
                                class: if active == candidate { "tab tab--active" } else { "tab" },
                                aria_selected: if active == candidate { "true" } else { "false" },
                                onclick: move |_| tab.set(candidate),
                                onkeydown: move |event| match event.key() {
                                    Key::ArrowLeft => tab.set(DetailTab::Overview),
                                    Key::ArrowRight => tab.set(DetailTab::Traffic),
                                    _ => {}
                                },
                                "{candidate.label()}"
                            }
                        }
                    }
                    div { class: "card", role: "tabpanel", aria_label: active.label(),
                        match active {
                            DetailTab::Overview => rsx! { OverviewPanel { endpoint: row.clone() } },
                            DetailTab::Traffic => rsx! { TrafficPanel { endpoint: row } },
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

    #[test]
    fn the_success_rate_never_invents_a_number() {
        assert_eq!(success_rate(0, 0), None, "no attempts means no rate");
        assert_eq!(success_rate(5, 10), Some(50));
        assert_eq!(success_rate(10, 10), Some(100));
        assert_eq!(
            success_rate(12, 10),
            Some(100),
            "a rate never exceeds 100 percent"
        );
        assert_eq!(
            success_rate(0, 7),
            Some(0),
            "failures alone are a real zero"
        );
    }
}
