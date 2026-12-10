//! Execute the framework's query operations through the object's synchronous SQLite cursor.

use std::marker::PhantomData;
use std::sync::Arc;

use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt as _, TryStreamExt as _};
use js_sys::{Array, ArrayBuffer, Number, Uint8Array};
use wasm_bindgen::{JsCast as _, JsValue};
use worker_sys::SqlStorageCursor;

use super::{Query, QueryOp, QueryOutput, QueryResult, QueryState, ReadyQuery};
use crate::db::driver::sqlite_row::{SqliteCell, SqliteRow};
use crate::db::driver::{DriverResult, DriverRow, LastInsertId};
use crate::db::durable_object::storage_error;
use crate::db::temporal::sqlite;
use crate::db::{Connection, Driver, Row, Value};
use crate::error::ErrorInternals as _;
use crate::{Error, Result};

pub(in crate::db) struct Source<'c>(Connection, PhantomData<&'c mut ()>);

impl Source<'_> {
    pub(in crate::db) fn new(connection: Connection) -> Self {
        Self(connection, PhantomData)
    }

    pub(super) fn driver(&self) -> Driver {
        self.0.driver()
    }
    pub(super) fn name(&self) -> &str {
        self.0.name()
    }
}

impl<'c> Query<'c> {
    fn ready(self) -> Result<ReadyQuery<'c>> {
        match self.0 {
            QueryState::Ready(query) => Ok(*query),
            QueryState::Failed(error) => Err(error),
        }
    }

    pub(super) async fn run_op(self, op: QueryOp) -> Result<QueryOutput> {
        let ready = self.ready()?;
        let location = ready.location;
        ready.execute_durable(&op).map_err(|error| error.returned_at(location))
    }

    /// Read the object's SQLite cursor as the caller polls it.
    pub fn cursor(self) -> BoxStream<'c, Result<Row>> {
        stream::once(async move {
            let mut ready = self.ready()?;
            let cursor = ready
                .storage_cursor()
                .map_err(|error| error.returned_at(ready.location))?;
            Ok::<_, Error>(stream::iter(rows(&cursor)?))
        })
        .try_flatten()
        .boxed()
    }
}

impl ReadyQuery<'_> {
    fn storage_cursor(&mut self) -> Result<SqlStorageCursor> {
        let connection = &self.source.0;
        let _span = super::span(connection.driver(), self.sql.as_str()).entered();
        let params = std::mem::take(self.params.as_mut().map_err(|error| Error::msg(error.clone()))?);
        let bindings = Array::new();
        for param in params {
            bindings.push(&bind(param, connection.configuration().time_precision)?);
        }
        connection
            .sql()
            .exec(self.sql.as_str(), bindings)
            .map_err(storage_error)
    }

    fn execute_durable(mut self, op: &QueryOp) -> Result<QueryOutput> {
        let cursor = self.storage_cursor()?;
        match op {
            QueryOp::Select => Ok(QueryOutput::Rows(rows(&cursor)?.collect::<Result<_>>()?)),
            QueryOp::SelectOne => Ok(QueryOutput::Row(rows(&cursor)?.next().transpose()?)),
            QueryOp::ColumnNames => Ok(QueryOutput::ColumnNames(columns(&cursor)?)),
            QueryOp::Statement | QueryOp::Unprepared | QueryOp::Update => {
                cursor
                    .raw()
                    .into_iter()
                    .try_for_each(|row| row.map(drop).map_err(storage_error))?;
                // rowsWritten includes index entries. SQLite reports the actual affected rows.
                let metadata = self
                    .source
                    .0
                    .sql()
                    .exec("SELECT changes(), last_insert_rowid()", Array::new())
                    .map_err(storage_error)?;
                let row = rows(&metadata)?
                    .next()
                    .transpose()?
                    .ok_or_else(|| Error::msg("SQLite did not return write metadata"))?;
                let result = QueryResult(DriverResult {
                    rows_affected: row.try_get(0)?,
                    last_insert_id: Some(LastInsertId::Signed(row.try_get(1)?)),
                });
                Ok(match op {
                    QueryOp::Update => QueryOutput::Affected(result.rows_affected()),
                    _ => QueryOutput::Result(result),
                })
            }
            QueryOp::Returning { limit, .. } => {
                let mut collected = Vec::new();
                for row in rows(&cursor)? {
                    let row = row?;
                    if collected.len() < *limit {
                        collected.push(row);
                    }
                }
                Ok(QueryOutput::Returning { rows: collected })
            }
        }
    }
}

fn columns(cursor: &SqlStorageCursor) -> Result<Vec<String>> {
    cursor
        .column_names()
        .iter()
        .map(|name| {
            name.as_string()
                .ok_or_else(|| Error::msg("SQLite returned an invalid column name"))
        })
        .collect()
}

fn rows(cursor: &SqlStorageCursor) -> Result<impl Iterator<Item = Result<Row>> + use<>> {
    let columns: Arc<[String]> = columns(cursor)?.into();
    Ok(cursor.raw().into_iter().map(move |row| {
        let array = row
            .map_err(storage_error)?
            .dyn_into::<Array>()
            .map_err(|_| Error::msg("SQLite did not return a row"))?;
        let values = array.iter().map(|value| cell(&value)).collect::<Result<_>>()?;
        Ok(Row(DriverRow::Sqlite(SqliteRow {
            columns: Arc::clone(&columns),
            values,
        })))
    }))
}

fn cell(value: &JsValue) -> Result<SqliteCell> {
    if value.is_null() {
        return Ok(SqliteCell::Null);
    }
    if let Some(n) = value.as_f64() {
        if n.fract() == 0.0 && n.abs() <= Number::MAX_SAFE_INTEGER {
            return Ok(SqliteCell::Integer(n as i64));
        }
        return Ok(SqliteCell::Real(n));
    }
    if let Some(text) = value.as_string() {
        return Ok(SqliteCell::Text(text));
    }
    if value.is_instance_of::<ArrayBuffer>() || value.is_instance_of::<Uint8Array>() {
        return Ok(SqliteCell::Blob(Uint8Array::new(value).to_vec()));
    }
    Err(Error::msg("unrecognized SQLite result type"))
}

fn bind(value: Value<'_>, precision: u8) -> Result<JsValue> {
    // Binding an integer as a JS number must never silently round it.
    fn integer(value: i64) -> Result<JsValue> {
        if value.unsigned_abs() > Number::MAX_SAFE_INTEGER as u64 {
            return Err(Error::msg(
                "integer exceeds the exact range of the Durable Object SQLite API",
            ));
        }
        Ok((value as f64).into())
    }
    let bound = match value {
        Value::Boolean(v) => v.map(|v| i32::from(v).into()),
        Value::SmallInteger(v) => v.map(Into::into),
        Value::Integer(v) => v.map(Into::into),
        Value::BigInteger(v) => v.map(integer).transpose()?,
        Value::UnsignedInteger(v) => v.map(|v| integer(i64::try_from(v)?)).transpose()?,
        Value::Real(v) => v.map(Into::into),
        Value::Double(v) => v.map(Into::into),
        Value::Text(v) => v.map(|v| JsValue::from_str(&v)),
        Value::Binary(v) => v.map(|v| Uint8Array::from(v.as_ref()).buffer().into()),
        Value::Date(v) => v.map(|v| sqlite::date(v).into()),
        Value::Time(v) => v.map(|v| sqlite::time(v, precision).into()),
        Value::DateTime(v) => v.map(|v| sqlite::datetime(v, precision).into()),
        Value::Timestamp(v) => v.map(|v| sqlite::timestamp(v, precision).into()),
        Value::Decimal(v) => v.map(|v| v.to_string().into()),
        Value::Json(None) => None,
        Value::Json(Some(value)) => Some(Value::Json(Some(value)).to_json_string()?.into()),
        Value::Uuid(v) => v.map(|v| v.to_string().into()),
        Value::Ulid(v) => v.map(|v| v.to_string().into()),
        Value::Vector(v) => v.map(|v| {
            let bytes: Vec<_> = v.iter().flat_map(|v| v.to_le_bytes()).collect();
            Uint8Array::from(bytes.as_slice()).buffer().into()
        }),
    };
    Ok(bound.unwrap_or(JsValue::NULL))
}
