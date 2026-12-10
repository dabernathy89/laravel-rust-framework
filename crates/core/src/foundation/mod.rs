//! The parts of the application that the core needs: Laravel Cloud's socket, shutdown, the
//! process's host, and the tracing targets.

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod cloud;
mod hosting;
pub mod shutdown;
pub mod telemetry;

pub use self::hosting::Host;
