//! `/bindings`: the client to pool bindings, listed and edited.
//!
//! Editing reuses [`BindingDialog`], the same dialog as the pools page. The
//! page needs the pool list to edit a binding, so the list's loading, error
//! and empty states gate the edit controls instead of offering a broken form.

use dioxus::prelude::*;
use proxy_pool_core::api::{BindingSummary, PoolSummary};

use crate::{
    api::ApiClient,
    components::{EmptyState, ErrorState, LoadingState, PageHeader, mark_restart_needed},
    dialogs::{BindingDialog, ConfirmDialog, DeleteTarget, binding::client_label},
};

/// What the page has open, if anything.
#[derive(Clone, PartialEq)]
enum OpenBinding {
    None,
    Create,
    Edit(BindingSummary),
    Confirm(BindingSummary),
}

/// Resolves a binding's pool ids to names, keeping the binding's order.
///
/// A pool id that no longer exists is shown as the id itself, so a dangling
/// binding is visible instead of silently shortened.
pub fn pool_names(pool_ids: &[String], pools: &[PoolSummary]) -> Vec<String> {
    pool_ids
        .iter()
        .map(|pool_id| {
            pools
                .iter()
                .find(|pool| &pool.id == pool_id)
                .map(|pool| pool.name.clone())
                .unwrap_or_else(|| pool_id.clone())
        })
        .collect()
}

/// The pools in fallback order, as one sentence.
pub fn order_text(pool_ids: &[String], pools: &[PoolSummary]) -> String {
    let names = pool_names(pool_ids, pools);
    if names.is_empty() {
        "No pools".to_string()
    } else {
        names.join(" then ")
    }
}

/// One binding row.
#[component]
fn BindingRow(
    row: BindingSummary,
    pools: Vec<PoolSummary>,
    on_edit: EventHandler<BindingSummary>,
    on_delete: EventHandler<BindingSummary>,
) -> Element {
    let order = order_text(&row.pool_ids, &pools);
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

/// `/bindings`.
#[component]
pub fn Bindings() -> Element {
    let api = use_context::<ApiClient>();
    let mut refresh = use_signal(|| 0u32);
    let mut open = use_signal(|| OpenBinding::None);
    let mut confirm_busy = use_signal(|| false);
    let mut confirm_error = use_signal(|| None::<String>);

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

    let close = move |_| open.set(OpenBinding::None);
    let saved = move |_| {
        open.set(OpenBinding::None);
        mark_restart_needed("Saved. Restart proxy-pool to apply the binding change.");
        refresh.set(refresh() + 1);
    };

    let api_for_confirm = api.clone();
    let confirm = move |_| {
        let OpenBinding::Confirm(binding) = open() else {
            return;
        };
        if confirm_busy() {
            return;
        }
        confirm_busy.set(true);
        confirm_error.set(None);
        let api = api_for_confirm.clone();
        spawn(async move {
            let path = format!("/bindings/{}", binding.client);
            let result = api.delete::<serde_json::Value>(&path).await;
            confirm_busy.set(false);
            match result {
                Ok(_) => {
                    open.set(OpenBinding::None);
                    mark_restart_needed("Deleted. Restart proxy-pool to apply the change.");
                    refresh.set(refresh() + 1);
                }
                Err(error) => confirm_error.set(Some(error.to_string())),
            }
        });
    };

    let pool_rows: Vec<PoolSummary> = match pools.value()() {
        Some(Ok(rows)) => rows,
        _ => Vec::new(),
    };

    rsx! {
        section { class: "page",
            PageHeader {
                title: "Bindings".to_string(),
                subtitle: Some("Which pool each client uses, in fallback order.".to_string()),
            }
            match pools.value()() {
                None => rsx! { LoadingState { label: "Loading pools".to_string() } },
                Some(Err(error)) => rsx! {
                    ErrorState {
                        message: error.to_string(),
                        on_retry: Some(EventHandler::new(move |_| pools.restart())),
                    }
                },
                Some(Ok(pools)) => rsx! {
                    section { class: "card section",
                        header { class: "section__header",
                            h2 { class: "section__title", "Client bindings" }
                            div { class: "section__actions",
                                button {
                                    r#type: "button",
                                    class: "button",
                                    onclick: move |_| open.set(OpenBinding::Create),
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
                                    message: "No bindings yet. Add a binding to route a client through a pool.".to_string()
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
                                                    pools: pools.clone(),
                                                    on_edit: move |binding| open.set(OpenBinding::Edit(binding)),
                                                    on_delete: move |binding| {
                                                        confirm_error.set(None);
                                                        open.set(OpenBinding::Confirm(binding));
                                                    },
                                                }
                                            }
                                        }
                                    }
                                }
                            },
                        }
                    }

                    match open() {
                        OpenBinding::None => rsx! {},
                        OpenBinding::Create => rsx! {
                            BindingDialog {
                                binding: None,
                                pools: pool_rows.clone(),
                                on_close: close,
                                on_saved: saved,
                            }
                        },
                        OpenBinding::Edit(binding) => rsx! {
                            BindingDialog {
                                binding: Some(binding),
                                pools: pool_rows.clone(),
                                on_close: close,
                                on_saved: saved,
                            }
                        },
                        OpenBinding::Confirm(binding) => rsx! {
                            ConfirmDialog {
                                target: DeleteTarget::binding(binding.client),
                                busy: confirm_busy(),
                                error: confirm_error(),
                                on_confirm: confirm,
                                on_close: close,
                            }
                        },
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_pool_core::strategy::Strategy;

    fn pool(id: &str, name: &str) -> PoolSummary {
        PoolSummary {
            id: id.into(),
            name: name.into(),
            strategy: Strategy::Weighted,
            sticky_window_minutes: 30,
            enabled: true,
            members: Vec::new(),
        }
    }

    #[test]
    fn binding_pool_names_keep_the_binding_order() {
        let pools = vec![pool("pool_a", "default"), pool("pool_b", "spare")];
        let names = pool_names(
            &[
                "pool_b".to_string(),
                "pool_a".to_string(),
                "pool_gone".to_string(),
            ],
            &pools,
        );
        assert_eq!(
            names,
            vec!["spare", "default", "pool_gone"],
            "the binding order is kept and a missing pool shows its id"
        );
        assert_eq!(
            order_text(&["pool_a".to_string(), "pool_b".to_string()], &pools),
            "default then spare"
        );
        assert_eq!(order_text(&[], &pools), "No pools");
    }
}
