//! HTTP endpoints for NQ-Exit health and recent audit decisions.

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/exit_model/health", get(health))
        .route("/exit_model/decisions", get(decisions))
        .route("/exit_model/versions", get(versions))
        .route("/exit_model/approve", post(approve))
        .route("/exit_model/rollback", post(rollback))
}

async fn versions(State(db): State<Db>) -> Json<Value> {
    let conn = db.lock();
    let items = crate::exit_model::governance::list_versions(&conn)
        .unwrap_or_default()
        .into_iter()
        .map(|v| {
            json!({
                "id": v.id,
                "version": v.version,
                "status": v.status,
                "created_at": v.created_at,
                "activated_at": v.activated_at,
                "retired_at": v.retired_at,
                "trigger": v.trigger,
            })
        })
        .collect::<Vec<_>>();
    let active = crate::exit_model::governance::list_versions(&conn)
        .ok()
        .and_then(|_| crate::signal_model::registry::active(&conn, "nq-exit").ok().flatten())
        .map(|(v, prev)| json!({"version": v.version, "version_id": v.id, "previous_version_id": prev}));
    Json(json!({"items": items, "active": active}))
}

#[derive(Deserialize)]
struct VersionIn {
    version: String,
}

async fn approve(State(db): State<Db>, Json(body): Json<VersionIn>) -> Json<Value> {
    let root = crate::exit_model::runner::default_model_root();
    let registry = crate::exit_model::ExitRegistry::new(root);
    let verified = match registry.verify(&body.version) {
        Ok(value) => value,
        Err(error) => return Json(json!({"ok": false, "error": error})),
    };
    let dir = registry.model_dir(&body.version);
    let manifest_path = dir.join("manifest.json");
    let mut manifest_value: Value = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = manifest_value.as_object_mut() {
        obj.insert("approved".into(), json!(true));
    }
    let manifest_text = match serde_json::to_string_pretty(&manifest_value) {
        Ok(text) => text,
        Err(error) => return Json(json!({"ok": false, "error": error.to_string()})),
    };
    if let Err(error) = std::fs::write(&manifest_path, &manifest_text) {
        return Json(json!({"ok": false, "error": format!("写 manifest 失败: {error}")}));
    }
    let manifest_json = std::fs::read_to_string(&manifest_path).unwrap_or(manifest_text);
    let metrics_json =
        std::fs::read_to_string(dir.join("metrics.json")).unwrap_or_else(|_| "{}".into());
    let conn = db.lock();
    let source_sha =
        crate::exit_model::registry::sha256_file(&dir.join(&verified.manifest.weights_file))
            .unwrap_or_default();
    let id = match crate::exit_model::governance::register_version(
        &conn,
        &body.version,
        &source_sha,
        &dir.to_string_lossy(),
        &manifest_json,
        &metrics_json,
    ) {
        Ok(id) => id,
        Err(error) => return Json(json!({"ok": false, "error": error})),
    };
    match crate::exit_model::governance::activate_version(&conn, id, "manual_approval") {
        Ok(()) => {
            Json(json!({"ok": true, "version": body.version, "version_id": id, "activated": true}))
        }
        Err(error) => Json(json!({"ok": false, "error": error})),
    }
}

#[derive(Deserialize)]
struct RollbackIn {
    #[serde(default)]
    reason: String,
}

async fn rollback(State(db): State<Db>, Json(body): Json<RollbackIn>) -> Json<Value> {
    let reason = if body.reason.trim().is_empty() {
        "manual_rollback"
    } else {
        body.reason.trim()
    };
    let conn = db.lock();
    match crate::exit_model::governance::rollback_active(&conn, reason, "manual_rollback") {
        Ok(()) => Json(json!({"ok": true, "reason": reason})),
        Err(error) => Json(json!({"ok": false, "error": error})),
    }
}

async fn health(State(db): State<Db>) -> Json<Value> {
    let conn = db.lock();
    let cfg = crate::exit_model::ExitModelConfig::load(&conn);
    let root = crate::exit_model::runner::default_model_root();
    let registry = crate::exit_model::ExitRegistry::new(root);
    let verified = registry.verify(&cfg.version);
    let (decision_count, error_count, last_ts): (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN execution_status='failed' THEN 1 ELSE 0 END),0), \
             COALESCE(MAX(ts_ms),0) FROM exit_model_decisions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap_or((0, 0, 0));
    let tick_state: serde_json::Value = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='exit_model.health'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(serde_json::Value::Null);
    let open_positions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE status='open' AND qty>0",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let health = crate::exit_model::ExitHealth {
        model_loaded: verified.is_ok() && tick_state["model_loaded"].as_bool().unwrap_or(true),
        schema_ok: verified.is_ok(),
        last_market_ts_ms: tick_state["last_market_ts_ms"].as_i64().unwrap_or(0),
        last_latency_ms: tick_state["last_latency_ms"].as_f64().unwrap_or(0.0),
        consecutive_errors: tick_state["errors"].as_u64().unwrap_or(0) as u32,
        decisions: decision_count.max(0) as u64,
        errors: error_count.max(0) as u64,
        open_positions: open_positions.max(0) as usize,
        monitored_positions: tick_state["processed"].as_u64().unwrap_or(0) as usize,
    };
    let now_ms = crate::now_millis();
    Json(json!({
        "mode": cfg.mode.as_str(),
        "version": cfg.version,
        "model_available": verified.is_ok(),
        "model_error": verified.err(),
        "health": health.to_json(now_ms, crate::exit_model::health::DEFAULT_STALE_MS, crate::exit_model::health::DEFAULT_LATENCY_BUDGET_MS),
        "decisions": decision_count,
        "errors": error_count,
        "last_decision_ts_ms": last_ts,
        "tick": tick_state,
    }))
}

#[derive(Deserialize)]
struct LimitQuery {
    #[serde(default)]
    limit: Option<i64>,
}

async fn decisions(State(db): State<Db>, Query(query): Query<LimitQuery>) -> Json<Value> {
    let conn = db.lock();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT decision_id, ts_ms, mode, position_id, symbol, side, model_version, action, \
         reduce_fraction, p_hold, p_reduce, p_close, consensus, dispersion, latency_ms, \
         execution_status, order_id, error FROM exit_model_decisions \
         ORDER BY ts_ms DESC, id DESC LIMIT ?1",
    ) {
        if let Ok(rows) = stmt.query_map([limit], |row| {
            Ok(json!({
                "decision_id": row.get::<_, String>(0)?,
                "ts_ms": row.get::<_, i64>(1)?,
                "mode": row.get::<_, String>(2)?,
                "position_id": row.get::<_, i64>(3)?,
                "symbol": row.get::<_, String>(4)?,
                "side": row.get::<_, String>(5)?,
                "model_version": row.get::<_, String>(6)?,
                "action": row.get::<_, String>(7)?,
                "reduce_fraction": row.get::<_, f64>(8)?,
                "p_hold": row.get::<_, f64>(9)?,
                "p_reduce": row.get::<_, f64>(10)?,
                "p_close": row.get::<_, f64>(11)?,
                "consensus": row.get::<_, f64>(12)?,
                "dispersion": row.get::<_, f64>(13)?,
                "latency_ms": row.get::<_, f64>(14)?,
                "execution_status": row.get::<_, String>(15)?,
                "order_id": row.get::<_, String>(16)?,
                "error": row.get::<_, String>(17)?,
            }))
        }) {
            items = rows.filter_map(Result::ok).collect();
        }
    }
    Json(json!({ "items": items, "limit": limit }))
}
