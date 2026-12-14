//! Execute with the regular binding validation, listeners, and SQLite codecs.
use super::*;
use crate::db::driver::{
    DriverRow,
    sqlite::{SqliteRow, encode_params},
};

pub(super) async fn run_query(mut ready: ReadyQuery<'_>, op: QueryOp) -> Result<QueryOutput> {
    if matches!(op, QueryOp::ResultSets) {
        return Err(Error::msg("the host only returns the last result set"));
    }
    let (mut info, entry, params) = start(&mut ready, op.is_read())?;
    let params = encode_params(&params, entry.config.time_precision).map_err(|e| info.error(e))?;
    let metadata = matches!(op, QueryOp::Statement | QueryOp::Unprepared | QueryOp::Update);
    let start = crate::clock::wall_time();
    let output = entry
        .host
        .execute(&info.sql, &params, metadata)
        .map_err(|e| info.error(e))?;
    info.elapsed = crate::clock::wall_time()
        .duration_since(start)
        .unwrap_or_default()
        .into();
    if output.rows.iter().any(|r| r.len() != output.columns.len()) {
        return Err(Error::msg("invalid SQLite row width"));
    }
    entry.record_query(&info);
    let columns: Arc<[String]> = output.columns.into();
    let mut rows = output.rows.into_iter().map(|values| {
        Row(DriverRow::Sqlite(SqliteRow {
            columns: Arc::clone(&columns),
            values,
        }))
    });
    Ok(match op {
        QueryOp::Select => QueryOutput::Rows(rows.collect()),
        QueryOp::SelectOne => QueryOutput::Row(rows.next()),
        QueryOp::ColumnNames => QueryOutput::ColumnNames(columns.to_vec()),
        QueryOp::Returning { limit, .. } => QueryOutput::Returning {
            modified: rows.len() > 0,
            rows: rows.take(limit).collect(),
        },
        QueryOp::Statement | QueryOp::Unprepared => QueryOutput::Result(QueryResult(DriverResult {
            rows_affected: output.rows_affected,
            last_insert_id: output.last_insert_id.map(LastInsertId::Signed),
        })),
        QueryOp::Update => QueryOutput::Affected(output.rows_affected),
        QueryOp::ResultSets => unreachable!(),
    })
}

impl<'c> Query<'c> {
    /// Materialize the cursor within the host call before yielding to asynchronous callers.
    pub fn cursor(self) -> BoxStream<'c, Result<Row>> {
        Box::pin(async_stream::try_stream! {
            for row in self.select().await? { yield row; }
        })
    }
}
