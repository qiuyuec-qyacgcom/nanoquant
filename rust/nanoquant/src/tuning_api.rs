//! 调参记录 API：独立于实时运行事件流，供调参 Dashboard 查询。

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::params_from_iter;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;

#[derive(Clone)]
pub struct TuningState {
    pub db: Db,
}

pub fn routes(db: Db) -> Router {
    Router::new()
        .route("/tuning/records", get(records))
        .route("/tuning/summary", get(summary))
        .with_state(TuningState { db })
}

type ApiError = (StatusCode, Json<Value>);

fn internal(message: impl Into<String>) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": message.into()})),
    )
}

#[derive(Debug, Deserialize, Default)]
struct RecordsQuery {
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn records(
    State(state): State<TuningState>,
    Query(query): Query<RecordsQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let mut where_sql = String::from(" WHERE 1=1");
    let mut args: Vec<String> = Vec::new();
    if let Some(category) = query.category.as_deref().filter(|value| !value.is_empty()) {
        args.push(category.to_string());
        where_sql.push_str(&format!(" AND category=?{}", args.len()));
    }
    if let Some(domain) = query.domain.as_deref().filter(|value| !value.is_empty()) {
        args.push(domain.to_string());
        where_sql.push_str(&format!(" AND domain=?{}", args.len()));
    }
    if let Some(status) = query.status.as_deref().filter(|value| !value.is_empty()) {
        args.push(status.to_string());
        where_sql.push_str(&format!(" AND status=?{}", args.len()));
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    args.push(limit.to_string());
    let limit_pos = args.len();
    args.push(offset.to_string());
    let offset_pos = args.len();
    let sql = format!(
        "SELECT id, ts, category, domain, model_name, from_version, to_version, trigger, status, \
         message, reason, changes_json, error FROM tuning_records{where_sql} \
         ORDER BY ts DESC, id DESC LIMIT ?{limit_pos} OFFSET ?{offset_pos}"
    );
    let total_sql = format!("SELECT COUNT(*) FROM tuning_records{where_sql}");
    let total: i64 = conn
        .query_row(
            &total_sql,
            params_from_iter(args[..args.len() - 2].iter()),
            |row| row.get(0),
        )
        .map_err(|error| internal(format!("统计调参记录失败: {error}")))?;
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| internal(format!("准备调参记录查询失败: {error}")))?;
    let rows = stmt
        .query_map(params_from_iter(args.iter()), |row| {
            let changes: String = row.get(11)?;
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "category": row.get::<_, String>(2)?,
                "domain": row.get::<_, String>(3)?,
                "model_name": row.get::<_, String>(4)?,
                "from_version": row.get::<_, String>(5)?,
                "to_version": row.get::<_, String>(6)?,
                "trigger": row.get::<_, String>(7)?,
                "status": row.get::<_, String>(8)?,
                "message": row.get::<_, String>(9)?,
                "reason": row.get::<_, String>(10)?,
                "changes": serde_json::from_str::<Value>(&changes).unwrap_or(Value::Null),
                "error": row.get::<_, String>(12)?,
            }))
        })
        .map_err(|error| internal(format!("查询调参记录失败: {error}")))?;
    let items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| internal(format!("读取调参记录失败: {error}")))?;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

#[derive(Debug, Deserialize, Default)]
struct SummaryQuery {
    #[serde(default)]
    hours: Option<i64>,
}

async fn summary(
    State(state): State<TuningState>,
    Query(query): Query<SummaryQuery>,
) -> Result<Json<Value>, ApiError> {
    let hours = query.hours.unwrap_or(24 * 7).clamp(1, 24 * 365);
    let since = crate::now() - hours * 3_600;
    let conn = state.db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT category, domain, status, COUNT(*) FROM tuning_records WHERE ts>=?1 \
             GROUP BY category, domain, status ORDER BY category, domain, status",
        )
        .map_err(|error| internal(format!("准备调参汇总查询失败: {error}")))?;
    let rows = stmt
        .query_map([since], |row| {
            Ok(json!({
                "category": row.get::<_, String>(0)?,
                "domain": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "count": row.get::<_, i64>(3)?,
            }))
        })
        .map_err(|error| internal(format!("查询调参汇总失败: {error}")))?;
    let items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| internal(format!("读取调参汇总失败: {error}")))?;
    Ok(Json(json!({"hours": hours, "items": items})))
}