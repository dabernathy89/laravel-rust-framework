//! Build an application for one SQLite-backed Cloudflare Durable Object.

#[path = "builder.rs"]
mod builder;

use std::sync::Arc;

use laravel_core::container::Services;
use laravel_core::context::{App, Context, InContext, Internals, RequestState};
use laravel_core::crypt::Encrypter;
use laravel_core::event::Dispatch;
use laravel_core::type_map::TypeMap;
use laravel_http::errors::{ErrorHandler, ResponseBoundary};
use laravel_http::http::RequestId;
use laravel_http::http::middleware::TrustProxies;
use laravel_http::http::request::lazy_origin;
use laravel_http::http::request_id::{self, RequestIdInternals as _};
use laravel_http::routing::{assets::Assets, table};
use tokio::sync::OnceCell;
use tower::ServiceExt;

use crate::config::{Config, Env};
use crate::container::Registrar;
use crate::db::{
    DatabaseManager, Migrations,
    migrations::{MigrationsInternals as _, Migrator},
};
use crate::{Error, Result};
use laravel_core::config::{ConfigInternals as _, EnvInternals as _};

/// An application's routes and services, scoped to one Durable Object instance.
#[derive(Debug)]
pub struct Application {
    router: axum::Router,
    shared: Arc<App>,
    migrations: Migrations,
    booted: OnceCell<()>,
    proxies: TrustProxies,
}

impl Application {
    /// Start configuring the application.
    pub fn configure() -> ApplicationBuilder {
        ApplicationBuilder::default()
    }

    /// Run this object's pending migrations before serving its first request.
    ///
    /// # Errors
    ///
    /// Returns the migration error. A later call can retry a failed boot.
    pub async fn boot(&self) -> Result<()> {
        self.booted
            .get_or_try_init(|| {
                Context::new(Arc::clone(&self.shared), None).scope(async {
                    if !self.migrations.by_name().is_empty() {
                        Migrator {
                            connection: crate::db::default_connection()?,
                            migrations: &self.migrations,
                        }
                        .migrate(|_| {})
                        .await?;
                    }
                    Ok::<(), Error>(())
                })
            })
            .await?;
        Ok(())
    }

    /// Run an RPC method or other object event in the application's database and service context.
    ///
    /// # Panics
    ///
    /// Panics if booting fails. Call [`Self::boot`] first to handle that error.
    pub async fn scope<T>(&self, callback: impl AsyncFnOnce() -> T) -> T {
        if let Err(error) = self.boot().await {
            panic!("the application failed to boot: {error:#}");
        }
        Context::new(Arc::clone(&self.shared), None).scope(callback()).await
    }

    /// Dispatch the object's fetch event through the application's router.
    ///
    /// # Errors
    ///
    /// Returns a Worker error if booting or converting the request or response fails.
    pub async fn fetch(&self, request: worker::Request) -> worker::Result<worker::Response> {
        self.boot()
            .await
            .map_err(|error| worker::Error::from(error.to_string()))?;
        let mut request = worker::HttpRequest::try_from(request)?.map(axum::body::Body::new);
        // A stub forwards the public Fetch URL, while Host can name the connection to the object.
        if let Some(authority) = request.uri().authority() {
            let host = http::HeaderValue::from_str(authority.as_str())?;
            request.headers_mut().insert(http::header::HOST, host);
        }
        self.proxies.apply(&mut request);
        let id = RequestId::of(request.headers());
        let origin = lazy_origin(request.headers(), request.uri());
        let state = RequestState::new(&request, origin).with_id(id.as_header_value());
        let context = Context::new(Arc::clone(&self.shared), Some(state));
        let mut response = context.clone().scope(self.router.clone().oneshot(request)).await?;
        response
            .headers_mut()
            .entry(request_id::HEADER_NAME)
            .or_insert_with(|| id.into_header_value());
        response
            .map(|body| InContext::wrap(body, context, tracing::Span::none()))
            .try_into()
    }
}

type Registration = Box<dyn FnOnce(&mut Registrar, &Config)>;
type ConfigFile = Box<dyn FnOnce(&mut Config, &Env)>;

/// The route files, middleware, environment, and migrations used to boot the object.
#[must_use = "an application builder does nothing until it is built"]
#[derive(Default)]
pub struct ApplicationBuilder {
    env: Option<Env>,
    env_vars: Vec<(String, String)>,
    config_files: Vec<ConfigFile>,
    registrations: Vec<Registration>,
}

impl std::fmt::Debug for ApplicationBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ApplicationBuilder").finish_non_exhaustive()
    }
}

impl ApplicationBuilder {
    /// Bind the object's storage as the default connection. String-valued Worker bindings
    /// supply the application's environment unless it was set with [`Self::replace_env`].
    ///
    /// # Errors
    ///
    /// Returns an error if the environment, routes, migrations or storage are invalid.
    pub fn into_durable_object(self, state: &worker::State, env: &worker::Env) -> Result<Application> {
        let mut env = self.env.unwrap_or_else(|| {
            use worker::js_sys::{Array, Object};
            use worker::wasm_bindgen::JsCast as _;

            Object::entries(env.unchecked_ref())
                .iter()
                .filter_map(|entry| {
                    let pair: Array = entry.unchecked_into();
                    Some((pair.get(0).as_string()?, pair.get(1).as_string()?))
                })
                .collect()
        });
        env.set(self.env_vars);
        let mut config = Config::from_env(&env);
        config.discover("app", &env);
        for configure in self.config_files {
            configure(&mut config, &env);
        }
        config.validate_env(&env)?;
        let config = Arc::new(config);
        let mut registrar = Registrar::new(Arc::clone(&config));
        registrar.instance(DatabaseManager::from_durable_object(
            state.storage().as_raw(),
            &config.database,
        )?);
        registrar.discover("app");
        for register in self.registrations {
            register(&mut registrar, &config);
        }
        if !registrar.services.conflicts.is_empty() {
            return Err(Error::msg(registrar.services.conflicts.join("\n")));
        }
        registrar.migrations.validate().map_err(Error::msg)?;
        let mut routing = registrar.routing;
        let middleware = registrar.middleware;
        let assets = Arc::new(Assets::new(std::mem::take(&mut routing.assets), config.app.debug));
        let health = routing.health.take();
        let handler = Arc::new(ErrorHandler::new(registrar.errors, &config));
        let boundary = ResponseBoundary::new(Arc::clone(&handler));
        let (mut router, table) = table::compile(
            routing.collect(),
            health.as_deref(),
            &middleware,
            &table::Serving {
                boundary: boundary.clone(),
                leaf_boundary: boundary.for_leaf(),
                unmatched: |request| Box::pin(async { Err(request) }),
            },
            &config.app.public_path(""),
            &assets,
        )
        .map_err(|errors| Error::msg(errors.join("\n")))?;
        router = middleware
            .global
            .apply_to_router(router)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .layer(boundary);
        if let Some(path) = health {
            router = router.route(&path, axum::routing::get(|| async { crate::http::StatusCode::OK }));
        }

        let mut parts = TypeMap::default();
        parts.insert(table);
        parts.insert_shared(Arc::clone(&handler));
        parts.insert(laravel_http::head::HeadConfig::default());
        parts.insert_shared(assets);
        parts.insert(laravel_database::model::Factories::default());
        parts.insert(Dispatch(|_, _, _, _| Box::pin(async { Ok(()) })));
        let shared = Arc::new_cyclic(|shared| App {
            services: Services::new(shared.clone(), Arc::clone(&config), registrar.services.bindings),
            encrypter: Encrypter::from_config(&config.app),
            config,
            reporter: Arc::clone(handler.reporter()),
            shutdown: Default::default(),
            clock: Default::default(),
            lottery_draws: Default::default(),
            host: laravel_core::foundation::Host::Server.into(),
            parts,
        });
        Ok(Application {
            router,
            shared,
            migrations: registrar.migrations,
            booted: OnceCell::new(),
            proxies: middleware.proxies,
        })
    }
}
