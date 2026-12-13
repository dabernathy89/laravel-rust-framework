//! A SQLite database whose lifetime and transaction boundaries belong to the host.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::FutureExt;

use crate::config::database::{ConnectionConfig, Database, Source};
use crate::{Error, Result};

use super::callbacks::{self, Enclosing, Frame};
use super::diagnostics::Diagnostics;
pub use super::driver::sqlite::SqliteCell;
use super::{DatabaseError, Driver, ErrorKind, Query, ServerError, SqlSafeStr};

/// The host returns positional values to preserve duplicate column names.
#[derive(Default, Debug)]
pub struct SqliteOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqliteCell>>,
    pub rows_affected: u64,
    pub last_insert_id: Option<i64>,
}

/// Execute statements on one connection. A transaction must invoke its callback
/// exactly once, roll back on error, and report commit failures.
pub trait SqliteHost: Send + Sync + 'static {
    /// Return all rows in column order. If requested, also read SQLite's change count
    /// and last insert ID before another statement can run.
    fn execute(
        &self,
        sql: &str,
        params: &[SqliteCell],
        write_metadata: bool,
    ) -> std::result::Result<SqliteOutput, DatabaseError>;
    /// Run the work synchronously on the same database, including nested calls.
    fn transaction(&self, work: &mut dyn FnMut() -> Result<()>) -> Result<()>;
}

impl DatabaseError {
    pub fn sqlite(message: String, kind: ErrorKind) -> Self {
        Self::Database(ServerError {
            message,
            kind,
            code: None,
            mysql_errno: None,
            constraint: None,
            routine: None,
        })
    }
}

pub(super) struct Entry {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) driver: Driver,
    pub(super) config: ConnectionConfig,
    pub(super) host: Box<dyn SqliteHost>,
    pub(super) diagnostics: Arc<Diagnostics>,
    pub(super) global_diagnostics: Arc<Diagnostics>,
}

#[derive(Clone)]
pub struct Connection {
    pub(super) entry: Arc<Entry>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

pub struct DatabaseManager {
    pub(super) diagnostics: Arc<Diagnostics>,
    connection: Connection,
}

impl std::fmt::Debug for DatabaseManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseManager")
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

impl DatabaseManager {
    /// Select the database supplied by the current host.
    pub const HOST_URL: &'static str = "sqlite://host";

    /// Register the host as the sole connection for this application.
    pub fn from_sqlite_host(host: impl SqliteHost, config: &Database) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let name = &config.default;
        let configuration = config
            .connections
            .get(name)
            .ok_or_else(|| Error::msg("missing default database"))?;
        if config.connections.len() != 1 || !matches!(&configuration.source, Source::Url(url) if url == Self::HOST_URL)
        {
            return Err(Error::msg("hosted SQLite requires one connection using sqlite://host"));
        }
        if configuration.read.is_some() || configuration.write.is_some() {
            return Err(Error::msg("a hosted database has no read or write endpoints"));
        }
        super::validate_config(configuration)?;
        if !configuration.init_sql.is_empty() {
            host.transaction(&mut || {
                for stmt in &configuration.init_sql {
                    host.execute(stmt.as_str(), &[], false)?;
                }
                Ok(())
            })?;
        }
        let diagnostics = Arc::default();
        let entry = Arc::new(Entry {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            name: name.clone(),
            driver: Driver::Sqlite,
            config: configuration.clone(),
            host: Box::new(host),
            diagnostics: Arc::default(),
            global_diagnostics: Arc::clone(&diagnostics),
        });
        Ok(Self {
            diagnostics,
            connection: Connection { entry },
        })
    }

    pub fn default_connection_name(&self) -> String {
        self.connection.name().to_owned()
    }

    pub(crate) fn configured_default_connection_name(&self) -> String {
        self.default_connection_name()
    }

    pub fn default_connection(&self) -> Result<Connection> {
        Ok(self.connection.clone())
    }

    pub fn connection(&self, name: &str) -> Result<Connection> {
        if name != self.connection.name() {
            return Err(Error::msg(format!("database connection {name} is not configured")));
        }
        self.default_connection()
    }
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    pub fn driver(&self) -> Driver {
        self.entry.driver
    }

    pub fn configuration(&self) -> &ConnectionConfig {
        &self.entry.config
    }

    pub fn driver_name(&self) -> &'static str {
        self.driver().name()
    }

    /// Whether the current scope is running a transaction on this connection.
    pub fn in_transaction(&self) -> bool {
        matches!(callbacks::enclosing(self.entry.id), Enclosing::Joins(_))
    }

    #[track_caller]
    pub fn query(&self, sql: impl SqlSafeStr) -> Query<'static> {
        Query::new(super::query::Source::Connection(self.clone()), sql)
    }

    pub async fn transaction<T, F>(&self, callback: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T>,
    {
        let parent = match callbacks::enclosing(self.entry.id) {
            Enclosing::Joins(frame) => Some(frame),
            Enclosing::OtherTask => return Err(Error::msg("cannot join another task's transaction")),
            _ => None,
        };
        let level = parent
            .as_ref()
            .and_then(|frame| frame.handle::<usize>())
            .map_or(1, |level| level + 1);
        self.entry.before_transaction(level - 1)?;
        let frame = Frame::new(self.entry.id, Box::new(level), parent.as_ref());
        if let Some(parent) = parent {
            parent.nest(Arc::clone(&frame));
        }
        let mut value = None;
        let status = {
            let mut tx = Transaction {
                connection: self,
                level,
                frame: &frame,
            };
            let mut work = Some(callbacks::scope(Arc::clone(&frame), callback(&mut tx)));
            self.entry.host.transaction(&mut || {
                let future = work.take().ok_or_else(|| Error::msg("transaction invoked twice"))?;
                value = Some(
                    future
                        .now_or_never()
                        .ok_or_else(|| Error::msg("hosted SQLite transactions cannot suspend"))??,
                );
                Ok(())
            })
        };
        if let Err(error) = status {
            frame.abort();
            return Err(error);
        }
        callbacks::run_committed(frame.commit(), None::<std::future::Pending<()>>).await?;
        value.ok_or_else(|| Error::msg("host did not run the transaction"))
    }
}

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
        Query::new(
            super::query::Source::Transaction {
                entry: Arc::clone(&self.connection.entry),
                joined: false,
                parent: std::marker::PhantomData,
            },
            sql,
        )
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
