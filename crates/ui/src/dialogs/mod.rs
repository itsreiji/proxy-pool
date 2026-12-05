//! The modal dialogs of the console and the shared form pieces.
//!
//! Every dialog renders inside [`Dialog`], which owns the modal frame, the
//! Escape close, the focus trap and the accessible labelling. Validation lives
//! next to each form in plain functions so it is unit-tested on the host
//! target without a browser.

pub mod binding;
pub mod confirm;
pub mod deploy;
pub mod endpoint;
pub mod pool;

pub use binding::BindingDialog;
pub use confirm::{ConfirmDialog, DeleteTarget, delete_consequence};
pub use deploy::DeployDialog;
pub use endpoint::EndpointDialog;
pub use pool::PoolDialog;

use dioxus::prelude::*;

/// One inline form error, tied to the field that caused it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

impl FieldError {
    pub fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

/// The message shown under a field, when that field has an error.
pub fn field_error<'a>(errors: &'a [FieldError], field: &str) -> Option<&'a str> {
    errors
        .iter()
        .find(|error| error.field == field)
        .map(|error| error.message.as_str())
}

/// The `aria-describedby` target of a field's error, when it has one.
///
/// [`Field`] renders the error with the id `{html_for}-error`.
pub fn error_id(errors: &[FieldError], field: &str, html_for: &str) -> Option<String> {
    field_error(errors, field).map(|_| format!("{html_for}-error"))
}

/// Keeps Tab and Shift+Tab inside the dialog and moves focus into it.
///
/// The listener is attached to the dialog element itself, so it disappears
/// with the dialog; focusables are queried at key time, so fields that appear
/// later are trapped too.
const FOCUS_TRAP: &str = r#"
const dialog = document.querySelector('[data-dialog="true"]');
if (dialog) {
  const trigger = document.activeElement;
  const selector = 'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
  const visible = () => Array.from(dialog.querySelectorAll(selector))
    .filter((element) => element.getClientRects().length > 0);
  dialog.addEventListener('keydown', (event) => {
    if (event.key !== 'Tab') return;
    const items = visible();
    if (items.length === 0) {
      event.preventDefault();
      return;
    }
    const first = items[0];
    const last = items[items.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  });
  const observer = new MutationObserver(() => {
    if (!dialog.isConnected) {
      observer.disconnect();
      if (trigger && trigger.focus) trigger.focus();
    }
  });
  observer.observe(document.body, { childList: true, subtree: true });
  const items = visible();
  if (items.length > 0) items[0].focus();
}
"#;

/// The modal frame shared by every dialog.
#[component]
pub fn Dialog(title: String, on_close: EventHandler<()>, children: Element) -> Element {
    rsx! {
        div { class: "dialog-backdrop",
            div {
                class: "dialog",
                role: "dialog",
                aria_modal: "true",
                aria_label: "{title}",
                tabindex: "-1",
                "data-dialog": "true",
                onmounted: move |_| {
                    let _ = document::eval(FOCUS_TRAP);
                },
                onkeydown: move |event| {
                    if event.key() == Key::Escape {
                        event.prevent_default();
                        on_close.call(());
                    }
                },
                header { class: "dialog__header",
                    h2 { class: "dialog__title", "{title}" }
                    button {
                        r#type: "button",
                        class: "button button--ghost",
                        aria_label: "Close dialog",
                        onclick: move |_| on_close.call(()),
                        "Close"
                    }
                }
                div { class: "dialog__body", {children} }
            }
        }
    }
}

/// A labelled form field with an optional hint and inline error.
#[component]
pub fn Field(
    label: String,
    html_for: String,
    hint: Option<String>,
    error: Option<String>,
    children: Element,
) -> Element {
    rsx! {
        div { class: "field",
            label { class: "field__label", r#for: "{html_for}", "{label}" }
            {children}
            if let Some(hint) = hint {
                p { class: "field__hint", "{hint}" }
            }
            if let Some(error) = error {
                p { class: "field-error", id: "{html_for}-error", role: "alert", "{error}" }
            }
        }
    }
}

/// One row of a manual test result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestRow {
    pub name: String,
    /// `healthy`, `dead`, `skipped`, `missing` or `error`.
    pub status: String,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

/// A manual test's outcome, shown in the results dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestResults {
    pub title: String,
    pub rows: Vec<TestRow>,
}

/// The results of a manual endpoint or pool test. It reports only: routing
/// health is untouched by a manual test.
#[component]
pub fn TestResultsDialog(results: TestResults, on_close: EventHandler<()>) -> Element {
    rsx! {
        Dialog { title: results.title.clone(), on_close,
            if results.rows.is_empty() {
                p { class: "hint", "No members to test." }
            } else {
                div { class: "table-wrap",
                    table { class: "table",
                        thead {
                            tr {
                                th { "Target" }
                                th { "Status" }
                                th { "Latency" }
                                th { "Detail" }
                            }
                        }
                        tbody {
                            for (index, row) in results.rows.iter().enumerate() {
                                tr { key: "{index}-{row.name}",
                                    td { "{row.name}" }
                                    td { crate::components::StatusBadge { status: row.status.clone() } }
                                    td { class: "mono",
                                        match row.latency_ms {
                                            Some(ms) => format!("{ms} ms"),
                                            None => "no sample".to_string(),
                                        }
                                    }
                                    td {
                                        match &row.error {
                                            Some(error) => error.clone(),
                                            None => "OK".to_string(),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            div { class: "dialog__footer",
                button {
                    r#type: "button",
                    class: "button button--primary",
                    onclick: move |_| on_close.call(()),
                    "Close"
                }
            }
        }
    }
}
