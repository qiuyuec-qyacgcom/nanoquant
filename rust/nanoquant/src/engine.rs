//! 引擎控制。启停状态双写 `engine` 配置组与 `engine_state` 表，
//! 对齐 `api/routes/trade.py` 的 `control`。

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::quant::{round2, round_to};

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/engine/control", post(control))
        .route("/engine/status", get(status))
        .route("/engine/stats", get(stats))
        .route("/engine/positions", get(positions))
        .route("/engine/orders", get(orders))
        .route("/engine/decisions", get(decisions))
        .route("/engine/trades", get(trades))
        .route("/engine/signals", get(signals))
        .route("/engine/equity", get(equity))
        .route("/engine/execution", get(execution))
        .route("/engine/reset-anchors", post(reset_anchors))
        .route("/engine/admission", get(admission))
        .route("/engine/model-status", get(model_status))
        .route("/engine/strategies", get(strategies))
}

#[derive(Deserialize)]
struct TradesQuery {
    #[serde(default = "default_trades_limit")]
    limit: i64,
    #[serde(default)]
    regime: String,
    #[serde(default)]
    sub_regime: String,
    #[serde(default)]
    strategy_type: String,
}

fn default_trades_limit() -> i64 {
    60
}

async fn trades(State(db): State<Db>, Query(q): Query<TradesQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 500);
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "stats": {}, "error": "数据库不可用"}).into();
    };
    let mut where_sql = "WHERE mode = ?1".to_string();
    let mut args: Vec<String> = vec![mode.clone()];
    for (value, column) in [
        (&q.regime, "regime"),
        (&q.sub_regime, "sub_regime"),
        (&q.strategy_type, "strategy_type"),
    ] {
        if !value.is_empty() {
            args.push(value.clone());
            where_sql.push_str(&format!(" AND {column} = ?{}", args.len()));
        }
    }
    args.push(limit.to_string());
    let sql = format!(
        "SELECT id, symbol, side, qty, entry_price, exit_price, leverage, notional, pnl, pnl_pct, roi_pct, \
         fees, opened_at, closed_at, hold_seconds, exit_reason, ai_reason, signal_score, \
         mode, reviewed, review_note, ai_action, ai_scale, ai_reviewed, ai_provider, \
         ai_model, ai_prompt_profile, ai_latency_ms, regime, sub_regime, strategy_type, regime_metrics \
         FROM trades {where_sql} ORDER BY closed_at DESC LIMIT ?{}",
        args.len()
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            tracing::error!(%err, "成交查询准备失败");
            return json!({"items": [], "stats": {}, "error": "成交查询失败"}).into();
        }
    };
    let params = rusqlite::params_from_iter(args.iter());
    let rows = match stmt.query_map(params, |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "symbol": r.get::<_, String>(1)?,
            "side": r.get::<_, String>(2)?,
            "qty": r.get::<_, f64>(3)?,
            "entry_price": r.get::<_, f64>(4)?,
            "exit_price": r.get::<_, f64>(5)?,
            "leverage": r.get::<_, f64>(6)?,
            "notional": r.get::<_, f64>(7)?,
            "pnl": round_to(r.get(8)?, 8),
            "pnl_pct": round_to(r.get(9)?, 4),
            "roi_pct": round_to(r.get(10)?, 4),
            "fees": round_to(r.get(11)?, 8),
            "opened_at": r.get::<_, i64>(12)?,
            "closed_at": r.get::<_, i64>(13)?,
            "hold_seconds": r.get::<_, i64>(14)?,
            "exit_reason": r.get::<_, Option<String>>(15)?.unwrap_or_default(),
            "ai_reason": r.get::<_, Option<String>>(16)?.unwrap_or_default(),
            "signal_score": r.get::<_, Option<f64>>(17)?.unwrap_or(0.0),
            "mode": r.get::<_, String>(18)?,
            "reviewed": r.get::<_, i64>(19)? != 0,
            "review_note": r.get::<_, Option<String>>(20)?.unwrap_or_default(),
            "ai_action": r.get::<_, Option<String>>(21)?.unwrap_or_default(),
            "ai_scale": r.get::<_, Option<f64>>(22)?.unwrap_or(0.0),
            "ai_reviewed": r.get::<_, Option<i64>>(23)?.unwrap_or(0) != 0,
            "ai_provider": r.get::<_, Option<String>>(24)?.unwrap_or_default(),
            "ai_model": r.get::<_, Option<String>>(25)?.unwrap_or_default(),
            "ai_prompt_profile": r.get::<_, Option<String>>(26)?.unwrap_or_default(),
            "ai_latency_ms": r.get::<_, Option<i64>>(27)?.unwrap_or(0),
            "regime": r
                .get::<_, Option<String>>(28)?
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            "sub_regime": r
                .get::<_, Option<String>>(29)?
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            "strategy_type": r
                .get::<_, Option<String>>(30)?
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            "regime_metrics": r
                .get::<_, Option<String>>(31)?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .unwrap_or(json!({})),
        }))
    }) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(%err, "成交查询失败");
            return json!({"items": [], "stats": {}, "error": "成交查询失败"}).into();
        }
    };
    let mut items = Vec::new();
    for row in rows {
        match row {
            Ok(value) => items.push(value),
            Err(err) => tracing::warn!(%err, "成交行解析失败，已跳过"),
        }
    }
    let stats = trade_stats(&conn, &mode);
    json!({ "items": items, "stats": stats }).into()
}

/// 成交统计，口径对齐 `evolution/review.py::trade_stats`：只看当前环境最近 200 笔。
fn trade_stats(conn: &Connection, mode: &str) -> Value {
    let Ok(mut stmt) = conn.prepare(
        "SELECT symbol, pnl, exit_reason, hold_seconds FROM trades WHERE mode = ?1 \
         ORDER BY closed_at DESC LIMIT 200",
    ) else {
        return json!({"trades": 0, "win_rate": 0.0, "pnl": 0.0, "profit_factor": 0.0, "by_reason": {}, "by_symbol": {}, "avg_hold": 0});
    };
    let rows: Vec<(String, f64, String, i64)> = match stmt.query_map([mode], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
        ))
    }) {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    };
    let total = rows.len();
    if total == 0 {
        return json!({"trades": 0, "win_rate": 0.0, "pnl": 0.0, "profit_factor": 0.0, "by_reason": {}, "by_symbol": {}, "avg_hold": 0});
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
    let mut by_reason = serde_json::Map::new();
    let mut by_symbol = serde_json::Map::new();
    for (symbol, pnl, reason, _) in &rows {
        bump(
            &mut by_reason,
            if reason.is_empty() { "unknown" } else { reason },
            *pnl,
        );
        bump(&mut by_symbol, symbol, *pnl);
    }
    let profit_factor = if gross_loss > 0.0 {
        round_to(gross_win / gross_loss, 3)
    } else if gross_win > 0.0 {
        999.0
    } else {
        0.0
    };
    json!({
        "trades": total,
        "wins": wins,
        "losses": total - wins,
        "win_rate": round_to(wins as f64 / total as f64 * 100.0, 2),
        "pnl": round_to(pnl_sum, 6),
        "avg_pnl": round_to(pnl_sum / total as f64, 6),
        "profit_factor": profit_factor,
        "avg_hold": hold_sum / total as i64,
        "by_reason": by_reason,
        "by_symbol": by_symbol,
    })
}

fn bump(map: &mut serde_json::Map<String, Value>, key: &str, pnl: f64) {
    let entry = map
        .entry(key.to_string())
        .or_insert_with(|| json!({"n": 0, "pnl": 0.0, "wins": 0}));
    let n = entry["n"].as_i64().unwrap_or(0) + 1;
    let total = round_to(entry["pnl"].as_f64().unwrap_or(0.0) + pnl, 6);
    let wins = entry["wins"].as_i64().unwrap_or(0) + if pnl > 0.0 { 1 } else { 0 };
    *entry = json!({"n": n, "pnl": total, "wins": wins});
}

#[derive(Deserialize)]
struct SignalsQuery {
    #[serde(default = "default_signals_limit")]
    limit: i64,
    #[serde(default)]
    symbol: String,
    #[serde(default)]
    decision: String,
    #[serde(default)]
    direction: String,
    #[serde(default)]
    regime: String,
    #[serde(default)]
    sub_regime: String,
    #[serde(default)]
    strategy_type: String,
    /// 默认列表隐藏「多策略无入场信号（0 分）」噪音；显式传 false 可查看全量。
    #[serde(default)]
    hide_noise: bool,
}

fn default_signals_limit() -> i64 {
    120
}

async fn signals(State(db): State<Db>, Query(q): Query<SignalsQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 1000);
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "summary": {}, "limit": limit, "error": "数据库不可用"}).into();
    };
    let mut where_sql = "WHERE mode = ?1".to_string();
    let mut args: Vec<String> = vec![mode];
    if !q.symbol.is_empty() {
        args.push(q.symbol.to_uppercase());
        where_sql.push_str(&format!(" AND symbol = ?{}", args.len()));
    }
    if !q.direction.is_empty() {
        args.push(q.direction.clone());
        where_sql.push_str(&format!(" AND direction = ?{}", args.len()));
    }
    for (value, column) in [
        (&q.regime, "regime"),
        (&q.sub_regime, "sub_regime"),
        (&q.strategy_type, "strategy_type"),
    ] {
        if !value.is_empty() {
            args.push(value.clone());
            where_sql.push_str(&format!(" AND {column} = ?{}", args.len()));
        }
    }
    if let Some(since) = model_history_started_at(&conn) {
        args.push(since.to_string());
        where_sql.push_str(&format!(" AND ts >= ?{}", args.len()));
    }
    let summary = signal_summary(&conn, &where_sql, &args);
    if !q.decision.is_empty() {
        args.push(q.decision.clone());
        where_sql.push_str(&format!(" AND decision = ?{}", args.len()));
    }
    if q.hide_noise {
        where_sql.push_str(
            " AND NOT (decision = 'flat' AND score = 0 AND reject_reason LIKE '%多策略无入场信号%')",
        );
    }
    args.push(limit.to_string());
    let sql = format!(
        "SELECT id, ts, symbol, direction, score, features, ai_action, ai_reason, decision, \
         reject_reason, repeats, regime, sub_regime, strategy_type, regime_metrics \
         FROM signals {where_sql} ORDER BY ts DESC LIMIT ?{}",
        args.len()
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            tracing::error!(%err, "信号审计查询准备失败");
            return json!({"items": [], "summary": summary, "limit": limit, "error": "信号查询失败"})
                .into();
        }
    };
    let params = rusqlite::params_from_iter(args.iter());
    let rows = match stmt.query_map(params, |r| {
        // features 是历史遗留的可空列：旧信号没有特征快照，
        // 不能因为一行 NULL 让整个信号审计接口 panic 成 502。
        let features: Option<String> = r.get(5)?;
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "ts": r.get::<_, i64>(1)?,
            "symbol": r.get::<_, String>(2)?,
            "direction": r.get::<_, String>(3)?,
            "score": r.get::<_, f64>(4)?,
            "features": features
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or_else(|| json!({})),
            "ai_action": r.get::<_, String>(6)?,
            "ai_reason": r.get::<_, String>(7)?,
            "decision": r.get::<_, String>(8)?,
            "reject_reason": r.get::<_, String>(9)?,
            "repeats": r.get::<_, i64>(10)?.max(1),
            "regime": r.get::<_, String>(11)?,
            "sub_regime": r.get::<_, String>(12)?,
            "strategy_type": r.get::<_, String>(13)?,
            "regime_metrics": r
                .get::<_, Option<String>>(14)?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .unwrap_or(json!({})),
        }))
    }) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(%err, "信号审计查询失败");
            return json!({"items": [], "summary": summary, "limit": limit, "error": "信号查询失败"})
                .into();
        }
    };
    let mut items = Vec::new();
    for row in rows {
        match row {
            Ok(value) => items.push(value),
            Err(err) => tracing::warn!(%err, "信号审计行解析失败，已跳过"),
        }
    }
    json!({ "items": items, "summary": summary, "limit": limit }).into()
}

/// 该模型首次激活的时间；老库没有模型表或从未激活时返回 None。
/// 审计统计从模型历史起点开始，避免每小时调参换版本把审计窗口整段清零；
/// 同时仍能挡住 legacy NQ-Fusion/MR 的历史数据。
fn model_history_started_at(conn: &Connection) -> Option<i64> {
    conn.query_row(
        "SELECT MIN(activated_at) FROM model_versions \
         WHERE model_name = ?1 AND activated_at > 0",
        [crate::signal_model::MODEL_NAME],
        |row| row.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
    .filter(|value| *value > 0)
}

fn signal_summary(conn: &Connection, where_sql: &str, args: &[String]) -> Value {
    let count_of = |decision: &str| -> i64 {
        let sql = format!(
            "SELECT COUNT(*) FROM signals {where_sql} AND decision = ?{}",
            args.len() + 1
        );
        let mut params = args.to_vec();
        params.push(decision.to_string());
        conn.query_row(&sql, rusqlite::params_from_iter(params.iter()), |r| {
            r.get(0)
        })
        .unwrap_or(0)
    };
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM signals {where_sql}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let scans: i64 = conn
        .query_row(
            &format!("SELECT COALESCE(SUM(repeats), 0) FROM signals {where_sql}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut reason_stmt = conn
        .prepare(&format!(
            "SELECT reject_reason, repeats FROM signals {where_sql} AND decision = 'rejected' AND reject_reason != ''"
        ))
        .expect("prepare reasons");
    let reasons: Vec<(String, i64)> = reason_stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("query reasons")
        .collect::<Result<_, _>>()
        .expect("reason rows");
    let mut weighted: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (reason, repeats) in reasons {
        *weighted.entry(reason).or_insert(0) += repeats.max(1);
    }
    let mut top: Vec<(&String, &i64)> = weighted.iter().collect();
    top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let top_reasons: Vec<Value> = top
        .into_iter()
        .take(8)
        .map(|(reason, count)| json!({"reason": reason, "count": count}))
        .collect();
    // 平盘/待定的真实原因分布：页面 KPI 不能再写死「分数不足或结构不符」。
    let mut flat_stmt = conn
        .prepare(&format!(
            "SELECT reject_reason, COALESCE(SUM(repeats), 0) FROM signals {where_sql} \
             AND decision = 'flat' AND reject_reason != '' GROUP BY reject_reason \
             ORDER BY SUM(repeats) DESC LIMIT 6"
        ))
        .expect("prepare flat reasons");
    let flat_rows: Vec<(String, i64)> = flat_stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("query flat reasons")
        .collect::<Result<_, _>>()
        .expect("flat reason rows");
    let flat_reasons: Vec<Value> = flat_rows
        .into_iter()
        .map(|(reason, count)| json!({"reason": reason, "count": count}))
        .collect();
    let since = crate::now() - 7 * 86400;
    let mut hour_stmt = conn
        .prepare(&format!(
            "SELECT CAST(strftime('%H', ts, 'unixepoch') AS INTEGER), COALESCE(SUM(repeats), 0) \
             FROM signals {where_sql} AND ts >= ?{} GROUP BY 1",
            args.len() + 1
        ))
        .expect("prepare hours");
    let mut hour_args = args.to_vec();
    hour_args.push(since.to_string());
    let mut buckets = [0_i64; 24];
    let hour_rows = hour_stmt
        .query_map(rusqlite::params_from_iter(hour_args.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })
        .expect("query hours")
        .collect::<Result<Vec<_>, _>>()
        .expect("hour rows");
    for (hour, count) in hour_rows {
        if (0..24).contains(&hour) {
            buckets[hour as usize] = count;
        }
    }
    let by_hour: Vec<Value> = buckets
        .iter()
        .enumerate()
        .map(|(hour, count)| json!({"hour": hour, "count": count}))
        .collect();
    json!({
        "total": total,
        "opened": count_of("opened"),
        "rejected": count_of("rejected"),
        "flat": count_of("flat"),
        "pending": count_of("pending"),
        "scans": scans,
        "top_reasons": top_reasons,
        "flat_reasons": flat_reasons,
        "by_hour": by_hour,
    })
}

#[derive(Deserialize)]
struct EquityQuery {
    #[serde(default = "default_hours")]
    hours: i64,
}

fn default_hours() -> i64 {
    72
}

async fn equity(State(db): State<Db>, Query(q): Query<EquityQuery>) -> Json<Value> {
    let hours = q.hours.clamp(1, 720);
    let since = crate::now() - hours * 3600;
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "hours": hours, "error": "数据库不可用"}).into();
    };
    let mut stmt = conn
        .prepare(
            "SELECT ts, wallet, available, unrealized, margin_used, positions, mode \
             FROM equity_points WHERE ts >= ?1 AND mode = ?2 ORDER BY ts ASC",
        )
        .expect("prepare equity");
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params![since, mode], |r| {
            Ok(json!({
                "ts": r.get::<_, i64>(0)?,
                "wallet": round_to(r.get(1)?, 6),
                "available": round_to(r.get(2)?, 6),
                "unrealized": round_to(r.get(3)?, 6),
                "margin_used": round_to(r.get(4)?, 6),
                "positions": r.get::<_, i64>(5)?,
                "mode": r.get::<_, String>(6)?,
            }))
        })
        .expect("query equity")
        .collect::<Result<_, _>>()
        .expect("equity rows");
    json!({ "items": items, "hours": hours }).into()
}

#[derive(Deserialize)]
struct OrdersQuery {
    #[serde(default = "default_orders_limit")]
    limit: i64,
}

fn default_orders_limit() -> i64 {
    80
}

async fn orders(State(db): State<Db>, Query(q): Query<OrdersQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 500);
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "source": "local", "error": "数据库不可用"}).into();
    };
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, symbol, side, order_type, qty, price, status, purpose, client_order_id, \
             exchange_order_id, reduce_only, mode FROM orders \
             WHERE mode = ?1 AND purpose = 'entry' ORDER BY ts DESC LIMIT ?2",
        )
        .expect("prepare orders");
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params![mode, limit], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "symbol": r.get::<_, String>(2)?,
                "side": r.get::<_, String>(3)?,
                "order_type": r.get::<_, String>(4)?,
                "qty": r.get::<_, f64>(5)?,
                "price": r.get::<_, f64>(6)?,
                "status": r.get::<_, String>(7)?,
                "purpose": r.get::<_, String>(8)?,
                "client_order_id": r.get::<_, String>(9)?,
                "exchange_order_id": r.get::<_, String>(10)?,
                "reduce_only": r.get::<_, i64>(11)? != 0,
                "mode": r.get::<_, String>(12)?,
            }))
        })
        .expect("query orders")
        .collect::<Result<_, _>>()
        .expect("order rows");
    json!({ "items": items, "source": "local" }).into()
}

#[derive(Deserialize)]
struct DecisionsQuery {
    #[serde(default = "default_decisions_limit")]
    limit: i64,
}

fn default_decisions_limit() -> i64 {
    50
}

/// 决策链路读模型：以开仓订单为锚点，按 decision_id 聚合拆单，
/// 再补上对应的持仓与成交，回答「这笔决策最后走到哪一步」。
/// 旧数据没有 decision_id，直接跳过，不与新链路混在一组。
async fn decisions(State(db): State<Db>, Query(q): Query<DecisionsQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 200);
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "mode": mode, "error": "数据库不可用"}).into();
    };
    // 老库/最小测试夹具没有 decision_id 列时降级为空列表，不把接口打成 500。
    let mut stmt = match conn.prepare(
        "SELECT decision_id, ts, symbol, side, qty, price, status, client_order_id, order_type \
         FROM orders WHERE mode=?1 AND purpose='entry' \
           AND decision_id IS NOT NULL AND decision_id != '' \
         ORDER BY ts DESC, id DESC LIMIT ?2",
    ) {
        Ok(stmt) => stmt,
        Err(error) => {
            return json!({"items": [], "mode": mode, "error": error.to_string()}).into();
        }
    };
    let rows = match stmt.query_map(rusqlite::params![mode, limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, f64>(4)?,
            r.get::<_, f64>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
        ))
    }) {
        Ok(rows) => rows,
        Err(error) => {
            return json!({"items": [], "mode": mode, "error": error.to_string()}).into();
        }
    };
    // 同一决策可能拆成多笔订单：数量累加，状态与笔数一并保留。
    let mut items: Vec<Value> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows {
        let Ok((decision_id, ts, symbol, side, qty, price, status, client_order_id, order_type)) =
            row
        else {
            continue;
        };
        if let Some(&slot) = index.get(&decision_id) {
            let order = &mut items[slot]["order"];
            let orders = order["orders"].as_i64().unwrap_or(0) + 1;
            let total_qty = order["qty"].as_f64().unwrap_or(0.0) + qty;
            order["orders"] = json!(orders);
            order["qty"] = json!(round_to(total_qty, 8));
            if let Some(statuses) = order["statuses"].as_array_mut() {
                statuses.push(json!(status));
            }
            continue;
        }
        index.insert(decision_id.clone(), items.len());
        items.push(json!({
            "decision_id": decision_id,
            "symbol": symbol,
            "side": side,
            "order": {
                "ts": ts,
                "price": price,
                "qty": round_to(qty, 8),
                "orders": 1,
                "statuses": [status],
                "client_order_id": client_order_id,
                "order_type": order_type,
            },
            "position": Value::Null,
            "trade": Value::Null,
        }));
    }
    for item in items.iter_mut() {
        let decision_id = item["decision_id"].as_str().unwrap_or_default().to_string();
        item["position"] = decision_position(&conn, &mode, &decision_id).unwrap_or(Value::Null);
        item["trade"] = decision_trade(&conn, &mode, &decision_id).unwrap_or(Value::Null);
    }
    let count = items.len();
    json!({"mode": mode, "count": count, "items": items}).into()
}

/// 某个决策对应的最新持仓；旧库缺列或没有持仓时返回 None。
fn decision_position(conn: &Connection, mode: &str, decision_id: &str) -> Option<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT id, COALESCE(status,''), COALESCE(qty,0), COALESCE(entry_price,0), \
             COALESCE(leverage,1), COALESCE(opened_at,0), COALESCE(closed_at,0), \
             COALESCE(exit_reason,''), COALESCE(realized_pnl,0) \
             FROM positions WHERE mode=?1 AND decision_id=?2 ORDER BY id DESC LIMIT 1",
        )
        .ok()?;
    stmt.query_row(rusqlite::params![mode, decision_id], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "status": r.get::<_, String>(1)?,
            "qty": round_to(r.get::<_, f64>(2)?, 8),
            "entry_price": r.get::<_, f64>(3)?,
            "leverage": r.get::<_, f64>(4)?,
            "opened_at": r.get::<_, i64>(5)?,
            "closed_at": r.get::<_, i64>(6)?,
            "exit_reason": r.get::<_, String>(7)?,
            "realized_pnl": round_to(r.get::<_, f64>(8)?, 8),
        }))
    })
    .ok()
}

/// 某个决策对应的最新成交；持仓未平时自然为 None。
fn decision_trade(conn: &Connection, mode: &str, decision_id: &str) -> Option<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT id, COALESCE(qty,0), COALESCE(exit_price,0), COALESCE(pnl,0), \
             COALESCE(pnl_pct,0), COALESCE(roi_pct,0), COALESCE(closed_at,0), \
             COALESCE(exit_reason,''), COALESCE(fees,0) \
             FROM trades WHERE mode=?1 AND decision_id=?2 ORDER BY id DESC LIMIT 1",
        )
        .ok()?;
    stmt.query_row(rusqlite::params![mode, decision_id], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "qty": round_to(r.get::<_, f64>(1)?, 8),
            "exit_price": r.get::<_, f64>(2)?,
            "pnl": round_to(r.get::<_, f64>(3)?, 8),
            "pnl_pct": round_to(r.get::<_, f64>(4)?, 4),
            "roi_pct": round_to(r.get::<_, f64>(5)?, 4),
            "closed_at": r.get::<_, i64>(6)?,
            "exit_reason": r.get::<_, String>(7)?,
            "fees": round_to(r.get::<_, f64>(8)?, 8),
        }))
    })
    .ok()
}

/// 交易所仓位快照超过这个秒数就回退到按标记价估算，对齐 `position_view.VENUE_FRESH_SEC`。
const VENUE_FRESH_SEC: i64 = 90;
const MMR: f64 = 0.005;
/// 成交统计统一窗口：概览、统计页、成交列表都用最近 200 笔，避免同刻三套口径。
const TRADE_STATS_LIMIT: i64 = 200;

#[derive(Deserialize)]
struct PositionsQuery {
    #[serde(default)]
    include_closed: bool,
    #[serde(default = "default_positions_limit")]
    limit: i64,
}

fn default_positions_limit() -> i64 {
    50
}

async fn positions(State(db): State<Db>, Query(q): Query<PositionsQuery>) -> Json<Value> {
    let limit = q.limit.clamp(1, 500);
    let mode = current_mode(&db);
    let Ok(conn) = db.read() else {
        return json!({"items": [], "error": "数据库不可用"}).into();
    };
    let status_filter = if q.include_closed {
        String::new()
    } else {
        "AND status = 'open'".to_string()
    };
    let sql = format!(
        "SELECT id, symbol, side, qty, entry_price, mark_price, leverage, margin, sl_price, tp_price, \
         opened_at, status, mode, venue_unrealized, venue_ts, partial_taken_at, COALESCE(features,'') \
         FROM positions WHERE mode = ?1 {status_filter} ORDER BY opened_at DESC LIMIT ?2"
    );
    let now = crate::now();
    let mut stmt = conn.prepare(&sql).expect("prepare positions");
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params![mode, limit], |r| position_value(r, now))
        .expect("query positions")
        .collect::<Result<_, _>>()
        .expect("position rows");
    json!({ "items": items }).into()
}

/// positions 行的统一映射：列表查询与单模式查询共用同一口径。
fn position_value(r: &rusqlite::Row<'_>, now: i64) -> rusqlite::Result<Value> {
    let side: String = r.get(2)?;
    let qty: f64 = r.get(3)?;
    let entry: f64 = r.get(4)?;
    let mark: f64 = r.get(5)?;
    let leverage: f64 = r.get(6)?;
    let margin: f64 = r.get(7)?;
    let venue_unrealized: f64 = r.get(13)?;
    let venue_ts: i64 = r.get(14)?;
    let partial_at: i64 = r.get(15)?;
    let features: String = r.get(16)?;
    let (leg_type, parent_id) = leg_meta(&features);
    position_row(
        r,
        &side,
        qty,
        entry,
        mark,
        leverage,
        margin,
        venue_unrealized,
        venue_ts,
        partial_at,
        &leg_type,
        parent_id,
        &features,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn position_row(
    r: &rusqlite::Row<'_>,
    side: &str,
    qty: f64,
    entry: f64,
    mark: f64,
    leverage: f64,
    margin: f64,
    venue_unrealized: f64,
    venue_ts: i64,
    partial_at: i64,
    leg_type: &str,
    parent_id: i64,
    features: &str,
    now: i64,
) -> rusqlite::Result<Value> {
    let direction = if side == "long" { 1.0 } else { -1.0 };
    let mark = if mark == 0.0 { entry } else { mark };
    let fresh = venue_ts > 0 && now - venue_ts < VENUE_FRESH_SEC;
    let unrealized = if fresh {
        venue_unrealized
    } else {
        (mark - entry) * qty * direction
    };
    let leverage = leverage.max(1.0);
    let tp_price = r.get::<_, f64>(9)?;
    // 历史救援腿已并入主仓，features.rescue_legs 是旧版分腿账；前端据此在主仓下展开子腿。
    let rescue_legs = serde_json::from_str::<Value>(features)
        .ok()
        .and_then(|value| value.get("rescue_legs").cloned())
        .unwrap_or_else(|| json!([]));
    let liq = if entry == 0.0 {
        0.0
    } else if side == "long" {
        (entry * (1.0 - 1.0 / leverage + MMR)).max(0.0)
    } else {
        entry * (1.0 + 1.0 / leverage - MMR)
    };
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "symbol": r.get::<_, String>(1)?,
        "side": side,
        "qty": qty,
        "entry_price": entry,
        "mark_price": mark,
        "leverage": leverage,
        "margin": margin,
        "sl_price": r.get::<_, f64>(8)?,
        "tp_price": tp_price,
        // 趋势仓不挂交易所止盈，由 ROI 阶梯/全局止盈接管；
        // 前端据此显示“止损已挂（ROI 止盈）”，不要误标成“部分保护”。
        "tp_mode": if tp_price > 0.0 { "exchange" } else { "roi" },
        "opened_at": r.get::<_, i64>(10)?,
        "status": r.get::<_, String>(11)?,
        "mode": r.get::<_, String>(12)?,
        "unrealized": (unrealized * 1e8).round() / 1e8,
        "unrealized_source": if fresh { "exchange" } else { "estimated" },
        "notional": ((qty * mark) * 1e6).round() / 1e6,
        "roi_pct": if margin == 0.0 { 0.0 } else { (unrealized / margin * 1000.0).round() / 10.0 },
        "liquidation_price": (liq * 1e8).round() / 1e8,
        "liquidation_estimated": true,
        "partial_taken_at": partial_at,
        "partial_tp": partial_at > 0,
        "leg_type": leg_type,
        "parent_id": parent_id,
        "rescue_legs": rescue_legs,
    }))
}

/// 从仓位 features 读取腿类型与父仓 id；老仓没有该字段时按主仓处理。
fn leg_meta(features: &str) -> (String, i64) {
    let leg_type = crate::rescue::leg_type(features);
    let leg_type = if leg_type.is_empty() {
        "main".to_string()
    } else {
        leg_type
    };
    (leg_type, crate::rescue::parent_id(features).unwrap_or(0))
}

#[derive(Deserialize)]
struct ControlIn {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    reverse_entry: Option<bool>,
    #[serde(default)]
    confirm: String,
}

async fn control(State(db): State<Db>, Json(body): Json<ControlIn>) -> (StatusCode, Json<Value>) {
    if let Some(mode) = &body.mode {
        let target = mode.trim().to_lowercase();
        if target != "demo" && target != "live" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "交易环境只能是 demo(模拟盘) 或 live(实盘)"})),
            );
        }
        if target == "live" && body.confirm.trim().to_uppercase() != "LIVE" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "切换到实盘需要输入确认短语 LIVE"})),
            );
        }
        write_state(&db, "mode", &target);
    }
    if let Some(enabled) = body.enabled {
        write_state(&db, "enabled", if enabled { "true" } else { "false" });
    }
    if let Some(reverse_entry) = body.reverse_entry {
        write_state(
            &db,
            "reverse_entry",
            if reverse_entry { "true" } else { "false" },
        );
    }
    (
        StatusCode::OK,
        Json(json!({"ok": true, "status": read_status(&db)})),
    )
}

/// 把日亏基准和回撤峰值对齐到当前权益。
///
/// 充值或换账户后旧基准会算出假的日内亏损并熔断，这个坑真实发生过两次。
/// 只解除「日内亏损」和「回撤」两类熔断；连亏、止损熔断是定时自愈的，不碰。
/// 权益取本地最近一次采样，交易所实时权益要等凭证接入。
async fn reset_anchors(State(db): State<Db>) -> (StatusCode, Json<Value>) {
    let conn = db.lock();
    let equity: f64 = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'equity'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    if equity <= 0.0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "当前权益为 0，不能作为日亏基准"})),
        );
    }
    let read = |key: &str| -> String {
        conn.query_row(
            "SELECT value FROM engine_state WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .unwrap_or_default()
    };
    let before = json!({
        "day_start_equity": read("day_start_equity"),
        "equity_peak": read("equity_peak"),
        "halted": read("halted"),
    });
    let now = crate::now();
    let value = format!("{equity:.8}");
    for key in ["day_start_equity", "equity_peak"] {
        conn.execute(
            "INSERT INTO engine_state(key, value, updated_at) VALUES(?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (key, &value, now),
        )
        .expect("reset anchor");
    }
    conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES('peak_anchor_ts', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (now.to_string(), now),
    )
    .expect("reset peak anchor");
    let halted = before["halted"].as_str().unwrap_or("");
    let cleared = if halted.contains("日内亏损") || halted.contains("回撤") {
        halted
    } else {
        ""
    };
    if !cleared.is_empty() {
        conn.execute(
            "UPDATE engine_state SET value = '', updated_at = ?1 WHERE key = 'halted'",
            [now],
        )
        .expect("clear halt");
    }
    (
        StatusCode::OK,
        Json(json!({"ok": true, "equity": equity, "before": before, "cleared_halt": cleared})),
    )
}

async fn status(State(db): State<Db>) -> Json<Value> {
    Json(read_status(&db))
}

struct CachedValue {
    at: i64,
    value: Value,
}

fn value_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, CachedValue>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, CachedValue>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 看板类聚合结果的短 TTL 缓存：轮询不会每次重扫 24h 信号与历史表。
fn cached_value(key: String, ttl_sec: i64, compute: impl FnOnce() -> Value) -> Value {
    let now = crate::now();
    if let Ok(cache) = value_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            if ttl_sec > 0 && now - hit.at < ttl_sec {
                return hit.value.clone();
            }
        }
    }
    let value = compute();
    if let Ok(mut cache) = value_cache().lock() {
        cache.retain(|_, hit| now - hit.at < 60);
        cache.insert(
            key,
            CachedValue {
                at: now,
                value: value.clone(),
            },
        );
    }
    value
}

/// 开仓下单请求到回报的端到端延迟分布（最近 500 笔开仓订单）。
fn order_rtt_stats(conn: &rusqlite::Connection, mode: &str) -> Value {
    let mut latencies: Vec<f64> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT latency_ms FROM orders WHERE mode=?1 AND purpose='entry' AND latency_ms>0 \
         ORDER BY ts DESC LIMIT 500",
    ) {
        if let Ok(rows) = stmt.query_map([mode], |row| row.get::<_, i64>(0)) {
            latencies.extend(
                rows.flatten()
                    .filter(|latency| *latency > 0)
                    .map(|latency| latency as f64),
            );
        }
    }
    latencies.sort_by(f64::total_cmp);
    let percentile = |ratio: f64| {
        if latencies.is_empty() {
            0.0
        } else {
            let index = ((latencies.len() as f64 - 1.0) * ratio).round() as usize;
            latencies[index.min(latencies.len() - 1)]
        }
    };
    json!({
        "samples": latencies.len(),
        "p50": round2(percentile(0.50)),
        "p95": round2(percentile(0.95)),
        "p99": round2(percentile(0.99)),
        "max": round2(latencies.last().copied().unwrap_or(0.0)),
    })
}

/// 执行质量视图：延迟读数来自执行内核七段指标（未连接时保持 null，前端显示「—」）。
fn execution_view(segments: &Value, order_rtt: &Value) -> Value {
    let total = &segments["total"];
    json!({
        "latency_p50_ms": total["p50"].clone(),
        "latency_p95_ms": total["p95"].clone(),
        "latency_p99_ms": total["p99"].clone(),
        "order_count": total["count"].as_u64().unwrap_or(0),
        "order_rtt": order_rtt,
        "segments": segments,
    })
}

async fn stats(State(db): State<Db>) -> Json<Value> {
    let mode = current_mode(&db);
    let segments = match crate::exec_client::global() {
        Some(client) => client.query_segments().await.ok().unwrap_or(Value::Null),
        None => Value::Null,
    };
    let (rows, half_ai, risk, cycle_phases, order_rtt): (
        Vec<(String, f64, i64, String)>,
        Value,
        (f64, f64, f64),
        Value,
        Value,
    ) = {
        let Ok(conn) = db.read() else {
            return json!({
                "trades": 0,
                "wins": 0,
                "losses": 0,
                "win_rate": 0.0,
                "pnl": 0.0,
                "avg_hold_seconds": 0.0,
                "profit_factor": Value::Null,
                "sharpe": 0.0,
                "sortino": 0.0,
                "calmar": 0.0,
                "by_symbol": {},
                "by_reason": {},
                "engine": read_status(&db),
            "execution": execution_view(&segments, &Value::Null),
                "half_ai": {},

                "cycle_phases": Value::Null,
                "error": "数据库不可用",
            })
            .into();
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT symbol, COALESCE(pnl,0), COALESCE(hold_seconds,0), COALESCE(exit_reason,'') \
                 FROM trades WHERE mode=?1 ORDER BY closed_at DESC LIMIT {TRADE_STATS_LIMIT}"
            ))
            .expect("prepare stats");
        let rows = stmt
            .query_map([&mode], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query stats")
            .flatten()
            .collect();
        let half_ai = cached_value(format!("half_ai:{}:{mode}", db.path), 5, || {
            crate::signal_audit::half_ai_stats(&conn, &mode, crate::now(), 86_400)
        });
        let risk = risk_adjusted(&conn, &mode);
        let cycle_phases = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [format!("cycle_phases.{mode}")],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value.as_array().cloned())
            .map(|rows| crate::cycle_timing::summary(&rows))
            .unwrap_or(Value::Null);
        let order_rtt = order_rtt_stats(&conn, &mode);
        (rows, half_ai, risk, cycle_phases, order_rtt)
    };
    let mut wins = 0_i64;
    let mut losses = 0_i64;
    let mut gross_profit = 0.0;
    let mut gross_loss = 0.0;
    let mut hold = 0_i64;
    let mut by_symbol: std::collections::BTreeMap<String, (i64, i64, f64)> =
        std::collections::BTreeMap::new();
    let mut by_reason: std::collections::BTreeMap<String, (i64, f64)> =
        std::collections::BTreeMap::new();
    for (symbol, pnl, seconds, reason) in &rows {
        if *pnl > 0.0 {
            wins += 1;
            gross_profit += pnl;
        } else if *pnl < 0.0 {
            losses += 1;
            gross_loss += pnl.abs();
        }
        hold += seconds;
        let symbol_row = by_symbol.entry(symbol.clone()).or_insert((0, 0, 0.0));
        symbol_row.0 += 1;
        symbol_row.1 += i64::from(*pnl > 0.0);
        symbol_row.2 += pnl;
        let reason_row = by_reason.entry(reason.clone()).or_insert((0, 0.0));
        reason_row.0 += 1;
        reason_row.1 += pnl;
    }
    let count = rows.len() as f64;
    let win_rate = if count == 0.0 {
        0.0
    } else {
        wins as f64 / count * 100.0
    };
    let profit_factor = if gross_loss > 0.0 {
        Value::from(round2(gross_profit / gross_loss))
    } else {
        Value::Null
    };
    let symbols = by_symbol
        .into_iter()
        .map(|(symbol, (n, symbol_wins, pnl))| {
            (
                symbol,
                json!({"n": n, "wins": symbol_wins, "pnl": round2(pnl)}),
            )
        })
        .collect::<serde_json::Map<String, Value>>();
    let reasons = by_reason
        .into_iter()
        .map(|(reason, (n, pnl))| (reason, json!({"n": n, "pnl": round2(pnl)})))
        .collect::<serde_json::Map<String, Value>>();

    let exec_view = execution_view(&segments, &order_rtt);
    let mut status_view = read_status(&db);
    status_view["stats"]["execution"] = exec_view.clone();
    Json(json!({
        "trades": rows.len(),
        "trades_window": TRADE_STATS_LIMIT,
        "wins": wins,
        "losses": losses,
        "win_rate": round2(win_rate),
        "pnl": round4(rows.iter().map(|row| row.1).sum()),
        "avg_hold_seconds": if count == 0.0 { 0.0 } else { round2(hold as f64 / count) },
        "profit_factor": profit_factor,
        "sharpe": risk.0,
        "sortino": risk.1,
        "calmar": risk.2,
        "by_symbol": symbols,
        "by_reason": reasons,
        "engine": status_view,
        "execution": exec_view,
        "half_ai": half_ai,

        "cycle_phases": cycle_phases,
    }))
}

async fn execution(State(db): State<Db>) -> Json<Value> {
    let segments = match crate::exec_client::global() {
        Some(client) => client.query_segments().await.ok().unwrap_or(Value::Null),
        None => Value::Null,
    };
    let mode = current_mode(&db);
    let rtt = db
        .read()
        .map(|conn| order_rtt_stats(&conn, &mode))
        .unwrap_or(Value::Null);
    let total = &segments["total"];
    Json(json!({
        "count": total["count"].as_u64().unwrap_or(0),
        "latency_ms": {
            "p50": total["p50"].clone(),
            "p95": total["p95"].clone(),
            "p99": total["p99"].clone(),
            "max": total["max"].clone(),
        },
        "order_rtt": rtt,
        "segments": segments,
    }))
}

fn write_state(db: &Db, key: &str, value: &str) {
    let conn = db.lock();
    let now = crate::now();
    conn.execute(
        "INSERT INTO engine_state(key, value, updated_at) VALUES(?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (key, value, now),
    )
    .expect("upsert engine_state");
    // 已持有连接锁，不能再走 db.setting()（它会再次加锁，把请求卡死）。
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'engine'",
            [],
            |r| r.get(0),
        )
        .ok();
    let mut group: Value = raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!({}));
    let json_value = match value {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        other => Value::String(other.to_string()),
    };
    if let Some(obj) = group.as_object_mut() {
        obj.insert(key.to_string(), json_value);
    }
    conn.execute(
        "INSERT INTO app_settings(key, value, updated_at) VALUES('engine', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (group.to_string(), now),
    )
    .expect("upsert engine settings");
}

fn current_mode(db: &Db) -> String {
    let Ok(conn) = db.read() else {
        return "demo".to_string();
    };
    conn.query_row(
        "SELECT value FROM engine_state WHERE key = 'mode'",
        [],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .filter(|m| !m.is_empty())
    .unwrap_or_else(|| "demo".to_string())
}

async fn admission(State(db): State<Db>) -> Json<Value> {
    Json(evaluate_admission(&db))
}

/// NQ-Godkiller 最近一轮评估状态（不包含完整信号与复核包，供系统诊断页轮询）。
async fn model_status(State(db): State<Db>) -> Json<Value> {
    let mode = current_mode(&db);
    let empty = |reason: &str| {
        json!({
            "available": false,
            "mode": mode,
            "model_version": "",
            "reason": reason,
            "signal_count": 0,
            "review_packet_count": 0,
            "elapsed_ms": 0,
            "state_bytes": 0,
            "neural_scale": 1.0,
            "neural_paused_until": 0,
            "neural_retrain_suggested": false,
            "model_dir": crate::signal_model::model_dir().map(|path| path.display().to_string()),
            "unvalidated_strategies": crate::signal_model::unvalidated_strategies(),
            "thresholds": thresholds_json(),
        })
    };
    let Ok(conn) = db.read() else {
        return Json(empty("数据库不可用"));
    };
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [format!("model_signals.{mode}")],
            |row| row.get(0),
        )
        .ok();
    let Some(raw) = raw else {
        return Json(empty("模型尚未运行评估"));
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Json(empty("模型状态 JSON 损坏"));
    };
    let signal_count = value["signals"].as_array().map(Vec::len).unwrap_or(0);
    let review_packet_count = value["review_packets"]
        .as_object()
        .map(|items| items.len())
        .unwrap_or(0);
    Json(json!({
        "available": value["available"].as_bool().unwrap_or(false),
        "mode": mode,
        "model_version": value["model_version"].as_str().unwrap_or(""),
        "as_of": value["as_of"],
        "reason": value["reason"].as_str().unwrap_or(""),
        "signal_count": signal_count,
        "review_packet_count": review_packet_count,
        "elapsed_ms": value["elapsed_ms"].as_u64().unwrap_or(0),
        "state_bytes": value["state_bytes"].as_u64().unwrap_or(0),
        "neural_scale": value["neural_scale"].as_f64().unwrap_or(1.0),
        "neural_paused_until": value["neural_paused_until"].as_i64().unwrap_or(0),
        "neural_retrain_suggested": value["neural_retrain_suggested"].as_bool().unwrap_or(false),
        "model_dir": crate::signal_model::model_dir().map(|path| path.display().to_string()),
        "unvalidated_strategies": crate::signal_model::unvalidated_strategies(),
        "thresholds": thresholds_json(),
        "temp_recal": temp_recal_json(),
    }))
}

/// 当前 NQ-Godkiller 策略与因子目录（只读）：策略 JSON、动态权重、模型阈值、
/// 神经模型特征名与在线状态。供「策略与因子」页面展示，不参与任何交易决策。
async fn strategies(State(db): State<Db>) -> Json<Value> {
    let mode = current_mode(&db);
    let root = crate::signal_model::strategy_root();
    let model_dir = crate::signal_model::model_dir();
    let state = godkiller_state_value();
    let mut items = Vec::new();
    let mut error: Option<String> = None;
    if let Some(root) = root.as_ref() {
        match nq_godkiller::StrategyRegistry::load(root) {
            Ok(registry) => {
                let dynamic = state.get("dynamic_weights").and_then(Value::as_object);
                let stats = state.get("stats").and_then(Value::as_object);
                for strategy in registry.iter() {
                    let dynamic_weight = dynamic
                        .and_then(|map| map.get(&strategy.id))
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0);
                    let mut value = serde_json::to_value(strategy).unwrap_or(Value::Null);
                    if let Some(object) = value.as_object_mut() {
                        object.insert("dynamic_weight".into(), json!(dynamic_weight));
                        object.insert(
                            "effective_weight".into(),
                            json!(round_to(strategy.weight * dynamic_weight, 4)),
                        );
                        if let Some(stat) = stats.and_then(|map| map.get(&strategy.id)) {
                            object.insert("stats".into(), stat.clone());
                        }
                    }
                    items.push(value);
                }
            }
            Err(err) => error = Some(format!("策略加载失败: {err}")),
        }
    } else {
        error = Some("未找到 NQ-Godkiller 策略目录".into());
    }
    let archived: Vec<Value> = root
        .as_ref()
        .map(|root| archived_strategies(root))
        .unwrap_or_default();
    let config = crate::signal_model::engine_config();
    let neural = model_dir
        .as_ref()
        .map(|dir| crate::signal_model::neural_model_path(dir));
    let neural_json = match neural.as_ref() {
        Some(path) if path.is_file() => match nq_godkiller::NeuralModel::from_file(path) {
            Ok(model) => json!({
                "available": true,
                "path": path.display().to_string(),
                "name": model.name,
                "version": model.version,
                "feature_count": model.features.len(),
                "features": model.features,
                "labels": model.labels,
                "min_confidence": config.neural_min_confidence,
                "allowed_directions": config.neural_allowed_directions,
            }),
            Err(error) => json!({
                "available": false,
                "path": path.display().to_string(),
                "error": format!("神经模型加载失败: {error}"),
                "min_confidence": config.neural_min_confidence,
                "allowed_directions": config.neural_allowed_directions,
            }),
        },
        Some(path) => json!({
            "available": false,
            "path": path.display().to_string(),
            "error": "神经模型文件不存在",
            "min_confidence": config.neural_min_confidence,
            "allowed_directions": config.neural_allowed_directions,
        }),
        None => json!({
            "available": false,
            "error": "未找到模型目录",
            "min_confidence": config.neural_min_confidence,
            "allowed_directions": config.neural_allowed_directions,
        }),
    };
    let enabled = items
        .iter()
        .filter(|item| item["enabled"].as_bool().unwrap_or(false))
        .count();
    Json(json!({
        "available": error.is_none(),
        "error": error,
        "mode": mode,
        "model_version": model_dir
            .as_ref()
            .map(|dir| crate::signal_model::installed_version(dir))
            .unwrap_or_else(|| crate::signal_model::MODEL_VERSION.to_string()),
        "model_dir": model_dir.as_ref().map(|path| path.display().to_string()),
        "strategy_root": root.as_ref().map(|path| path.display().to_string()),
        "counts": {
            "total": items.len(),
            "enabled": enabled,
            "archived": archived.len(),
        },
        "thresholds": {
            "min_confidence": config.min_confidence,
            "min_analysis_coverage": config.min_analysis_coverage,
            "ai_veto_penalty_min_confidence": config.ai_veto_penalty_min_confidence,
            "neural_min_confidence": config.neural_min_confidence,
            "neural_allowed_directions": config.neural_allowed_directions,
        },
        "unvalidated": crate::signal_model::unvalidated_strategies(),
        "neural": neural_json,
        "state": {
            "inference_scale": state["inference_scale"].as_f64().unwrap_or(1.0),
            "neural_scale": state["neural_scale"].as_f64().unwrap_or(1.0),
            "neural_paused_until": state["neural_paused_until"].as_i64().unwrap_or(0),
            "dynamic_weights": state.get("dynamic_weights").cloned().unwrap_or_else(|| json!({})),
            "stats": state.get("stats").cloned().unwrap_or_else(|| json!({})),
        },
        "strategies": items,
        "archived": archived,
    }))
}

/// 读取 NQ-Godkiller 在线状态文件（动态权重/统计）；缺失或损坏时返回空对象。
fn godkiller_state_value() -> Value {
    let path = std::env::var("NQ_GODKILLER_STATE")
        .unwrap_or_else(|_| "data/nq-godkiller-state.json".into());
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// 归档策略只做只读展示，不进入运行中的 StrategyRegistry。
fn archived_strategies(root: &std::path::Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(root.join("archive")) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            let strategy: nq_godkiller::Strategy = serde_json::from_str(&text).ok()?;
            serde_json::to_value(strategy).ok()
        })
        .collect()
}

/// 运行时温度重校准状态：生效温度、制品温度、样本数与下次触发时间。
fn temp_recal_json() -> Value {
    let state = godkiller_state_value();
    let (artifact_primary, artifact_secondary) = crate::signal_model::neural_artifact_temps();
    let primary_effective = state
        .get("temp_primary")
        .and_then(Value::as_f64)
        .or(artifact_primary);
    let secondary_effective = state
        .get("temp_secondary")
        .and_then(Value::as_f64)
        .or(artifact_secondary);
    let last_recal_at = state
        .get("temp_recal_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let samples = state
        .get("temp_samples")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let interval = nq_godkiller::feedback::TEMP_RECAL_INTERVAL_MS;
    json!({
        "primary_effective": primary_effective,
        "secondary_effective": secondary_effective,
        "artifact_primary": artifact_primary,
        "artifact_secondary": artifact_secondary,
        "last_recal_at": last_recal_at,
        "next_trigger_at": if last_recal_at > 0 { Some(last_recal_at + interval) } else { None },
        "samples": samples,
        "min_samples": nq_godkiller::feedback::TEMP_RECAL_MIN_SAMPLES,
        "ce_improvement": state.get("temp_ce_improvement").and_then(Value::as_f64),
    })
}

/// 当前生效的量化闸门（来自模型 manifest），用于诊断面板核对复核包数量。
fn thresholds_json() -> Value {
    let config = crate::signal_model::engine_config();
    json!({
        "min_confidence": config.min_confidence,
        "min_analysis_coverage": config.min_analysis_coverage,
    })
}

fn evaluate_admission(db: &Db) -> Value {
    let Ok(conn) = db.read() else {
        return json!({
            "ok": false,
            "can_open": false,
            "score": 0.0,
            "mode": "demo",
            "steps": [],
            "blocking": [],
            "warnings": [],
            "account": {},
            "params": {},
            "symbols": [],
            "tradeable_count": 0,
            "evaluated_at": crate::now(),
            "error": "数据库不可用",
        });
    };
    let group = |name: &str| -> Value {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key=?1",
                [name],
                |row| row.get(0),
            )
            .ok();
        let stored = raw
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null);
        let mut merged = crate::settings_api::defaults_of(name);
        if let (Some(base), Some(extra)) = (merged.as_object_mut(), stored.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        merged
    };
    let state = |key: &str| -> String {
        conn.query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .unwrap_or_default()
    };
    let engine = group("engine");
    let risk = group("risk");
    let ai = group("ai");
    let strategy = group("strategy");
    let data = group("data");
    let mode = {
        let stored = state("mode");
        if stored == "live" || stored == "demo" {
            stored
        } else {
            engine["mode"].as_str().unwrap_or("demo").to_string()
        }
    };
    let snapshot: Value =
        serde_json::from_str(&state(&format!("snapshot.{mode}"))).unwrap_or(Value::Null);
    let equity = snapshot["account"]["equity"].as_f64().unwrap_or(0.0);
    let available = snapshot["account"]["available_balance"]
        .as_f64()
        .unwrap_or(0.0);
    let account_ok = snapshot["account"].is_object();
    let prefix = if mode == "live" { "live" } else { "demo" };
    let credential = |name: &str| {
        data.get(&format!("{prefix}_api_{name}_enc"))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    let key_ok = credential("key") && credential("secret");
    let label = if mode == "demo" {
        "模拟盘（币安测试网）"
    } else {
        "实盘（币安主网）"
    };
    let mut steps = vec![step(
        "channel",
        "交易通道",
        key_ok && account_ok,
        if !key_ok {
            format!("{label} 缺少 API Key/Secret")
        } else if account_ok {
            format!("{label} 凭证已配置，最近一次账户快照可用")
        } else {
            format!("{label} 凭证已配置，但还没有可用的账户快照")
        },
        "fail",
        "#/strategy?group=data",
        "配置当前环境密钥",
    )];
    let model_step =
        match crate::signal_model::registry::active(&conn, crate::signal_model::MODEL_NAME) {
            Ok(Some((version, _))) => match crate::signal_model::probe_install() {
                Ok(detail) => step(
                    "model",
                    "信号模型",
                    true,
                    format!("{}（registry active {}）", detail, version.version),
                    "fail",
                    "#/admin/overview/system",
                    "查看系统诊断",
                ),
                Err(error) => step(
                    "model",
                    "信号模型",
                    false,
                    format!("模型文件不可用，引擎会 fail-closed 不开新仓: {error}"),
                    "fail",
                    "#/admin/overview/system",
                    "检查模型目录",
                ),
            },
            Ok(None) => step(
                "model",
                "信号模型",
                false,
                "没有 active 模型版本，引擎会 fail-closed 不开新仓".into(),
                "fail",
                "#/admin/overview/system",
                "检查模型目录",
            ),
            Err(error) => step(
                "model",
                "信号模型",
                false,
                format!("模型状态读取失败: {error}"),
                "fail",
                "#/admin/overview/system",
                "检查模型目录",
            ),
        };
    steps.push(model_step);
    let ai_enabled = ai["enabled"].as_bool().unwrap_or(false);
    let models: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ai_providers WHERE enabled != 0",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    steps.push(step(
        "ai",
        "AI 复核",
        !ai_enabled || models > 0,
        if !ai_enabled {
            "AI 已关闭: 纯量化决策, 不影响开仓".into()
        } else if models > 0 {
            "已接入可用模型, 开仓前会做方向/杠杆复核".into()
        } else {
            "AI 已开启但未配置模型: 当前自动回退纯量化 (不会阻塞开仓)".into()
        },
        "warn",
        "#/ai",
        "接入模型",
    ));
    let symbols = load_symbol_rows(&conn);
    let enabled: Vec<_> = symbols.into_iter().filter(|row| row.enabled).collect();
    steps.push(step(
        "pool",
        "标的池",
        !enabled.is_empty(),
        if enabled.is_empty() {
            "标的池为空, 引擎不会扫描任何品种".into()
        } else {
            // 标的池上限 20，直接列全，避免只显示前 6 个让人以为池里就这些。
            format!(
                "已启用 {} 个标的: {}",
                enabled.len(),
                enabled
                    .iter()
                    .map(|row| row.symbol.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
        "fail",
        "#/symbols",
        "管理标的池",
    ));
    // 单仓保证金比例与最大持仓数来自可配置参数。
    let margin_pct = risk["margin_pct"]
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(100.0)
        .clamp(0.0, 100.0);
    let max_positions = engine["max_positions"].as_i64().unwrap_or(2).clamp(1, 10);
    let leverage_floor = risk["min_leverage"].as_f64().unwrap_or(1.0).max(1.0);
    let leverage_cap = risk["max_leverage"]
        .as_f64()
        .unwrap_or(100.0)
        .max(leverage_floor);
    let margin_mult = 1.0;
    let allocatable_low = equity * margin_pct / 100.0 * leverage_floor * margin_mult;
    let allocatable_high = equity * margin_pct / 100.0 * leverage_cap * margin_mult;
    let min_equity = risk["min_equity_usdt"].as_f64().unwrap_or(0.5);
    steps.push(step(
        "funds",
        "资金与风控",
        account_ok && equity >= min_equity && available > 0.0,
        if account_ok {
            format!(
                "权益 {equity:.4} USDT (下限 {min_equity}), 单笔可分配名义额约 {allocatable_low:.2}–{allocatable_high:.2} USDT（保证金 {margin_pct:.0}%，杠杆由本地规则计算）"
            )
        } else {
            "账户读取失败: 还没有可用的账户快照".into()
        },
        "fail",
        "#/strategy?group=risk",
        "调整风控参数",
    ));
    let enabled_flag = state("enabled") == "true";
    // 后台是否真的在跑：只看 enabled 会把「开关开着但任务已经死了」说成运行中。
    let last_cycle = state("last_cycle_ts").parse::<i64>().unwrap_or(0);
    let cycle_interval_sec = crate::runtime::cycle_interval_sec(&conn);
    let liveness_threshold_sec = crate::runtime::liveness_threshold_sec(cycle_interval_sec);
    let heartbeat_age = if last_cycle > 0 {
        (crate::now() - last_cycle).max(0)
    } else {
        -1
    };
    let engine_alive = (0..liveness_threshold_sec).contains(&heartbeat_age);
    let windows = engine["trading_windows"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| vec!["00:00-24:00".into()]);
    let offset = engine["timezone_offset"]
        .as_i64()
        .unwrap_or(8)
        .clamp(-12, 14);
    let local = crate::now() + offset * 3600;
    let minutes = local.rem_euclid(86_400) / 60;
    let window_ok = crate::risk::trading_window_open(&windows, minutes);
    let consecutive: i64 = state("consecutive_losses").parse().unwrap_or(0);
    let loss_limit = risk["consecutive_loss_limit"].as_i64().unwrap_or(i64::MAX);
    let halted = state("halted");
    let halted_on = !halted.is_empty() && halted != "0" && halted != "false";
    // 全局冷却：任何标的亏损平仓后写一条 kind='global' 的 cooldown，冷却内禁止新开仓。
    let global_cooldown_until = conn
        .query_row(
            "SELECT until_ts FROM cooldowns WHERE kind='global' AND until_ts>?1 \
             ORDER BY until_ts DESC LIMIT 1",
            [crate::now()],
            |row| row.get::<_, i64>(0),
        )
        .ok();
    let global_cooldown = global_cooldown_until.is_some();
    let engine_ok = enabled_flag
        && engine_alive
        && window_ok
        && consecutive < loss_limit
        && !halted_on
        && !global_cooldown;
    let mut details = Vec::new();
    if !enabled_flag {
        details.push("引擎未启动 (总览页点「启动引擎」)".to_string());
    } else if !engine_alive {
        // 这是 warn 级别：不拦开仓，但必须说清楚「开关开着 ≠ 引擎在跑」。
        details.push(if last_cycle > 0 {
            format!(
                "引擎开关已开但后台没有心跳（上次扫描 {heartbeat_age} 秒前，判活阈值 {liveness_threshold_sec} 秒，扫描周期 {cycle_interval_sec} 秒）：服务重启后引擎未恢复，或后台任务已退出"
            )
        } else {
            format!(
                "引擎开关已开但后台从未跑过一轮（判活阈值 {liveness_threshold_sec} 秒，扫描周期 {cycle_interval_sec} 秒）：服务重启后引擎未恢复，或后台任务已退出"
            )
        });
    }
    if !window_ok {
        details.push("当前不在允许开仓的时段".to_string());
    }
    if consecutive >= loss_limit {
        details.push(format!("连亏 {consecutive} 笔触发冷静期"));
    }
    if halted_on {
        details.push(format!("已熔断: {}", &halted[..halted.len().min(60)]));
    }
    if let Some(until) = global_cooldown_until {
        details.push(format!(
            "全局冷却中，剩余 {}s",
            (until - crate::now()).max(0)
        ));
    }
    steps.push(step(
        "engine",
        "引擎与交易时段",
        engine_ok,
        if details.is_empty() {
            "引擎运行中, 处于允许开仓的时段".into()
        } else {
            details.join("; ")
        },
        "warn",
        "#/strategy?group=engine",
        "调整时段/间隔",
    ));
    let params = crate::risk::SizeParams {
        margin_pct,
        min_notional_buffer: risk["min_notional_buffer"].as_f64().unwrap_or(1.05),
        // 设置面板预览拿不到本次开仓的止损价，风险预算不参与预览；
        // 实际下单在 runtime 里按实盘 stop_pct 生效。
        max_trade_risk_pct: 0.0,
        max_portfolio_risk_pct: 0.0,
        stop_pct: 0.0,
        existing_risk: 0.0,
    };
    let max_leverage = risk["max_leverage"].as_i64().unwrap_or(100);
    let min_leverage = risk["min_leverage"]
        .as_i64()
        .unwrap_or(1)
        .clamp(1, max_leverage);
    let mut rows = Vec::new();
    for symbol in &enabled {
        let market = snapshot["markets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["symbol"].as_str() == Some(symbol.symbol.as_str()));
        let Some(price) = market
            .and_then(|item| item["mark_price"].as_f64())
            .filter(|v| *v > 0.0)
        else {
            rows.push(json!({
                "symbol": symbol.symbol, "tradeable": false, "reason": "缺少交易规则或行情",
                "max_leverage": 0, "min_notional": Value::Null, "leverage_used": 0,
                "required_margin": 0.0, "suggested_leverage": 0,
                "max_leverage_used": 0, "required_margin_at_max": 0.0,
            }));
            continue;
        };
        let filter = symbol.filter();
        let upper = 1.max(max_leverage.min(symbol.max_leverage).min(100));
        // 自检按 AI 未给杠杆时的回退值（下限）估算，避免夸大仓位
        let leverage = min_leverage.min(upper).max(1);
        let available_for_size = if account_ok { Some(available) } else { None };
        let (qty, note) = crate::risk::estimate_qty(
            equity,
            price,
            leverage as f64,
            &params,
            &filter,
            available_for_size,
        );
        let need =
            filter.effective_min_notional(price) * params.min_notional_buffer.clamp(1.0, 3.0);
        rows.push(json!({
            "symbol": symbol.symbol,
            "tradeable": qty > 0.0,
            "reason": if qty > 0.0 { "" } else { note.as_str() },
            "price": price,
            "max_leverage": symbol.max_leverage,
            "leverage_used": leverage,
            "max_leverage_used": upper,
            "min_qty": filter.effective_min_qty(price),
            "min_notional": (need * 10_000.0).round() / 10_000.0,
            "required_margin": (need / leverage as f64 * 10_000.0).round() / 10_000.0,
            "required_margin_at_max": (need / upper as f64 * 10_000.0).round() / 10_000.0,
            "allocatable_notional": (equity * margin_pct / 100.0 * leverage as f64 * 10_000.0).round() / 10_000.0,
            "suggested_leverage": 0,
            "qty_if_open": qty,
            "notional_if_open": if qty > 0.0 { (qty * price * 10_000.0).round() / 10_000.0 } else { 0.0 },
        }));
    }
    let tradeable = rows.iter().filter(|row| row["tradeable"] == true).count();
    let all_tradeable = !rows.is_empty() && tradeable == rows.len();
    steps.push(step(
        "symbols",
        "可交易标的",
        all_tradeable,
        if all_tradeable {
            format!("{tradeable}/{} 个标的在当前权益下可下单", rows.len())
        } else if rows.is_empty() {
            "标的池为空".into()
        } else if tradeable > 0 {
            format!(
                "{tradeable}/{} 个标的在当前权益下可下单；{} 个暂不可下单（详见下表）",
                rows.len(),
                rows.len() - tradeable
            )
        } else {
            "当前权益不足以满足任何标的的最小名义额".into()
        },
        "warn",
        "#/symbols",
        "优化标的池",
    ));
    let blocking: Vec<_> = steps
        .iter()
        .filter(|item| item["ok"] == false && item["level"] == "fail")
        .map(|item| item["key"].clone())
        .collect();
    let warnings: Vec<_> = steps
        .iter()
        .filter(|item| item["ok"] == false && item["level"] == "warn")
        .map(|item| item["key"].clone())
        .collect();
    let passed = steps.iter().filter(|item| item["ok"] == true).count();
    let open_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE status='open' AND mode=?1 \
             AND CASE WHEN json_valid(features) \
               THEN COALESCE(json_extract(features,'$.leg_type'),'main') ELSE 'main' END='main'",
            [&mode],
            |row| row.get(0),
        )
        .unwrap_or(0);
    json!({
        "ok": blocking.is_empty(),
        "can_open": tradeable > 0 && blocking.is_empty() && enabled_flag && !global_cooldown,
        "score": (passed as f64 / steps.len() as f64 * 1000.0).round() / 1000.0,
        "mode": mode,
        "steps": steps,
        "blocking": blocking,
        "warnings": warnings,
        "account": {
            "equity": (equity * 1_000_000.0).round() / 1_000_000.0,
            "available": (available * 1_000_000.0).round() / 1_000_000.0,
            "positions": open_count,
            "max_positions": max_positions,
        },
        "params": {

            "margin_pct": margin_pct,
            "min_leverage": min_leverage,
            "max_leverage": max_leverage,
            "sl_estimate_pct": 0.5,
            "timeframe": strategy["timeframe"].as_str().unwrap_or("15m"),

        },
        "symbols": rows,
        "tradeable_count": tradeable,
        "evaluated_at": crate::now(),
    })
}

struct SymbolRow {
    symbol: String,
    enabled: bool,
    max_leverage: i64,
    tick_sz: String,
    min_sz: String,
    min_notional: f64,
}

impl SymbolRow {
    fn filter(&self) -> crate::live::SymbolFilter {
        crate::live::SymbolFilter {
            qty_step: self.min_sz.parse().unwrap_or(0.001),
            min_qty: self.min_sz.parse().unwrap_or(0.001),
            price_tick: self.tick_sz.parse().unwrap_or(0.01),
            min_notional: self.min_notional,
        }
    }
}

fn load_symbol_rows(conn: &Connection) -> Vec<SymbolRow> {
    let mut stmt = match conn.prepare(
        "SELECT symbol, enabled, max_leverage, tick_sz, min_sz, min_notional FROM trading_symbols",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return Vec::new(),
    };
    stmt.query_map([], |row| {
        Ok(SymbolRow {
            symbol: row.get(0)?,
            enabled: row.get::<_, i64>(1)? != 0,
            max_leverage: row.get(2)?,
            tick_sz: row.get(3)?,
            min_sz: row.get(4)?,
            min_notional: row.get(5)?,
        })
    })
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

fn step(
    key: &str,
    title: &str,
    ok: bool,
    detail: String,
    level: &str,
    action: &str,
    action_text: &str,
) -> Value {
    json!({
        "key": key,
        "title": title,
        "ok": ok,
        "level": if ok { "ok" } else { level },
        "detail": detail,
        "action": action,
        "action_text": action_text,
    })
}

/// 引擎运行态。前端总览、引擎控制都读这一份，
/// 账户权益、持仓、统计必须在这里齐活——少一个字段页面就显示 0。
fn read_status(db: &Db) -> Value {
    let Ok(conn) = db.read() else {
        return json!({
            "enabled": false,
            "reverse_entry": false,
            "mode": "demo",
            "env_label": "模拟盘 · 币安测试网",
            "running": false,
            "heartbeat_age": -1,
            "cycle_interval_sec": 0,
            "liveness_threshold_sec": 0,
            "version": env!("CARGO_PKG_VERSION"),
            "last_cycle_ts": 0,
            "last_cycle_ms": 0,
            "last_error": "",
            "halted": "",
            "account": {},
            "positions": [],
            "stats": {},
            "error": "数据库不可用",
        });
    };
    let mut stmt = conn
        .prepare("SELECT key, value FROM engine_state")
        .expect("prepare state");
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let get = |k: &str| {
        rows.iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let mode = get("mode");
    let mode = if mode.is_empty() {
        "demo".to_string()
    } else {
        mode
    };
    let last_cycle = get("last_cycle_ts").parse::<i64>().unwrap_or(0);
    let now = crate::now();
    // 心跳年龄：后台任务还在跑就是新鲜的。引擎停用时后台仍然心跳，
    // 所以 running 与 enabled 要分开看。
    let heartbeat_age = if last_cycle > 0 {
        (now - last_cycle).max(0)
    } else {
        -1
    };
    // 判活阈值跟着扫描周期走：周期 10 分钟时，两轮之间的间歇期长达近 10 分钟，
    // 阈值写死 180 秒会把间歇期误报成「引擎停了」。
    let cycle_interval_sec = crate::runtime::cycle_interval_sec(&conn);
    let liveness_threshold_sec = crate::runtime::liveness_threshold_sec(cycle_interval_sec);
    let running = (0..liveness_threshold_sec).contains(&heartbeat_age);

    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "enabled": get("enabled") == "true",
        "reverse_entry": get("reverse_entry") == "true",
        "mode": mode,
        "env_label": if mode == "live" { "实盘 · 币安主网" } else { "模拟盘 · 币安测试网" },
        "running": running,
        "heartbeat_age": heartbeat_age,
        "cycle_interval_sec": cycle_interval_sec,
        "liveness_threshold_sec": liveness_threshold_sec,
        // 前端只靠 enabled 分辨不出「后台任务是否真的跑过周期」，带上心跳便于判断
        "last_cycle_ts": last_cycle,
        "last_cycle_ms": get("last_cycle_ms").parse::<i64>().unwrap_or(0),
        "last_error": get("last_error"),
        "halted": get("halted"),
        "account": account_view(&conn, &mode),
        "positions": open_positions(&conn, &mode),
        "stats": stats_view(&conn, &mode),
    })
}

/// 账户视图：权益 = 钱包 + 浮动盈亏。
/// 优先用最近一次账户快照；没有快照就用权益采样；再没有就用配置的初始资金，
/// 不能返回 0——0 会被当成「账户爆仓」。
fn account_view(conn: &rusqlite::Connection, mode: &str) -> Value {
    let now = crate::now();
    let mut margin_used = 0.0;
    let mut position_unrealized = 0.0;
    let mut position_count = 0_i64;
    if let Ok(mut stmt) = conn.prepare(
        "SELECT side, qty, entry_price, mark_price, margin, venue_unrealized, venue_ts \
         FROM positions WHERE mode=?1 AND status='open'",
    ) {
        if let Ok(rows) = stmt.query_map([mode], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        }) {
            for row in rows.flatten() {
                let (side, qty, entry, mark, margin, venue_unrealized, venue_ts) = row;
                let direction = if side == "long" { 1.0 } else { -1.0 };
                let mark = if mark == 0.0 { entry } else { mark };
                let fresh = venue_ts > 0 && now - venue_ts < VENUE_FRESH_SEC;
                position_unrealized += if fresh {
                    venue_unrealized
                } else {
                    (mark - entry) * qty * direction
                };
                margin_used += margin;
                position_count += 1;
            }
        }
    }
    let snapshot: Option<Value> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [format!("snapshot.{mode}")],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let live = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='account.live'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let live_ts = live
        .as_ref()
        .and_then(|value| value["ts"].as_i64())
        .unwrap_or(0);
    let live_fresh = live_ts > 0 && now - live_ts < 30;
    let refresh_error = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='account.live.error'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value["error"].as_str().map(str::to_string))
        .unwrap_or_default();
    let snapshot_equity = snapshot
        .as_ref()
        .and_then(|value| value["account"]["equity"].as_f64());
    let snapshot_wallet = snapshot
        .as_ref()
        .and_then(|value| value["account"]["wallet"].as_f64());
    let snapshot_available = snapshot
        .as_ref()
        .and_then(|value| value["account"]["available_balance"].as_f64());
    let snapshot_ts = snapshot
        .as_ref()
        .and_then(|value| {
            value["ts"]
                .as_i64()
                .or_else(|| value["updated_at"].as_i64())
        })
        .unwrap_or(0);
    let point: Option<(f64, f64, f64)> = conn
        .query_row(
            "SELECT wallet, available, unrealized FROM equity_points \
             WHERE mode=?1 ORDER BY ts DESC LIMIT 1",
            [mode],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let engine_settings: Value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key='engine'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let initial = engine_settings["initial_equity"].as_f64().unwrap_or(1000.0);
    // 最大持仓数与开仓检查同口径：engine.max_positions，缺省 2。
    let max_positions = engine_settings["max_positions"]
        .as_i64()
        .unwrap_or(2)
        .clamp(1, 10);
    // 权益口径：实时账户快照优先，其次最近一次账户快照，最后账本/初始资金。
    // `wallet + unrealized == equity` 必须始终成立；仓位浮盈单独用
    // `positions_unrealized` 暴露，便于对账时定位交易所快照与本地持仓的差异。
    let (equity, wallet, available, unrealized, source, updated_at, stale, error) = if let (
        true,
        Some(equity),
    ) =
        (live_fresh, live.as_ref().and_then(|v| v["equity"].as_f64()))
    {
        let wallet = live
            .as_ref()
            .and_then(|value| value["wallet"].as_f64())
            .unwrap_or((equity - position_unrealized).max(0.0));
        let unrealized = live
            .as_ref()
            .and_then(|value| value["unrealized"].as_f64())
            .unwrap_or(equity - wallet);
        let available = live
            .as_ref()
            .and_then(|value| value["available"].as_f64())
            .unwrap_or(0.0);
        (
            equity, wallet, available, unrealized, "live", live_ts, false, "",
        )
    } else if let Some(equity) = snapshot_equity {
        let wallet = snapshot_wallet.unwrap_or_else(|| (equity - position_unrealized).max(0.0));
        (
            equity,
            wallet,
            snapshot_available.unwrap_or(0.0),
            equity - wallet,
            "snapshot",
            snapshot_ts,
            true,
            "实时账户快照不可用，显示最近一次快照",
        )
    } else if let Some((wallet, available, unrealized)) = point {
        (
            wallet + unrealized,
            wallet,
            available,
            unrealized,
            "ledger",
            0,
            true,
            "账户快照不可用，显示账本采样",
        )
    } else {
        (
            initial,
            initial,
            initial,
            0.0,
            "initial",
            0,
            true,
            "账户快照不可用，显示初始资金",
        )
    };
    let error = if source == "snapshot" && !refresh_error.is_empty() {
        format!("实时账户快照不可用: {refresh_error}")
    } else {
        error.to_string()
    };
    json!({
        "equity": round4(equity),
        "wallet": round4(wallet),
        "available": round4(available),
        "unrealized": round4(unrealized),
        "positions_unrealized": round4(position_unrealized),
        "margin_used": round4(margin_used),
        "positions": position_count,
        "max_positions": max_positions,
        "mode": mode,
        "source": source,
        "updated_at": updated_at,
        "stale": stale,
        "error": error,
    })
}

fn round4(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    crate::quant::round4(value)
}

/// 当前环境的在仓持仓，字段与 /engine/positions 一致。
fn open_positions(conn: &rusqlite::Connection, mode: &str) -> Vec<Value> {
    let now = crate::now();
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, symbol, side, qty, entry_price, mark_price, leverage, margin, sl_price, tp_price, \
         opened_at, status, mode, venue_unrealized, venue_ts, partial_taken_at, COALESCE(features,'') \
         FROM positions WHERE mode = ?1 AND status='open' ORDER BY opened_at DESC LIMIT 100",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([mode], |r| position_value(r, now));
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// 风险调整指标：与回测共用 performance 实现，口径只由权益采样点决定。
/// 样本不足或库缺 equity_points 表时返回全 0，不 panic。
fn risk_adjusted(conn: &rusqlite::Connection, mode: &str) -> (f64, f64, f64) {
    let mut points: Vec<(i64, f64)> = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT ts, wallet + unrealized FROM equity_points WHERE mode=?1 ORDER BY ts ASC")
    {
        if let Ok(rows) = stmt.query_map([mode], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        {
            points = rows.flatten().collect();
        }
    }
    let returns = crate::performance::returns_from_equity(&points);
    let periods_per_year = crate::performance::periods_per_year(&points);
    let drawdown_pct = crate::performance::max_drawdown_pct(&points);
    (
        round4(crate::performance::sharpe(&returns, periods_per_year)),
        round4(crate::performance::sortino(&returns, periods_per_year)),
        round4(crate::performance::calmar(
            &returns,
            periods_per_year,
            drawdown_pct,
        )),
    )
}

/// 总览用的统计：已实现盈亏、胜率、连亏、冷却、死信、执行质量。
fn stats_view(conn: &rusqlite::Connection, mode: &str) -> Value {
    let mut trades = 0_i64;
    let mut wins = 0_i64;

    let mut realized_pnl = 0.0;
    if let Ok(mut stmt) =
        conn.prepare(&format!(
            "SELECT COALESCE(pnl,0) FROM trades WHERE mode=?1 ORDER BY closed_at DESC LIMIT {TRADE_STATS_LIMIT}"
        ))
    {
        if let Ok(rows) = stmt.query_map([mode], |r| r.get::<_, f64>(0)) {
            for pnl in rows.flatten() {
                trades += 1;
                realized_pnl += pnl;
                if pnl > 0.0 {
                    wins += 1;

                }
            }
        }
    }
    let win_rate = if trades == 0 {
        0.0
    } else {
        (wins as f64 / trades as f64 * 100.0 * 100.0).round() / 100.0
    };
    let consecutive_losses = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='consecutive_losses'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let guard_until = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='sl_guard_until'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let stoploss_guard_remaining = (guard_until - crate::now()).max(0);
    let mut cooldowns = serde_json::Map::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT symbol, until_ts, reason FROM cooldowns WHERE until_ts > ?1")
    {
        if let Ok(rows) = stmt.query_map([crate::now()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for row in rows.flatten() {
                let (symbol, until_ts, reason) = row;
                cooldowns.insert(
                    symbol,
                    json!({
                        "until_ts": until_ts,
                        "remaining": (until_ts - crate::now()).max(0),
                        "reason": reason,
                    }),
                );
            }
        }
    }
    let dead_pending = conn
        .query_row(
            "SELECT COUNT(*) FROM write_failures WHERE resolved=0",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    let dead_stuck = conn
        .query_row(
            "SELECT COUNT(*) FROM write_failures WHERE resolved=0 AND auto_attempts >= 5",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    let dead_last_ts = conn
        .query_row("SELECT COALESCE(MAX(ts),0) FROM write_failures", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0);
    // 风险调整指标与回测共用同一套 performance 实现，口径只由权益采样点决定。
    json!({
        "trades": trades,
        "win_rate": win_rate,
        "realized_pnl": round4(realized_pnl),
        "consecutive_losses": consecutive_losses,
        "cooldowns": cooldowns,
        "stoploss_guard_remaining": stoploss_guard_remaining,
        "dead_letters": {
            "pending": dead_pending,
            "stuck": dead_stuck,
            "last_ts": dead_last_ts,
        },
        "execution": Value::Null,
    })
}

/// 测试夹具：建一张最小可用的引擎库（positions / orders / trades / engine_state）。
///
/// 仅测试可见；正式构建不编译，避免把夹具当成可用 API。
#[cfg(test)]
fn seed(path: &std::path::Path) -> Db {
    let _ = std::fs::remove_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
         CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
         CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
         mark_price REAL, leverage REAL, margin REAL, sl_price REAL, tp_price REAL, peak_price REAL, \
         trough_price REAL, \
         initial_sl_price REAL, signal_score REAL, opened_at INTEGER, closed_at INTEGER, exit_price REAL, \
         exit_reason TEXT, realized_pnl REAL, fees REAL, \
         status TEXT, mode TEXT, venue_unrealized REAL, venue_ts INTEGER, partial_taken_at INTEGER, \
         features TEXT); \
         CREATE TABLE orders(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, side TEXT, order_type TEXT, \
         qty REAL, price REAL, status TEXT, purpose TEXT, client_order_id TEXT, exchange_order_id TEXT, \
         reduce_only INTEGER, mode TEXT); \
         CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
         exit_price REAL, leverage REAL, notional REAL, pnl REAL, pnl_pct REAL, roi_pct REAL, fees REAL, \
         opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, exit_reason TEXT, ai_confidence REAL, \
ai_reason TEXT, signal_score REAL, mode TEXT, reviewed INTEGER, review_note TEXT, \
          ai_action TEXT, ai_scale REAL, ai_reviewed INTEGER, ai_provider TEXT, ai_model TEXT, \
         ai_prompt_profile TEXT, ai_latency_ms INTEGER, regime TEXT, sub_regime TEXT, \
         strategy_type TEXT, regime_metrics JSON); \
         INSERT INTO engine_state VALUES('enabled','false',0); \
         INSERT INTO engine_state VALUES('mode','demo',0); \
         INSERT INTO app_settings VALUES('engine','{\"enabled\":false,\"mode\":\"demo\"}',0);",
    )
    .unwrap();
    drop(conn);
    Db::open(path.to_str().unwrap()).unwrap()
}

#[cfg(test)]
mod tests;
