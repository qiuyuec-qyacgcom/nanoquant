//! 败率特征库 API：库列表、阈值/状态人工修改、候选审核、命中与归因观察。

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::loss_signature::{
    entry_feature_allowed, load_all, load_by_id, normalize_operator, observation_config,
    operator_hits, parse_entry_features, LossSignature, MIN_CANDIDATE_SAMPLES,
};

type ApiError = (StatusCode, Json<Value>);

fn bad(message: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(json!({"detail": message.into()})))
}

fn internal(message: impl Into<String>) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": message.into()})),
    )
}

fn not_found(message: impl Into<String>) -> ApiError {
    (StatusCode::NOT_FOUND, Json(json!({"detail": message.into()})))
}

pub fn routes() -> Router<Db> {
    Router::new()
        .route("/loss-signatures", get(list).post(create))

        .route("/loss-signatures/candidates", get(candidates))
        .route(
            "/loss-signatures/candidates/{id}/approve",
            post(approve_candidate),
        )
        .route(
            "/loss-signatures/candidates/{id}/reject",
            post(reject_candidate),
        )
        .route("/loss-signatures/hits", get(hits))
        .route("/loss-signatures/observations", get(observations))
        .route("/loss-signatures/{id}", get(detail).delete(delete_signature))
        .route("/loss-signatures/{id}/threshold", post(update_threshold))
        .route("/loss-signatures/{id}/status", post(update_status))
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    enabled: Option<String>,
}

fn bool_from_text(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn signature_json(conn: &rusqlite::Connection, signature: &LossSignature) -> Value {
    let hits_7d: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM loss_signature_hits WHERE code=?1 AND ts>=?2",
            rusqlite::params![signature.code, crate::now() - 7 * 86_400],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let (shadow_n, shadow_losses) =
        crate::loss_signature::shadow_signature_stats(conn, &signature.code);
    json!({
        "id": signature.id,
        "code": signature.code,
        "name": signature.name,
        "category": signature.category,
        "feature_key": signature.feature_key,
        "operator": signature.operator,
        "threshold": signature.threshold,
        "unit": signature.unit,
        "description": signature.description,
        "evidence": signature.evidence,
        "status": signature.status,
        "enabled": signature.enabled,
        "version": signature.version,
        "source": signature.source,
        "scope_side": signature.scope_side,
        "scope_regime": signature.scope_regime,
        "scope_symbol": signature.scope_symbol,
        "scope_timeframe": signature.scope_timeframe,
        "hits_7d": hits_7d,
        "shadow": {
            "samples": shadow_n,
            "losses": shadow_losses,
            "loss_rate_pct": if shadow_n > 0 { shadow_losses as f64 / shadow_n as f64 * 100.0 } else { 0.0 },
        },
    })
}

async fn list(
    State(db): State<Db>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let mut items = load_all(&conn).map_err(internal)?;
    if let Some(status) = query.status.as_deref().filter(|value| !value.is_empty()) {
        items.retain(|item| item.status == status);
    } else {
        // 默认不展示已删除（retired）条目；需要审计时显式传 status=retired。
        items.retain(|item| item.status != "retired");
    }
    if let Some(enabled) = query
        .enabled
        .as_deref()
        .filter(|value| !value.is_empty())
        .and_then(bool_from_text)
    {
        items.retain(|item| item.enabled == enabled);
    }
    let rows: Vec<Value> = items
        .iter()
        .map(|item| signature_json(&conn, item))
        .collect();
    Ok(Json(json!({"items": rows})))
}

#[derive(Deserialize)]
struct CreateIn {
    code: String,
    name: String,
    feature_key: String,
    operator: String,
    threshold: f64,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope_side: Option<String>,
    #[serde(default)]
    scope_regime: Option<String>,
    #[serde(default)]
    scope_symbol: Option<String>,
    #[serde(default)]
    scope_timeframe: Option<String>,
    reason: String,
}

/// 人工新增任意特征条目；feature_key 直接对应候选 features 中的数值键。
async fn create(
    State(db): State<Db>,
    Json(body): Json<CreateIn>,
) -> Result<Json<Value>, ApiError> {
    let code = body.code.trim();
    if code.is_empty() {
        return Err(bad("必须填写 code"));
    }
    let feature_key = body.feature_key.trim();
    if feature_key.is_empty() {
        return Err(bad("必须填写 feature_key"));
    }
    if !entry_feature_allowed(feature_key) {
        return Err(bad("该特征不适合作为入场判据（结果泄漏或未归一化）"));
    }
    let operator = normalize_operator(&body.operator)
        .ok_or_else(|| bad("operator 只能是 gt/lt"))?;
    if !body.threshold.is_finite() {
        return Err(bad("threshold 必须是有限数值"));
    }
    if body.reason.trim().is_empty() {
        return Err(bad("新增条目必须填写 reason"));
    }
    let name = if body.name.trim().is_empty() {
        feature_key.to_string()
    } else {
        body.name.trim().to_string()
    };
    let scope_side = body
        .scope_side
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_side.is_empty() && scope_side != "long" && scope_side != "short" {
        return Err(bad("scope_side 只能是 long / short / 空"));
    }
    let scope_regime = body
        .scope_regime
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_regime.is_empty()
        && !["trend", "range", "chaos", "unknown"].contains(&scope_regime.as_str())
    {
        return Err(bad(
            "scope_regime 只能是 trend / range / chaos / unknown / 空",
        ));
    }
    let scope_symbol = body
        .scope_symbol
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let scope_timeframe = body
        .scope_timeframe
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_timeframe.is_empty()
        && !["1m", "5m", "15m", "30m", "1h", "4h", "1d"].contains(&scope_timeframe.as_str())
    {
        return Err(bad(
            "scope_timeframe 只能是 1m / 5m / 15m / 30m / 1h / 4h / 1d / 空",
        ));
    }
    let conn = db.lock();
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM loss_signatures WHERE code=?1)",
            [code],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if exists {
        return Err(bad(format!("code {code} 已存在")));
    }
    let now = crate::now();
    conn.execute(
        "INSERT INTO loss_signatures(code,name,category,rule_kind,operator,threshold,unit,\
         description,evidence_json,status,enabled,version,source,created_at,updated_at,scope_side,scope_regime,scope_symbol,scope_timeframe) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'{}','active',1,1,'manual',?9,?9,?10,?11,?12,?13)",
        rusqlite::params![
            code,
            name,
            body.category.as_deref().unwrap_or("custom"),
            feature_key,
            operator,
            body.threshold,
            body.unit.as_deref().unwrap_or(""),
            body.description.as_deref().unwrap_or(""),
            now,
            scope_side,
            scope_regime,
            scope_symbol,
            scope_timeframe,
        ],
    )
    .map_err(|error| internal(error.to_string()))?;
    let id = conn.last_insert_rowid();
    let _ = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) \
         VALUES(?1,'info','risk','败率特征已人工新增',?2)",
        rusqlite::params![
            now,
            json!({
                "id": id,
                "code": code,
                "feature_key": feature_key,
                "operator": operator,
                "threshold": body.threshold,
                "reason": body.reason,
            })
            .to_string()
        ],
    );
    let created = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| internal("新增后读取失败"))?;
    Ok(Json(json!({"ok": true, "signature": signature_json(&conn, &created)})))
}


async fn detail(
    State(db): State<Db>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let signature = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("败率特征 {id} 不存在")))?;
    let mut stmt = conn
        .prepare(
            "SELECT ts,symbol,direction,phase,actual_value,threshold \
             FROM loss_signature_hits WHERE code=?1 ORDER BY ts DESC LIMIT 50",
        )
        .map_err(|error| internal(error.to_string()))?;
    let hits: Vec<Value> = stmt
        .query_map([&signature.code], |row| {
            Ok(json!({
                "ts": row.get::<_, i64>(0)?,
                "symbol": row.get::<_, String>(1)?,
                "direction": row.get::<_, String>(2)?,
                "phase": row.get::<_, String>(3)?,
                "actual_value": row.get::<_, f64>(4)?,
                "threshold": row.get::<_, f64>(5)?,
            }))
        })
        .map_err(|error| internal(error.to_string()))?
        .flatten()
        .collect();
    Ok(Json(json!({
        "signature": signature_json(&conn, &signature),
        "hits": hits,
    })))
}

#[derive(Deserialize)]
struct ThresholdIn {
    threshold: f64,
    #[serde(default)]
    operator: Option<String>,
    reason: String,
}

async fn update_threshold(
    State(db): State<Db>,
    Path(id): Path<i64>,
    Json(body): Json<ThresholdIn>,
) -> Result<Json<Value>, ApiError> {
    if !body.threshold.is_finite() {
        return Err(bad("threshold 必须是有限数值"));
    }
    if body.reason.trim().is_empty() {
        return Err(bad("修改阈值必须填写 reason"));
    }
    let operator = match body.operator.as_deref() {
        Some(text) => Some(normalize_operator(text).ok_or_else(|| bad("operator 只能是 gt/lt"))?),
        None => None,
    };
    let conn = db.lock();
    let signature = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("败率特征 {id} 不存在")))?;
    let operator = operator.unwrap_or(signature.operator.as_str());
    conn.execute(
        "UPDATE loss_signatures SET threshold=?1, operator=?2, version=version+1, updated_at=?3 WHERE id=?4",
        rusqlite::params![body.threshold, operator, crate::now(), id],
    )
    .map_err(|error| internal(error.to_string()))?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) \
         VALUES(?1,'info','risk','败率特征阈值已人工修改',?2)",
        rusqlite::params![
            crate::now(),
            json!({
                "id": id,
                "code": signature.code,
                "old": signature.threshold,
                "new": body.threshold,
                "reason": body.reason,
            })
            .to_string()
        ],
    );
    let updated = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found("败率特征不存在"))?;
    Ok(Json(json!({"ok": true, "signature": signature_json(&conn, &updated)})))
}

#[derive(Deserialize)]
struct StatusIn {
    status: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    reason: String,
}

async fn update_status(
    State(db): State<Db>,
    Path(id): Path<i64>,
    Json(body): Json<StatusIn>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(
        body.status.as_str(),
        "active" | "candidate" | "stale" | "paused" | "retired"
    ) {
        return Err(bad("status 只能是 active/candidate/stale/paused/retired"));
    }
    let conn = db.lock();
    let signature = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("败率特征 {id} 不存在")))?;
    let enabled = body.enabled.unwrap_or(signature.enabled);
    // 关闭开关不能保留 active 状态，否则页面仍显示“生效”且状态语义与门禁不一致。
    let next_status = if !enabled && body.status == "active" {
        "paused"
    } else {
        body.status.as_str()
    };
    conn.execute(
        "UPDATE loss_signatures SET status=?1, enabled=?2, version=version+1, updated_at=?3 WHERE id=?4",
        rusqlite::params![next_status, i64::from(enabled), crate::now(), id],
    )
    .map_err(|error| internal(error.to_string()))?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) \
         VALUES(?1,'info','risk','败率特征状态已人工修改',?2)",
        rusqlite::params![
            crate::now(),
            json!({
                "id": id,
                "code": signature.code,
                "status": next_status,
                "enabled": enabled,
                "reason": body.reason,
            })
            .to_string()
        ],
    );
    let updated = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found("败率特征不存在"))?;
    Ok(Json(json!({"ok": true, "signature": signature_json(&conn, &updated)})))
}

/// 删除（退役）一条败率特征：保留审计历史，但立即从门禁查询中移除。
async fn delete_signature(
    State(db): State<Db>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let signature = load_by_id(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("败率特征 {id} 不存在")))?;
    conn.execute(
        "UPDATE loss_signatures SET status='retired', enabled=0, version=version+1, updated_at=?1 \
         WHERE id=?2",
        rusqlite::params![crate::now(), id],
    )
    .map_err(|error| internal(error.to_string()))?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) \
         VALUES(?1,'info','risk','败率特征已删除并退出硬门禁',?2)",
        rusqlite::params![
            crate::now(),
            json!({"id": id, "code": signature.code, "action": "delete"})
                .to_string()
        ],
    );
    Ok(Json(json!({"ok": true, "id": id, "code": signature.code, "deleted": true})))
}

fn candidate_control_stats(
    conn: &rusqlite::Connection,
    feature_key: &str,
    operator: &str,
    threshold: f64,
) -> Value {
    let empty = json!({
        "match_n": 0,
        "match_loss_rate": null,
        "control_n": 0,
        "control_loss_rate": null,
        "lift_pp": null,
    });
    let cutoff = crate::now() - 30 * 86_400;
    let mut stmt = match conn.prepare(
        "SELECT pnl, features FROM trades WHERE closed_at>=?1 AND features IS NOT NULL",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return empty,
    };
    let rows = match stmt.query_map([cutoff], |row| {
        Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(rows) => rows,
        Err(_) => return empty,
    };
    let mut match_n = 0i64;
    let mut match_loss = 0i64;
    let mut control_n = 0i64;
    let mut control_loss = 0i64;
    for (pnl, raw) in rows.flatten() {
        let value: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let features = parse_entry_features(&value);
        let hit = features
            .get(feature_key)
            .copied()
            .is_some_and(|value| operator_hits(operator, value, threshold));
        if hit {
            match_n += 1;
            if pnl <= 0.0 {
                match_loss += 1;
            }
        } else {
            control_n += 1;
            if pnl <= 0.0 {
                control_loss += 1;
            }
        }
    }
    let match_rate = if match_n > 0 {
        Some((match_loss as f64 / match_n as f64 * 100.0 * 100.0).round() / 100.0)
    } else {
        None
    };
    let control_rate = if control_n > 0 {
        Some((control_loss as f64 / control_n as f64 * 100.0 * 100.0).round() / 100.0)
    } else {
        None
    };
    let lift_pp = match (match_rate, control_rate) {
        (Some(a), Some(b)) => Some(((a - b) * 100.0).round() / 100.0),
        _ => None,
    };
    json!({
        "match_n": match_n,
        "match_loss_rate": match_rate,
        "control_n": control_n,
        "control_loss_rate": control_rate,
        "lift_pp": lift_pp,
    })
}

#[derive(Deserialize, Default)]
struct CandidatesQuery {
    #[serde(default)]
    status: Option<String>,
}

async fn candidates(
    State(db): State<Db>,
    Query(query): Query<CandidatesQuery>,
) -> Result<Json<Value>, ApiError> {
    let status = query.status.unwrap_or_else(|| "pending".to_string());
    let conn = db.lock();
    let config = observation_config(&conn);
    let min_evidence = config.min_evidence_n.max(MIN_CANDIDATE_SAMPLES);
    let mut stmt = conn
        .prepare(
            "SELECT id,ts,code,name,rule_kind,operator,threshold,source_observation_ids,sample_n,\
             loss_rate,status,reviewed_at,reviewer,note FROM loss_signature_candidates \
             WHERE (?1='' OR \
                    (?1='pending' AND status='pending' AND sample_n>=?2) OR \
                    (?1='watching' AND (status='watching' OR (status='pending' AND sample_n<?2))) OR \
                    (?1 NOT IN ('pending','watching') AND status=?1)) \
             ORDER BY sample_n DESC, ts DESC LIMIT 200",
        )
        .map_err(|error| internal(error.to_string()))?;
    let mut items: Vec<Value> = stmt
        .query_map(rusqlite::params![&status, min_evidence], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "code": row.get::<_, String>(2)?,
                "name": row.get::<_, String>(3)?,
                "feature_key": row.get::<_, String>(4)?,
                "operator": row.get::<_, String>(5)?,
                "threshold": row.get::<_, f64>(6)?,
                "source_observation_ids": serde_json::from_str::<Value>(&row.get::<_, String>(7)?)
                    .unwrap_or_else(|_| json!([])),
                "sample_n": row.get::<_, i64>(8)?,
                "loss_rate": row.get::<_, f64>(9)?,
                "status": row.get::<_, String>(10)?,
                "reviewed_at": row.get::<_, Option<i64>>(11)?,
                "reviewer": row.get::<_, String>(12)?,
                "note": row.get::<_, String>(13)?,
            }))
        })
        .map_err(|error| internal(error.to_string()))?
        .flatten()
        .collect();
    for item in &mut items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        let feature_key = object
            .get("feature_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let operator = object
            .get("operator")
            .and_then(Value::as_str)
            .unwrap_or("gt")
            .to_string();
        let threshold = object.get("threshold").and_then(Value::as_f64).unwrap_or(0.0);
        let stats = candidate_control_stats(&conn, &feature_key, &operator, threshold);
        if let Some(stats) = stats.as_object() {
            for (key, value) in stats {
                object.insert(key.clone(), value.clone());
            }
            if let Some(value) = stats.get("match_loss_rate") {
                object.insert("loss_rate".to_string(), value.clone());
            }
        }
    }
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM loss_signature_candidates \
             WHERE status='pending' AND sample_n>=?1",
            [min_evidence],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let watching: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM loss_signature_candidates \
             WHERE status='watching' OR (status='pending' AND sample_n<?1)",
            [min_evidence],
            |row| row.get(0),
        )
        .unwrap_or(0);
    Ok(Json(json!({
        "items": items,
        "pending": pending,
        "watching": watching,
        "min_evidence_n": min_evidence,
    })))
}

#[derive(Deserialize)]
struct ApproveIn {
    code: String,
    feature_key: String,
    operator: String,
    threshold: f64,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    reviewer: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    scope_side: Option<String>,
    #[serde(default)]
    scope_regime: Option<String>,
    #[serde(default)]
    scope_symbol: Option<String>,
    #[serde(default)]
    scope_timeframe: Option<String>,
}

async fn approve_candidate(
    State(db): State<Db>,
    Path(id): Path<i64>,
    Json(body): Json<ApproveIn>,
) -> Result<Json<Value>, ApiError> {
    let code = body.code.trim();
    if code.is_empty() {
        return Err(bad("批准时必须填写 code"));
    }
    let feature_key = body.feature_key.trim();
    if feature_key.is_empty() {
        return Err(bad("批准时必须填写 feature_key"));
    }
    if !entry_feature_allowed(feature_key) {
        return Err(bad("该特征不适合作为入场判据（结果泄漏或未归一化）"));
    }
    let operator = normalize_operator(&body.operator)
        .ok_or_else(|| bad("operator 只能是 gt/lt"))?;
    if !body.threshold.is_finite() {
        return Err(bad("批准时必须填写有限 threshold"));
    }
    let conn = db.lock();
    let candidate: Option<(String, String, i64, String)> = conn
        .query_row(
            "SELECT code,status,sample_n,name FROM loss_signature_candidates WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|error| internal(error.to_string()))?;
    let Some((candidate_code, status, sample_n, candidate_name)) = candidate else {
        return Err(not_found(format!("候选 {id} 不存在")));
    };
    if status != "pending" {
        return Err(bad("只有 pending 候选可以批准"));
    }
    let min_evidence = observation_config(&conn).min_evidence_n;
    if sample_n < min_evidence {
        return Err(bad(format!(
            "证据不足：当前 {sample_n} 条亏损样本，至少需要 {min_evidence} 条独立亏损样本"
        )));
    }
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM loss_signatures WHERE code=?1)",
            [code],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if exists {
        return Err(bad(format!("code {code} 已存在")));
    }
    let stats = candidate_control_stats(&conn, &feature_key, &operator, body.threshold);
    let evidence = json!({
        "n": sample_n,
        "loss_rate": stats["match_loss_rate"].clone(),
        "control_loss_rate": stats["control_loss_rate"].clone(),
        "lift_pp": stats["lift_pp"].clone(),
        "source_candidate": candidate_code,
        "updated_at": crate::now(),
    });
    let name = if candidate_name.trim().is_empty() {
        feature_key
    } else {
        candidate_name.trim()
    };
    let scope_side = body
        .scope_side
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_side.is_empty() && scope_side != "long" && scope_side != "short" {
        return Err(bad("scope_side 只能是 long / short / 空"));
    }
    let scope_regime = body
        .scope_regime
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_regime.is_empty()
        && !["trend", "range", "chaos", "unknown"].contains(&scope_regime.as_str())
    {
        return Err(bad(
            "scope_regime 只能是 trend / range / chaos / unknown / 空",
        ));
    }
    let scope_symbol = body
        .scope_symbol
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let scope_timeframe = body
        .scope_timeframe
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !scope_timeframe.is_empty()
        && !["1m", "5m", "15m", "30m", "1h", "4h", "1d"].contains(&scope_timeframe.as_str())
    {
        return Err(bad(
            "scope_timeframe 只能是 1m / 5m / 15m / 30m / 1h / 4h / 1d / 空",
        ));
    }
    conn.execute(
        "INSERT INTO loss_signatures(code,name,category,rule_kind,operator,threshold,unit,\
         description,evidence_json,status,enabled,version,source,created_at,updated_at,scope_side,scope_regime,scope_symbol,scope_timeframe) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'active',1,1,'candidate',?10,?10,?11,?12,?13,?14)",
        rusqlite::params![
            code,
            name,
            body.category.as_deref().unwrap_or("candidate"),
            feature_key,
            operator,
            body.threshold,
            body.unit.as_deref().unwrap_or(""),
            body.note.clone().unwrap_or_default(),
            evidence.to_string(),
            crate::now(),
            scope_side,
            scope_regime,
            scope_symbol,
            scope_timeframe,
        ],
    )
    .map_err(|error| internal(error.to_string()))?;
    conn.execute(
        "UPDATE loss_signature_candidates SET status='approved', reviewed_at=?1, reviewer=?2, \
         note=?3 WHERE id=?4",
        rusqlite::params![
            crate::now(),
            body.reviewer.unwrap_or_else(|| "manual".to_string()),
            body.note.unwrap_or_default(),
            id
        ],
    )
    .map_err(|error| internal(error.to_string()))?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts,level,category,message,payload) \
         VALUES(?1,'info','risk','败率候选已人工批准并进入硬门禁',?2)",
        rusqlite::params![
            crate::now(),
            json!({"candidate_id": id, "code": code, "feature_key": feature_key, "operator": operator, "threshold": body.threshold})
                .to_string()
        ],
    );
    Ok(Json(json!({"ok": true, "code": code})))
}

#[derive(Deserialize, Default)]
struct RejectIn {
    #[serde(default)]
    reviewer: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

async fn reject_candidate(
    State(db): State<Db>,
    Path(id): Path<i64>,
    Json(body): Json<RejectIn>,
) -> Result<Json<Value>, ApiError> {
    let conn = db.lock();
    let changed = conn
        .execute(
            "UPDATE loss_signature_candidates SET status='rejected', reviewed_at=?1, reviewer=?2, \
             note=?3 WHERE id=?4 AND status IN ('pending','watching')",
            rusqlite::params![
                crate::now(),
                body.reviewer.unwrap_or_else(|| "manual".to_string()),
                body.note.unwrap_or_default(),
                id
            ],
        )
        .map_err(|error| internal(error.to_string()))?;
    if changed == 0 {
        return Err(not_found("候选不存在或不是 pending"));
    }
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize, Default)]
struct HitsQuery {
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    days: Option<i64>,
}

async fn hits(
    State(db): State<Db>,
    Query(query): Query<HitsQuery>,
) -> Result<Json<Value>, ApiError> {
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let cutoff = crate::now() - days * 86_400;
    let symbol = query.symbol.filter(|value| !value.trim().is_empty());
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT ts,trade_id,symbol,direction,phase,code,actual_value,threshold,\
             COALESCE(decision_id,'') AS decision_id \
             FROM loss_signature_hits WHERE ts>=?2 AND (?1 IS NULL OR symbol=?1) \
             ORDER BY ts DESC LIMIT 500",
        )
        .map_err(|error| internal(error.to_string()))?;
    let items: Vec<Value> = stmt
        .query_map(rusqlite::params![symbol, cutoff], |row| {
            Ok(json!({
                "ts": row.get::<_, i64>(0)?,
                "trade_id": row.get::<_, Option<i64>>(1)?,
                "symbol": row.get::<_, String>(2)?,
                "direction": row.get::<_, String>(3)?,
                "phase": row.get::<_, String>(4)?,
                "code": row.get::<_, String>(5)?,
                "actual_value": row.get::<_, f64>(6)?,
                "threshold": row.get::<_, f64>(7)?,
                "decision_id": row.get::<_, String>(8)?,
            }))
        })
        .map_err(|error| internal(error.to_string()))?
        .flatten()
        .collect();
    let mut stats_stmt = conn
        .prepare(
            "SELECT code,COUNT(*),AVG(actual_value) FROM loss_signature_hits \
             WHERE ts>=?1 GROUP BY code ORDER BY COUNT(*) DESC",
        )
        .map_err(|error| internal(error.to_string()))?;
    let stats: Vec<Value> = stats_stmt
        .query_map([cutoff], |row| {
            Ok(json!({
                "code": row.get::<_, String>(0)?,
                "hits": row.get::<_, i64>(1)?,
                "avg_value": row.get::<_, Option<f64>>(2)?,
            }))
        })
        .map_err(|error| internal(error.to_string()))?
        .flatten()
        .collect();
    Ok(Json(json!({"days": days, "items": items, "stats": stats})))
}

#[derive(Deserialize, Default)]
struct ObservationsQuery {
    #[serde(default)]
    days: Option<i64>,
}

async fn observations(
    State(db): State<Db>,
    Query(query): Query<ObservationsQuery>,
) -> Result<Json<Value>, ApiError> {
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let cutoff = crate::now() - days * 86_400;
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT id,ts,trade_id,symbol,direction,exit_reason,roi_pct,features_json,\
             engine_matched,ai_matched,verdict,ai_reason,ai_model,ai_latency_ms,ai_disagreement \
             FROM loss_signature_observations WHERE ts>=?1 ORDER BY ts DESC LIMIT 200",
        )
        .map_err(|error| internal(error.to_string()))?;
    let items: Vec<Value> = stmt
        .query_map([cutoff], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "trade_id": row.get::<_, i64>(2)?,
                "symbol": row.get::<_, String>(3)?,
                "direction": row.get::<_, String>(4)?,
                "exit_reason": row.get::<_, String>(5)?,
                "roi_pct": row.get::<_, f64>(6)?,
                "features": serde_json::from_str::<Value>(&row.get::<_, String>(7)?).unwrap_or_else(|_| json!([])),
                "engine_matched": serde_json::from_str::<Value>(&row.get::<_, String>(8)?).unwrap_or_else(|_| json!([])),
                "ai_matched": serde_json::from_str::<Value>(&row.get::<_, String>(9)?).unwrap_or_else(|_| json!([])),
                "verdict": row.get::<_, String>(10)?,
                "ai_reason": row.get::<_, String>(11)?,
                "ai_model": row.get::<_, String>(12)?,
                "ai_latency_ms": row.get::<_, i64>(13)?,
                "ai_disagreement": row.get::<_, i64>(14)? != 0,
            }))
        })
        .map_err(|error| internal(error.to_string()))?
        .flatten()
        .collect();
    let mut stats_stmt = conn
        .prepare(
            "SELECT verdict,COUNT(*) FROM loss_signature_observations WHERE ts>=?1 GROUP BY verdict",
        )
        .map_err(|error| internal(error.to_string()))?;
    let mut verdicts = serde_json::Map::new();
    for row in stats_stmt
        .query_map([cutoff], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|error| internal(error.to_string()))?
        .flatten()
    {
        verdicts.insert(row.0, json!(row.1));
    }
    let (total, disagreements): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(ai_disagreement),0) \
             FROM loss_signature_observations WHERE ts>=?1",
            [cutoff],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or((0, 0));
    Ok(Json(json!({
        "days": days,
        "items": items,
        "stats": {
            "verdicts": verdicts,
            "total": total,
            "ai_agreement_pct": if total > 0 { (1.0 - disagreements as f64 / total as f64) * 100.0 } else { 0.0 },
        },
    })))
}
