//! The `/api` resource modules.
//!
//! Each module owns its routes; [`crate::app`] mounts them behind the session
//! guard.

pub mod bindings;
pub mod deploy;
pub mod endpoints;
pub mod observability;
pub mod overview;
pub mod pools;
pub mod route_test;
pub mod settings;
pub mod transfer;
