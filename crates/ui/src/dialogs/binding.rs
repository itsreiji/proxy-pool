//! The binding edit dialog: an ordered list of pools for one client.

use dioxus::prelude::*;
use proxy_pool_core::api::{BindingSummary, BindingUpdate, PoolSummary};

use crate::{
    api::ApiClient,
    dialogs::{Dialog, Field, FieldError, error_id, field_error},
};

/// The client keys M5 accepts, matching the server.
pub const ACCEPTED_CLIENTS: [&str; 2] = ["*", "http"];

/// A human label for a binding client key.
pub fn client_label(client: &str) -> &str {
    match client {
        "*" => "Every client (*)",
        "http" => "HTTP listener (http)",
        other => other,
    }
}

/// The binding form: client key plus the ordered pool list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingForm {
    pub client: String,
    /// Pool ids in the order the binding tries them.
    pub pool_ids: Vec<String>,
    pub allow_legacy_fallback: bool,
    pub edit: bool,
}

impl BindingForm {
    pub fn new() -> Self {
        Self {
            client: "*".into(),
            pool_ids: Vec::new(),
            allow_legacy_fallback: false,
            edit: false,
        }
    }

    pub fn from_summary(binding: &BindingSummary) -> Self {
        Self {
            client: binding.client.clone(),
            pool_ids: binding.pool_ids.clone(),
            allow_legacy_fallback: binding.allow_legacy_fallback,
            edit: true,
        }
    }
}

impl Default for BindingForm {
    fn default() -> Self {
        Self::new()
    }
}

pub fn validate_binding(
    form: &BindingForm,
    known_pool_ids: &[String],
) -> Result<BindingUpdate, Vec<FieldError>> {
    let mut errors = Vec::new();
    if !ACCEPTED_CLIENTS.contains(&form.client.as_str()) {
        errors.push(FieldError::new(
            "client",
            "The client must be '*' or 'http' in this version.",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for pool_id in &form.pool_ids {
        if !known_pool_ids.iter().any(|known| known == pool_id) {
            errors.push(FieldError::new(
                "pools",
                format!("Pool '{pool_id}' does not exist."),
            ));
        }
        if !seen.insert(pool_id) {
            errors.push(FieldError::new(
                "pools",
                format!("Pool '{pool_id}' is listed twice."),
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(BindingUpdate {
        pool_ids: form.pool_ids.clone(),
        allow_legacy_fallback: form.allow_legacy_fallback,
    })
}

/// The binding dialog; `binding` is the row being edited, if any.
#[component]
pub fn BindingDialog(
    binding: Option<BindingSummary>,
    pools: Vec<PoolSummary>,
    on_close: EventHandler<()>,
    on_saved: EventHandler<()>,
) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(|| match &binding {
        Some(found) => BindingForm::from_summary(found),
        None => BindingForm::new(),
    });
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut server_error = use_signal(|| None::<String>);
    let mut submitting = use_signal(|| false);
    let editing = binding.is_some();
    let title = if editing {
        "Edit binding"
    } else {
        "Add binding"
    };
    let known_pool_ids: Vec<String> = pools.iter().map(|pool| pool.id.clone()).collect();
    let pool_name = |pool_id: &str| {
        pools
            .iter()
            .find(|pool| pool.id == pool_id)
            .map(|pool| pool.name.clone())
            .unwrap_or_else(|| pool_id.to_string())
    };

    let submit = {
        let api = api.clone();
        let known_pool_ids = known_pool_ids.clone();
        move |event: FormEvent| {
            event.prevent_default();
            if submitting() {
                return;
            }
            let current = form();
            let body = match validate_binding(&current, &known_pool_ids) {
                Ok(body) => body,
                Err(found) => {
                    errors.set(found);
                    return;
                }
            };
            errors.set(Vec::new());
            server_error.set(None);
            submitting.set(true);
            let api = api.clone();
            let client = current.client.clone();
            spawn(async move {
                let path = format!("/bindings/{client}");
                let result = api.put::<BindingSummary, _>(&path, &body).await.map(|_| ());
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
    let remaining: Vec<PoolSummary> = pools
        .iter()
        .filter(|pool| !current.pool_ids.contains(&pool.id))
        .cloned()
        .collect();
    rsx! {
        Dialog { title, on_close,
            form { class: "form", onsubmit: submit,
                Field {
                    label: "Client",
                    html_for: "binding-client",
                    hint: Some("'*' is every client; 'http' is the HTTP listener. An exact binding wins over '*', and saving replaces an existing binding for the same client.".into()),
                    error: field_error(&current_errors, "client").map(str::to_string),
                    select {
                        id: "binding-client",
                        class: "input",
                        aria_describedby: error_id(&current_errors, "client", "binding-client"),
                        value: current.client.clone(),
                        disabled: editing,
                        onchange: move |event| form.set(BindingForm { client: event.value(), ..form() }),
                        for client in ACCEPTED_CLIENTS {
                            option { value: client, "{client_label(client)}" }
                        }
                    }
                }
                div { class: "field",
                    span { class: "field__label", "Pools in fallback order" }
                    if current.pool_ids.is_empty() {
                        p { class: "field__hint", "No pools in this binding. It routes nothing unless the legacy fallback is allowed." }
                    } else {
                        ol {
                            class: "ordered-list",
                            aria_describedby: field_error(&current_errors, "pools").map(|_| "binding-pools-error"),
                            for (index, pool_id) in current.pool_ids.iter().enumerate() {
                                li { key: "{pool_id}", class: "ordered-list__item",
                                    span { class: "ordered-list__name", "{pool_name(pool_id)}" }
                                    div { class: "ordered-list__actions",
                                        button {
                                            r#type: "button",
                                            class: "button button--ghost",
                                            disabled: index == 0,
                                            aria_label: "Move {pool_name(pool_id)} up",
                                            onclick: move |_| {
                                                form.with_mut(|form| form.pool_ids.swap(index, index.saturating_sub(1)));
                                            },
                                            "Move up"
                                        }
                                        button {
                                            r#type: "button",
                                            class: "button button--ghost",
                                            disabled: index + 1 == current.pool_ids.len(),
                                            aria_label: "Move {pool_name(pool_id)} down",
                                            onclick: move |_| {
                                                form.with_mut(|form| {
                                                    let last = form.pool_ids.len().saturating_sub(1);
                                                    form.pool_ids.swap(index, (index + 1).min(last));
                                                });
                                            },
                                            "Move down"
                                        }
                                        button {
                                            r#type: "button",
                                            class: "button button--ghost",
                                            aria_label: "Remove {pool_name(pool_id)}",
                                            onclick: move |_| {
                                                form.with_mut(|form| form.pool_ids.remove(index));
                                            },
                                            "Remove"
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if remaining.is_empty() {
                        p { class: "field__hint", "Every pool is already in this binding." }
                    } else {
                        div { class: "add-row",
                            label { class: "field__label", r#for: "binding-add-pool", "Add a pool" }
                            select {
                                id: "binding-add-pool",
                                class: "input",
                                aria_describedby: field_error(&current_errors, "pools").map(|_| "binding-pools-error"),
                                onchange: move |event| {
                                    let pool_id = event.value();
                                    if !pool_id.is_empty() {
                                        form.with_mut(|form| form.pool_ids.push(pool_id));
                                    }
                                },
                                option { value: "", "Choose a pool" }
                                for pool in remaining {
                                    option { key: "{pool.id}", value: "{pool.id}", "{pool.name}" }
                                }
                            }
                        }
                    }
                    if let Some(error) = field_error(&current_errors, "pools") {
                        p { id: "binding-pools-error", class: "field-error", role: "alert", "{error}" }
                    }
                }
                label { class: "check",
                    input {
                        r#type: "checkbox",
                        checked: current.allow_legacy_fallback,
                        onchange: move |event| form.set(BindingForm { allow_legacy_fallback: event.checked(), ..form() }),
                    }
                    span { "Allow the legacy relay fallback when no pool is usable" }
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
                        if submitting() { "Saving..." } else { "Save binding" }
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
    fn a_binding_rejects_a_pool_listed_twice() {
        let form = BindingForm {
            pool_ids: vec!["pool_a".into(), "pool_a".into()],
            ..BindingForm::new()
        };
        let errors = validate_binding(&form, &["pool_a".to_string()])
            .expect_err("a duplicate pool is rejected");
        assert!(
            errors.iter().any(|error| error.field == "pools"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_binding_keeps_the_order_it_was_given() {
        let form = BindingForm {
            pool_ids: vec!["pool_b".into(), "pool_a".into()],
            allow_legacy_fallback: true,
            ..BindingForm::new()
        };
        let body = validate_binding(&form, &["pool_a".to_string(), "pool_b".to_string()])
            .expect("a valid binding");
        assert_eq!(body.pool_ids, vec!["pool_b", "pool_a"]);
        assert!(body.allow_legacy_fallback);
    }
}
