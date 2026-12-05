//! The routed pages.

pub mod login;
pub mod pools;

pub use login::Login;
pub use pools::Pools;

use dioxus::prelude::*;

use crate::components::{EmptyState, PageHeader};

/// `/endpoints/:id`: one endpoint's detail.
#[component]
pub fn EndpointDetail(id: String) -> Element {
    rsx! {
        section { class: "page",
            PageHeader { title: "Endpoint", subtitle: Some(id) }
            EmptyState { message: "The endpoint detail view is not built yet." }
        }
    }
}

/// `/listeners`: proxy and web listeners.
#[component]
pub fn Listeners() -> Element {
    rsx! {
        section { class: "page",
            PageHeader { title: "Listeners" }
            EmptyState { message: "The listeners view is not built yet." }
        }
    }
}

/// `/bindings`: client to pool bindings.
#[component]
pub fn Bindings() -> Element {
    rsx! {
        section { class: "page",
            PageHeader { title: "Bindings" }
            EmptyState { message: "The bindings view is not built yet." }
        }
    }
}

/// `/settings`: version, binds, export and the theme.
#[component]
pub fn Settings() -> Element {
    rsx! {
        section { class: "page",
            PageHeader { title: "Settings" }
            EmptyState { message: "The settings view is not built yet." }
        }
    }
}
