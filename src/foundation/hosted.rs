//! Run a Laravel application on a host that supplies SQLite storage and timers.

use std::sync::Arc;

use crate::container::Services;
use crate::context::{App, Context, InContext, Internals, RequestState};
use crate::crypt::Encrypter;
use crate::db::hosted::SqliteHost;
use crate::errors::{ErrorHandler, ResponseBoundary};
use crate::http::middleware::TrustProxies;
use crate::http::request::lazy_origin;
use crate::http::request_id::{self, RequestIdInternals as _};
use laravel_core::event::Dispatch;
use laravel_core::type_map::TypeMap;
use laravel_http::http::RequestId;

/// Supplies the host's asynchronous sleep function for HTTP request limits.
pub use laravel_http::http::middleware::Timer;

use laravel_http::routing::{assets::Assets, table};
use tokio::sync::OnceCell;
use tower::ServiceExt;

use crate::config::{Config, Env};
use crate::config::{ConfigInternals as _, EnvInternals as _};
use crate::container::Registrar;
use crate::db::{DatabaseManager, migrations::MigrationsInternals as _};
use crate::{Error, Result};

/// A host instance's routes, services and database.
#[derive(Debug)]
pub struct Application {
    router: axum::Router,
    shared: Arc<App>,
    migrations_run: OnceCell<usize>,
    proxies: TrustProxies,
}

impl Application {
    /// Run one request through Laravel's middleware, router, and exception handler.
    ///
    /// # Errors
    ///
    /// Returns an error if the application's migrations fail.
    pub async fn handle(&self, mut request: axum::extract::Request) -> Result<axum::response::Response> {
        // Concurrent first requests share this migration run. A failed run can be retried.
        self.migrations_run
            .get_or_try_init(|| Context::new(Arc::clone(&self.shared), None).scope(crate::db::migrate()))
            .await?;
        self.proxies.apply(&mut request);
        let id = RequestId::of(request.headers());
        let origin = lazy_origin(request.headers(), request.uri());
        let state = RequestState::new(&request, origin).with_id(id.as_header_value());
        let context = Context::new(Arc::clone(&self.shared), Some(state));
        let Ok(mut response) = context.clone().scope(self.router.clone().oneshot(request)).await;
        response
            .headers_mut()
            .entry(request_id::HEADER_NAME)
            .or_insert_with(|| id.into_header_value());
        Ok(response.map(|body| axum::body::Body::new(InContext::wrap(body, context, tracing::Span::none()))))
    }

    /// Build the application for one host instance. Register ordinary route files and
    /// migrations in the callback, using the consumer crate's name for service discovery.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid configuration, services, routes, or migrations.
    pub fn from_host(
        mut env: Env,
        crate_name: &str,
        database: impl SqliteHost,
        timer: Timer,
        register: impl FnOnce(&mut Registrar),
    ) -> Result<Self> {
        env.set_fallbacks([("DB_CONNECTION", "sqlite"), ("DATABASE_URL", DatabaseManager::HOST_URL)]);
        let mut config = Config::from_env(&env);
        config.discover(crate_name, &env);
        config.validate_env(&env)?;
        crate::hash::valid_rounds(config.hashing.rounds).map_err(Error::msg)?;
        let config = Arc::new(config);
        let mut registrar = Registrar::new(Arc::clone(&config));
        registrar.instance(DatabaseManager::from_sqlite_host(database, &config.database)?);
        registrar.discover(crate_name);
        register(&mut registrar);
        registrar.bind_builders();
        let migrations = std::mem::take(&mut registrar.migrations);
        migrations.validate().map_err(Error::msg)?;
        let migrations_run = OnceCell::new_with(migrations.by_name().is_empty().then_some(0));
        registrar.instance(migrations);
        if !registrar.services.conflicts.is_empty() {
            return Err(Error::msg(registrar.services.conflicts.join("\n")));
        }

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
        parts.insert(timer);
        parts.insert_shared(Arc::clone(&handler));
        parts.insert(laravel_http::head::HeadConfig::default());
        parts.insert_shared(assets);
        parts.insert(crate::model::Factories::default());
        // Listener registration is unavailable on this host. Model hooks still run before dispatch.
        parts.insert(Dispatch(|_, _, _, _, _| Box::pin(async { Ok(()) })));
        let shared = Arc::new_cyclic(|shared| App {
            services: Services::new(shared.clone(), Arc::clone(&config), registrar.services.bindings),
            encrypter: Encrypter::from_config(&config.app),
            config,
            reporter: Arc::clone(handler.reporter()),
            shutdown: Default::default(),
            clock: Default::default(),
            lottery_draws: crate::lottery::Draws::default(),
            host: laravel_core::foundation::Host::Server.into(),
            parts,
        });
        Ok(Application {
            router,
            shared,
            migrations_run,
            proxies: middleware.proxies,
        })
    }
}
