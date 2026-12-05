//! The proxy-pool web console.
//!
//! A Dioxus client-side app: the shell, the router and the pages live here,
//! and [`api::ApiClient`] is the one place that talks to the server.

pub mod api;
/// The `Routable` derive for a dynamic segment emits an unreachable arm in
/// dioxus-router 0.7.10; the allow is scoped to the router module.
#[allow(unreachable_code)]
pub mod app;
pub mod components;
pub mod dialogs;
pub mod pages;
