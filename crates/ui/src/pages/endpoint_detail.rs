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

/// One view's id, used by the tab and its panel.
fn tab_id(tab: DetailTab) -> &'static str {
    match tab {
        DetailTab::Overview => "endpoint-tab-overview",
        DetailTab::Traffic => "endpoint-tab-traffic",
    }
}

fn panel_id(tab: DetailTab) -> &'static str {
    match tab {
        DetailTab::Overview => "endpoint-panel-overview",
        DetailTab::Traffic => "endpoint-panel-traffic",
    }
}

/// A key the tablist handles, independent of Dioxus's key type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabKey {
    Left,
    Right,
    Home,
    End,
}

/// The tab a key moves to, following the ARIA tabs pattern: arrows wrap
/// between the two views, Home and End jump to the first and last.
pub fn tab_target(current: DetailTab, key: TabKey) -> DetailTab {
    match key {
        TabKey::Left | TabKey::Right => match current {
            DetailTab::Overview => DetailTab::Traffic,
            DetailTab::Traffic => DetailTab::Overview,
        },
        TabKey::Home => DetailTab::Overview,
        TabKey::End => DetailTab::Traffic,
    }
}

/// What the page shows.
#[derive(Clone, Debug, PartialEq)]
pub enum DetailView {
    Loading,
    Error(String),
    NotFound,
    Ready(EndpointSummary),
}

/// Decides the view from the route id, the pending flag and the fetched
/// result.
///
/// A result for another id, or a pending refetch, is loading: the router
/// reuses this component across `/endpoints/:id` URLs and a resource keeps its
/// previous value, so the previous endpoint must never be shown.
pub fn detail_view(
    route_id: &str,
    pending: bool,
    fetched: Option<Result<(&str, Option<&EndpointSummary>), String>>,
) -> DetailView {
    if pending {
        return DetailView::Loading;
    }
    match fetched {
        None => DetailView::Loading,
        Some(Err(message)) => DetailView::Error(message),
        Some(Ok((fetched_id, _))) if fetched_id != route_id => DetailView::Loading,
        Some(Ok((_, Some(row)))) => DetailView::Ready(row.clone()),
        Some(Ok((_, None))) => DetailView::NotFound,
    }
}

/// The tab button: roving tabindex, selection by click or key, and focus moved
/// with the selection.
#[component]
fn ViewTab(tab: DetailTab, active: DetailTab, on_select: EventHandler<DetailTab>) -> Element {
    let selected = tab == active;
    let id = tab_id(tab);
    let panel = panel_id(tab);
    rsx! {
        button {
            id: "{id}",
            r#type: "button",
            role: "tab",
            class: if selected { "tab tab--active" } else { "tab" },
            aria_selected: if selected { "true" } else { "false" },
            aria_controls: "{panel}",
            tabindex: if selected { "0" } else { "-1" },
            onclick: move |_| on_select.call(tab),
            onkeydown: move |event: KeyboardEvent| {
                let key = match event.key() {
                    Key::ArrowLeft => Some(TabKey::Left),
                    Key::ArrowRight => Some(TabKey::Right),
                    Key::Home => Some(TabKey::Home),
                    Key::End => Some(TabKey::End),
                    _ => None,
                };
                if let Some(key) = key {
                    event.prevent_default();
                    let target = tab_target(tab, key);
                    on_select.call(target);
                    let id = tab_id(target);
                    let _ = document::eval(&format!(
                        "document.getElementById('{id}')?.focus()"
                    ));
                }
            },
            "{tab.label()}"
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
            let found = rows.into_iter().find(|row| row.id == id);
            Ok::<(String, Option<EndpointSummary>), crate::api::ApiError>((id, found))
        }
    }));

    let active = tab();
    // A pending refetch keeps the previous row, and a finished fetch may
    // belong to the previous route id: both are loading, never the old data.
    let value = endpoint.value()();
    let fetched = value.as_ref().map(|result| match result {
        Ok((fetched_id, row)) => Ok((fetched_id.as_str(), row.as_ref())),
        Err(error) => Err(error.to_string()),
    });
    let view = detail_view(&id, endpoint.pending(), fetched);
    rsx! {
        section { class: "page",
            match view {
                DetailView::Loading => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    LoadingState { label: "Loading the endpoint".to_string() }
                },
                DetailView::Error(message) => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    ErrorState {
                        message,
                        on_retry: Some(EventHandler::new(move |_| endpoint.restart())),
                    }
                },
                DetailView::NotFound => rsx! {
                    PageHeader { title: "Endpoint".to_string(), subtitle: Some(id.clone()) }
                    EmptyState { message: format!("No endpoint with id '{id}'. It may have been deleted.") }
                    Link { class: "button", to: Route::Home {}, "Back to pools" }
                },
                DetailView::Ready(row) => rsx! {
                    PageHeader { title: row.name.clone(), subtitle: Some(row.endpoint.clone()) }
                    div { class: "tabs", role: "tablist", aria_label: "Endpoint views",
                        for candidate in [DetailTab::Overview, DetailTab::Traffic] {
                            ViewTab {
                                key: "{candidate.label()}",
                                tab: candidate,
                                active,
                                on_select: move |target| tab.set(target),
                            }
                        }
                    }
                    for candidate in [DetailTab::Overview, DetailTab::Traffic] {
                        div {
                            key: "{panel_id(candidate)}",
                            id: "{panel_id(candidate)}",
                            class: "card",
                            role: "tabpanel",
                            aria_labelledby: "{tab_id(candidate)}",
                            tabindex: "0",
                            hidden: active != candidate,
                            match candidate {
                                DetailTab::Overview => rsx! { OverviewPanel { endpoint: row.clone() } },
                                DetailTab::Traffic => rsx! { TrafficPanel { endpoint: row.clone() } },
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
    use proxy_pool_core::config::EndpointKind;

    fn row(id: &str) -> EndpointSummary {
        EndpointSummary {
            id: id.into(),
            name: format!("name-{id}"),
            kind: EndpointKind::Cloudflare,
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            allowed_origins: Vec::new(),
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

    #[test]
    fn a_pending_or_stale_fetch_never_shows_the_previous_endpoint() {
        let old = row("ep_old");
        let new = row("ep_new");

        // A pending refetch hides even a value that matches the route.
        assert_eq!(
            detail_view("ep_old", true, Some(Ok(("ep_old", Some(&old))))),
            DetailView::Loading
        );
        // A finished fetch for another id is hidden too: the route moved on.
        assert_eq!(
            detail_view("ep_new", false, Some(Ok(("ep_old", Some(&old))))),
            DetailView::Loading
        );
        // The matching result is shown.
        assert_eq!(
            detail_view("ep_new", false, Some(Ok(("ep_new", Some(&new))))),
            DetailView::Ready(new.clone())
        );
        // A matching miss is the not-found state, not loading forever.
        assert_eq!(
            detail_view("ep_new", false, Some(Ok(("ep_new", None)))),
            DetailView::NotFound
        );
        // Errors are shown as text.
        assert_eq!(
            detail_view("ep_new", false, Some(Err("offline".into()))),
            DetailView::Error("offline".into())
        );
        // Nothing fetched yet.
        assert_eq!(detail_view("ep_new", false, None), DetailView::Loading);
    }

    #[test]
    fn the_tab_keys_follow_the_aria_pattern() {
        // Arrow keys wrap between the two views.
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::Right),
            DetailTab::Traffic
        );
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Right),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Left),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::Left),
            DetailTab::Traffic
        );
        // Home and End go to the first and last view.
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Home),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::End),
            DetailTab::Traffic
        );
    }
}
