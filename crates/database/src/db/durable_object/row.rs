use std::sync::Arc;

use js_sys::{Array, ArrayBuffer, Number, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};

use crate::db::{AnyRow, ColumnIndex, Json, Value, sqlx};
use crate::numeric::Decimal;
use crate::{Error, Result};

#[derive(Debug)]
pub struct Column {
    name: String,
    ordinal: usize,
}

impl Column {
    pub(super) fn list(names: &Array) -> Result<Arc<[Column]>> {
        names
            .iter()
            .enumerate()
            .map(|(ordinal, name)| {
                let name = name
                    .as_string()
                    .ok_or_else(|| Error::msg("SQLite returned an invalid column name"))?;
                Ok(Column { name, ordinal })
            })
            .collect()
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn ordinal(&self) -> usize {
        self.ordinal
    }
}

#[derive(Debug)]
pub struct Row {
    columns: Arc<[Column]>,
    values: Vec<Cell>,
}

impl From<Row> for AnyRow {
    fn from(row: Row) -> Self {
        Self::DurableObject(row)
    }
}

impl Row {
    pub(super) fn new(columns: Arc<[Column]>, values: JsValue) -> Result<Self> {
        let values = values
            .dyn_into::<Array>()
            .map_err(|_| Error::msg("SQLite did not return a row"))?;
        let values = values
            .iter()
            .map(|value| Cell::from_js(&value))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { columns, values })
    }

    pub(crate) fn columns(&self) -> &[Column] {
        &self.columns
    }
    pub(crate) fn len(&self) -> usize {
        self.columns.len()
    }

    pub(crate) fn try_column<'a>(&self, index: impl Into<ColumnIndex<'a>>) -> sqlx::Result<&Column> {
        match index.into() {
            ColumnIndex::Position(index) => self
                .columns
                .get(index)
                .ok_or(sqlx::Error::ColumnIndexOutOfBounds { len: self.len(), index }),
            ColumnIndex::Name(name) => self
                .columns
                .iter()
                .rev()
                .find(|column| column.name == name)
                .ok_or_else(|| sqlx::Error::ColumnNotFound(name.into_owned())),
        }
    }
    pub(crate) fn try_get_raw(&self, index: usize) -> sqlx::Result<&Cell> {
        self.values
            .get(index)
            .ok_or(sqlx::Error::ColumnIndexOutOfBounds { len: self.len(), index })
    }
    pub(crate) fn try_get<'a, T: Read<'a>>(&'a self, index: usize) -> sqlx::Result<T> {
        T::read(self.try_get_raw(index)?).ok_or_else(|| sqlx::Error::ColumnDecode {
            index: index.to_string(),
            source: format!("cannot decode SQLite column as {}", std::any::type_name::<T>()).into(),
        })
    }
    pub(crate) fn try_get_unchecked<'a, T: Read<'a>>(&'a self, index: usize) -> sqlx::Result<T> {
        self.try_get(index)
    }
    pub(crate) fn value(&self, index: usize) -> Result<Value<'static>> {
        Ok(match self.try_get_raw(index)? {
            Cell::Null => Value::Text(None),
            Cell::Number(value) if js_safe_integer(*value) => (*value as i64).into(),
            Cell::Number(value) => (*value).into(),
            Cell::Text(text) => text.clone().into(),
            Cell::Blob(data) => data.clone().into(),
        })
    }
    pub(crate) fn decimal(&self, index: usize) -> Result<Decimal> {
        match self.try_get_raw(index)? {
            Cell::Number(value) => Ok(value.to_string().parse()?),
            _ => Ok(self.try_get::<&str>(index)?.parse()?),
        }
    }
}

// Numbers crossing the Cloudflare SQL API are JavaScript numbers, including SQLite integers.
pub(super) fn js_safe_integer(value: f64) -> bool {
    value.fract() == 0.0 && value.abs() <= Number::MAX_SAFE_INTEGER
}

#[derive(Debug)]
pub(crate) enum Cell {
    Null,
    Number(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    fn from_js(value: &JsValue) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        if let Some(number) = value.as_f64() {
            return Ok(Self::Number(number));
        }
        if let Some(text) = value.as_string() {
            return Ok(Self::Text(text));
        }
        if value.is_instance_of::<ArrayBuffer>() || value.is_instance_of::<Uint8Array>() {
            return Ok(Self::Blob(Uint8Array::new(value).to_vec()));
        }
        Err(Error::msg("unrecognized SQLite result type"))
    }
    pub(crate) const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Number(value) if js_safe_integer(*value) => "INTEGER",
            Self::Number(_) => "REAL",
            Self::Text(_) => "TEXT",
            Self::Blob(_) => "BLOB",
        }
    }
}

pub(crate) trait Read<'a>: Sized {
    fn read(value: &'a Cell) -> Option<Self>;
}

impl Read<'_> for i64 {
    fn read(value: &Cell) -> Option<Self> {
        match value {
            Cell::Number(n) if js_safe_integer(*n) => Some(*n as i64),
            _ => None,
        }
    }
}
impl Read<'_> for f64 {
    fn read(value: &Cell) -> Option<Self> {
        if let Cell::Number(n) = value { Some(*n) } else { None }
    }
}
impl Read<'_> for f32 {
    fn read(value: &Cell) -> Option<Self> {
        f64::read(value).map(|n| n as f32)
    }
}
impl Read<'_> for bool {
    fn read(value: &Cell) -> Option<Self> {
        i64::read(value).map(|n| n != 0)
    }
}
impl<'a> Read<'a> for &'a str {
    fn read(value: &'a Cell) -> Option<Self> {
        if let Cell::Text(text) = value { Some(text) } else { None }
    }
}
impl Read<'_> for String {
    fn read(value: &Cell) -> Option<Self> {
        <&str>::read(value).map(str::to_owned)
    }
}
impl Read<'_> for Vec<u8> {
    fn read(value: &Cell) -> Option<Self> {
        if let Cell::Blob(data) = value {
            Some(data.clone())
        } else {
            None
        }
    }
}
impl<T: serde::de::DeserializeOwned> Read<'_> for Json<T> {
    fn read(value: &Cell) -> Option<Self> {
        match value {
            Cell::Text(json) => serde_json::from_str(json).ok().map(Json),
            Cell::Number(n) => serde_json::from_value(if js_safe_integer(*n) {
                (*n as i64).into()
            } else {
                (*n).into()
            })
            .ok()
            .map(Json),
            _ => None,
        }
    }
}
