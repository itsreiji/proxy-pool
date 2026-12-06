//! `/`: the pools page. Traffic, live connections, endpoint registry, pools and
//! bindings, each with its own empty, loading and error state, plus the
//! dialogs that edit them.

use crate::{
    api::{ApiClient, ApiError},
    app::Route,
    components::{
        Badge, EmptyState, EnabledBadge, ErrorState, HealthBadge, LoadingState, PageHeader, Tone,
        mark_restart_needed,
    },
    dialogs::{
        BindingDialog, ConfirmDialog, DeleteTarget, DeployDialog, EndpointDialog, PoolDialog,
        TestResults, TestResultsDialog, TestRow, binding::client_label, pool::strategy_name,
    },
};
use dioxus::prelude::*;
use proxy_pool_core::{
    api::{
        BindingSummary, ConnectionSummary, EndpointSummary, EndpointTestReport, Overview,
        PoolSummary, PoolTestReport, TrafficRow,
    },
    config::Capability,
};

/// What the page has open, if anything.
#[derive(Clone, PartialEq)]
enum OpenDialog {
    None,
    EndpointCreate,
    EndpointEdit(EndpointSummary),
    PoolCreate,
    PoolEdit(PoolSummary),
    BindingEdit(Option<BindingSummary>),
    Deploy,
    TestResults(TestResults),
    Confirm(DeleteTarget),
}

fn latency_label(latency: Option<u64>) -> String {
    match latency {
        Some(ms) => format!("{ms} ms"),
        None => "no sample".to_string(),
    }
}

/// Whether a registry row matches the search text and the enabled filter.
///
/// The server's `q` matches the name, id and URL, case-insensitively; the
/// table also matches the kind label because the column is visible.
pub fn matches_filter(row: &EndpointSummary, query: &str, enabled: Option<bool>) -> bool {
    if let Some(wanted) = enabled
        && row.enabled != wanted
    {
        return false;
    }
    let query = query.trim().to_lowercase();
    query.is_empty()
        || row.name.to_lowercase().contains(&query)
        || row.id.to_lowercase().contains(&query)
        || row.endpoint.to_lowercase().contains(&query)
        || kind_label(row.kind).to_lowercase().contains(&query)
}

fn kind_label(kind: proxy_pool_core::config::EndpointKind) -> &'static str {
    match kind {
        proxy_pool_core::config::EndpointKind::Cloudflare => "Cloudflare",
        proxy_pool_core::config::EndpointKind::Vercel => "Vercel",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 0;
    let mut scale = 1u64;
    while unit < UNITS.len() - 1 && bytes / scale >= 1024 {
        scale *= 1024;
        unit += 1;
    }
    // Truncate, never round up beyond the observed count. u128 covers u64::MAX * 10.
    let tenths = u128::from(bytes) * 10 / u128::from(scale);
    format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
}

fn format_duration(ms: u64) -> String {
    if ms > 0 && ms < 1000 {
        return format!("{ms} ms");
    }
    let seconds = ms / 1000;
    let (days, hours, minutes, seconds) = (
        seconds / 86_400,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
    );
    if days > 0 {
        format!("{days}d {hours}h {minutes}m {seconds}s")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn format_coverage(count: u64, attempts: u64) -> String {
    format!("{count}/{attempts}")
}

fn traffic_row_key(row: &TrafficRow) -> String {
    let kind = if row.kind == "removed" {
        "endpoint"
    } else {
        row.kind.as_str()
    };
    format!("{kind}:{}", row.id.as_deref().unwrap_or_default())
}

#[component]
fn TrafficCard(mut overview: Resource<Result<Overview, ApiError>>) -> Element {
    let busy = overview.state()() == UseResourceState::Pending;
    let data = overview.value()();
    let reload = EventHandler::new(move |_| {
        if !overview.pending() {
            overview.restart();
        }
    });
    rsx! {
        section { class: "card section observability", aria_label: "Traffic summary",
            header { class: "section__header",
                h2 { class: "section__title", "Traffic" }
                if let Some(Ok(snapshot)) = &data {
                    span { class: "section__meta mono", "snapshot {snapshot.generated_at}" }
                }
                button {
                    r#type: "button",
                    class: "button",
                    disabled: busy,
                    onclick: move |_| reload.call(()),
                    if busy { "Refresh traffic (loading...)" } else { "Refresh traffic" }
                }
            }
            p { class: "observability__note",
                "Since start; resets on restart. Unknown-length uploads count as attempts without bytes. Health tests are excluded. Known uploads and complete downloads are counts over attempts. Byte units and durations are truncated; exact values are available on hover."
            }
            if busy {
                LoadingState { label: "Loading traffic from /api/overview".to_string() }
            }
            match data {
                Some(Err(error)) if !busy => rsx! {
                    ErrorState { message: error.to_string(), on_retry: Some(reload) }
                },
                Some(Ok(data)) if data.routes.is_empty() => rsx! {
                    EmptyState { message: "No traffic recorded yet. Requests through the proxy appear here.".to_string() }
                },
                Some(Ok(data)) => rsx! {
                    if data.routes.iter().all(|row| row.attempts == 0) {
                        p { class: "observability__note", "No traffic recorded yet. Requests through the proxy appear here." }
                    }
                    div { class: "table-wrap", tabindex: "0", role: "region", aria_label: "Traffic table, scroll horizontally for all columns",
                        table { class: "table observation-table", aria_label: "Traffic by route",
                            thead {
                                tr {
                                    th { scope: "col", "Route" }
                                    th { scope: "col", class: "numeric", "Upload" }
                                    th { scope: "col", class: "numeric", "Download" }
                                    th { scope: "col", class: "numeric", "Attempts" }
                                    th { scope: "col", class: "numeric", "Known uploads" }
                                    th { scope: "col", class: "numeric", "Complete downloads" }
                                    th { scope: "col", class: "numeric", "Send failures" }
                                    th { scope: "col", class: "numeric", "Cancelled" }
                                    th { scope: "col", class: "numeric", "Download errors" }
                                }
                            }
                            tbody {
                                for row in data.routes {
                                    tr { key: "{traffic_row_key(&row)}", class: if row.kind == "overall" { "traffic-row--overall" } else { "" },
                                        th { scope: "row", class: "observation-table__identity",
                                            div { class: "cell-stack",
                                                span { class: "cell-primary", "{row.route}" }
                                                if let Some(id) = &row.id {
                                                    span { class: "cell-meta mono", "{id}" }
                                                }
                                                if row.kind == "removed" {
                                                    div { Badge { label: "Removed".to_string(), tone: Tone::Neutral } }
                                                }
                                            }
                                        }
                                        td { class: "numeric mono", title: "{row.upload_bytes} B", "{format_bytes(row.upload_bytes)}" }
                                        td { class: "numeric mono", title: "{row.download_bytes} B", "{format_bytes(row.download_bytes)}" }
                                        td { class: "numeric mono", "{row.attempts}" }
                                        td { class: "numeric mono", "{format_coverage(row.known_upload_attempts, row.attempts)}" }
                                        td { class: "numeric mono", "{format_coverage(row.complete_download_attempts, row.attempts)}" }
                                        td { class: "numeric mono", "{row.send_failures}" }
                                        td { class: "numeric mono", "{row.cancelled_downloads}" }
                                        td { class: "numeric mono", "{row.download_errors}" }
                                    }
                                }
                            }
                        }
                    }
                },
                _ => rsx! {},
            }
        }
    }
}

#[component]
fn ConnectionsTable(
    mut connections: Resource<Result<Vec<ConnectionSummary>, ApiError>>,
) -> Element {
    let busy = connections.state()() == UseResourceState::Pending;
    let reload = EventHandler::new(move |_| {
        if !connections.pending() {
            connections.restart();
        }
    });
    rsx! {
        section { class: "card section observability", aria_label: "Active connections",
            header { class: "section__header",
                h2 { class: "section__title", "Connections" }
                div { class: "section__actions",
                    button {
                        r#type: "button",
                        class: "button",
                        disabled: busy,
                        onclick: move |_| reload.call(()),
                        if busy { "Refresh connections (loading...)" } else { "Refresh connections" }
                    }
                }
            }
            p { class: "observability__note", "Snapshot on load, refresh and after actions. No automatic refresh. Route IDs are not selected while connecting." }
            if busy {
                LoadingState { label: "Loading connections from /api/connections".to_string() }
            }
            match connections.value()() {
                Some(Err(error)) if !busy => rsx! {
                    ErrorState { message: error.to_string(), on_retry: Some(reload) }
                },
                Some(Ok(rows)) if rows.is_empty() => rsx! {
                    EmptyState { message: "No active connections.".to_string() }
                },
                Some(Ok(rows)) => rsx! {
                    div { class: "table-wrap", tabindex: "0", role: "region", aria_label: "Connections table, scroll horizontally for all columns",
                        table { class: "table observation-table", aria_label: "Active connections",
                            thead {
                                tr {
                                    th { scope: "col", "Client" }
                                    th { scope: "col", "Listener" }
                                    th { scope: "col", "Target" }
                                    th { scope: "col", "Pool" }
                                    th { scope: "col", "Endpoint" }
                                    th { scope: "col", class: "numeric", "Up" }
                                    th { scope: "col", class: "numeric", "Down" }
                                    th { scope: "col", class: "numeric", "Duration" }
                                }
                            }
                            tbody {
                                for row in rows {
                                    tr { key: "{row.id}",
                                        th { scope: "row", class: "observation-table__identity",
                                            div { class: "cell-stack",
                                                span { class: "mono", "{row.client}" }
                                                span { class: "cell-meta", "#{row.id}, {row.state}" }
                                            }
                                        }
                                        td { "{row.listener}" }
                                        td { class: "mono observation-table__identity", "{row.target}" }
                                        td { class: "mono observation-table__identity", "{row.pool.as_deref().unwrap_or(\"Not selected\")}" }
                                        td { class: "mono observation-table__identity", "{row.endpoint.as_deref().unwrap_or(\"Not selected\")}" }
                                        td { class: "numeric mono", title: "{row.up_bytes} B", "{format_bytes(row.up_bytes)}" }
                                        td { class: "numeric mono", title: "{row.down_bytes} B", "{format_bytes(row.down_bytes)}" }
                                        td { class: "numeric mono", title: "{row.duration_ms} ms", "{format_duration(row.duration_ms)}" }
                                    }
                                }
                            }
                        }
                    }
                },
                _ => rsx! {},
            }
        }
    }
}

/// One endpoint registry row.
#[component]
fn EndpointRow(
    row: EndpointSummary,
    testing: Option<String>,
    on_edit: EventHandler<EndpointSummary>,
    on_test: EventHandler<EndpointSummary>,
    on_delete: EventHandler<EndpointSummary>,
) -> Element {
    let busy = testing.as_deref() == Some(row.id.as_str());
    let blocked = testing.is_some();
    let fetch_only = row.capabilities == [Capability::Fetch];
    let tunnel = row.capabilities.contains(&Capability::Tunnel);
    let fetch = row.capabilities.contains(&Capability::Fetch);
    let latency = latency_label(row.latency_ms);
    let usage = format!(
        "{} sent, {} ok, {} failed",
        row.attempts, row.successes, row.failures
    );
    let inflight = format!("{} in flight, {latency}", row.in_flight);
    let display_url = row.endpoint.clone();
    let edit_row = row.clone();
    let test_row = row.clone();
    let delete_row = row.clone();
    rsx! {
        tr {
            td {
                div { class: "cell-stack",
                    Link {
                        class: "cell-primary",
                        to: Route::EndpointDetail { id: row.id.clone() },
                        "{row.name}"
                    }
                    span { class: "cell-meta mono", "{row.id}" }
                }
            }
            td { "{kind_label(row.kind)}" }
            td { class: "mono cell-url", title: "{display_url}", "{row.endpoint}" }
            td {
                div { class: "badge-row",
                    EnabledBadge { enabled: row.enabled }
                    if fetch_only {
                        Badge { label: "Fetch only".to_string(), tone: Tone::Warn }
                    }
                    if tunnel {
                        Badge { label: "Tunnel".to_string(), tone: Tone::Neutral }
                    }
                    if fetch && !fetch_only {
                        Badge { label: "Fetch".to_string(), tone: Tone::Neutral }
                    }
                }
            }
            td { HealthBadge { health: row.health.clone() } }
            td {
                div { class: "cell-stack",
                    span { class: "cell-meta mono", "{usage}" }
                    span { class: "cell-meta mono", "{inflight}" }
                }
            }
            td {
                div { class: "row-actions",
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        onclick: move |_| on_edit.call(edit_row.clone()),
                        "Edit"
                    }
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        disabled: blocked,
                        onclick: move |_| on_test.call(test_row.clone()),
                        if busy { "Testing..." } else { "Test" }
                    }
                    button {
                        r#type: "button",
                        class: "button button--danger-ghost",
                        onclick: move |_| on_delete.call(delete_row.clone()),
                        "Delete"
                    }
                }
            }
        }
    }
}

/// One pool row.
#[component]
fn PoolRow(
    row: PoolSummary,
    testing: Option<String>,
    on_edit: EventHandler<PoolSummary>,
    on_test: EventHandler<PoolSummary>,
    on_delete: EventHandler<PoolSummary>,
) -> Element {
    let busy = testing.as_deref() == Some(row.id.as_str());
    let blocked = testing.is_some();
    let members: Vec<String> = row
        .members
        .iter()
        .map(|member| {
            if member.endpoint_name.is_empty() {
                format!("{} x{}", member.endpoint_id, member.weight)
            } else {
                format!("{} x{}", member.endpoint_name, member.weight)
            }
        })
        .collect();
    let member_text = if members.is_empty() {
        "No members".to_string()
    } else {
        members.join(", ")
    };
    let window = format!("{} min", row.sticky_window_minutes);
    let edit_row = row.clone();
    let test_row = row.clone();
    let delete_row = row.clone();
    rsx! {
        tr {
            td {
                div { class: "cell-stack",
                    span { class: "cell-primary", "{row.name}" }
                    span { class: "cell-meta mono", "{row.id}" }
                }
            }
            td { "{strategy_name(row.strategy)}" }
            td { class: "cell-url", title: "{member_text}", "{member_text}" }
            td { class: "mono", "{window}" }
            td { EnabledBadge { enabled: row.enabled } }
            td {
                div { class: "row-actions",
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        onclick: move |_| on_edit.call(edit_row.clone()),
                        "Edit"
                    }
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        disabled: blocked,
                        onclick: move |_| on_test.call(test_row.clone()),
                        if busy { "Testing..." } else { "Test" }
                    }
                    button {
                        r#type: "button",
                        class: "button button--danger-ghost",
                        onclick: move |_| on_delete.call(delete_row.clone()),
                        "Delete"
                    }
                }
            }
        }
    }
}

/// One binding row, with pool ids resolved to names.
#[component]
fn BindingRow(
    row: BindingSummary,
    pools: Vec<PoolSummary>,
    on_edit: EventHandler<BindingSummary>,
    on_delete: EventHandler<BindingSummary>,
) -> Element {
    let names: Vec<String> = row
        .pool_ids
        .iter()
        .map(|pool_id| {
            pools
                .iter()
                .find(|pool| &pool.id == pool_id)
                .map(|pool| pool.name.clone())
                .unwrap_or_else(|| pool_id.clone())
        })
        .collect();
    let order = if names.is_empty() {
        "No pools".to_string()
    } else {
        names.join(" then ")
    };
    let fallback = if row.allow_legacy_fallback {
        "Allowed"
    } else {
        "Off"
    };
    let edit_row = row.clone();
    let delete_row = row.clone();
    rsx! {
        tr {
            td {
                div { class: "cell-stack",
                    span { class: "cell-primary", "{client_label(&row.client)}" }
                    span { class: "cell-meta mono", "{row.client}" }
                }
            }
            td { class: "cell-url", title: "{order}", "{order}" }
            td { "{fallback}" }
            td {
                div { class: "row-actions",
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        onclick: move |_| on_edit.call(edit_row.clone()),
                        "Edit"
                    }
                    button {
                        r#type: "button",
                        class: "button button--danger-ghost",
                        onclick: move |_| on_delete.call(delete_row.clone()),
                        "Delete"
                    }
                }
            }
        }
    }
}

#[component]
pub fn Pools() -> Element {
    let api = use_context::<ApiClient>();
    let mut refresh = use_signal(|| 0u32);
    let mut open = use_signal(|| OpenDialog::None);
    let mut confirm_busy = use_signal(|| false);
    let mut confirm_error = use_signal(|| None::<String>);
    let mut filter_query = use_signal(String::new);
    let mut filter_enabled = use_signal(|| None::<bool>);
    let mut testing = use_signal(|| None::<String>);

    let api_overview = api.clone();
    let overview = use_resource(move || {
        let api = api_overview.clone();
        refresh();
        async move { api.overview().await }
    });
    let api_connections = api.clone();
    let connections = use_resource(move || {
        let api = api_connections.clone();
        refresh();
        async move { api.connections().await }
    });
    let api_endpoints = api.clone();
    let mut endpoints = use_resource(move || {
        let api = api_endpoints.clone();
        refresh();
        async move { api.get::<Vec<EndpointSummary>>("/endpoints").await }
    });
    let api_pools = api.clone();
    let mut pools = use_resource(move || {
        let api = api_pools.clone();
        refresh();
        async move { api.get::<Vec<PoolSummary>>("/pools").await }
    });
    let api_bindings = api.clone();
    let mut bindings = use_resource(move || {
        let api = api_bindings.clone();
        refresh();
        async move { api.get::<Vec<BindingSummary>>("/bindings").await }
    });

    let close = move |_| open.set(OpenDialog::None);
    let saved = move |_| {
        open.set(OpenDialog::None);
        mark_restart_needed("Saved. Restart proxy-pool to apply the change.");
        refresh.set(refresh() + 1);
    };

    let edit_endpoint = EventHandler::new(move |endpoint: EndpointSummary| {
        open.set(OpenDialog::EndpointEdit(endpoint));
    });
    let api_for_endpoint_test = api.clone();
    let test_endpoint = EventHandler::new(move |endpoint: EndpointSummary| {
        if testing().is_some() {
            return;
        }
        testing.set(Some(endpoint.id.clone()));
        let api = api_for_endpoint_test.clone();
        spawn(async move {
            let path = format!("/endpoints/{}/test", endpoint.id);
            let result = api
                .post::<EndpointTestReport, _>(&path, &serde_json::json!({}))
                .await;
            let results = match result {
                Ok(report) => TestResults {
                    title: format!("Test results: endpoint '{}'", endpoint.name),
                    rows: vec![TestRow {
                        name: endpoint.name.clone(),
                        status: report.status,
                        latency_ms: report.latency_ms,
                        error: report.error,
                    }],
                },
                Err(error) => TestResults {
                    title: format!("Test results: endpoint '{}'", endpoint.name),
                    rows: vec![TestRow {
                        name: endpoint.name.clone(),
                        status: "error".into(),
                        latency_ms: None,
                        error: Some(error.to_string()),
                    }],
                },
            };
            testing.set(None);
            open.set(OpenDialog::TestResults(results));
            refresh.set(refresh() + 1);
        });
    });
    let delete_endpoint = EventHandler::new(move |endpoint: EndpointSummary| {
        confirm_error.set(None);
        open.set(OpenDialog::Confirm(DeleteTarget::endpoint(
            endpoint.id,
            endpoint.name,
        )));
    });

    let edit_pool = EventHandler::new(move |pool: PoolSummary| {
        open.set(OpenDialog::PoolEdit(pool));
    });
    let api_for_pool_test = api.clone();
    let test_pool = EventHandler::new(move |pool: PoolSummary| {
        if testing().is_some() {
            return;
        }
        testing.set(Some(pool.id.clone()));
        let api = api_for_pool_test.clone();
        spawn(async move {
            let path = format!("/pools/{}/test", pool.id);
            let result = api
                .post::<PoolTestReport, _>(&path, &serde_json::json!({}))
                .await;
            let results = match result {
                Ok(report) => TestResults {
                    title: format!("Test results: pool '{}'", pool.name),
                    rows: report
                        .members
                        .into_iter()
                        .map(|member| TestRow {
                            name: if member.endpoint_name.is_empty() {
                                "unknown endpoint".into()
                            } else {
                                member.endpoint_name
                            },
                            status: member.status,
                            latency_ms: member.latency_ms,
                            error: member.error,
                        })
                        .collect(),
                },
                Err(error) => TestResults {
                    title: format!("Test results: pool '{}'", pool.name),
                    rows: vec![TestRow {
                        name: pool.name.clone(),
                        status: "error".into(),
                        latency_ms: None,
                        error: Some(error.to_string()),
                    }],
                },
            };
            testing.set(None);
            open.set(OpenDialog::TestResults(results));
            refresh.set(refresh() + 1);
        });
    });
    let delete_pool = EventHandler::new(move |pool: PoolSummary| {
        let bound_clients: Option<Vec<String>> = match bindings.value()() {
            Some(Ok(rows)) => Some(
                rows.iter()
                    .filter(|binding| binding.pool_ids.contains(&pool.id))
                    .map(|binding| binding.client.clone())
                    .collect(),
            ),
            // Loading or failed: the confirmation says the clients are
            // unknown instead of claiming that nothing is bound.
            _ => None,
        };
        confirm_error.set(None);
        open.set(OpenDialog::Confirm(DeleteTarget::pool(
            pool.id,
            pool.name,
            bound_clients,
        )));
    });

    let edit_binding = EventHandler::new(move |binding: BindingSummary| {
        open.set(OpenDialog::BindingEdit(Some(binding)));
    });
    let delete_binding = EventHandler::new(move |binding: BindingSummary| {
        confirm_error.set(None);
        open.set(OpenDialog::Confirm(DeleteTarget::binding(binding.client)));
    });

    let api_for_confirm = api.clone();
    let confirm = move |_| {
        let OpenDialog::Confirm(target) = open() else {
            return;
        };
        if confirm_busy() {
            return;
        }
        confirm_busy.set(true);
        confirm_error.set(None);
        let api = api_for_confirm.clone();
        spawn(async move {
            let result = api.delete::<serde_json::Value>(&target.path()).await;
            confirm_busy.set(false);
            match result {
                Ok(_) => {
                    open.set(OpenDialog::None);
                    mark_restart_needed("Deleted. Restart proxy-pool to apply the change.");
                    refresh.set(refresh() + 1);
                }
                Err(error) => confirm_error.set(Some(error.to_string())),
            }
        });
    };

    let deployed = move |_| {
        mark_restart_needed("Deployed. Restart proxy-pool to apply the new endpoint.");
        refresh.set(refresh() + 1);
    };

    let endpoint_rows: Vec<EndpointSummary> = match endpoints.value()() {
        Some(Ok(rows)) => rows,
        _ => Vec::new(),
    };
    let pool_rows: Vec<PoolSummary> = match pools.value()() {
        Some(Ok(rows)) => rows,
        _ => Vec::new(),
    };
    let visible_endpoints: Vec<EndpointSummary> = endpoint_rows
        .iter()
        .filter(|row| matches_filter(row, &filter_query(), filter_enabled()))
        .cloned()
        .collect();

    rsx! {
        section { class: "page",
            PageHeader {
                title: "Pools".to_string(),
                subtitle: Some("Traffic, connections, endpoints, pools and bindings for this daemon.".to_string()),
            }

            TrafficCard { overview }
            ConnectionsTable { connections }

            section { class: "card section",
                header { class: "section__header",
                    h2 { class: "section__title", "Endpoints" }
                    div { class: "section__actions",
                        button {
                            r#type: "button",
                            class: "button",
                            onclick: move |_| open.set(OpenDialog::EndpointCreate),
                            "Add endpoint"
                        }
                        button {
                            r#type: "button",
                            class: "button",
                            onclick: move |_| open.set(OpenDialog::Deploy),
                            "Deploy relay"
                        }
                    }
                }
                div { class: "filters",
                    div { class: "segmented", role: "group", aria_label: "Filter endpoints by status",
                        button {
                            r#type: "button",
                            class: if filter_enabled().is_none() { "segment segment--active" } else { "segment" },
                            aria_pressed: if filter_enabled().is_none() { "true" } else { "false" },
                            onclick: move |_| filter_enabled.set(None),
                            "All"
                        }
                        button {
                            r#type: "button",
                            class: if filter_enabled() == Some(true) { "segment segment--active" } else { "segment" },
                            aria_pressed: if filter_enabled() == Some(true) { "true" } else { "false" },
                            onclick: move |_| filter_enabled.set(Some(true)),
                            "Enabled"
                        }
                        button {
                            r#type: "button",
                            class: if filter_enabled() == Some(false) { "segment segment--active" } else { "segment" },
                            aria_pressed: if filter_enabled() == Some(false) { "true" } else { "false" },
                            onclick: move |_| filter_enabled.set(Some(false)),
                            "Disabled"
                        }
                    }
                    input {
                        class: "input filters__search",
                        r#type: "search",
                        placeholder: "Search name, id, URL or kind",
                        aria_label: "Search endpoints",
                        value: filter_query(),
                        oninput: move |event| filter_query.set(event.value()),
                    }
                }
                match endpoints.value()() {
                    None => rsx! { LoadingState { label: "Loading endpoints".to_string() } },
                    Some(Err(error)) => rsx! {
                        ErrorState {
                            message: error.to_string(),
                            on_retry: Some(EventHandler::new(move |_| endpoints.restart())),
                        }
                    },
                    Some(Ok(rows)) if rows.is_empty() => rsx! {
                        EmptyState { message: "No endpoints yet. Add an endpoint or deploy a relay.".to_string() }
                    },
                    Some(Ok(_)) if visible_endpoints.is_empty() => rsx! {
                        EmptyState { message: "No endpoints match the filter.".to_string() }
                    },
                    Some(Ok(_)) => rsx! {
                        div { class: "table-wrap",
                            table { class: "table", aria_label: "Endpoint registry",
                                thead {
                                    tr {
                                        th { "Name" }
                                        th { "Kind" }
                                        th { "Endpoint" }
                                        th { "Status" }
                                        th { "Health" }
                                        th { "Usage" }
                                        th { "Actions" }
                                    }
                                }
                                tbody {
                                    for row in visible_endpoints {
                                        EndpointRow {
                                            key: "{row.id}",
                                            row,
                                            testing: testing(),
                                            on_edit: edit_endpoint,
                                            on_test: test_endpoint,
                                            on_delete: delete_endpoint,
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            }

            section { class: "card section",
                header { class: "section__header",
                    h2 { class: "section__title", "Pools" }
                    div { class: "section__actions",
                        button {
                            r#type: "button",
                            class: "button",
                            onclick: move |_| open.set(OpenDialog::PoolCreate),
                            "Add pool"
                        }
                    }
                }
                match pools.value()() {
                    None => rsx! { LoadingState { label: "Loading pools".to_string() } },
                    Some(Err(error)) => rsx! {
                        ErrorState {
                            message: error.to_string(),
                            on_retry: Some(EventHandler::new(move |_| pools.restart())),
                        }
                    },
                    Some(Ok(rows)) if rows.is_empty() => rsx! {
                        EmptyState { message: "No pools yet. Add a pool and choose its endpoints.".to_string() }
                    },
                    Some(Ok(rows)) => rsx! {
                        div { class: "table-wrap",
                            table { class: "table", aria_label: "Pools",
                                thead {
                                    tr {
                                        th { "Name" }
                                        th { "Strategy" }
                                        th { "Members" }
                                        th { "Sticky window" }
                                        th { "Status" }
                                        th { "Actions" }
                                    }
                                }
                                tbody {
                                    for row in rows {
                                        PoolRow {
                                            key: "{row.id}",
                                            row,
                                            testing: testing(),
                                            on_edit: edit_pool,
                                            on_test: test_pool,
                                            on_delete: delete_pool,
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            }

            section { class: "card section",
                header { class: "section__header",
                    h2 { class: "section__title", "Bindings" }
                    div { class: "section__actions",
                        button {
                            r#type: "button",
                            class: "button",
                            onclick: move |_| open.set(OpenDialog::BindingEdit(None)),
                            "Add binding"
                        }
                    }
                }
                match bindings.value()() {
                    None => rsx! { LoadingState { label: "Loading bindings".to_string() } },
                    Some(Err(error)) => rsx! {
                        ErrorState {
                            message: error.to_string(),
                            on_retry: Some(EventHandler::new(move |_| bindings.restart())),
                        }
                    },
                    Some(Ok(rows)) if rows.is_empty() => rsx! {
                        EmptyState {
                            message: "No bindings yet. With pools configured, a client is unbound until a binding points it at one.".to_string()
                        }
                    },
                    Some(Ok(rows)) => rsx! {
                        div { class: "table-wrap",
                            table { class: "table", aria_label: "Bindings",
                                thead {
                                    tr {
                                        th { "Client" }
                                        th { "Pools in order" }
                                        th { "Legacy fallback" }
                                        th { "Actions" }
                                    }
                                }
                                tbody {
                                    for row in rows {
                                        BindingRow {
                                            key: "{row.client}",
                                            row,
                                            pools: pool_rows.clone(),
                                            on_edit: edit_binding,
                                            on_delete: delete_binding,
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            }

            match open() {
                OpenDialog::None => rsx! {},
                OpenDialog::EndpointCreate => rsx! {
                    EndpointDialog { endpoint: None, on_close: close, on_saved: saved }
                },
                OpenDialog::EndpointEdit(endpoint) => rsx! {
                    EndpointDialog { endpoint: Some(endpoint), on_close: close, on_saved: saved }
                },
                OpenDialog::PoolCreate => rsx! {
                    PoolDialog { pool: None, endpoints: endpoint_rows.clone(), on_close: close, on_saved: saved }
                },
                OpenDialog::PoolEdit(pool) => rsx! {
                    PoolDialog { pool: Some(pool), endpoints: endpoint_rows.clone(), on_close: close, on_saved: saved }
                },
                OpenDialog::BindingEdit(binding) => rsx! {
                    BindingDialog { binding, pools: pool_rows.clone(), on_close: close, on_saved: saved }
                },
                OpenDialog::Deploy => rsx! {
                    DeployDialog { on_close: close, on_deployed: deployed }
                },
                OpenDialog::TestResults(results) => rsx! {
                    TestResultsDialog { results, on_close: close }
                },
                OpenDialog::Confirm(target) => rsx! {
                    ConfirmDialog {
                        target,
                        busy: confirm_busy(),
                        error: confirm_error(),
                        on_confirm: confirm,
                        on_close: close,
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
    fn bytes_and_durations_format_honestly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(65_000), "1m 5s");
    }

    #[test]
    fn byte_units_do_not_round_up_or_overflow() {
        for (bytes, expected) in [
            (1, "1 B"),
            (1023, "1023 B"),
            (1025, "1.0 KiB"),
            (1_048_575, "1023.9 KiB"),
            (1_048_576, "1.0 MiB"),
            (1 << 30, "1.0 GiB"),
            (1 << 40, "1.0 TiB"),
            (1 << 50, "1.0 PiB"),
            (1 << 60, "1.0 EiB"),
            (u64::MAX, "15.9 EiB"),
        ] {
            assert_eq!(format_bytes(bytes), expected, "{bytes} bytes");
        }
    }

    #[test]
    fn durations_preserve_subseconds_and_support_the_entire_u64_range() {
        for (ms, expected) in [
            (1, "1 ms"),
            (999, "999 ms"),
            (1_000, "1s"),
            (59_999, "59s"),
            (60_000, "1m 0s"),
            (3_600_000, "1h 0m 0s"),
            (90_061_000, "1d 1h 1m 1s"),
            (u64::MAX, "213503982334d 14h 25m 51s"),
        ] {
            assert_eq!(format_duration(ms), expected, "{ms} ms");
        }
    }

    #[test]
    fn coverage_is_a_count_over_attempts_even_when_zero_or_large() {
        assert_eq!(format_coverage(0, 0), "0/0");
        assert_eq!(format_coverage(2, 3), "2/3");
        assert_eq!(
            format_coverage(u64::MAX - 1, u64::MAX),
            "18446744073709551614/18446744073709551615"
        );
    }

    #[test]
    fn route_identity_survives_renaming_and_endpoint_removal() {
        let mut row = TrafficRow {
            route: "Repeated name".into(),
            kind: "endpoint".into(),
            id: Some("ep_a".into()),
            upload_bytes: 0,
            download_bytes: 0,
            attempts: 0,
            known_upload_attempts: 0,
            complete_download_attempts: 0,
            send_failures: 0,
            cancelled_downloads: 0,
            download_errors: 0,
        };
        assert_eq!(traffic_row_key(&row), "endpoint:ep_a");
        row.route = "Renamed".into();
        assert_eq!(traffic_row_key(&row), "endpoint:ep_a");
        row.kind = "removed".into();
        assert_eq!(traffic_row_key(&row), "endpoint:ep_a");
        row.kind = "pool".into();
        assert_eq!(traffic_row_key(&row), "pool:ep_a");
        row.id = None;
        row.kind = "overall".into();
        assert_eq!(traffic_row_key(&row), "overall:");
        row.kind = "direct".into();
        assert_eq!(traffic_row_key(&row), "direct:");
    }

    fn row(name: &str, enabled: bool, kind: EndpointKind) -> EndpointSummary {
        EndpointSummary {
            id: format!("ep_{name}"),
            name: name.into(),
            kind,
            endpoint: format!("https://{name}.example"),
            capabilities: Vec::new(),
            allowed_origins: Vec::new(),
            enabled,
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
    fn the_endpoint_filter_matches_text_and_status() {
        let primary = row("primary", true, EndpointKind::Cloudflare);
        let spare = row("spare", false, EndpointKind::Vercel);
        assert!(matches_filter(&primary, "", None));
        assert!(
            matches_filter(&primary, "PRIM", None),
            "names match case-insensitively"
        );
        assert!(
            matches_filter(&primary, "https://primary", None),
            "urls match"
        );
        assert!(matches_filter(&primary, "ep_primary", None), "ids match");
        assert!(matches_filter(&primary, "cloudflare", None), "kinds match");
        assert!(
            !matches_filter(&spare, "", Some(true)),
            "the enabled filter excludes a disabled row"
        );
        assert!(matches_filter(&spare, "", Some(false)));
        assert!(!matches_filter(&primary, "nope", None));
    }
}
