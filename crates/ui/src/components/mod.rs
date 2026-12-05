//! Small shared pieces of the console: state blocks, badges, the theme toggle
//! and the restart banner slot.
//!
//! The component functions are not rendered in unit tests (there is no SSR
//! renderer in this workspace), so the tests that guard their output assert on
//! the RSX source colocated here: a component that stops rendering a required
//! piece fails its source check.

use dioxus::prelude::*;

use crate::app::Theme;

/// The tone of a badge. Color is never the only signal: every badge has text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Warn,
    Danger,
    Ok,
}

impl Tone {
    fn class(self) -> &'static str {
        match self {
            Self::Neutral => "badge--neutral",
            Self::Accent => "badge--accent",
            Self::Warn => "badge--warn",
            Self::Danger => "badge--danger",
            Self::Ok => "badge--ok",
        }
    }
}

/// A small text pill.
#[component]
pub fn Badge(label: String, tone: Tone) -> Element {
    let tone = tone.class();
    rsx! {
        span { class: "badge {tone}", "{label}" }
    }
}

/// The text label of a health state.
///
/// It is the status: the dot is decorative (`aria-hidden`), so the state is
/// readable without seeing color, and each state has its own words.
pub fn health_label(health: &str) -> &'static str {
    match health {
        "healthy" => "Healthy",
        "dead" => "Dead",
        _ => "Unknown",
    }
}

/// A health status: the dot is decorative, the text carries the status.
#[component]
pub fn HealthBadge(health: String) -> Element {
    let class = match health.as_str() {
        "healthy" => "status--healthy",
        "dead" => "status--dead",
        _ => "status--unknown",
    };
    let label = health_label(&health);
    rsx! {
        span { class: "status {class}",
            span { class: "status__dot", aria_hidden: "true" }
            "{label}"
        }
    }
}

/// Enabled or disabled, always as text.
#[component]
pub fn EnabledBadge(enabled: bool) -> Element {
    rsx! {
        Badge {
            label: if enabled { "Enabled".to_string() } else { "Disabled".to_string() },
            tone: if enabled { Tone::Ok } else { Tone::Neutral },
        }
    }
}

/// A test outcome: `healthy`, `dead`, `skipped`, `missing`, `error`, `enabled`
/// or `disabled`.
#[component]
pub fn StatusBadge(status: String) -> Element {
    let (label, tone) = match status.as_str() {
        "healthy" => ("Healthy", Tone::Ok),
        "dead" => ("Dead", Tone::Danger),
        "missing" => ("Missing", Tone::Warn),
        "skipped" => ("Skipped", Tone::Neutral),
        "error" => ("Error", Tone::Danger),
        "enabled" => ("Enabled", Tone::Ok),
        "disabled" => ("Disabled", Tone::Neutral),
        _ => ("Unknown", Tone::Neutral),
    };
    rsx! {
        Badge { label: label.to_string(), tone }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_badge_text_never_depends_on_color_only() {
        // Every state, including one the server may add later, has words.
        for health in ["healthy", "dead", "unknown", "something-new"] {
            assert!(
                !health_label(health).is_empty(),
                "every health state has a text label: {health}"
            );
        }
        assert_eq!(health_label("healthy"), "Healthy");
        assert_eq!(health_label("dead"), "Dead");
        assert_eq!(health_label("unknown"), "Unknown");
        assert_eq!(
            health_label("something-new"),
            "Unknown",
            "an unrecognized state is named honestly, not guessed"
        );

        // The three known states are distinguishable by text alone.
        let labels: std::collections::HashSet<&str> = ["healthy", "dead", "unknown"]
            .map(health_label)
            .into_iter()
            .collect();
        assert_eq!(labels.len(), 3, "each state has its own text: {labels:?}");

        // The badge itself must render the label next to a decorative dot:
        // testing `health_label` alone would stay green if the badge dropped
        // it. The source check below fails if the label leaves the RSX.
        let source = include_str!("mod.rs");
        let ui = source
            .split("#[cfg(test)]")
            .next()
            .expect("the module has a test section");
        let badge = ui
            .split("pub fn HealthBadge")
            .nth(1)
            .expect("HealthBadge is defined");
        let badge = badge
            .split("/// Enabled or disabled")
            .next()
            .expect("the badge ends before the next component");
        assert!(
            badge.contains("let label = health_label(&health);"),
            "the badge derives its text from health_label: {badge}"
        );
        assert!(
            badge.contains("\"{label}\""),
            "the badge renders the label, not only the dot: {badge}"
        );
        assert!(
            badge.contains("aria_hidden: \"true\""),
            "the dot is decorative because the text carries the status: {badge}"
        );
    }
}
