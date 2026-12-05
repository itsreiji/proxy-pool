//! The routed pages.

pub mod bindings;
pub mod endpoint_detail;
pub mod listeners;
pub mod login;
pub mod pools;
pub mod settings;

pub use bindings::Bindings;
pub use endpoint_detail::EndpointDetail;
pub use listeners::Listeners;
pub use login::Login;
pub use pools::Pools;
pub use settings::Settings;
