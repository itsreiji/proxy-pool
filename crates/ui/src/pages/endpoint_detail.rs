//! Endpoint facts, manual tunnel diagnostics and process-wide log snapshots.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::{EndpointSummary, RouteTestReport, RouteTestRequest},
    config::{Capability, EndpointKind},
};

use crate::{
    api::{ApiClient, LogFilter, level_query},
    app::Route,
    components::{
        Badge, EmptyState, EnabledBadge, ErrorState, HealthBadge, LoadingState, PageHeader, Tone,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailTab {
    #[default]
    Overview,
    Traffic,
    Logs,
}

impl DetailTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Traffic => "Traffic",
            Self::Logs => "Logs",
        }
    }
}

fn log_time(timestamp_ms: u64) -> String {
    format!("{}.{:03}", timestamp_ms / 1000, timestamp_ms % 1000)
}

fn parse_route_target(input: &str) -> Result<RouteTestRequest, &'static str> {
    const INVALID: &str = "Enter a host:port or [IPv6]:port with a port from 1 to 65535. Do not use a URL or credentials.";
    let (authority, port) = input.rsplit_once(':').ok_or(INVALID)?;
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID);
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(INVALID)?;
    let host = if authority.starts_with('[') {
        let bare = authority
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .ok_or(INVALID)?;
        bare.parse::<std::net::Ipv6Addr>().map_err(|_| INVALID)?;
        bare
    } else {
        let name = authority.strip_suffix('.').unwrap_or(authority);
        if name.is_empty()
            || name.len() > 253
            || !name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return Err(INVALID);
        }
        authority
    };
    if proxy_pool_core::net::forbidden_literal(host) {
        return Err("Local and private route test targets are unavailable. Use a public target.");
    }
    Ok(RouteTestRequest {
        host: Some(host.into()),
        port: Some(port),
    })
}

fn route_outcome(report: &RouteTestReport) -> String {
    if report.ok {
        return format!("Route test ok. Tunnel opened in {} ms.", report.latency_ms);
    }
    let error = report
        .error
        .as_deref()
        .filter(|error| {
            matches!(
                *error,
                "the route test timed out"
                    | "the relay rejected the target"
                    | "the relay protocol version does not match"
            )
        })
        .unwrap_or("the route test failed");
    format!("Route test failed: {error}.")
}

#[component]
fn RouteTestPanel(endpoint: EndpointSummary) -> Element {
    let api = use_context::<ApiClient>();
    let mut target = use_signal(|| "example.com:443".to_string());
    let mut busy = use_signal(|| false);
    let mut validation = use_signal(|| None::<&'static str>);
    let mut result = use_signal(|| None::<(String, Result<RouteTestReport, crate::api::ApiError>)>);
    let tunnel = endpoint.capabilities.contains(&Capability::Tunnel);
    let submit = move |event: FormEvent| {
        event.prevent_default();
        if busy() || !tunnel {
            return;
        }
        let request = match parse_route_target(&target()) {
            Ok(request) => request,
            Err(error) => {
                validation.set(Some(error));
                result.set(None);
                return;
            }
        };
        validation.set(None);
        result.set(None);
        busy.set(true);
        let api = api.clone();
        let id = endpoint.id.clone();
        let submitted_target = target();
        // The keyed endpoint scope owns this task, so navigation drops its result.
        spawn(async move {
            let outcome = api.route_test(&id, &request).await;
            result.set(Some((submitted_target, outcome)));
            busy.set(false);
        });
    };
    rsx! {
        section { class: "route-test", aria_labelledby: "route-test-title",
            h2 { id: "route-test-title", class: "section__title", "Route test" }
            p { class: "hint", "Opens and closes one tunnel through this endpoint. This does not update routing health or traffic counters. Disabled or dead endpoints can be tested manually." }
            if tunnel {
                form { class: "route-test__form", onsubmit: submit,
                    div { class: "field",
                        label { class: "field__label", r#for: "route-test-target", "Target host:port" }
                        input {
                            id: "route-test-target", class: "input mono", r#type: "text",
                            value: "{target}", disabled: busy(),
                            autocomplete: "off", spellcheck: "false",
                            aria_describedby: "route-test-hint route-test-error",
                            aria_invalid: if validation().is_some() { "true" } else { "false" },
                            oninput: move |event| {
                                target.set(event.value());
                                validation.set(None);
                                result.set(None);
                            },
                        }
                        p { id: "route-test-hint", class: "field__hint", "Use a public host:port or [IPv6]:port. No URL or credentials." }
                        div { id: "route-test-error",
                            if let Some(error) = validation() {
                                p { class: "field-error", role: "alert", "{error}" }
                            }
                        }
                    }
                    button { class: "button", r#type: "submit", disabled: busy(),
                        if busy() { "Test route (testing...)" } else { "Test route" }
                    }
                }
                if busy() {
                    LoadingState { label: "Testing the route".to_string() }
                } else if let Some((tested_target, outcome)) = result() {
                    match outcome {
                        Ok(report) => rsx! {
                            div { class: "route-test__result", role: if report.ok { "status" } else { "alert" },
                                p { class: "mono mono-wrap", "{tested_target}" }
                                p { "{route_outcome(&report)}" }
                            }
                        },
                        Err(error) => rsx! {
                            ErrorState { message: error.to_string(), on_retry: None }
                            p { class: "hint", "Use Test route to retry this target." }
                        },
                    }
                } else {
                    p { class: "hint", "No route test result yet. Choose a target and use Test route." }
                }
            } else {
                p { class: "note", "Route test unavailable: this endpoint does not support tunnels. Fetch-only endpoints cannot open a diagnostic tunnel." }
            }
        }
    }
}

#[component]
fn LogsPanel() -> Element {
    let api = use_context::<ApiClient>();
    let mut filter = use_signal(LogFilter::default);
    let client = api.clone();
    let mut logs = use_resource(move || {
        let api = client.clone();
        let selected = filter();
        async move { (selected, api.logs(selected).await) }
    });
    let selected = filter();
    let value = logs.value()();
    let loading = logs.state()() == UseResourceState::Pending
        || value
            .as_ref()
            .is_none_or(|(fetched, _)| *fetched != selected);
    let reload = EventHandler::new(move |_| {
        if !logs.pending() {
            logs.restart();
        }
    });
    let choices = [
        (LogFilter::All, "All levels"),
        (LogFilter::Trace, "Trace and above"),
        (LogFilter::Debug, "Debug and above"),
        (LogFilter::Info, "Info and above"),
        (LogFilter::Warn, "Warn and above"),
        (LogFilter::Error, "Error only"),
    ];
    rsx! {
        section { class: "tab-panel endpoint-logs", aria_labelledby: "process-logs-title",
            h2 { id: "process-logs-title", class: "section__title", "Process-wide logs" }
            p { class: "hint", "Logs from the whole process, not filtered to this endpoint. Newest first, up to 200 entries. Refresh manually for new entries." }
            div { class: "logs-controls",
                div { class: "field",
                    label { class: "field__label", r#for: "log-minimum-level", "Minimum log level" }
                    select { id: "log-minimum-level", class: "input",
                        value: level_query(selected).unwrap_or("all"),
                        onchange: move |event| {
                            let value = event.value();
                            if let Some((choice, _)) = choices.iter().find(|(choice, _)| level_query(*choice).unwrap_or("all") == value) {
                                filter.set(*choice);
                            }
                        },
                        for (choice, label) in choices {
                            option { value: level_query(choice).unwrap_or("all"), "{label}" }
                        }
                    }
                }
                button { class: "button", r#type: "button", disabled: loading,
                    onclick: move |_| reload.call(()),
                    if loading { "Refresh logs (loading...)" } else { "Refresh logs" }
                }
                a { class: "button", href: api.logs_download_url(selected), download: "logs.txt", "Download logs" }
            }
            p { class: "hint", "Times are exact Unix seconds since 1970-01-01 00:00:00 UTC, not local time. Download includes all retained entries at this minimum level, oldest first." }
            if loading {
                LoadingState { label: "Loading process-wide logs".to_string() }
            } else if let Some((_, result)) = value {
                match result {
                    Err(error) => rsx! { ErrorState {
                        message: error.to_string(),
                        on_retry: Some(reload),
                    } },
                    Ok(entries) if entries.is_empty() => rsx! { EmptyState {
                        message: "No process-wide logs at this minimum level. Lower the minimum level or refresh after activity.".to_string(),
                    } },
                    Ok(entries) => rsx! {
                        div { class: "table-wrap", role: "region", aria_label: "Process-wide logs table", tabindex: "0",
                            table { class: "table logs-table", aria_label: "Process-wide logs, newest first",
                                thead { tr {
                                    th { scope: "col", "Level" }
                                    th { scope: "col", "Time (Unix s)" }
                                    th { scope: "col", "Target" }
                                    th { scope: "col", "Message" }
                                } }
                                tbody {
                                    for entry in entries {
                                        tr {
                                            td { "{entry.level}" }
                                            td { class: "mono", title: "{entry.timestamp_ms} ms since Unix epoch", "{log_time(entry.timestamp_ms)}" }
                                            td { class: "mono mono-wrap", "{entry.target}" }
                                            td { class: "logs-table__message", "{entry.message}" }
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
            RouteTestPanel { key: "{endpoint.id}", endpoint: endpoint.clone() }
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
        DetailTab::Logs => "endpoint-tab-logs",
    }
}

fn panel_id(tab: DetailTab) -> &'static str {
    match tab {
        DetailTab::Overview => "endpoint-panel-overview",
        DetailTab::Traffic => "endpoint-panel-traffic",
        DetailTab::Logs => "endpoint-panel-logs",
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
/// between views, Home and End jump to the first and last.
pub fn tab_target(current: DetailTab, key: TabKey) -> DetailTab {
    match key {
        TabKey::Right => match current {
            DetailTab::Overview => DetailTab::Traffic,
            DetailTab::Traffic => DetailTab::Logs,
            DetailTab::Logs => DetailTab::Overview,
        },
        TabKey::Left => match current {
            DetailTab::Overview => DetailTab::Logs,
            DetailTab::Traffic => DetailTab::Overview,
            DetailTab::Logs => DetailTab::Traffic,
        },
        TabKey::Home => DetailTab::Overview,
        TabKey::End => DetailTab::Logs,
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
    fetched: Option<(&str, Result<Option<&EndpointSummary>, String>)>,
) -> DetailView {
    if pending {
        return DetailView::Loading;
    }
    match fetched {
        None => DetailView::Loading,
        Some((fetched_id, _)) if fetched_id != route_id => DetailView::Loading,
        Some((_, Err(message))) => DetailView::Error(message),
        Some((_, Ok(Some(row)))) => DetailView::Ready(row.clone()),
        Some((_, Ok(None))) => DetailView::NotFound,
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
            let found = api
                .get::<Vec<EndpointSummary>>("/endpoints")
                .await
                .map(|rows| rows.into_iter().find(|row| row.id == id));
            (id, found)
        }
    }));

    let active = tab();
    // A pending refetch keeps the previous row, and a finished fetch may
    // belong to the previous route id: both are loading, never the old data.
    let value = endpoint.value()();
    let fetched = value.as_ref().map(|(fetched_id, result)| {
        (
            fetched_id.as_str(),
            result
                .as_ref()
                .map(|row| row.as_ref())
                .map_err(|error| error.to_string()),
        )
    });
    let view = detail_view(
        &id,
        endpoint.state()() == UseResourceState::Pending,
        fetched,
    );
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
                        for candidate in [DetailTab::Overview, DetailTab::Traffic, DetailTab::Logs] {
                            ViewTab {
                                key: "{candidate.label()}",
                                tab: candidate,
                                active,
                                on_select: move |target| tab.set(target),
                            }
                        }
                    }
                    for candidate in [DetailTab::Overview, DetailTab::Traffic, DetailTab::Logs] {
                        div {
                            key: "{panel_id(candidate)}",
                            id: "{panel_id(candidate)}",
                            class: "card",
                            role: "tabpanel",
                            aria_labelledby: "{tab_id(candidate)}",
                            tabindex: "0",
                            hidden: active != candidate,
                            match candidate {
                                DetailTab::Overview => rsx! { OverviewPanel { key: "{row.id}", endpoint: row.clone() } },
                                DetailTab::Traffic => rsx! { TrafficPanel { endpoint: row.clone() } },
                                DetailTab::Logs => rsx! { LogsPanel { key: "{row.id}" } },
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

    #[test]
    fn log_times_are_exact_unix_seconds_for_every_u64() {
        for (ms, expected) in [
            (0, "0.000"),
            (1, "0.001"),
            (999, "0.999"),
            (1000, "1.000"),
            (1_780_000_000_123, "1780000000.123"),
            (u64::MAX, "18446744073709551.615"),
        ] {
            assert_eq!(log_time(ms), expected);
        }
    }

    #[test]
    fn route_targets_require_a_host_and_nonzero_port() {
        for (input, host, port) in [
            ("example.com:443", "example.com", 443),
            ("EXAMPLE.COM.:65535", "EXAMPLE.COM.", 65535),
            ("192.0.2.1:80", "192.0.2.1", 80),
            ("[2001:db8::1]:443", "2001:db8::1", 443),
        ] {
            let target = parse_route_target(input).expect("valid target");
            assert_eq!(target.host.as_deref(), Some(host));
            assert_eq!(target.port, Some(port));
        }
        for input in [
            "",
            "example.com",
            ":443",
            "example.com:",
            "example.com:0",
            "example.com:65536",
            "example.com:+443",
            "example.com:-1",
            "example.com:4.43",
            "example.com:443:80",
            " example.com:443",
            "example.com:443 ",
            "exam ple.com:443",
            "example.com:44\n3",
            "https://example.com:443",
            "user@example.com:443",
            "user:pass@example.com:443",
            "example.com/path:443",
            "example.com?query:443",
            "example.com#fragment:443",
            "2001:db8::1:443",
            "[2001:db8::1]",
            "[invalid]:443",
            "[2001:db8::1]:0",
            "[192.0.2.1]:443",
            "[fe80::1%eth0]:443",
            "-bad.example:443",
            "bad-.example:443",
            "bad..example:443",
            "a_b.example:443",
            "localhost:443",
            "127.0.0.1:443",
            "[::1]:443",
        ] {
            assert!(
                parse_route_target(input).is_err(),
                "accepted invalid target"
            );
        }
    }

    #[test]
    fn route_outcomes_never_repeat_untrusted_transport_detail() {
        use proxy_pool_core::api::RouteTestReport;
        let mut report = RouteTestReport {
            ok: true,
            latency_ms: 0,
            error: None,
        };
        assert_eq!(
            route_outcome(&report),
            "Route test ok. Tunnel opened in 0 ms."
        );
        report.latency_ms = u64::MAX;
        assert_eq!(
            route_outcome(&report),
            "Route test ok. Tunnel opened in 18446744073709551615 ms."
        );
        report.ok = false;
        report.error = Some("the route test timed out".into());
        assert_eq!(
            route_outcome(&report),
            "Route test failed: the route test timed out."
        );
        report.error = Some("untrusted relay detail".into());
        assert_eq!(
            route_outcome(&report),
            "Route test failed: the route test failed."
        );
        report.error = None;
        assert_eq!(
            route_outcome(&report),
            "Route test failed: the route test failed."
        );
    }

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
            detail_view("ep_old", true, Some(("ep_old", Ok(Some(&old))))),
            DetailView::Loading
        );
        // A finished fetch for another id is hidden too: the route moved on.
        assert_eq!(
            detail_view("ep_new", false, Some(("ep_old", Ok(Some(&old))))),
            DetailView::Loading
        );
        // The matching result is shown.
        assert_eq!(
            detail_view("ep_new", false, Some(("ep_new", Ok(Some(&new))))),
            DetailView::Ready(new.clone())
        );
        // A matching miss is the not-found state, not loading forever.
        assert_eq!(
            detail_view("ep_new", false, Some(("ep_new", Ok(None)))),
            DetailView::NotFound
        );
        // Errors are shown as text.
        assert_eq!(
            detail_view("ep_new", false, Some(("ep_new", Err("offline".into())))),
            DetailView::Error("offline".into())
        );
        assert_eq!(
            detail_view("ep_new", false, Some(("ep_old", Err("offline".into())))),
            DetailView::Loading
        );
        // Nothing fetched yet.
        assert_eq!(detail_view("ep_new", false, None), DetailView::Loading);
    }

    #[test]
    fn the_tab_keys_follow_the_aria_pattern() {
        // Arrows wrap across all three views.
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::Right),
            DetailTab::Traffic
        );
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Right),
            DetailTab::Logs
        );
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Left),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::Left),
            DetailTab::Logs
        );
        assert_eq!(
            tab_target(DetailTab::Logs, TabKey::Right),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Logs, TabKey::Left),
            DetailTab::Traffic
        );
        // Home and End go to the first and last view.
        assert_eq!(
            tab_target(DetailTab::Traffic, TabKey::Home),
            DetailTab::Overview
        );
        assert_eq!(
            tab_target(DetailTab::Overview, TabKey::End),
            DetailTab::Logs
        );
    }
}
