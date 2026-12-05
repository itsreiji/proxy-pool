//! Delete confirmations that state the consequence.

use dioxus::prelude::*;

use super::Dialog;

/// What a delete confirmation is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteTarget {
    Endpoint {
        id: String,
        name: String,
    },
    Pool {
        id: String,
        name: String,
        /// `None` while the bindings are loading or failed to load, so the
        /// confirmation does not claim that no client is bound.
        bound_clients: Option<Vec<String>>,
    },
    Binding {
        client: String,
    },
}

impl DeleteTarget {
    pub fn endpoint(id: String, name: String) -> Self {
        Self::Endpoint { id, name }
    }

    pub fn pool(id: String, name: String, bound_clients: Option<Vec<String>>) -> Self {
        Self::Pool {
            id,
            name,
            bound_clients,
        }
    }

    pub fn binding(client: String) -> Self {
        Self::Binding { client }
    }

    /// The noun used in the dialog title and on the confirm button.
    pub fn noun(&self) -> &'static str {
        match self {
            Self::Endpoint { .. } => "endpoint",
            Self::Pool { .. } => "pool",
            Self::Binding { .. } => "binding",
        }
    }

    /// The API path that deletes this target.
    pub fn path(&self) -> String {
        match self {
            Self::Endpoint { id, .. } => format!("/endpoints/{id}"),
            Self::Pool { id, .. } => format!("/pools/{id}"),
            Self::Binding { client } => format!("/bindings/{client}"),
        }
    }
}

/// The sentence a confirmation shows: what is deleted and what stops working.
pub fn delete_consequence(target: &DeleteTarget) -> String {
    match target {
        DeleteTarget::Endpoint { name, .. } => format!(
            "Delete endpoint '{name}'? It leaves the registry. The delete is refused while a pool still lists it, so remove it from its pools first."
        ),
        DeleteTarget::Pool {
            name,
            bound_clients: None,
            ..
        } => format!(
            "Delete pool '{name}'? The bindings are still loading, so the clients using it are unknown. The delete is refused while any binding points at it."
        ),
        DeleteTarget::Pool {
            name,
            bound_clients: Some(bound_clients),
            ..
        } if bound_clients.is_empty() => format!(
            "Delete pool '{name}'? No client is bound to it; its member endpoints stay registered."
        ),
        DeleteTarget::Pool {
            name,
            bound_clients: Some(bound_clients),
            ..
        } => format!(
            "Delete pool '{name}'? Bindings for {} still point at it, so the delete is refused until they are changed.",
            bound_clients.join(", ")
        ),
        DeleteTarget::Binding { client } if client == "*" => "Delete the binding for '*'? Requests with no exact binding have no pool to route to and become unbound."
            .to_string(),
        DeleteTarget::Binding { client } => format!(
            "Delete the binding for '{client}'? Its traffic falls back to the '*' binding, or is unbound when there is none."
        ),
    }
}

/// The confirmation frame; the page owns the request so the dialog stays
/// purely presentational.
#[component]
pub fn ConfirmDialog(
    target: DeleteTarget,
    busy: bool,
    error: Option<String>,
    on_confirm: EventHandler<()>,
    on_close: EventHandler<()>,
) -> Element {
    let consequence = delete_consequence(&target);
    let title = format!("Delete {}?", target.noun());
    rsx! {
        Dialog { title, on_close,
            p { class: "confirm__text", "{consequence}" }
            if let Some(error) = error {
                p { class: "field-error", role: "alert", "{error}" }
            }
            div { class: "dialog__footer",
                button {
                    r#type: "button",
                    class: "button",
                    onclick: move |_| on_close.call(()),
                    "Cancel"
                }
                button {
                    r#type: "button",
                    class: "button button--danger",
                    disabled: busy,
                    onclick: move |_| on_confirm.call(()),
                    if busy { "Deleting..." } else { "Delete {target.noun()}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_confirmation_names_the_consequence() {
        let pool = DeleteTarget::pool(
            "pool_0123456789abcdef".into(),
            "default".into(),
            Some(vec!["*".into(), "http".into()]),
        );
        let message = delete_consequence(&pool);
        assert!(message.contains("default"), "the pool is named: {message}");
        assert!(
            message.contains("refused"),
            "the consequence is named: {message}"
        );
        assert!(
            message.contains('*') && message.contains("http"),
            "the bound clients are named: {message}"
        );
        assert_eq!(pool.path(), "/pools/pool_0123456789abcdef");

        let endpoint = DeleteTarget::endpoint("ep_0123456789abcdef".into(), "primary".into());
        let message = delete_consequence(&endpoint);
        assert!(message.contains("primary"), "{message}");
        assert!(
            message.contains("pool") && message.contains("registry"),
            "the pools that use it are named: {message}"
        );

        let binding = DeleteTarget::binding("http".into());
        let message = delete_consequence(&binding);
        assert!(message.contains("http"), "{message}");
        assert!(
            message.contains("fall back") || message.contains("unbound"),
            "the routing consequence is named: {message}"
        );
        assert_eq!(binding.path(), "/bindings/http");

        let unbound = DeleteTarget::pool("pool_a".into(), "spare".into(), Some(Vec::new()));
        assert!(
            delete_consequence(&unbound).contains("No client is bound"),
            "an unbound pool says so instead of inventing a client"
        );

        let unknown = DeleteTarget::pool("pool_a".into(), "spare".into(), None);
        let message = delete_consequence(&unknown);
        assert!(
            message.contains("still loading") && !message.contains("No client is bound"),
            "a loading binding list never claims that nothing is bound: {message}"
        );

        let wildcard = DeleteTarget::binding("*".into());
        let message = delete_consequence(&wildcard);
        assert!(
            message.contains("unbound") && !message.contains("falls back"),
            "deleting the '*' binding makes traffic unbound, it does not fall back to itself: {message}"
        );

        let exact = DeleteTarget::binding("http".into());
        assert!(
            delete_consequence(&exact).contains("falls back"),
            "an exact binding falls back to '*'"
        );
    }
}
