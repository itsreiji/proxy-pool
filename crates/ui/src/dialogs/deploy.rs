//! The Vercel deploy dialog: deploy the fetch relay and register it.
//!
//! The provider token is sent once with this request and is never stored in
//! the config or shown again; the result panel names the registered endpoint.

use dioxus::prelude::*;
use proxy_pool_core::api::{DeployVercelRequest, DeployVercelResponse};

use crate::{
    api::ApiClient,
    dialogs::{Dialog, Field, FieldError, error_id, field_error},
};

/// The deploy form's raw values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployForm {
    pub project: String,
    pub origins: String,
    pub endpoint_name: String,
    pub token: String,
}

fn origin_error(origin: &str) -> Option<String> {
    let Some(rest) = origin.strip_prefix("https://") else {
        return Some(format!("Origin '{origin}' must start with https://."));
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains('*')
        || rest.chars().any(char::is_whitespace)
    {
        return Some(format!(
            "Origin '{origin}' must be a bare HTTPS origin such as https://api.example."
        ));
    }
    None
}

pub fn validate_deploy(form: &DeployForm) -> Result<DeployVercelRequest, Vec<FieldError>> {
    let mut errors = Vec::new();
    let project = form.project.trim();
    if project.is_empty() {
        errors.push(FieldError::new("project", "A project name is required."));
    }
    let origins: Vec<String> = form
        .origins
        .split([',', '\n'])
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect();
    if origins.is_empty() {
        errors.push(FieldError::new(
            "origins",
            "At least one approved origin is required.",
        ));
    }
    for origin in &origins {
        if let Some(message) = origin_error(origin) {
            errors.push(FieldError::new("origins", message));
            break;
        }
    }
    let endpoint_name = form.endpoint_name.trim();
    let token = form.token.trim();
    if token.is_empty() {
        errors.push(FieldError::new(
            "token",
            "A Vercel provider token is required.",
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(DeployVercelRequest {
        project: project.to_string(),
        origins,
        endpoint_name: (!endpoint_name.is_empty()).then(|| endpoint_name.to_string()),
        token: token.to_string(),
    })
}

/// The deploy dialog. `on_deployed` reports the registered endpoint to the
/// page so it can refresh and show the restart banner.
#[component]
pub fn DeployDialog(on_close: EventHandler<()>, on_deployed: EventHandler<()>) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(DeployForm::default);
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut server_error = use_signal(|| None::<String>);
    let mut submitting = use_signal(|| false);
    let mut result = use_signal(|| None::<DeployVercelResponse>);

    let submit = {
        let api = api.clone();
        move |event: FormEvent| {
            event.prevent_default();
            if submitting() {
                return;
            }
            let body = match validate_deploy(&form()) {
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
            spawn(async move {
                let outcome = api
                    .post::<DeployVercelResponse, _>("/deploy/vercel", &body)
                    .await;
                submitting.set(false);
                match outcome {
                    Ok(response) => {
                        result.set(Some(response));
                        on_deployed.call(());
                    }
                    Err(error) => server_error.set(Some(error.to_string())),
                }
            });
        }
    };

    let current = form();
    let current_errors = errors();
    rsx! {
        Dialog { title: "Deploy relay".to_string(), on_close,
            if let Some(deployed) = result() {
                div { class: "deploy-result",
                    p { class: "deploy-result__title",
                        if deployed.updated { "Updated the registered relay." } else { "The relay is deployed and registered." }
                    }
                    dl { class: "deploy-result__list",
                        div { dt { "Endpoint" } dd { "{deployed.endpoint_name}" } }
                        div { dt { "URL" } dd { class: "mono", "{deployed.endpoint_url}" } }
                        div { dt { "Id" } dd { class: "mono", "{deployed.endpoint_id}" } }
                    }
                    p { class: "field__hint",
                        "The endpoint is registered as fetch-only. The provider token was used once and is not stored."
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
            } else {
                form { class: "form", onsubmit: submit,
                    Field {
                        label: "Vercel project",
                        html_for: "deploy-project",
                        hint: Some("An existing project name, or a new one the token may create.".into()),
                        error: field_error(&current_errors, "project").map(str::to_string),
                        input {
                            id: "deploy-project",
                            aria_describedby: error_id(&current_errors, "project", "deploy-project"),
                            class: "input",
                            r#type: "text",
                            required: true,
                            value: "{current.project}",
                            oninput: move |event| form.set(DeployForm { project: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Approved origins",
                        html_for: "deploy-origins",
                        hint: Some("One HTTPS origin per line or comma separated; these may call the relay.".into()),
                        error: field_error(&current_errors, "origins").map(str::to_string),
                        textarea {
                            id: "deploy-origins",
                            aria_describedby: error_id(&current_errors, "origins", "deploy-origins"),
                            class: "input",
                            rows: "2",
                            placeholder: "https://api.example",
                            value: "{current.origins}",
                            oninput: move |event| form.set(DeployForm { origins: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Endpoint name (optional)",
                        html_for: "deploy-name",
                        hint: Some("Blank uses the project name.".into()),
                        error: None,
                        input {
                            id: "deploy-name",
                            class: "input",
                            r#type: "text",
                            value: "{current.endpoint_name}",
                            oninput: move |event| form.set(DeployForm { endpoint_name: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Vercel token",
                        html_for: "deploy-token",
                        hint: Some("Used once for this deployment; it is not saved.".into()),
                        error: field_error(&current_errors, "token").map(str::to_string),
                        input {
                            id: "deploy-token",
                            aria_describedby: error_id(&current_errors, "token", "deploy-token"),
                            class: "input",
                            r#type: "password",
                            autocomplete: "off",
                            value: "{current.token}",
                            oninput: move |event| form.set(DeployForm { token: event.value(), ..form() }),
                        }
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
                            if submitting() { "Deploying..." } else { "Deploy relay" }
                        }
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
    fn a_deploy_requires_a_project_token_and_canonical_origin() {
        let form = DeployForm {
            project: "demo".into(),
            origins: "https://api.example/path".into(),
            token: "dummy-provider-token".into(),
            ..DeployForm::default()
        };
        let errors = validate_deploy(&form).expect_err("a path in an origin is rejected");
        assert!(
            errors.iter().any(|error| error.field == "origins"),
            "{errors:?}"
        );

        let form = DeployForm {
            origins: "https://api.example".into(),
            ..form
        };
        let request = validate_deploy(&form).expect("a valid deploy");
        assert_eq!(request.project, "demo");
        assert_eq!(request.origins, vec!["https://api.example"]);
        assert_eq!(request.endpoint_name, None);
    }
}
