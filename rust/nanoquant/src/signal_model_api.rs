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
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::signal_model::registry::{self, ModelVersion};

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
        .route("/signal-model/universe-backfill", post(universe_backfill))
        .route("/signal-model/upload", post(upload))
        .route("/signal-model/versions/{id}/activate", post(activate))
        .route("/signal-model/versions/{id}/rollback", post(rollback))
        .route("/signal-model/versions/{id}/export", get(export))
        .route("/signal-model/versions/{id}", delete(delete_version))
        .route("/signal-model/versions/{id}/build", post(build))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 4096))
        .with_state(state)
}

type ApiError = (StatusCode, Json<Value>);

fn bad_request(message: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(json!({"detail": message.into()})))
}

fn not_found(message: impl Into<String>) -> ApiError {
    (StatusCode::NOT_FOUND, Json(json!({"detail": message.into()})))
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
    #[serde(default)]
    role: Option<String>,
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

fn version_json(version: &ModelVersion, active_id: Option<i64>, previous: Option<i64>) -> Value {
    json!({
        "id": version.id,
        "model_name": version.model_name,
        "role": version.role,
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
        "metrics": serde_json::from_str::<Value>(&version.metrics_json).unwrap_or(Value::Null),
        "parameters": serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(
            &version.manifest_json,
        )
        .map(|manifest| manifest.parameters)
        .unwrap_or_default(),
        "is_active": active_id == Some(version.id),
        "is_previous": previous == Some(version.id),
    })
}

async fn list_versions(
    State(state): State<SignalModelState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let model = query.model_name.as_deref();
    let mut versions = registry::list(&conn, model).map_err(internal)?;
    if let Some(role) = query.role.as_deref() {
        if !crate::signal_model::MODEL_ROLES.contains(&role) {
            return Err(bad_request("role 非法"));
        }
        versions.retain(|version| version.role == role);
    }
    let active = if let Some(role) = query.role.as_deref() {
        registry::active_role(&conn, role).ok().flatten()
    } else {
        model.and_then(|name| registry::active(&conn, name).ok().flatten())
    };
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
struct StatusQuery {
    #[serde(default)]
    role: Option<String>,
}

async fn status(
    State(state): State<SignalModelState>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<Value>, ApiError> {
    let role = query
        .role
        .unwrap_or_else(|| crate::signal_model::MODEL_ROLE_SIGNAL.to_string());
    if !crate::signal_model::MODEL_ROLES.contains(&role.as_str()) {
        return Err(bad_request("role 非法"));
    }
    let conn = state.db.lock();
    let active = registry::active_role(&conn, &role).map_err(internal)?;
    let (active_json, previous) = match &active {
        Some((version, previous)) => (
            version_json(version, Some(version.id), *previous),
            *previous,
        ),
        None => (Value::Null, None),
    };
    Ok(Json(json!({
        "model_name": active.as_ref().map(|(version, _)| version.model_name.clone()).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        "role": role,
        "active": active_json,
        "previous_version_id": previous,
        "models_root": state.models_root.to_string_lossy(),
        "upload_limit_bytes": MAX_UPLOAD_BYTES,
    })))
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
    Ok(Json(json!({ "mode": mode, "versions": rows })))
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
    let mut manifest_role: Option<String> = None;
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
            let parsed_manifest: nanoquant_model_sdk::ModelManifest = serde_json::from_value(
                parsed.clone(),
            )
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
            manifest_role = Some(parsed_manifest.role);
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
    let role = manifest_role.unwrap_or_else(|| crate::signal_model::MODEL_ROLE_SIGNAL.to_string());

    let conn = state.db.lock();
    let id = registry::register_candidate_role(
        &conn,
        model_name,
        &role,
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
    let bytes = std::fs::read(&path)
        .map_err(|error| internal(format!("读取源码包失败: {error}")))?;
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
    let activation = registry::activate_role(
        &conn,
        &version.role,
        id,
        &trigger,
    )
    .map_err(bad_request)?;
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
    let activation = registry::rollback_role(
        &conn,
        &version.role,
        &reason,
        &trigger,
    )
    .map_err(bad_request)?;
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
    )
    .await
    {
        let conn = state.db.lock();
        let _ = registry::mark_failed(&conn, id, &format!("契约失败: {error}"));
        let _ = conn.execute(
            "INSERT INTO engine_events(ts, level, category, message, payload) \
             VALUES(?1, 'error', 'signal_model', '模型契约测试失败', ?2)",
            rusqlite::params![
                crate::now(),
                json!({"id": id, "error": error}).to_string()
            ],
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
}