use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt, TryStreamExt};
use js_sys::{Array, Number, Uint8Array};
use wasm_bindgen::JsValue;
use worker_sys::SqlStorageCursor;

use super::row::{Column, Row};
use super::{AnyConnection, storage_error};
use crate::db::neutral::temporal::sqlite;
use crate::db::{AnyQuery, AnyQueryResult, FromRow, Value, sqlx};
use crate::{Error, Result};

/// A query against the object's SQLite storage.
#[derive(Debug)]
pub struct Query<'c> {
    connection: AnyConnection,
    sql: sqlx::SqlStr,
    bindings: Result<Array>,
    location: &'static Location<'static>,
    borrow: PhantomData<&'c mut ()>,
}

impl<'c> From<Query<'c>> for AnyQuery<'c> {
    fn from(query: Query<'c>) -> Self {
        Self::DurableObject(query)
    }
}

/// SQLite completion metadata.
#[derive(Debug)]
pub struct WriteResult {
    affected: u64,
    pub(crate) last_insert_id: Option<i64>,
}
impl WriteResult {
    pub(crate) fn rows_affected(&self) -> u64 {
        self.affected
    }
}
impl From<WriteResult> for AnyQueryResult {
    fn from(result: WriteResult) -> Self {
        Self::DurableObject(result)
    }
}

impl<'c> Query<'c> {
    #[track_caller]
    pub(super) fn new(connection: AnyConnection, sql: impl sqlx::SqlSafeStr) -> Self {
        Self {
            connection,
            sql: sql.into_sql_str(),
            bindings: Ok(Array::new()),
            location: Location::caller(),
            borrow: PhantomData,
        }
    }
    pub(crate) fn bind(mut self, value: Value<'_>) -> Self {
        if let Ok(bindings) = &self.bindings {
            match bind(value, self.connection.configuration().time_precision) {
                Ok(value) => {
                    bindings.push(&value);
                }
                Err(error) => self.bindings = Err(error),
            }
        }
        self
    }
    pub(crate) fn bind_visible(self, value: Value<'_>) -> Self {
        self.bind(value)
    }
    pub(crate) fn __bind_template(self, sql: &mut String, value: Value<'_>) -> Self {
        sql.push('?');
        self.bind(value)
    }
    pub(crate) fn __finish_template(mut self, sql: impl sqlx::SqlSafeStr, empty_list: bool) -> Self {
        self.sql = sql.into_sql_str();
        if empty_list {
            self.bindings = Err(Error::msg("SQL expansion requires at least one value or row"));
        }
        self
    }
    pub(crate) fn location(&self) -> &'static Location<'static> {
        self.location
    }
    pub(crate) fn at(mut self, location: &'static Location<'static>) -> Self {
        self.location = location;
        self
    }
    pub(crate) fn connection_name(&self) -> Arc<str> {
        Arc::clone(&self.connection.0.name)
    }
    pub(crate) fn use_write_connection(self) -> Self {
        self
    }
    pub(crate) fn retry_on_lost_connection(self) -> Self {
        self
    }

    fn execute(self) -> Result<SqlStorageCursor> {
        self.connection
            .0
            .sql
            .exec(self.sql.as_str(), self.bindings?)
            .map_err(|error| storage_error(error).at(self.location))
    }

    pub(crate) async fn select(self) -> Result<Vec<Row>> {
        rows(&self.execute()?)?.collect()
    }
    pub(crate) async fn select_one(self) -> Result<Option<Row>> {
        rows(&self.execute()?)?.next().transpose()
    }
    pub(crate) async fn column_names(self) -> Result<Vec<String>> {
        let cursor = self.execute()?;
        Ok(Column::list(&cursor.column_names())?
            .iter()
            .map(|col| col.name().to_owned())
            .collect())
    }
    pub(crate) fn cursor(self) -> BoxStream<'c, Result<Row>> {
        stream::once(async move { Ok::<_, Error>(stream::iter(rows(&self.execute()?)?)) })
            .try_flatten()
            .boxed()
    }
    pub(crate) async fn statement(self) -> Result<WriteResult> {
        let connection = self.connection.clone();
        let cursor = self.execute()?;
        rows(&cursor)?.try_for_each(|row| row.map(drop))?;
        // rowsWritten counts index entries as well as table rows. SQLite's changes() reports
        // the number of rows matched by a write. No event can interleave these synchronous calls.
        let metadata = connection
            .query("SELECT changes(), last_insert_rowid()")
            .select_one()
            .await?
            .ok_or_else(|| Error::msg("SQLite did not return write metadata"))?;
        Ok(WriteResult {
            affected: metadata.try_get(0)?,
            last_insert_id: metadata.try_get(1)?,
        })
    }
    pub(crate) async fn insert(self) -> Result<WriteResult> {
        self.statement().await
    }
    pub(crate) async fn update(self) -> Result<u64> {
        Ok(self.statement().await?.affected)
    }
    pub(crate) async fn delete(self) -> Result<u64> {
        self.update().await
    }
    pub(crate) async fn unprepared(self) -> Result<WriteResult> {
        if self.bindings.as_ref().is_ok_and(|bindings| bindings.length() != 0) {
            return Err(Error::msg("unprepared database statements don't accept bindings"));
        }
        self.statement().await
    }

    pub(crate) async fn insert_returning(self) -> Result<Option<Row>> {
        let mut rows = rows(&self.execute()?)?;
        let first = rows.next().transpose()?;
        rows.try_for_each(|row| row.map(drop))?;
        Ok(first)
    }
    pub(crate) async fn insert_returning_all(self) -> Result<Vec<Row>> {
        self.select().await
    }
    pub(crate) async fn update_returning(self) -> Result<Option<Row>> {
        self.insert_returning().await
    }
    pub(crate) async fn update_returning_all(self) -> Result<Vec<Row>> {
        self.select().await
    }
    pub(crate) async fn delete_returning(self) -> Result<Option<Row>> {
        self.insert_returning().await
    }
    pub(crate) async fn delete_returning_all(self) -> Result<Vec<Row>> {
        self.select().await
    }
    pub(crate) async fn insert_returning_id(self) -> Result<Option<i64>> {
        self.insert_returning()
            .await?
            .map(|row| i64::from_row(&row.into()))
            .transpose()
    }
}

fn rows(cursor: &SqlStorageCursor) -> Result<impl Iterator<Item = Result<Row>> + use<>> {
    let columns = Column::list(&cursor.column_names())?;
    Ok(cursor
        .raw()
        .into_iter()
        .map(move |row| Row::new(Arc::clone(&columns), row.map_err(storage_error)?)))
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
