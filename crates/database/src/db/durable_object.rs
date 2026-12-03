//! The SQLite connection that belongs to one Cloudflare Durable Object.

mod query;
mod row;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::FutureExt;
use wasm_bindgen::prelude::*;
use worker_sys::{DurableObjectStorage, SqlStorage};

use crate::config::database::{ConnectionConfig, Database, Source};
use crate::{Error, Result};

use super::callbacks::{self, Enclosing, Frame};
use super::{AnyQuery, Driver, Literal, sqlx};

pub use query::{Query, WriteResult};
pub use row::Row;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(extends = DurableObjectStorage)]
    type StorageTransaction;

    #[wasm_bindgen(method, structural, catch, js_name = transactionSync)]
    fn transaction_sync(
        this: &StorageTransaction,
        callback: &mut dyn FnMut() -> std::result::Result<(), JsValue>,
    ) -> std::result::Result<(), JsValue>;
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StorageError(String);

fn storage_error(error: JsValue) -> Error {
    let message = error
        .dyn_into::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .unwrap_or_else(|value| value.as_string().unwrap_or_else(|| format!("{value:?}")));
    sqlx::Error::Database(Box::new(StorageError(message))).into()
}

impl sqlx::error::DatabaseError for StorageError {
    fn message(&self) -> &str {
        &self.0
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        use sqlx::error::ErrorKind;

        // workerd exposes SQLite's constraint message and appends the SQLite result-code name.
        if self.0.starts_with("UNIQUE constraint failed") {
            ErrorKind::UniqueViolation
        } else if self.0.starts_with("FOREIGN KEY constraint failed") {
            ErrorKind::ForeignKeyViolation
        } else if self.0.starts_with("CHECK constraint failed") {
            ErrorKind::CheckViolation
        } else if self.0.starts_with("NOT NULL constraint failed") {
            ErrorKind::NotNullViolation
        } else {
            ErrorKind::Other
        }
    }
}

/// The database manager of one Durable Object instance.
#[derive(Clone, Debug)]
pub struct DatabaseManager(AnyConnection);

impl DatabaseManager {
    /// Bind the object's storage to the default connection in the application's configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection settings are invalid, the object has no SQLite
    /// storage, or a session initialization statement fails.
    pub fn from_durable_object(storage: &DurableObjectStorage, config: &Database) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let name = &config.default;
        let configuration = config
            .connections
            .get(name)
            .ok_or_else(|| Error::msg(format!("database connection `{name}` is not configured")))?;
        if !matches!(configuration.source, Source::DurableObject) {
            return Err(Error::msg(format!(
                "database connection `{name}` must use Durable Object storage"
            )));
        }
        if configuration.read.is_some() || configuration.write.is_some() {
            return Err(Error::msg(format!(
                "database connection `{name}` cannot use read or write endpoints with Durable Object storage"
            )));
        }
        super::validate_config(configuration)?;
        // A namespace created without new_sqlite_classes throws when the sql getter is read.
        let sql: SqlStorage = js_sys::Reflect::get(storage, &"sql".into())
            .map_err(storage_error)?
            .unchecked_into();
        if !configuration.init_sql.is_empty() {
            let host = storage.unchecked_ref::<StorageTransaction>();
            host.transaction_sync(&mut || {
                for statement in &configuration.init_sql {
                    let cursor = sql.exec(statement.as_str(), js_sys::Array::new())?;
                    cursor.raw().into_iter().try_for_each(|row| row.map(drop))?;
                }
                Ok(())
            })
            .map_err(storage_error)?;
        }
        Ok(Self(AnyConnection(Arc::new(Connection {
            storage: JsValue::clone(storage).unchecked_into(),
            sql,
            name: name.as_str().into(),
            config: configuration.clone(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }))))
    }

    /// Return the configured name of the object's database connection.
    pub fn default_connection_name(&self) -> String {
        self.0.name().to_owned()
    }

    /// Return this object's default connection.
    ///
    /// # Errors
    ///
    /// The storage binding is checked when the manager is created, so this always succeeds.
    pub fn default_connection(&self) -> Result<AnyConnection> {
        Ok(self.0.clone())
    }

    /// Return the connection registered under `name`.
    ///
    /// # Errors
    ///
    /// Returns an error when the application hasn't registered this connection name.
    pub fn connection(&self, name: &str) -> Result<AnyConnection> {
        if name != self.0.name() {
            return Err(Error::msg(format!("database connection `{name}` is not configured")));
        }
        self.default_connection()
    }
}

struct Connection {
    storage: DurableObjectStorage,
    sql: SqlStorage,
    name: Arc<str>,
    config: ConnectionConfig,
    id: u64,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The current object's SQLite connection.
#[derive(Debug, Clone)]
pub struct AnyConnection(Arc<Connection>);

impl AnyConnection {
    /// Return the name the application registered this connection under.
    pub fn name(&self) -> &str {
        &self.0.name
    }
    /// Return the connection's SQL dialect.
    pub const fn driver(&self) -> Driver {
        Driver::Sqlite
    }
    /// Return the connection's configuration.
    pub fn configuration(&self) -> &ConnectionConfig {
        &self.0.config
    }
    /// Return the database driver's name.
    pub const fn driver_name(&self) -> &'static str {
        "SQLite"
    }

    pub(crate) fn in_transaction(&self) -> bool {
        matches!(callbacks::enclosing(self.0.id), Enclosing::Joins(_))
    }

    /// Start a query that binds values to SQLite placeholders.
    #[track_caller]
    pub fn query(&self, sql: impl sqlx::SqlSafeStr) -> AnyQuery<'static> {
        Query::new(self.clone(), sql).into()
    }

    /// Escape a literal for a statement that cannot bind a parameter.
    ///
    /// # Errors
    ///
    /// Returns an error for an infinite float, NaN, or text containing a NUL character.
    pub fn escape<'a>(&self, value: impl Into<Literal<'a>>) -> Result<sqlx::SqlStr> {
        super::literal::escape(self.driver(), value.into())
    }

    /// Run queries inside a storage transaction. The closure may await database operations.
    /// If it suspends for external I/O, the storage transaction rolls back.
    ///
    /// # Errors
    ///
    /// Returns the callback's error when the transaction rolls back, or an error when the callback
    /// suspends, the database fails to commit, or an after-commit callback fails.
    pub async fn transaction<T, F>(&self, callback: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut AnyTransaction<'_>) -> Result<T>,
    {
        let parent = match callbacks::enclosing(self.0.id) {
            Enclosing::Joins(frame) => Some(frame),
            _ => None,
        };
        let level = parent
            .as_ref()
            .and_then(|frame| frame.handle::<usize>())
            .map_or(1, |level| level + 1);
        let frame = Frame::new(self.0.id, Box::new(level), parent.as_ref());
        if let Some(parent) = parent {
            parent.nest(Arc::clone(&frame));
        }
        let value = self.run_transaction(callback, &frame, level);
        match value {
            Ok(value) => {
                callbacks::run_committed(frame.commit(), None::<std::future::Pending<()>>).await?;
                Ok(value)
            }
            Err(error) => {
                frame.abort();
                Err(error)
            }
        }
    }

    fn run_transaction<T, F>(&self, callback: F, frame: &Arc<Frame>, level: usize) -> Result<T>
    where
        F: AsyncFnOnce(&mut AnyTransaction<'_>) -> Result<T>,
    {
        let mut tx = AnyTransaction {
            connection: self,
            level,
            frame,
        };
        let work = callbacks::scope(Arc::clone(frame), callback(&mut tx));
        let mut work = Some(work);
        let mut result = None;
        let host = self.0.storage.unchecked_ref::<StorageTransaction>();
        let status = host.transaction_sync(&mut || {
            let work = work.take().expect("transactionSync calls its closure once");
            let outcome = work.now_or_never().unwrap_or_else(|| {
                Err(Error::msg(
                    "a Durable Object database transaction cannot suspend for external I/O",
                ))
            });
            let failed = outcome.is_err();
            result = Some(outcome);
            if failed {
                Err("rolling back the Durable Object transaction".into())
            } else {
                Ok(())
            }
        });
        match result {
            Some(Err(error)) => Err(error),
            Some(Ok(value)) => status.map(|()| value).map_err(storage_error),
            None => Err(status
                .err()
                .map(storage_error)
                .unwrap_or_else(|| Error::msg("storage did not run the transaction"))),
        }
    }
}

/// A transaction on the object's SQLite connection.
#[derive(Debug)]
pub struct AnyTransaction<'a> {
    connection: &'a AnyConnection,
    level: usize,
    frame: &'a Arc<Frame>,
}

impl AnyTransaction<'_> {
    /// Start a query inside this transaction.
    #[track_caller]
    pub fn query(&mut self, sql: impl sqlx::SqlSafeStr) -> AnyQuery<'_> {
        Query::new(self.connection.clone(), sql).into()
    }
    /// Return the transaction's SQL dialect.
    pub const fn driver(&self) -> Driver {
        Driver::Sqlite
    }
    /// Return one for the outer transaction, or the current nested transaction level.
    pub const fn level(&self) -> usize {
        self.level
    }
    pub(crate) fn time_precision(&self) -> u8 {
        self.connection.configuration().time_precision
    }
    /// Run work after the outermost transaction commits.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction can no longer register callbacks.
    pub async fn after_commit<F, Fut>(&self, callback: F) -> Result<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        callbacks::register(Some(Arc::clone(self.frame)), callback).await
    }
}
