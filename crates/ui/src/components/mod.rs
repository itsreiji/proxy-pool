//! Small shared pieces of the console: state blocks, the theme toggle and the
//! restart banner slot.

use dioxus::prelude::*;

use crate::app::Theme;

/// A page title row: the heading and an optional one-line explanation.
#[component]
pub fn PageHeader(title: String, subtitle: Option<String>) -> Element {
    rsx! {
        header { class: "page-header",
            h1 { class: "page-title", "{title}" }
            if let Some(subtitle) = subtitle {
                p { class: "page-subtitle", "{subtitle}" }
            }
        }
    }
}

/// The empty state: one sentence saying what is missing.
#[component]
pub fn EmptyState(message: String) -> Element {
    rsx! {
        div { class: "empty-state",
            p { class: "empty-state__text", "{message}" }
        }
    }
}

/// The loading state: skeleton rows, not a blank spinner.
#[component]
pub fn LoadingState(label: String) -> Element {
    rsx! {
        div { class: "loading-state", role: "status", aria_busy: "true", aria_label: "{label}",
            div { class: "skeleton skeleton--title" }
            div { class: "skeleton skeleton--row" }
            div { class: "skeleton skeleton--row" }
            div { class: "skeleton skeleton--row" }
        }
    }
}

/// The error state: the message and, when given, a retry action.
#[component]
pub fn ErrorState(message: String, on_retry: Option<EventHandler<()>>) -> Element {
    rsx! {
        div { class: "error-state", role: "alert",
            p { class: "error-state__text", "{message}" }
            if let Some(retry) = on_retry {
                button {
                    r#type: "button",
                    class: "button",
                    onclick: move |_| retry.call(()),
                    "Retry"
                }
            }
        }
    }
}

/// The light/dark toggle. The choice is stored in localStorage.
#[component]
pub fn ThemeToggle() -> Element {
    let mut theme = use_context::<Signal<Theme>>();
    let next = theme().toggled();
    let label = format!("Switch to the {} theme", next.as_str());
    rsx! {
        button {
            r#type: "button",
            class: "button button--ghost theme-toggle",
            aria_label: "{label}",
            aria_pressed: if theme() == Theme::Dark { "true" } else { "false" },
            onclick: move |_| {
                let next = theme().toggled();
                theme.set(next);
                crate::app::save_theme(next);
            },
            if theme() == Theme::Dark { "Light theme" } else { "Dark theme" }
        }
    }
}

/// A saved change that still needs a restart. Pages set it after a mutation;
/// the shell shows it until the operator dismisses it.
static RESTART_NOTICE: GlobalSignal<Option<String>> = GlobalSignal::new(|| None);

/// Marks the running proxy as stale. Call it after a mutation was saved.
pub fn mark_restart_needed(message: impl Into<String>) {
    RESTART_NOTICE.signal().set(Some(message.into()));
}

/// The restart banner slot: empty until a page reports a saved change.
#[component]
pub fn RestartBanner() -> Element {
    let mut notice = RESTART_NOTICE.signal();
    match notice() {
        Some(message) => rsx! {
            div { class: "restart-banner", role: "status",
                span { class: "restart-banner__text", "{message}" }
                button {
                    r#type: "button",
                    class: "button button--ghost",
                    onclick: move |_| notice.set(None),
                    "Dismiss"
                }
            }
        },
        None => rsx! {},
    }
}
