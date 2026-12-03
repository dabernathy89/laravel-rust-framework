//! Application configuration shared by the native and Durable Object hosts.

use super::ApplicationBuilder;
use crate::config::{Config, Env};
use crate::container::Registrar;
use crate::errors::Errors;
use crate::http::MiddlewareConfig;
use crate::routing::Routing;

impl ApplicationBuilder {
    /// Read configuration from this environment alone, instead of the process's environment and
    /// `.env`.
    ///
    /// Use this in tests that need full control over the variables. To add variables instead, use
    /// [`with_env`](Self::with_env) or [`with_envs`](Self::with_envs).
    pub fn replace_env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// Set an environment variable on top of the variables the application reads.
    ///
    /// The value replaces any variable with the same name, as [`with_envs`](Self::with_envs) does:
    ///
    /// ```
    /// let app = laravel::Application::configure()
    ///     .for_testing(env!("CARGO_MANIFEST_DIR"))
    ///     .with_env("APP_NAME", "Bookings")
    ///     .create();
    ///
    /// assert_eq!(app.config().app.name, "Bookings");
    /// ```
    pub fn with_env(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.with_envs([(key, value)])
    }

    /// Set environment variables on top of the variables the application reads.
    ///
    /// Each value replaces any variable with the same name. The values apply to whichever
    /// environment the application reads, whether that's the one from
    /// [`for_testing`](Self::for_testing), the one from [`replace_env`](Self::replace_env), or the
    /// process's environment and `.env`. The order of the calls doesn't matter:
    ///
    /// ```
    /// use laravel::config::Env;
    ///
    /// let app = laravel::Application::configure()
    ///     .with_envs([("APP_DEBUG", "true")])
    ///     .replace_env(Env::from_iter([("APP_DEBUG", "false")]))
    ///     .create();
    ///
    /// assert!(app.config().app.debug);
    /// ```
    pub fn with_envs<K: Into<String>, V: Into<String>>(mut self, vars: impl IntoIterator<Item = (K, V)>) -> Self {
        self.env_vars
            .extend(vars.into_iter().map(|(key, value)| (key.into(), value.into())));
        self
    }

    /// Adjust the configuration read from the environment.
    ///
    /// The callbacks run after every service provider has set its config defaults and after the
    /// application's [`#[config::section]`](macro@crate::config::section) functions, so they can
    /// replace both. They run before providers register services.
    pub fn with_config(mut self, configure: impl FnOnce(&mut Config, &Env) + 'static) -> Self {
        self.config_files.push(Box::new(configure));
        self
    }

    /// Register the application's services, as a provider's `register` hook does.
    ///
    /// The callback runs after every service provider has registered its services, and after
    /// Laravel discovers the `app` crate's [`#[singleton]`](crate::container::singleton) and
    /// [`#[bind]`](crate::container::bind) services. Registering one of those types again replaces
    /// it. Register drivers here too, such as [cache drivers](crate::cache::Drivers) with
    /// `app.cache().extend(..)`.
    ///
    /// ```
    /// use laravel::Application;
    /// # pub struct Clock;
    /// # impl Clock { fn system() -> Self { Clock } }
    ///
    /// Application::configure()
    ///     .with_services(|app| {
    ///         app.instance(Clock::system());
    ///     })
    ///     # ;
    /// ```
    pub fn with_services(self, register: impl FnOnce(&mut Registrar) + 'static) -> Self {
        self.registration(|app, _| register(app))
    }

    /// Register the route files and the health check.
    ///
    /// The callback runs after every service provider has added its routes. It receives the final
    /// configuration, so it can decide which routes to add.
    pub fn with_routing(self, configure: impl FnOnce(&mut Routing, &Config) + 'static) -> Self {
        self.registration(|app, config| configure(app.routing(), config))
    }

    /// Configure global middleware and the `web` and `api` groups.
    ///
    /// The callback runs after every service provider has added its middleware, so it can remove
    /// middleware a provider added. It receives the final configuration, so it can decide which
    /// middleware to add.
    ///
    /// ```
    /// use laravel::Application;
    /// # use laravel::http::{Middleware, Next, Response};
    /// # struct Debugbar;
    /// # impl Middleware for Debugbar {
    /// #     async fn handle(&self, request: laravel::http::Request, next: Next) -> laravel::Result<Response> {
    /// #         Ok(next.run(request).await)
    /// #     }
    /// # }
    ///
    /// Application::configure()
    ///     .with_middleware(|middleware, config| {
    ///         if config.app.debug {
    ///             middleware.web(|web| {
    ///                 web.append(Debugbar);
    ///             });
    ///         }
    ///     })
    ///     # ;
    /// ```
    pub fn with_middleware(self, configure: impl FnOnce(&mut MiddlewareConfig, &Config) + 'static) -> Self {
        self.registration(|app, config| configure(app.middleware(), config))
    }

    /// Configure how errors are reported and rendered.
    ///
    /// The callback runs after every service provider's registrations and receives the final
    /// configuration. The statuses and renderers it sets replace a package's.
    pub fn with_errors(self, configure: impl FnOnce(&mut Errors, &Config) + 'static) -> Self {
        self.registration(|app, config| configure(app.errors(), config))
    }

    /// Register the application's migrations.
    ///
    /// The `migrate` commands run these migrations and every package's migrations, in name order.
    ///
    /// ```ignore
    /// laravel::db::migrations!(fn migrations = "database/migrations");
    /// laravel::Application::configure().with_migrations(migrations());
    /// ```
    #[cfg(any(feature = "database", all(target_arch = "wasm32", feature = "durable-object")))]
    pub fn with_migrations(self, migrations: crate::db::Migrations) -> Self {
        self.registration(|app, _| {
            app.migrations().add(migrations);
        })
    }

    pub(super) fn registration(mut self, register: impl FnOnce(&mut Registrar, &Config) + 'static) -> Self {
        self.registrations.push(Box::new(register));
        self
    }
}
