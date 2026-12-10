//! The SQLite connection that belongs to one Cloudflare Durable Object.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::FutureExt;
use wasm_bindgen::prelude::*;
use worker_sys::{DurableObjectStorage, SqlStorage};

use crate::config::database::{ConnectionConfig, Database, Source};
use crate::{Error, Result};

use super::callbacks::{self, Enclosing, Frame};
use super::{DatabaseError, Driver, ErrorKind, Query, ServerError, SqlSafeStr};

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

pub(super) fn storage_error(error: JsValue) -> Error {
    let message = error
        .dyn_into::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .unwrap_or_else(|value| value.as_string().unwrap_or_else(|| format!("{value:?}")));
    let kind = if message.starts_with("UNIQUE constraint failed") {
        ErrorKind::UniqueViolation
    } else if message.starts_with("FOREIGN KEY constraint failed") {
        ErrorKind::ForeignKeyViolation
    } else if message.starts_with("CHECK constraint failed") {
        ErrorKind::CheckViolation
    } else if message.starts_with("NOT NULL constraint failed") {
        ErrorKind::NotNullViolation
    } else {
        ErrorKind::Other
    };
    DatabaseError::Database(ServerError {
        message,
        kind,
        code: None,
        mysql_errno: None,
        constraint: None,
        routine: None,
    })
    .into()
}

/// The database manager of one Durable Object instance.
#[derive(Clone, Debug)]
pub struct DatabaseManager(Connection);

impl DatabaseManager {
    /// The connection URL for the SQLite storage attached to the current object.
    pub const STORAGE_URL: &'static str = "durable-object://storage";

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
        if !matches!(&configuration.source, Source::Url(url) if url == Self::STORAGE_URL) {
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
        Ok(Self(Connection(Arc::new(Storage {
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

    pub(crate) fn configured_default_connection_name(&self) -> String {
        self.default_connection_name()
    }

    /// Return this object's default connection.
    ///
    /// # Errors
    ///
    /// The storage binding is checked when the manager is created, so this always succeeds.
    pub fn default_connection(&self) -> Result<Connection> {
        Ok(self.0.clone())
    }

    /// Return the connection registered under `name`.
    ///
    /// # Errors
    ///
    /// Returns an error when the application hasn't registered this connection name.
    pub fn connection(&self, name: &str) -> Result<Connection> {
        if name != self.0.name() {
            return Err(Error::msg(format!("database connection `{name}` is not configured")));
        }
        self.default_connection()
    }
}

struct Storage {
    storage: DurableObjectStorage,
    sql: SqlStorage,
    name: Arc<str>,
    config: ConnectionConfig,
    id: u64,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The current object's SQLite connection.
#[derive(Debug, Clone)]
pub struct Connection(Arc<Storage>);

impl Connection {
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

    pub(super) fn sql(&self) -> &SqlStorage {
        &self.0.sql
    }

    pub(crate) fn in_transaction(&self) -> bool {
        matches!(callbacks::enclosing(self.0.id), Enclosing::Joins(_))
    }

    /// Start a query that binds values to SQLite placeholders.
    #[track_caller]
    pub fn query(&self, sql: impl SqlSafeStr) -> Query<'static> {
        Query::new(super::query::Source::new(self.clone()), sql)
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
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T>,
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
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T>,
    {
        let mut tx = Transaction {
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
pub struct Transaction<'a> {
    connection: &'a Connection,
    level: usize,
    frame: &'a Arc<Frame>,
}

impl Transaction<'_> {
    /// Start a query inside this transaction.
    #[track_caller]
    pub fn query(&mut self, sql: impl SqlSafeStr) -> Query<'_> {
        self.connection.query(sql)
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
