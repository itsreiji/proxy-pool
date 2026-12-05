//! The `/api` resource modules.
//!
//! Each module owns its routes; [`crate::app`] mounts them behind the session
//! guard.

pub mod bindings;
pub mod deploy;
pub mod endpoints;
pub mod overview;
pub mod pools;
pub mod settings;
pub mod transfer;
