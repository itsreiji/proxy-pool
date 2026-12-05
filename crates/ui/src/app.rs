//! The application shell, the routes and the theme.

use dioxus::prelude::*;

use crate::{
    api::ApiClient,
    components::{ErrorState, LoadingState, RestartBanner, ThemeToggle},
    pages::{Bindings, EndpointDetail, Listeners, Login, Pools, Settings},
};

/// The console's routes.
///
/// `/login` stands on its own; every other page renders inside the shell.
#[rustfmt::skip]
#[derive(Clone, Debug, PartialEq, Routable)]
pub enum Route {
    #[route("/login")]
    Login {},
    #[layout(Shell)]
        #[route("/", Pools)]
        Home {},
        #[route("/endpoints/:id")]
        EndpointDetail { id: String },
        #[route("/listeners")]
        Listeners {},
        #[route("/bindings")]
        Bindings {},
        #[route("/settings")]
        Settings {},
}

/// The root component: shared API client and theme, stylesheet and router.
#[component]
pub fn App() -> Element {
    use_context_provider(ApiClient::default);
    let theme = use_context_provider(|| Signal::new(load_theme()));
    use_effect(move || apply_theme(theme()));

    rsx! {
        document::Stylesheet { href: asset!("/src/theme.css") }
        Router::<Route> {}
    }
}

/// What the shell knows about the session before it renders a page.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionState {
    Checking,
    /// A session exists, or no login is configured.
    Ready {
        open: bool,
    },
    Failed(String),
}

/// The shell every page but login renders in: title row, nav, restart banner
/// slot and content. It sends an unauthenticated visitor to `/login`.
#[component]
fn Shell() -> Element {
    let api = use_context::<ApiClient>();
    let navigator = use_navigator();
    let current = use_route::<Route>();
    let on_home = matches!(current, Route::Home {});
    let on_listeners = matches!(current, Route::Listeners {});
    let on_bindings = matches!(current, Route::Bindings {});
    let on_settings = matches!(current, Route::Settings {});
    let mut session = use_signal(|| SessionState::Checking);
    let mut sign_out_error = use_signal(|| None::<String>);
    let api_for_check = api.clone();
    let mut check = use_future(move || {
        let api = api_for_check.clone();
        async move {
            session.set(SessionState::Checking);
            match api.session().await {
                Ok(info) => session.set(SessionState::Ready {
                    open: info.expires_at.is_empty(),
                }),
                Err(error) if error.status == Some(401) => {
                    navigator.replace(Route::Login {});
                }
                Err(error) => session.set(SessionState::Failed(error.to_string())),
            }
        }
    });

    let sign_out = move |_| {
        let api = api.clone();
        spawn(async move {
            match api.logout().await {
                Ok(()) => {
                    navigator.replace(Route::Login {});
                }
                // The session is already gone: the login page is the right place.
                Err(error) if error.status == Some(401) => {
                    navigator.replace(Route::Login {});
                }
                Err(error) => sign_out_error.set(Some(error.to_string())),
            }
        });
    };

    match session() {
        SessionState::Checking => rsx! {
            div { class: "gate",
                LoadingState { label: "Checking the session".to_string() }
            }
        },
        SessionState::Failed(message) => rsx! {
            div { class: "gate",
                ErrorState {
                    message,
                    on_retry: move |_| check.restart(),
                }
            }
        },
        SessionState::Ready { open } => rsx! {
            div { class: "shell",
                header { class: "title-row",
                    div { class: "title-row__identity",
                        span { class: "title-row__name", "proxy-pool" }
                        span { class: "title-row__role", "operator console" }
                    }
                    nav { class: "nav", aria_label: "Primary",
                        Link {
                            class: "nav__link",
                            active_class: "nav__link--active",
                            aria_current: if on_home { "page" } else { "false" },
                            to: Route::Home {},
                            "Pools"
                        }
                        Link {
                            class: "nav__link",
                            active_class: "nav__link--active",
                            aria_current: if on_listeners { "page" } else { "false" },
                            to: Route::Listeners {},
                            "Listeners"
                        }
                        Link {
                            class: "nav__link",
                            active_class: "nav__link--active",
                            aria_current: if on_bindings { "page" } else { "false" },
                            to: Route::Bindings {},
                            "Bindings"
                        }
                        Link {
                            class: "nav__link",
                            active_class: "nav__link--active",
                            aria_current: if on_settings { "page" } else { "false" },
                            to: Route::Settings {},
                            "Settings"
                        }
                    }
                    div { class: "title-row__actions",
                        if open {
                            span { class: "status",
                                span { class: "status__dot" }
                                "No login configured"
                            }
                        } else {
                            button {
                                r#type: "button",
                                class: "button button--ghost",
                                onclick: sign_out,
                                "Log out"
                            }
                        }
                        ThemeToggle {}
                    }
                }
                if let Some(message) = sign_out_error() {
                    div { class: "restart-banner", role: "alert",
                        span { class: "restart-banner__text", "Could not sign out: {message}" }
                        button {
                            r#type: "button",
                            class: "button button--ghost",
                            onclick: move |_| sign_out_error.set(None),
                            "Dismiss"
                        }
                    }
                }
                RestartBanner {}
                main { class: "content",
                    Outlet::<Route> {}
                }
            }
        },
    }
}

/// The two shipped themes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Light,
    Dark,
}

impl Theme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Light,
        }
    }

    /// The theme to start with: the stored choice, else the system setting.
    pub fn resolve(stored: Option<&str>, prefers_dark: bool) -> Self {
        match stored {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ if prefers_dark => Self::Dark,
            _ => Self::Light,
        }
    }
}

/// The localStorage key for the manual theme choice.
#[cfg(target_arch = "wasm32")]
const THEME_KEY: &str = "proxy-pool.theme";

fn load_theme() -> Theme {
    Theme::resolve(stored_theme().as_deref(), prefers_dark())
}

pub(crate) fn save_theme(theme: Theme) {
    #[cfg(target_arch = "wasm32")]
    if let Some(storage) =
        web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    {
        let _ = storage.set_item(THEME_KEY, theme.as_str());
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = theme;
}

fn apply_theme(theme: Theme) {
    #[cfg(target_arch = "wasm32")]
    if let Some(root) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.document_element())
    {
        let _ = root.set_attribute("data-theme", theme.as_str());
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = theme;
}

#[cfg(target_arch = "wasm32")]
fn stored_theme() -> Option<String> {
    let storage = web_sys::window()?.local_storage().ok()??;
    storage.get_item(THEME_KEY).ok()?
}

#[cfg(not(target_arch = "wasm32"))]
fn stored_theme() -> Option<String> {
    None
}

#[cfg(target_arch = "wasm32")]
fn prefers_dark() -> bool {
    web_sys::window()
        .and_then(|window| {
            window
                .match_media("(prefers-color-scheme: dark)")
                .ok()
                .flatten()
        })
        .is_some_and(|query| query.matches())
}

#[cfg(not(target_arch = "wasm32"))]
fn prefers_dark() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::Theme;

    #[test]
    fn the_stored_theme_wins_over_the_system_one() {
        assert_eq!(Theme::resolve(Some("light"), true), Theme::Light);
        assert_eq!(Theme::resolve(Some("dark"), false), Theme::Dark);
        assert_eq!(Theme::resolve(None, true), Theme::Dark);
        assert_eq!(Theme::resolve(None, false), Theme::Light);
        assert_eq!(Theme::resolve(Some("garbage"), false), Theme::Light);
        assert_eq!(Theme::Light.toggled(), Theme::Dark);
        assert_eq!(Theme::Dark.toggled(), Theme::Light);
    }
}
