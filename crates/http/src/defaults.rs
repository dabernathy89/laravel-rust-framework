//! The defaults every application starts with: the middleware in the global, `web`, and `api` groups, and the
//! renderers for errors that the framework raises. This module assembles them because they draw on every subsystem.

#[cfg(not(target_arch = "wasm32"))]
use crate::cookie::EncryptCookies;
use crate::errors::Errors;
use crate::http::middleware::{
    ConvertEmptyStringsToNull, HandleCors, SecurityHeaders, SpoofMethods, TrimStrings, TrustHosts, TrustProxies,
};
use crate::http::{MiddlewareConfig, MiddlewareGroup};
#[cfg(not(target_arch = "wasm32"))]
use crate::session::{PreventRequestForgery, StartSession};

impl Default for MiddlewareConfig {
    fn default() -> Self {
        Self {
            global: MiddlewareGroup::new()
                .with(SecurityHeaders)
                .with(TrustHosts::default())
                .with(HandleCors::default())
                .with(SpoofMethods)
                .with(TrimStrings::default())
                .with(ConvertEmptyStringsToNull::default()),
            #[cfg(target_arch = "wasm32")]
            web: MiddlewareGroup::new(),
            #[cfg(not(target_arch = "wasm32"))]
            web: MiddlewareGroup::new()
                .with(EncryptCookies::default())
                .with(StartSession)
                .with(PreventRequestForgery::default()),
            api: MiddlewareGroup::new(),
            proxies: TrustProxies::default(),
        }
    }
}

impl Default for Errors {
    fn default() -> Self {
        let mut errors = Self::bare();
        #[cfg(not(target_arch = "wasm32"))]
        {
            errors.respond(|mut response, error, _request| {
                if let Some(limited) = error.downcast_ref::<crate::rate_limit::TooManyAttempts>() {
                    crate::errors::append_missing(&limited.headers(), response.headers_mut(), &[]);
                }
                response
            });
            errors.render_any(crate::auth::redirect_guest);
        }
        errors.render_any(crate::validation::invalid_input::render);
        errors
    }
}
