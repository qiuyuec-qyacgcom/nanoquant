//! 自进化执行记录只读接口：保留 `/evolution/runs` 与 `/evolution/stats`。
//!
//! 心法、注入与经验库已整链删除；这里只读复盘执行记录与成交统计。

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/evolution/runs", get(list_runs))
        .route("/evolution/stats", get(stats))
}

#[derive(Deserialize)]
struct RunsQuery {
    #[serde(default)]
    limit: Option<i64>,
}

async fn list_runs(State(db): State<Db>, Query(query): Query<RunsQuery>) -> Json<Value> {
    let limit = query.limit.unwrap_or(20).clamp(1, 200);
    let conn = db.lock();
    json!({ "items": run_items(&conn, limit) }).into()
}

async fn stats(State(db): State<Db>) -> Json<Value> {
    let conn = db.lock();
    let mode = current_mode(&conn);
    json!({ "trades": trade_stats(&conn, &mode) }).into()
}

fn run_items(conn: &rusqlite::Connection, limit: i64) -> Vec<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, kind, input_count, produced, replaced, ok, summary, raw \
             FROM evolution_runs ORDER BY ts DESC LIMIT ?1",
        )
        .expect("prepare runs");
    stmt.query_map([limit], |row| {
        let raw: String = row.get::<_, String>(8).unwrap_or_default();
        Ok(json!({
            "id": row.get::<_, i64>(0)?,
            "ts": row.get::<_, i64>(1)?,
            "kind": row.get::<_, String>(2)?,
            "input_count": row.get::<_, i64>(3)?,
            "produced": row.get::<_, i64>(4)?,
            "replaced": row.get::<_, i64>(5)?,
            "ok": row.get::<_, i64>(6)? != 0,
            "summary": row.get::<_, String>(7)?,
            "raw": serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
        }))
    })
    .expect("query runs")
    .collect::<Result<_, _>>()
    .expect("run rows")
}

fn current_mode(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT value FROM engine_state WHERE key = 'mode'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .filter(|mode| !mode.is_empty())
    .unwrap_or_else(|| "demo".to_string())
}

/// 成交统计口径与 `engine.rs` 一致：只看当前环境最近 200 笔。
fn trade_stats(conn: &rusqlite::Connection, mode: &str) -> Value {
    let mut stmt = conn
        .prepare(
            "SELECT symbol, pnl, exit_reason, hold_seconds FROM trades WHERE mode = ?1 \
             ORDER BY closed_at DESC LIMIT 200",
        )
        .expect("prepare trade stats");
    let rows: Vec<(String, f64, String, i64)> = stmt
        .query_map([mode], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query trade stats")
        .collect::<Result<_, _>>()
        .expect("trade stat rows");
    let total = rows.len();
    if total == 0 {
        return json!({"trades": 0, "win_rate": 0.0, "pnl": 0.0, "profit_factor": 0.0});
    }
    let wins = rows.iter().filter(|(_, pnl, _, _)| *pnl > 0.0).count();
    let gross_win: f64 = rows
        .iter()
        .filter(|(_, pnl, _, _)| *pnl > 0.0)
        .map(|(_, pnl, _, _)| pnl)
        .sum();
    let gross_loss: f64 = rows
        .iter()
        .filter(|(_, pnl, _, _)| *pnl <= 0.0)
        .map(|(_, pnl, _, _)| pnl.abs())
        .sum();
    let pnl_sum: f64 = rows.iter().map(|(_, pnl, _, _)| pnl).sum();
    let hold_sum: i64 = rows.iter().map(|(_, _, _, hold)| hold).sum();
    let profit_factor = if gross_loss > 0.0 {
        round_n(gross_win / gross_loss, 3)
    } else if gross_win > 0.0 {
        999.0
    } else {
        0.0
    };
    json!({
        "trades": total, "wins": wins, "losses": total - wins,
        "win_rate": round_n(wins as f64 / total as f64 * 100.0, 2),
        "pnl": round_n(pnl_sum, 6), "avg_pnl": round_n(pnl_sum / total as f64, 6),
        "profit_factor": profit_factor, "avg_hold": hold_sum / total as i64,
    })
}

pub(crate) fn round_n(value: f64, digits: u32) -> f64 {
    let scale = 10_f64.powi(digits as i32);
    (value * scale).round() / scale
}
