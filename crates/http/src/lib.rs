//! The HTTP layer of Laravel for Rust: requests and responses, routing, validation, sessions, views,
//! authentication, and file storage.
//!
//! This crate is internal. The `laravel-rust` package re-exports all of it, and applications depend
//! on that package instead. Like every crate in the framework, its library is named `laravel`, so
//! type names and compiler errors read `laravel::…`.

extern crate self as laravel;

#[cfg(not(target_arch = "wasm32"))]
pub mod auth;
#[cfg(not(target_arch = "wasm32"))]
pub mod broadcast;
#[cfg(not(target_arch = "wasm32"))]
pub mod cookie;
mod defaults;
pub mod errors;
pub mod head;
pub mod http;
#[cfg(feature = "inertia")]
pub mod inertia;
pub mod routing;
#[cfg(not(target_arch = "wasm32"))]
pub mod session;
#[cfg(not(target_arch = "wasm32"))]
pub mod storage;
pub mod url;
pub mod validation;
#[cfg(not(target_arch = "wasm32"))]
pub mod view;

pub use axum;
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub use laravel_cache::cache;
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub use laravel_cache::rate_limit;
#[doc(hidden)]
pub use laravel_core::*;
#[cfg(feature = "redis")]
#[doc(hidden)]
pub use laravel_redis::redis;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::view::view;
