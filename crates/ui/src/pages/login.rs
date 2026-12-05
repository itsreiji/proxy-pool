//! `/login`: the web console sign-in form.

use dioxus::prelude::*;
use proxy_pool_core::api::LoginRequest;

use crate::{
    api::{ApiClient, ApiError},
    app::Route,
    components::LoadingState,
};

/// What `/login` shows once it knows whether a session already exists.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LoginState {
    Checking,
    /// No login is configured, so there is nothing to sign in to.
    Open,
    Form,
}

/// A sign-in failure the way the operator should read it.
fn login_message(error: &ApiError) -> String {
    match error.status {
        Some(401) => "The username or password is wrong. Try again.".into(),
        Some(429) => "Too many sign-in attempts. Wait a minute, then try again.".into(),
        _ => error.to_string(),
    }
}

#[component]
pub fn Login() -> Element {
    let api = use_context::<ApiClient>();
    let navigator = use_navigator();
    let mut state = use_signal(|| LoginState::Checking);
    let mut username = use_signal(String::new);
    let mut password = use_signal(String::new);
    let mut error = use_signal(|| None::<String>);
    let mut loading = use_signal(|| false);

    let api_for_check = api.clone();
    use_future(move || {
        let api = api_for_check.clone();
        async move {
            match api.session().await {
                Ok(info) if info.expires_at.is_empty() => state.set(LoginState::Open),
                Ok(_) => {
                    navigator.replace(Route::Home {});
                }
                Err(_) => state.set(LoginState::Form),
            }
        }
    });

    let submit = move |event: FormEvent| {
        event.prevent_default();
        if loading() {
            return;
        }
        loading.set(true);
        error.set(None);
        let request = LoginRequest {
            username: username(),
            password: password(),
        };
        let api = api.clone();
        spawn(async move {
            match api.login(&request).await {
                Ok(_) => {
                    navigator.replace(Route::Home {});
                }
                Err(failure) => error.set(Some(login_message(&failure))),
            }
            loading.set(false);
        });
    };

    let body = match state() {
        LoginState::Checking => rsx! {
            LoadingState { label: "Checking the session".to_string() }
        },
        LoginState::Open => rsx! {
            h1 { class: "page-title", "No login configured" }
            p { class: "page-subtitle",
                "This console is open on the loopback address. Set a web password hash in the proxy-pool config to require a sign-in."
            }
            Link { class: "button button--primary login__submit", to: Route::Home {}, "Open the console" }
        },
        LoginState::Form => rsx! {
            h1 { class: "page-title", "Sign in" }
            p { class: "page-subtitle", "Use the web username and password from the proxy-pool config." }
            form { class: "form", onsubmit: submit,
                label { class: "field", r#for: "username",
                    span { class: "field__label", "Username" }
                    input {
                        id: "username",
                        class: "input",
                        r#type: "text",
                        autocomplete: "username",
                        required: true,
                        disabled: loading(),
                        value: username(),
                        oninput: move |event| username.set(event.value()),
                    }
                }
                label { class: "field", r#for: "password",
                    span { class: "field__label", "Password" }
                    input {
                        id: "password",
                        class: "input",
                        r#type: "password",
                        autocomplete: "current-password",
                        required: true,
                        disabled: loading(),
                        value: password(),
                        oninput: move |event| password.set(event.value()),
                    }
                }
                if let Some(message) = error() {
                    p { class: "field-error", role: "alert", "{message}" }
                }
                button {
                    r#type: "submit",
                    class: "button button--primary login__submit",
                    disabled: loading(),
                    if loading() { "Signing in..." } else { "Sign in" }
                }
            }
        },
    };

    rsx! {
        section { class: "login",
            div { class: "card login__card", {body} }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HttpMethod, RequestContext};

    #[test]
    fn login_errors_are_actionable() {
        let context = RequestContext::api(HttpMethod::Post, "/login");
        let wrong = ApiError::from_response(
            context.clone(),
            401,
            r#"{"error":"unauthorized","message":"authentication required"}"#,
        );
        assert!(login_message(&wrong).contains("username or password"));
        let limited = ApiError::from_response(
            context.clone(),
            429,
            r#"{"error":"rate_limited","message":"too many attempts; retry later"}"#,
        );
        assert!(login_message(&limited).contains("Wait a minute"));
        let other = ApiError::from_response(context, 500, "{}");
        assert!(login_message(&other).contains("500"));
    }
}
