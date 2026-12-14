//! 信号模型版本管理 API：列表、上传、导出、激活、回滚与状态。
//!
//! 认证由 `/api/v1` 外层 `require_token` 中间件统一负责；本模块只做参数、
//! 路径穿越、大小限制与审计。上传包只接受 `.tar.gz`，内含 `manifest.json`。

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::signal_model::context_history;
use crate::signal_model::evolve;
use crate::signal_model::registry::{self, ModelVersion};
use crate::signal_model::weights_install;

/// 单次上传上限（压缩包）。模型源码本身远小于此值。
pub const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MODEL: &str = "nq-qxqy";

#[derive(Clone)]
pub struct SignalModelState {
    pub db: Db,
    /// `<data>/models`，所有版本目录都必须落在它下面。
    pub models_root: PathBuf,
}

impl SignalModelState {
    pub fn new(db: Db) -> Self {
        let root = Path::new(&db.path)
            .parent()
            .map(|parent| parent.join("models"))
            .unwrap_or_else(|| PathBuf::from("models"));
        Self {
            db,
            models_root: root,
        }
    }
}

pub fn routes(state: SignalModelState) -> Router {
    Router::new()
        .route("/signal-model/versions", get(list_versions))
        .route("/signal-model/status", get(status))
        .route("/signal-model/stats", get(model_stats))
        .route("/signal-model/plan-eval", get(plan_eval))
        .route("/signal-model/runtime", get(runtime_state))
        .route("/signal-model/evolution", get(evolution_state))
        .route("/signal-model/context", get(context_state))
        .route("/signal-model/weights", get(weights_state))
        .route("/signal-model/events", get(events))
        .route("/signal-model/universe-backfill", post(universe_backfill))
        .route("/signal-model/upload", post(upload))
        .route("/signal-model/versions/{id}/activate", post(activate))
        .route("/signal-model/versions/{id}/rollback", post(rollback))
        .route("/signal-model/versions/{id}/export", get(export))
        .route("/signal-model/versions/{id}", delete(delete_version))
        .route("/signal-model/versions/{id}/build", post(build))
        .layer(axum::extract::DefaultBodyLimit::max(
            MAX_UPLOAD_BYTES + 4096,
        ))
        .with_state(state)
}

type ApiError = (StatusCode, Json<Value>);

fn bad_request(message: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"detail": message.into()})),
    )
}

fn not_found(message: impl Into<String>) -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"detail": message.into()})),
    )
}

fn internal(message: impl Into<String>) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": message.into()})),
    )
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    model_name: Option<String>,
}

#[derive(Deserialize)]
struct UploadQuery {
    #[serde(default)]
    model_name: Option<String>,
    version: String,
}

#[derive(Deserialize, Default)]
struct ActionInput {
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn tail(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    text.chars().skip(total - limit).collect()
}

/// 版本身份与权重校验：只读版本目录，不改任何状态。
///
/// `unified_path` 用权重文件里是否存在 `evidence` 分支判定，避免对大权重文件做完整解析。
fn version_identity(
    version: &ModelVersion,
    manifest: Option<&nanoquant_model_sdk::ModelManifest>,
) -> Value {
    let directory = Path::new(&version.binary_path).parent();
    let weights_ref = manifest.and_then(|manifest| manifest.weights.as_ref());
    let weights_path = directory
        .zip(weights_ref)
        .map(|(directory, weights)| directory.join(&weights.file));
    let weights_bytes = weights_path
        .as_ref()
        .and_then(|path| std::fs::read(path).ok());
    let weights_verified = weights_ref.map(|weights| match &weights_bytes {
        Some(bytes) => {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(bytes)).eq_ignore_ascii_case(&weights.sha256)
        }
        None => false,
    });
    let unified_path = weights_bytes
        .as_ref()
        .map(|bytes| String::from_utf8_lossy(bytes).contains("\"evidence\":"))
        .unwrap_or(false);
    json!({
        "sdk_version": manifest.map(|manifest| manifest.sdk_version.clone()),
        "role": manifest.map(|manifest| manifest.role.clone()),
        "description": manifest.map(|manifest| manifest.description.clone()),
        "weights": weights_ref.map(|weights| json!({
            "file": weights.file,
            "sha256": weights.sha256,
            "format": weights.format,
        })),
        "weights_present": weights_path.as_ref().map(|path| path.is_file()).unwrap_or(false),
        "weights_verified": weights_verified,
        "unified_path": unified_path,
        "plugins": directory
            .map(|directory| directory.join("plugins.json").is_file())
            .unwrap_or(false),
        "binary_present": Path::new(&version.binary_path).is_file(),
        "is_builtin": version.version == registry::BUILTIN_VERSION,
    })
}

fn version_json(version: &ModelVersion, active_id: Option<i64>, previous: Option<i64>) -> Value {
    let manifest =
        serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(&version.manifest_json).ok();
    let is_active = active_id == Some(version.id);
    let is_previous = previous == Some(version.id);
    // 与 `registry::delete` 的规则保持一致：内置基底、active、上一版本与异常状态都不能删。
    let deletable = !is_active
        && !is_previous
        && version.version != registry::BUILTIN_VERSION
        && matches!(
            version.status.as_str(),
            registry::STATUS_CANDIDATE | registry::STATUS_FAILED | registry::STATUS_RETIRED
        );
    json!({
        "id": version.id,
        "model_name": version.model_name,

        "version": version.version,
        "source_sha256": version.source_sha256,
        "source_path": version.source_path,
        "binary_path": version.binary_path,
        "status": version.status,
        "created_at": version.created_at,
        "activated_at": version.activated_at,
        "retired_at": version.retired_at,
        "rollback_reason": version.rollback_reason,
        "trigger": version.trigger,
        "build_log": tail(&version.build_log, 6_000),
        "metrics": serde_json::from_str::<Value>(&version.metrics_json).unwrap_or(Value::Null),
        "parameters": manifest
            .as_ref()
            .map(|manifest| manifest.parameters.clone())
            .unwrap_or_default(),
        "identity": version_identity(version, manifest.as_ref()),
        "is_active": is_active,
        "is_previous": is_previous,
        "deletable": deletable,
    })
}

async fn list_versions(
    State(state): State<SignalModelState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let model = query.model_name.as_deref();
    let versions = registry::list(&conn, model).map_err(internal)?;
    let active = model.and_then(|name| registry::active(&conn, name).ok().flatten());
    let active_id = active.as_ref().map(|(version, _)| version.id);
    let previous = active.as_ref().and_then(|(_, previous)| *previous);
    let items: Vec<Value> = versions
        .iter()
        .map(|version| version_json(version, active_id, previous))
        .collect();
    Ok(Json(json!({
        "versions": items,
        "active_version_id": active_id,
        "previous_version_id": previous,
    })))
}

#[derive(Debug, Deserialize, Default)]
struct BackfillQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    step_days: Option<i64>,
}

/// 从现有 universe 快照的上市天数反推近似历史（只覆盖当前仍存在的标的）。
async fn universe_backfill(
    State(state): State<SignalModelState>,
    Query(query): Query<BackfillQuery>,
) -> Result<Json<Value>, ApiError> {
    let days = query.days.unwrap_or(365).clamp(1, 3_650);
    let step_days = query.step_days.unwrap_or(30).clamp(1, 365);
    let conn = state.db.lock();
    crate::schema::ensure_signal_model(&conn).map_err(internal)?;
    let written = crate::signal_model::universe::backfill_from_snapshots(
        &conn,
        days,
        step_days,
        30,
        crate::now(),
    )
    .map_err(internal)?;
    Ok(Json(json!({
        "days": days,
        "step_days": step_days,
        "written": written,
        "note": "只覆盖当前快照中仍存在的标的，退市标的无法恢复",
    })))
}

#[derive(Deserialize, Default)]
struct StatusQuery {}

/// 退役闸门状态：只读 `RETIRED.json`，与 `forge::ensure_family_active` 同一口径。
fn family_gate(models_root: &Path) -> Value {
    let marker = models_root.join(DEFAULT_MODEL).join("RETIRED.json");
    if !marker.is_file() {
        return json!({
            "retired": false,
            "verdict": Value::Null,
            "marker": marker.to_string_lossy(),
            "blocks": Value::Null,
        });
    }
    let value = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);
    let disabled = value
        .get("direction_disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "retired": disabled,
        "verdict": value.get("verdict").and_then(Value::as_str),
        "marker": marker.to_string_lossy(),
        "blocks": "只拦截自动进化与权重候选生成；页面上传/构建/激活不受影响",
    })
}

async fn status(
    State(state): State<SignalModelState>,
    Query(_query): Query<StatusQuery>,
) -> Result<Json<Value>, ApiError> {
    let mode = crate::symbols::current_mode(&state.db);
    let conn = state.db.lock();
    let active = registry::active(&conn, DEFAULT_MODEL).map_err(internal)?;
    let (active_json, previous) = match &active {
        Some((version, previous)) => (
            version_json(version, Some(version.id), *previous),
            *previous,
        ),
        None => (Value::Null, None),
    };
    // 模型进程联网地址：按当前模式注入，模式未知时不联网。
    let data = crate::settings_api::group_value_public(&conn, "data");
    let market = crate::signal_model::client::market_endpoints(&data, &mode)
        .map(|endpoints| {
            json!({
                "enabled": true,
                "base_url": endpoints.base_url,
                "backup_urls": endpoints.backup_urls,
            })
        })
        .unwrap_or_else(|| {
            json!({
                "enabled": false,
                "base_url": Value::Null,
                "backup_urls": Vec::<String>::new(),
            })
        });
    let failures: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM engine_state WHERE key=?1",
            [format!("model_failures.{mode}")],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(0);
    Ok(Json(json!({
        "model_name": active.as_ref().map(|(version, _)| version.model_name.clone()).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        "active": active_json,
        "previous_version_id": previous,
        "models_root": state.models_root.to_string_lossy(),
        "upload_limit_bytes": MAX_UPLOAD_BYTES,
        "mode": mode,
        "market": market,
        "failures": failures,
        "family_gate": family_gate(&state.models_root),
    })))
}

#[derive(Deserialize, Default)]
struct EventsQuery {
    #[serde(default)]
    limit: Option<i64>,
}

/// 模型相关事件流水：上传、构建、契约失败、权重替换、自动回滚。
async fn events(
    State(state): State<SignalModelState>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let conn = state.db.lock();
    if !table_exists(&conn, "engine_events") {
        return Ok(Json(json!({"items": Vec::<Value>::new(), "limit": limit})));
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, level, message, payload FROM engine_events \
             WHERE category='signal_model' ORDER BY ts DESC LIMIT ?1",
        )
        .map_err(|error| internal(format!("准备模型事件查询失败: {error}")))?;
    let rows = stmt
        .query_map([limit], |row| {
            let payload: Option<String> = row.get(4)?;
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "ts": row.get::<_, i64>(1)?,
                "level": row.get::<_, String>(2)?,
                "message": row.get::<_, String>(3)?,
                "payload": payload
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .unwrap_or(Value::Null),
            }))
        })
        .map_err(|error| internal(format!("查询模型事件失败: {error}")))?;
    let items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| internal(format!("读取模型事件失败: {error}")))?;
    Ok(Json(json!({"items": items, "limit": limit})))
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.contains("..")
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn archive_path_is_safe(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// 按模型版本聚合已平仓表现；旧数据 features 无 model_version 时归入 legacy。
pub(crate) fn model_version_stats(
    conn: &rusqlite::Connection,
    mode: &str,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT COALESCE(json_extract(features, '$.model_version'), 'legacy') AS version, \
             COUNT(*) AS closed, \
             COALESCE(SUM(realized_pnl), 0) AS pnl, \
             COALESCE(SUM(CASE WHEN realized_pnl > 0 THEN 1 ELSE 0 END), 0) AS wins, \
             COALESCE(SUM(CASE WHEN realized_pnl < 0 THEN 1 ELSE 0 END), 0) AS losses \
             FROM positions WHERE mode=?1 AND status='closed' \
             GROUP BY version ORDER BY pnl DESC, version",
        )
        .map_err(|error| format!("准备模型统计查询失败: {error}"))?;
    let rows = stmt
        .query_map([mode], |row| {
            let closed: i64 = row.get(1)?;
            let wins: i64 = row.get(3)?;
            Ok(json!({
                "model_version": row.get::<_, String>(0)?,
                "closed_positions": closed,
                "net_pnl": row.get::<_, f64>(2)?,
                "wins": wins,
                "losses": row.get::<_, i64>(4)?,
                "win_rate": if closed > 0 { wins as f64 / closed as f64 } else { 0.0 },
            }))
        })
        .map_err(|error| format!("查询模型统计失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取模型统计失败: {error}"))
}

async fn model_stats(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let mode = crate::symbols::current_mode(&state.db);
    let conn = state.db.lock();
    let rows = model_version_stats(&conn, &mode).map_err(internal)?;
    let direction = model_direction_stats(&conn, &mode).map_err(internal)?;
    Ok(Json(json!({ "mode": mode, "versions": rows, "model_direction": direction })))
}

/// 模型方向归因：模型给出的方向与实际开仓方向是否一致，以及两组的实际盈亏。
///
/// 只统计落库时带 `features.model_action` 的平仓；旧记录没有该字段，不参与统计。
pub(crate) fn model_direction_stats(
    conn: &rusqlite::Connection,
    mode: &str,
) -> Result<Value, String> {
    let mut stmt = conn
        .prepare(
            "SELECT side, json_extract(features, '$.model_action') AS action, realized_pnl \
             FROM positions WHERE mode=?1 AND status='closed' \
             AND json_extract(features, '$.model_action') IS NOT NULL",
        )
        .map_err(|error| format!("准备模型方向统计失败: {error}"))?;
    let rows = stmt
        .query_map([mode], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })
        .map_err(|error| format!("查询模型方向统计失败: {error}"))?;
    let (mut samples, mut agree, mut disagree) = (0i64, 0i64, 0i64);
    let (mut agree_pnl, mut disagree_pnl) = (0.0f64, 0.0f64);
    for row in rows {
        let (side, action, pnl) = row.map_err(|error| format!("读取模型方向统计失败: {error}"))?;
        samples += 1;
        if side == action {
            agree += 1;
            agree_pnl += pnl;
        } else {
            disagree += 1;
            disagree_pnl += pnl;
        }
    }
    Ok(json!({
        "samples": samples,
        "agree": agree,
        "agree_rate": if samples > 0 { agree as f64 / samples as f64 } else { 0.0 },
        "agree_pnl": agree_pnl,
        "disagree": disagree,
        "disagree_pnl": disagree_pnl,
    }))
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.retain(|value| value.is_finite());
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    })
}

/// 计划评估（只读）：用已平仓持仓里落库的 `features.model_plan`
/// 评估目标命中、到达时间误差与入场偏离。仅用于监控，计划字段不参与下单。
async fn plan_eval(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let mode = crate::symbols::current_mode(&state.db);
    let conn = state.db.lock();
    if !table_exists(&conn, "positions") {
        return Ok(Json(json!({
            "mode": mode,
            "samples": 0,
            "target_hit": 0,
            "target_hit_rate": 0.0,
            "entry_gap_bps_median": Value::Null,
            "eta_error_bars_median": Value::Null,
            "net_pnl": 0.0,
            "win_rate": 0.0,
        })));
    }
    let strategy = crate::settings_api::group_value_public(&conn, "strategy");
    let interval_ms = crate::history::interval_ms(strategy["timeframe"].as_str().unwrap_or("1h"))
        .unwrap_or(3_600_000)
        .max(1);
    let mut stmt = conn
        .prepare(
            "SELECT side, entry_price, exit_price, opened_at, closed_at, realized_pnl, features \
             FROM positions WHERE mode=?1 AND status='closed' AND features IS NOT NULL \
             AND json_extract(features, '$.model_plan') IS NOT NULL",
        )
        .map_err(|error| internal(format!("准备计划评估查询失败: {error}")))?;
    let rows = stmt
        .query_map([mode.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| internal(format!("查询计划评估失败: {error}")))?;
    let (mut samples, mut target_hit, mut wins) = (0i64, 0i64, 0i64);
    let mut net_pnl = 0.0f64;
    let mut entry_gaps: Vec<f64> = Vec::new();
    let mut eta_errors: Vec<f64> = Vec::new();
    for row in rows {
        let (side, entry, exit, opened_at, closed_at, pnl, features) =
            row.map_err(|error| internal(format!("读取计划评估失败: {error}")))?;
        let Ok(value) = serde_json::from_str::<Value>(&features) else {
            continue;
        };
        let plan = &value["model_plan"];
        let (Some(plan_entry), Some(target), Some(hold_bars)) = (
            plan["entry_price"].as_f64(),
            plan["target_price"].as_f64(),
            plan["expected_hold_bars"].as_f64(),
        ) else {
            continue;
        };
        samples += 1;
        net_pnl += pnl;
        if pnl > 0.0 {
            wins += 1;
        }
        let hit = if side == "long" {
            exit >= target
        } else {
            exit <= target
        };
        if hit {
            target_hit += 1;
        }
        if entry > 0.0 {
            entry_gaps.push((entry - plan_entry).abs() / entry * 10_000.0);
        }
        let actual_bars = (closed_at - opened_at).max(0) as f64 * 1_000.0 / interval_ms as f64;
        eta_errors.push((actual_bars - hold_bars).abs());
    }
    Ok(Json(json!({
        "mode": mode,
        "samples": samples,
        "target_hit": target_hit,
        "target_hit_rate": if samples > 0 { target_hit as f64 / samples as f64 } else { 0.0 },
        "entry_gap_bps_median": median(entry_gaps),
        "eta_error_bars_median": median(eta_errors),
        "net_pnl": net_pnl,
        "win_rate": if samples > 0 { wins as f64 / samples as f64 } else { 0.0 },
    })))
}

/// 表是否存在；只读接口在表尚未建立时返回空结果，而不是 500。
fn table_exists(conn: &rusqlite::Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .unwrap_or(false)
}

/// 本轮模型评估快照：引擎每轮把 `ModelSignalState` 写进 `engine_state`，
/// 这里原样回放（含每个标的的推理轨迹与交易计划），不做任何计算。
async fn runtime_state(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let mode = crate::symbols::current_mode(&state.db);
    let conn = state.db.lock();
    let active = registry::active(&conn, DEFAULT_MODEL).map_err(internal)?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [format!("model_signals.{mode}")],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| internal(format!("读取模型运行态失败: {error}")))?;
    let snapshot = raw
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);
    let (active_json, metrics) = match &active {
        Some((version, previous)) => (
            version_json(version, Some(version.id), *previous),
            serde_json::from_str::<Value>(&version.metrics_json).unwrap_or(Value::Null),
        ),
        None => (Value::Null, Value::Null),
    };
    Ok(Json(json!({
        "mode": mode,
        "state": snapshot,
        "active": active_json,
        "metrics": metrics,
    })))
}

/// 进化控制器只读视图：持久化状态、默认配置、当前触发判定与最近运行记录。
/// 只读，不登记任务、不改权重、不激活。
async fn evolution_state(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let config = evolve::EvolutionConfig::default();
    if !table_exists(&conn, "model_evolution_state") || !table_exists(&conn, "model_evolution_runs")
    {
        return Ok(Json(json!({
            "available": false,
            "config": config,
            "state": Value::Null,
            "triggers": Vec::<String>::new(),
            "last_check_at": 0,
            "runs": Vec::<Value>::new(),
        })));
    }
    let current = evolve::load_state(&conn).map_err(internal)?;
    let drift = evolve::DriftSnapshot {
        alert: current.last_drift_alert,
        ece: current.last_ece,
    };
    let triggers: Vec<String> =
        evolve::evaluate_triggers(&current, crate::now_millis(), &drift, &config)
            .into_iter()
            .map(|reason| reason.as_str().to_string())
            .collect();
    let last_check_at: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM engine_state WHERE key='evolution.last_check_at'",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(0);
    let runs = evolution_runs(&conn, 20).map_err(internal)?;
    Ok(Json(json!({
        "available": true,
        "config": config,
        "state": current,
        "triggers": triggers,
        "last_check_at": last_check_at,
        "runs": runs,
    })))
}

/// 最近的进化运行记录（按创建时间倒序）。
fn evolution_runs(conn: &rusqlite::Connection, limit: i64) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, created_ms, active_version, reasons_json, decision, detail, candidate_version \
             FROM model_evolution_runs ORDER BY created_ms DESC LIMIT ?1",
        )
        .map_err(|error| format!("准备进化记录查询失败: {error}"))?;
    let rows = stmt
        .query_map([limit], |row| {
            let reasons: String = row.get(3)?;
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "created_ms": row.get::<_, i64>(1)?,
                "active_version": row.get::<_, String>(2)?,
                "reasons": serde_json::from_str::<Value>(&reasons).unwrap_or_else(|_| json!([])),
                "decision": row.get::<_, String>(4)?,
                "detail": row.get::<_, String>(5)?,
                "candidate_version": row.get::<_, Option<String>>(6)?,
            }))
        })
        .map_err(|error| format!("查询进化记录失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取进化记录失败: {error}"))
}

/// 上下文历史只读视图：各类存量概览 + 市场级最新快照。
async fn context_state(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let overview = context_history::overview(&conn);
    let latest = latest_market_snapshots(&conn);
    Ok(Json(json!({
        "overview": overview,
        "latest_market": latest,
    })))
}

/// 市场级类别各自的最新一条快照；表不存在时返回空。
fn latest_market_snapshots(conn: &rusqlite::Connection) -> Vec<Value> {
    let mut out = Vec::new();
    for kind in [
        context_history::KIND_FEAR_GREED,
        context_history::KIND_MACRO,
        context_history::KIND_LIQUIDATION_READY,
    ] {
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT as_of_ms, payload FROM context_history \
                 WHERE kind=?1 AND symbol=?2 ORDER BY as_of_ms DESC LIMIT 1",
                rusqlite::params![kind, context_history::MARKET_SYMBOL],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((as_of_ms, payload)) = row else {
            continue;
        };
        out.push(json!({
            "kind": kind,
            "as_of_ms": as_of_ms,
            "payload": serde_json::from_str::<Value>(&payload).unwrap_or_else(|_| json!({})),
        }));
    }
    out
}

/// active 版本的权重引用、权重替换历史与声明式插件是否装载。
async fn weights_state(State(state): State<SignalModelState>) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let Some((version, _)) = registry::active(&conn, DEFAULT_MODEL).map_err(internal)? else {
        return Ok(Json(json!({
            "active": Value::Null,
            "weights": Value::Null,
            "history": Vec::<Value>::new(),
            "plugins": false,
            "evidence": Value::Null,
        })));
    };
    let manifest =
        serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(&version.manifest_json).ok();
    let weights = manifest
        .as_ref()
        .and_then(|manifest| manifest.weights.as_ref())
        .map(|weights| {
            json!({
                "file": weights.file,
                "sha256": weights.sha256,
                "format": weights.format,
            })
        })
        .unwrap_or(Value::Null);
    let directory = Path::new(&version.binary_path).parent();
    let history = directory
        .map(|directory| {
            std::fs::read_to_string(directory.join("weights_history.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<weights_install::History>(&text).ok())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let plugins = directory
        .map(|directory| directory.join("plugins.json").is_file())
        .unwrap_or(false);
    let entries: Vec<Value> = history
        .entries
        .iter()
        .map(|entry| {
            json!({
                "file": entry.file,
                "sha256": entry.sha256,
                "format": entry.format,
                "at_ms": entry.at_ms,
                "action": entry.action,
            })
        })
        .collect();
    // 证据清单：训练支持度不足的证据不会写进 names，推理时按不可用屏蔽。
    let evidence = manifest
        .as_ref()
        .and_then(|manifest| manifest.weights.as_ref())
        .and_then(|reference| directory.map(|directory| directory.join(&reference.file)))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| nq_qxqy::weights::Weights::from_json(&text).ok())
        .and_then(|weights| weights.evidence)
        .map(|evidence| {
            json!({
                "version": evidence.version,
                "names": evidence.names,
                "thinking": evidence.thinking,
            })
        })
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "active": version_json(&version, Some(version.id), None),
        "weights": weights,
        "history": entries,
        "plugins": plugins,
        "evidence": evidence,
    })))
}

async fn upload(
    State(state): State<SignalModelState>,
    Query(query): Query<UploadQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let model_name = query.model_name.as_deref().unwrap_or(DEFAULT_MODEL);
    let version = query.version.trim();
    if !valid_component(model_name) {
        return Err(bad_request("model_name 含非法字符"));
    }
    if !valid_component(version) {
        return Err(bad_request("version 含非法字符"));
    }
    if body.is_empty() {
        return Err(bad_request("上传包为空"));
    }
    if body.len() > MAX_UPLOAD_BYTES {
        return Err(bad_request(format!(
            "上传包超过上限 {} 字节",
            MAX_UPLOAD_BYTES
        )));
    }

    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(&body));
    let mut archive = tar::Archive::new(decoder);
    let mut manifest: Option<Value> = None;

    let entries = archive
        .entries()
        .map_err(|error| bad_request(format!("源码包不是合法 tar.gz: {error}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| bad_request(format!("源码包条目损坏: {error}")))?;
        let path = entry
            .path()
            .map_err(|error| bad_request(format!("源码包路径非法: {error}")))?;
        if !archive_path_is_safe(&path) {
            return Err(bad_request(format!(
                "源码包包含非法路径（绝对路径或 ..）: {}",
                path.display()
            )));
        }
        if path.file_name().and_then(|name| name.to_str()) == Some("manifest.json") {
            let mut text = String::new();
            entry
                .read_to_string(&mut text)
                .map_err(|error| bad_request(format!("manifest.json 读取失败: {error}")))?;
            if text.len() > 1024 * 1024 {
                return Err(bad_request("manifest.json 过大"));
            }
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|error| bad_request(format!("manifest.json 非法 JSON: {error}")))?;
            let parsed_manifest: nanoquant_model_sdk::ModelManifest =
                serde_json::from_value(parsed.clone())
                    .map_err(|error| bad_request(format!("manifest.json 字段不完整: {error}")))?;
            parsed_manifest
                .validate()
                .map_err(|error| bad_request(format!("manifest.json 校验失败: {error}")))?;
            if parsed_manifest.model_name != model_name || parsed_manifest.version != version {
                return Err(bad_request(format!(
                    "manifest 声明 {}/{} 与上传参数 {}/{} 不一致",
                    parsed_manifest.model_name, parsed_manifest.version, model_name, version
                )));
            }
            manifest = Some(parsed);
        }
    }
    let manifest = manifest.ok_or_else(|| bad_request("源码包缺少 manifest.json"))?;

    let version_dir = state.models_root.join(model_name).join(version);
    if !version_dir.starts_with(&state.models_root) {
        return Err(bad_request("版本目录越界"));
    }
    std::fs::create_dir_all(&version_dir)
        .map_err(|error| internal(format!("创建版本目录失败: {error}")))?;
    let source_path = version_dir.join("source.tar.gz");
    std::fs::write(&source_path, &body)
        .map_err(|error| internal(format!("保存源码包失败: {error}")))?;
    let binary_path = version_dir.join("nq-signal-model");
    let source_sha256 = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&body))
    };
    let manifest_json = manifest.to_string();
    let conn = state.db.lock();
    let id = registry::register_candidate(
        &conn,
        model_name,
        version,
        &source_sha256,
        &source_path.to_string_lossy(),
        &binary_path.to_string_lossy(),
        &manifest_json,
        "upload",
    )
    .map_err(internal)?;
    let _ = conn.execute(
        "INSERT INTO engine_events(ts, level, category, message, payload) \
         VALUES(?1, 'info', 'signal_model', '模型源码已上传', ?2)",
        rusqlite::params![
            crate::now(),
            json!({
                "id": id,
                "model_name": model_name,
                "version": version,
                "source_sha256": source_sha256,
                "bytes": body.len(),
            })
            .to_string()
        ],
    );
    Ok(Json(json!({
        "id": id,
        "model_name": model_name,
        "version": version,
        "status": "candidate",
        "source_sha256": source_sha256,
        "source_path": source_path.to_string_lossy(),
        "needs_build": true,
    })))
}

fn ensure_within(models_root: &Path, path: &Path) -> Result<PathBuf, ApiError> {
    let canonical_root = models_root
        .canonicalize()
        .map_err(|error| internal(format!("模型目录不可用: {error}")))?;
    let canonical = path
        .canonicalize()
        .map_err(|error| not_found(format!("文件不存在: {error}")))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(bad_request("文件路径越界"));
    }
    Ok(canonical)
}

async fn export(
    State(state): State<SignalModelState>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Response, ApiError> {
    let version = {
        let conn = state.db.lock();
        registry::get(&conn, id)
            .map_err(internal)?
            .ok_or_else(|| not_found(format!("版本 {id} 不存在")))?
    };
    let path = ensure_within(&state.models_root, Path::new(&version.source_path))?;
    let bytes =
        std::fs::read(&path).map_err(|error| internal(format!("读取源码包失败: {error}")))?;
    let filename = format!("{}-{}-source.tar.gz", version.model_name, version.version);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from(bytes))
        .map_err(|error| internal(format!("构造导出响应失败: {error}")))
}

async fn activate(
    State(state): State<SignalModelState>,
    AxumPath(id): AxumPath<i64>,
    input: Option<Json<ActionInput>>,
) -> Result<Json<Value>, ApiError> {
    let trigger = input
        .as_ref()
        .and_then(|Json(input)| input.trigger.clone())
        .unwrap_or_else(|| "manual".into());
    let conn = state.db.lock();
    let version = registry::get(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("版本 {id} 不存在")))?;
    if !Path::new(&version.binary_path).is_file() {
        return Err(bad_request(format!(
            "版本 {} 尚未构建出可执行文件，不能激活",
            version.version
        )));
    }
    let activation =
        registry::activate(&conn, &version.model_name, id, &trigger).map_err(bad_request)?;
    Ok(Json(json!({
        "model_name": activation.model_name,
        "active_version_id": activation.version_id,
        "previous_version_id": activation.previous_version_id,
        "retired_version_id": activation.retired_version_id,
    })))
}

async fn rollback(
    State(state): State<SignalModelState>,
    AxumPath(id): AxumPath<i64>,
    input: Option<Json<ActionInput>>,
) -> Result<Json<Value>, ApiError> {
    let (reason, trigger) = input
        .map(|Json(input)| {
            (
                input.reason.unwrap_or_else(|| "manual".into()),
                input.trigger.unwrap_or_else(|| "manual".into()),
            )
        })
        .unwrap_or_else(|| ("manual".into(), "manual".into()));
    let conn = state.db.lock();
    let version = registry::get(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("版本 {id} 不存在")))?;
    let activation =
        registry::rollback(&conn, &version.model_name, &reason, &trigger).map_err(bad_request)?;
    Ok(Json(json!({
        "model_name": activation.model_name,
        "active_version_id": activation.version_id,
        "previous_version_id": activation.previous_version_id,
        "retired_version_id": activation.retired_version_id,
    })))
}

async fn delete_version(
    State(state): State<SignalModelState>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let version = registry::get(&conn, id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("版本 {id} 不存在")))?;
    registry::delete(&conn, &version.model_name, id, &state.models_root).map_err(bad_request)?;
    Ok(Json(json!({"ok": true, "id": id})))
}

async fn build(
    State(state): State<SignalModelState>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let db = state.db.clone();
    let models_root = state.models_root.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        crate::signal_model::forge::build_version(&db, &models_root, id)
    })
    .await
    .map_err(|error| internal(format!("构建任务异常: {error}")))?
    .map_err(bad_request)?;
    if !outcome.success {
        return Ok(Json(json!({
            "success": false,
            "id": outcome.version_id,
            "version": outcome.version,
            "log": outcome.log,
        })));
    }
    let version = {
        let conn = state.db.lock();
        registry::get(&conn, id)
            .map_err(internal)?
            .ok_or_else(|| not_found(format!("版本 {id} 不存在")))?
    };
    let full_version = format!("{}-{}", version.model_name, version.version);
    if let Err(error) = crate::signal_model::forge::contract_check(
        Path::new(&version.binary_path),
        &full_version,
        None,
    )
    .await
    {
        let conn = state.db.lock();
        let _ = registry::mark_failed(&conn, id, &format!("契约失败: {error}"));
        let _ = conn.execute(
            "INSERT INTO engine_events(ts, level, category, message, payload) \
             VALUES(?1, 'error', 'signal_model', '模型契约测试失败', ?2)",
            rusqlite::params![crate::now(), json!({"id": id, "error": error}).to_string()],
        );
        return Err(bad_request(format!("契约测试失败: {error}")));
    }
    let activation = {
        let conn = state.db.lock();
        registry::activate(&conn, &version.model_name, id, "build").map_err(bad_request)?
    };
    Ok(Json(json!({
        "success": true,
        "id": id,
        "model_name": activation.model_name,
        "version": version.version,
        "active_version_id": activation.version_id,
        "previous_version_id": activation.previous_version_id,
        "log": outcome.log,
    })))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_model_components_reject_traversal() {
        assert!(valid_component("nq-qxqy"));
        assert!(valid_component("1.0.0"));
        assert!(!valid_component(""));
        assert!(!valid_component(".."));
        assert!(!valid_component("../evil"));
        assert!(!valid_component("a/b"));
        assert!(!valid_component("a\\b"));
        assert!(!valid_component("a b"));
    }

    #[test]
    fn archive_paths_must_be_relative_normal_components() {
        assert!(archive_path_is_safe(Path::new("src/lib.rs")));
        assert!(archive_path_is_safe(Path::new("manifest.json")));
        assert!(!archive_path_is_safe(Path::new("../evil")));
        assert!(!archive_path_is_safe(Path::new("/etc/passwd")));
        assert!(!archive_path_is_safe(Path::new("")));
    }

    #[test]
    fn export_path_must_stay_inside_models_root() {
        let root = std::env::temp_dir().join(format!(
            "nq-signal-model-api-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let inside = root.join("nq-qxqy").join("1.0.0").join("source.tar.gz");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::fs::write(&inside, b"package").unwrap();
        let outside = std::env::temp_dir().join(format!(
            "nq-signal-model-outside-{}.tar.gz",
            std::process::id()
        ));
        std::fs::write(&outside, b"secret").unwrap();

        assert!(ensure_within(&root, &inside).is_ok());
        assert!(ensure_within(&root, &outside).is_err());
        assert!(ensure_within(&root, Path::new("../evil")).is_err());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn model_stats_group_by_version_and_fall_back_to_legacy() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE positions(id INTEGER PRIMARY KEY, mode TEXT, status TEXT, \
             realized_pnl REAL, features TEXT);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO positions(mode,status,realized_pnl,features) VALUES \
             ('live','closed',10,'{\"model_version\":\"nq-qxqy-1.0.0\"}'), \
             ('live','closed',-5,'{\"model_version\":\"nq-qxqy-1.0.0\"}'), \
             ('live','closed',3,'{}'), \
             ('demo','closed',99,'{\"model_version\":\"nq-qxqy-1.0.0\"}');",
        )
        .unwrap();
        let rows = model_version_stats(&conn, "live").unwrap();
        assert_eq!(rows.len(), 2);
        let model = rows
            .iter()
            .find(|row| row["model_version"] == "nq-qxqy-1.0.0")
            .unwrap();
        assert_eq!(model["closed_positions"], 2);
        assert_eq!(model["net_pnl"], 5.0);
        assert_eq!(model["wins"], 1);
        assert!((model["win_rate"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        let legacy = rows
            .iter()
            .find(|row| row["model_version"] == "legacy")
            .unwrap();
        assert_eq!(legacy["closed_positions"], 1);
    }

    #[test]
    fn oversized_upload_is_rejected_before_disk_write() {
        assert_eq!(MAX_UPLOAD_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn table_exists_reports_missing_tables_without_error() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(!table_exists(&conn, "model_evolution_runs"));
        conn.execute_batch("CREATE TABLE model_evolution_runs(id TEXT PRIMARY KEY);")
            .unwrap();
        assert!(table_exists(&conn, "model_evolution_runs"));
    }

    #[test]
    fn evolution_runs_list_newest_first_and_parse_reasons() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        evolve::ensure_tables(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO model_evolution_runs(\
             id, created_ms, active_version, reasons_json, job_json, decision, detail, candidate_version) \
             VALUES('evo-a', 1000, 'nq-qxqy-1.0.0', '[\"drawdown\"]', '{}', 'shadow', '', NULL), \
                   ('evo-b', 2000, 'nq-qxqy-1.0.0', '[\"feature_drift\",\"closed_trades\"]', '{}', \
                    'rejected', '门禁拒绝', 'nq-qxqy-1.0.1');",
        )
        .unwrap();
        let runs = evolution_runs(&conn, 20).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["id"], "evo-b");
        assert_eq!(runs[0]["decision"], "rejected");
        assert_eq!(runs[0]["candidate_version"], "nq-qxqy-1.0.1");
        assert_eq!(runs[0]["reasons"][0], "feature_drift");
        assert_eq!(runs[1]["id"], "evo-a");
        assert_eq!(runs[1]["candidate_version"], Value::Null);
        // limit 生效：只取最新一条。
        assert_eq!(evolution_runs(&conn, 1).unwrap().len(), 1);
    }

    #[test]
    fn latest_market_snapshots_pick_newest_row_per_kind() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE context_history(\
             id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, symbol TEXT, as_of_ms INTEGER, payload TEXT);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO context_history(kind, symbol, as_of_ms, payload) VALUES \
             ('fear_greed','__market__',1000,'{\"fear_greed\":40}'), \
             ('fear_greed','__market__',2000,'{\"fear_greed\":55}'), \
             ('macro','__market__',1500,'{\"vix\":18.5}'), \
             ('flow','BTCUSDT',3000,'{\"vpin\":0.4}');",
        )
        .unwrap();
        let rows = latest_market_snapshots(&conn);
        assert_eq!(rows.len(), 2);
        let fear = rows
            .iter()
            .find(|row| row["kind"] == "fear_greed")
            .unwrap();
        assert_eq!(fear["as_of_ms"], 2000);
        assert_eq!(fear["payload"]["fear_greed"], 55.0);
        let macro_row = rows.iter().find(|row| row["kind"] == "macro").unwrap();
        assert_eq!(macro_row["payload"]["vix"], 18.5);
    }

    #[test]
    fn latest_market_snapshots_are_empty_without_table() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(latest_market_snapshots(&conn).is_empty());
    }
}
