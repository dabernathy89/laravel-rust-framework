use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use uuid::Uuid;

use super::DatabaseError;
use crate::db::Value;
use crate::numeric::Decimal;

#[derive(Clone, Debug)]
pub(crate) enum SqliteCell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Clone)]
pub(crate) struct SqliteRow {
    pub(crate) columns: Arc<[String]>,
    pub(crate) values: Vec<SqliteCell>,
}

impl fmt::Debug for SqliteRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteRow")
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl SqliteRow {
    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn column_names(&self) -> Vec<&str> {
        self.columns.iter().map(String::as_str).collect()
    }

    pub(crate) fn column_index(&self, name: &str) -> Result<usize, DatabaseError> {
        if let Some(pos) = self.columns.iter().position(|c| c == name) {
            return Ok(pos);
        }
        Err(DatabaseError::ColumnNotFound(name.to_owned()))
    }

    pub(crate) fn check_position(&self, index: usize) -> Result<usize, DatabaseError> {
        if index < self.values.len() {
            Ok(index)
        } else {
            Err(DatabaseError::ColumnNotFound(index.to_string()))
        }
    }

    pub(crate) fn is_null(&self, index: usize) -> Result<bool, DatabaseError> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Ok(true),
            Some(_) => Ok(false),
            None => Err(DatabaseError::ColumnNotFound(index.to_string())),
        }
    }

    pub(crate) fn cell(&self, index: usize) -> crate::Result<&SqliteCell> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Err(crate::error::fail("unexpected null value")),
            Some(cell) => Ok(cell),
            None => Err(DatabaseError::ColumnNotFound(index.to_string()).into()),
        }
    }

    pub(crate) fn decode_bool(&self, index: usize) -> crate::Result<bool> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok(*n != 0),
            other => Err(sqlite_type_mismatch("bool", other)),
        }
    }

    pub(crate) fn decode_i64(&self, index: usize) -> crate::Result<i64> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok(*n),
            other => Err(sqlite_type_mismatch("i64", other)),
        }
    }

    pub(crate) fn decode_f32(&self, index: usize) -> crate::Result<f32> {
        match self.cell(index)? {
            SqliteCell::Real(v) => Ok(*v as f32),
            SqliteCell::Integer(n) => Ok(*n as f32),
            other => Err(sqlite_type_mismatch("f32", other)),
        }
    }

    pub(crate) fn decode_f64(&self, index: usize) -> crate::Result<f64> {
        match self.cell(index)? {
            SqliteCell::Real(v) => Ok(*v),
            SqliteCell::Integer(n) => Ok(*n as f64),
            other => Err(sqlite_type_mismatch("f64", other)),
        }
    }

    pub(crate) fn decode_string(&self, index: usize) -> crate::Result<String> {
        match self.cell(index)? {
            SqliteCell::Text(text) => Ok(text.clone()),
            other => Err(sqlite_type_mismatch("String", other)),
        }
    }

    pub(crate) fn decode_bytes(&self, index: usize) -> crate::Result<Vec<u8>> {
        match self.cell(index)? {
            SqliteCell::Blob(bytes) => Ok(bytes.clone()),
            SqliteCell::Text(text) => Ok(text.as_bytes().to_vec()),
            other => Err(sqlite_type_mismatch("Vec<u8>", other)),
        }
    }

    pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(&self, index: usize) -> crate::Result<T> {
        match self.cell(index)? {
            SqliteCell::Text(text) => Ok(serde_json::from_str(text)?),
            SqliteCell::Blob(bytes) => Ok(serde_json::from_slice(bytes)?),
            other => Err(sqlite_type_mismatch("Json", other)),
        }
    }

    pub(crate) fn decode_uuid(&self, index: usize) -> crate::Result<Uuid> {
        Ok(self.decode_string(index)?.parse()?)
    }

    pub(crate) fn decode_decimal(&self, index: usize) -> crate::Result<Decimal> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok((*n).into()),
            // A `decimal` column has numeric affinity, so SQLite stores a fraction as a float.
            // Rounding to 15 significant digits strips SQL float noise regardless of SQLite version.
            SqliteCell::Real(v) => Ok(format!("{v:.14e}").parse::<Decimal>()?.normalized()),
            SqliteCell::Text(text) => Ok(text.parse()?),
            other => Err(sqlite_type_mismatch("Decimal", other)),
        }
    }

    pub(crate) fn decode_date(&self, index: usize) -> crate::Result<Date> {
        crate::db::temporal::sqlite::decode_date(self, index)
    }

    pub(crate) fn decode_time(&self, index: usize) -> crate::Result<Time> {
        crate::db::temporal::sqlite::decode_time(self, index)
    }

    pub(crate) fn decode_datetime(&self, index: usize) -> crate::Result<DateTime> {
        crate::db::temporal::sqlite::decode_datetime(self, index)
    }

    pub(crate) fn decode_timestamp(&self, index: usize) -> crate::Result<Timestamp> {
        crate::db::temporal::sqlite::decode_timestamp(self, index)
    }

    pub(crate) fn value(&self, index: usize) -> crate::Result<Value<'static>> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Ok(Value::Text(None)),
            Some(SqliteCell::Integer(n)) => Ok((*n).into()),
            Some(SqliteCell::Real(v)) => Ok((*v).into()),
            Some(SqliteCell::Text(text)) => Ok(text.clone().into()),
            Some(SqliteCell::Blob(bytes)) => Ok(bytes.clone().into()),
            None => Err(DatabaseError::ColumnNotFound(index.to_string()).into()),
        }
    }
}

fn sqlite_type_mismatch(expected: &str, actual: &SqliteCell) -> crate::Error {
    let kind = match actual {
        SqliteCell::Null => "NULL",
        SqliteCell::Integer(_) => "INTEGER",
        SqliteCell::Real(_) => "REAL",
        SqliteCell::Text(_) => "TEXT",
        SqliteCell::Blob(_) => "BLOB",
    };
    crate::error::fail(format!(
        "mismatched types; Rust type `{expected}` is not compatible with SQLite type `{kind}`"
    ))
}
