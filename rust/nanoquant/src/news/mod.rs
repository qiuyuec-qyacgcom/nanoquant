//! 1ms.news 资讯：REST 回填/增量、SSE 实时、SQLite 存储、筛选 API 与负面否决。

pub mod client;
pub mod store;

use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};

use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::Db;
use crate::secret;
use client::{NewsClient, NewsItem};
use store::{IngestStats, QueryFilter};

type ApiError = (StatusCode, Json<Value>);

fn bad(message: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        json!({"detail": message.into()}).into(),
    )
}

fn internal(message: impl Into<String>) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"detail": message.into()}).into(),
    )
}

#[derive(Debug, Clone)]
pub struct NewsCfg {
    pub enabled: bool,
    pub base_url: String,
    pub api_key_enc: String,
    pub request_timeout_sec: i64,
    pub poll_interval_sec: i64,
    pub hours: i64,
    pub limit: i64,
    pub keep_days: i64,
    pub realtime_enabled: bool,
    pub veto_enabled: bool,
    pub veto_window_min: i64,
    pub veto_min_importance: i64,
    pub veto_max_items: i64,
}

impl Default for NewsCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "https://api.1ms.news".into(),
            api_key_enc: String::new(),
            request_timeout_sec: 12,
            poll_interval_sec: 30,
            hours: 24,
            limit: 100,
            keep_days: 7,
            realtime_enabled: true,
            veto_enabled: true,
            veto_window_min: 30,
            veto_min_importance: 2,
            veto_max_items: 3,
        }
    }
}

impl NewsCfg {
    fn from_value(value: &Value) -> Self {
        let defaults = Self::default();
        let string = |key: &str, fallback: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|item| !item.trim().is_empty())
                .unwrap_or(fallback)
                .to_string()
        };
        let number = |key: &str, fallback: i64, min: i64, max: i64| {
            value
                .get(key)
                .and_then(Value::as_i64)
                .unwrap_or(fallback)
                .clamp(min, max)
        };
        Self {
            enabled: value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.enabled),
            base_url: string("base_url", &defaults.base_url),
            api_key_enc: value
                .get("api_key_enc")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            request_timeout_sec: number(
                "request_timeout_sec",
                defaults.request_timeout_sec,
                1,
                120,
            ),
            poll_interval_sec: number("poll_interval_sec", defaults.poll_interval_sec, 5, 3600),
            hours: number("hours", defaults.hours, 1, 336),
            limit: number("limit", defaults.limit, 1, 200),
            keep_days: number("keep_days", defaults.keep_days, 1, 365),
            realtime_enabled: value
                .get("realtime_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.realtime_enabled),
            veto_enabled: value
                .get("veto_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.veto_enabled),
            veto_window_min: number("veto_window_min", defaults.veto_window_min, 5, 240),
            veto_min_importance: number("veto_min_importance", defaults.veto_min_importance, 0, 3),
            veto_max_items: number("veto_max_items", defaults.veto_max_items, 1, 10),
        }
    }

    fn api_key(&self, master_key: &[u8]) -> Option<String> {
        if self.api_key_enc.trim().is_empty() {
            return None;
        }
        let key = std::str::from_utf8(master_key).ok()?;
        let plain = secret::decrypt_secret(key, &self.api_key_enc).ok()?;
        if plain.trim().is_empty() {
            None
        } else {
            Some(plain)
        }
    }
}

pub(crate) fn read_cfg(db: &Db) -> NewsCfg {
    db.setting("news")
        .ok()
        .flatten()
        .map(|value| NewsCfg::from_value(&value))
        .unwrap_or_default()
}

pub(crate) fn read_cfg_tx(tx: &rusqlite::Transaction<'_>) -> NewsCfg {
    tx.query_row(
        "SELECT value FROM app_settings WHERE key='news'",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .map(|value| NewsCfg::from_value(&value))
    .unwrap_or_default()
}

#[derive(Clone)]
pub struct NewsState {
    pub db: Db,
    pub master_key: Vec<u8>,
}

impl NewsState {
    pub fn new(db: Db, master_key: Vec<u8>) -> Self {
        Self { db, master_key }
    }
}

pub fn routes() -> Router<NewsState> {
    Router::new()
        .route("/news", get(list))
        .route("/news/overview", get(overview))
        .route("/news/events/{id}", get(event))
        .route("/news/search", get(search))
        .route("/news/sources", get(sources))
        .route("/news/digests", get(digests))
        .route("/news/refresh", post(refresh))
        .route("/news/diagnostics", get(diagnostics))
        .route("/news/key", put(put_key).delete(delete_key))
        .route("/news/key/request", post(request_key))
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<i64>,
    #[serde(default)]
    sentiment: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    hours: Option<i64>,
    before_id: Option<i64>,
}

async fn list(
    State(state): State<NewsState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let items = store::query(
        &conn,
        &QueryFilter {
            limit: query.limit.unwrap_or(60),
            before_id: query.before_id,
            sentiment: query.sentiment,
            source: query.source,
            symbol: query.symbol,
            hours: query.hours,
            event_id: None,
        },
    )
    .map_err(internal)?;
    let next_before_id = items.last().and_then(|item| item["id"].as_i64());
    Ok(Json(
        json!({"items": items, "next_before_id": next_before_id}),
    ))
}

#[derive(Deserialize)]
struct OverviewQuery {
    hours: Option<i64>,
}

async fn overview(
    State(state): State<NewsState>,
    Query(query): Query<OverviewQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock();
    let value = store::overview(&conn, query.hours.unwrap_or(24)).map_err(internal)?;
    Ok(Json(value))
}

async fn event(
    State(state): State<NewsState>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    let local = {
        let conn = state.db.lock();
        store::event(&conn, id).map_err(internal)?
    };
    if let Some(value) = local {
        return Ok(Json(value));
    }
    let client = client_for(&state, &cfg).map_err(bad)?;
    let remote = client
        .event(id)
        .await
        .map_err(|error| bad(error.to_string()))?;
    Ok(Json(serde_json::to_value(remote).unwrap_or(Value::Null)))
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    hours: Option<i64>,
    limit: Option<i64>,
}

async fn search(
    State(state): State<NewsState>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let q = query.q.trim();
    if q.is_empty() {
        return Ok(Json(json!({"items": []})));
    }
    let cfg = read_cfg(&state.db);
    let client = client_for(&state, &cfg).map_err(bad)?;
    match client
        .search(
            q,
            query.hours.unwrap_or(336),
            query.limit.unwrap_or(50) as usize,
        )
        .await
    {
        Ok(list) => Ok(Json(json!({"items": list.data, "source": "1ms.news"}))),
        Err(_) => {
            let conn = state.db.lock();
            let items =
                store::search_local(&conn, q, query.limit.unwrap_or(50)).map_err(internal)?;
            Ok(Json(json!({"items": items, "source": "local"})))
        }
    }
}

async fn sources(State(state): State<NewsState>) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    let client = client_for(&state, &cfg).map_err(bad)?;
    let items = client
        .sources()
        .await
        .map_err(|error| bad(error.to_string()))?;
    Ok(Json(json!({"items": items})))
}

#[derive(Deserialize)]
struct DigestQuery {
    limit: Option<i64>,
}

async fn digests(
    State(state): State<NewsState>,
    Query(query): Query<DigestQuery>,
) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    let client = client_for(&state, &cfg).map_err(bad)?;
    let items = client
        .digests(query.limit.unwrap_or(6) as usize)
        .await
        .map_err(|error| bad(error.to_string()))?;
    Ok(Json(json!({"items": items})))
}

async fn refresh(State(state): State<NewsState>) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    if !cfg.enabled {
        return Ok(Json(json!({"ok": false, "reason": "news disabled"})));
    }
    let stats = refresh_once(&state, &cfg).await.map_err(internal)?;
    Ok(Json(json!({
        "ok": true,
        "inserted": stats.inserted,
        "max_id": stats.max_id,
    })))
}

async fn diagnostics(State(state): State<NewsState>) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    let key = cfg.api_key(&state.master_key);
    let (last_sync_at, last_id, last_error, messages, events, sources) =
        {
            let conn = state.db.lock();
            (
            read_state(&conn, "news.last_sync_at"),
            read_state(&conn, "news.last_id"),
            read_state_text(&conn, "news.last_error"),
            conn.query_row("SELECT COUNT(*) FROM news_messages", [], |row| row.get::<_, i64>(0))
                .unwrap_or(0),
            conn.query_row("SELECT COUNT(*) FROM news_events", [], |row| row.get::<_, i64>(0))
                .unwrap_or(0),
            conn.query_row(
                "SELECT COUNT(DISTINCT source_id) FROM news_messages WHERE source_id IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0),
        )
        };
    let mut me = Value::Null;
    if key.is_some() {
        if let Ok(client) = client_for(&state, &cfg) {
            me = client
                .me()
                .await
                .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
                .unwrap_or_else(|error| json!({"error": error.to_string()}));
        }
    }
    Ok(Json(json!({
        "enabled": cfg.enabled,
        "configured": key.is_some(),
        "prefix": key.as_deref().map(prefix).unwrap_or_default(),
        "mode": if cfg.realtime_enabled && key.is_some() { "sse" } else { "rest" },
        "last_sync_at": last_sync_at,
        "last_id": last_id,
        "last_error": last_error,
        "messages": messages,
        "events": events,
        "sources": sources,
        "me": me,
    })))
}

#[derive(Deserialize)]
struct KeyInput {
    #[serde(default)]
    key: String,
}

async fn put_key(
    State(state): State<NewsState>,
    Json(input): Json<KeyInput>,
) -> Result<Json<Value>, ApiError> {
    let key = input.key.trim().to_string();
    if key.len() < 8 || !key.starts_with("1ms_") {
        return Err(bad("1ms.news API key 格式不正确"));
    }
    let cfg = read_cfg(&state.db);
    let client = NewsClient::new(
        &cfg.base_url,
        Some(key.clone()),
        cfg.request_timeout_sec as u64,
    )
    .map_err(bad)?;
    client
        .me()
        .await
        .map_err(|error| bad(format!("key 校验失败: {error}")))?;
    save_key(&state, &key)?;
    Ok(Json(json!({"configured": true, "prefix": prefix(&key)})))
}

async fn request_key(State(state): State<NewsState>) -> Result<Json<Value>, ApiError> {
    let cfg = read_cfg(&state.db);
    let client =
        NewsClient::new(&cfg.base_url, None, cfg.request_timeout_sec as u64).map_err(bad)?;
    let key = client
        .request_key()
        .await
        .map_err(|error| bad(format!("申请 1ms.news key 失败: {error}")))?;
    let verifier = NewsClient::new(
        &cfg.base_url,
        Some(key.clone()),
        cfg.request_timeout_sec as u64,
    )
    .map_err(bad)?;
    verifier
        .me()
        .await
        .map_err(|error| bad(format!("新 key 校验失败: {error}")))?;
    save_key(&state, &key)?;
    Ok(Json(json!({
        "configured": true,
        "key": key,
        "prefix": prefix(&key),
    })))
}

async fn delete_key(State(state): State<NewsState>) -> Result<Json<Value>, ApiError> {
    set_key_enc(&state, "")?;
    Ok(Json(json!({"configured": false})))
}

fn save_key(state: &NewsState, key: &str) -> Result<(), ApiError> {
    let master =
        std::str::from_utf8(&state.master_key).map_err(|_| internal("主密钥不是 UTF-8"))?;
    let encrypted = secret::encrypt_secret(master, key).map_err(internal)?;
    set_key_enc(state, &encrypted)
}

fn set_key_enc(state: &NewsState, encrypted: &str) -> Result<(), ApiError> {
    let mut value = state
        .db
        .setting("news")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    value["api_key_enc"] = json!(encrypted);
    let conn = state.db.lock();
    conn.execute(
        "INSERT INTO app_settings(key,value,updated_at) VALUES('news',?1,?2) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        rusqlite::params![value.to_string(), crate::now()],
    )
    .map_err(|error| internal(format!("保存资讯配置失败: {error}")))?;
    Ok(())
}

fn prefix(key: &str) -> String {
    let visible: String = key.chars().take(12).collect();
    format!("{visible}…")
}

fn client_for(state: &NewsState, cfg: &NewsCfg) -> Result<NewsClient, String> {
    NewsClient::new(
        &cfg.base_url,
        cfg.api_key(&state.master_key),
        cfg.request_timeout_sec as u64,
    )
}

async fn refresh_once(state: &NewsState, cfg: &NewsCfg) -> Result<IngestStats, String> {
    let client = client_for(state, cfg)?;
    let since = {
        let conn = state.db.lock();
        store::max_id(&conn)
    };
    let list = if since > 0 {
        client.news_since(since, cfg.limit as usize).await
    } else {
        client.news_backfill(cfg.hours, cfg.limit as usize).await
    }
    .map_err(|error| error.to_string())?;
    let stats = {
        let conn = state.db.lock();
        let stats = store::ingest(&conn, &list.data)?;
        store::purge(
            &conn,
            crate::now_millis() - cfg.keep_days.max(1) * 86_400_000,
        )?;
        write_state(&conn, "news.last_sync_at", crate::now());
        write_state(&conn, "news.last_id", stats.max_id.max(since));
        let _ = conn.execute("DELETE FROM engine_state WHERE key='news.last_error'", []);
        stats
    };
    Ok(stats)
}

fn write_state(conn: &rusqlite::Connection, key: &str, value: i64) {
    let _ = conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES(?1,?2,?3)",
        rusqlite::params![key, value.to_string(), crate::now()],
    );
}

fn write_error(state: &NewsState, error: &str) {
    let conn = state.db.lock();
    let _ = conn.execute(
        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES('news.last_error',?1,?2)",
        rusqlite::params![error, crate::now()],
    );
}

fn read_state(conn: &rusqlite::Connection, key: &str) -> i64 {
    conn.query_row(
        "SELECT value FROM engine_state WHERE key=?1",
        [key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|raw| raw.parse().ok())
    .unwrap_or(0)
}

fn read_state_text(conn: &rusqlite::Connection, key: &str) -> String {
    conn.query_row(
        "SELECT value FROM engine_state WHERE key=?1",
        [key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// 后台任务：REST 对账 + SSE 实时。配置关闭时均空转。
pub fn spawn_scheduler(state: NewsState, stop: tokio::sync::watch::Receiver<bool>) {
    tokio::spawn(run_poll(state.clone(), stop.clone()));
    tokio::spawn(run_sse(state, stop));
}

async fn run_poll(state: NewsState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut last_attempt = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { return; }
            }
        }
        if *stop.borrow() {
            return;
        }
        let cfg = read_cfg(&state.db);
        if !cfg.enabled {
            continue;
        }
        let now = crate::now();
        if now - last_attempt < cfg.poll_interval_sec {
            continue;
        }
        last_attempt = now;
        if let Err(error) = refresh_once(&state, &cfg).await {
            tracing::warn!(%error, "1ms.news REST 对账失败");
            write_error(&state, &error);
        }
    }
}

async fn run_sse(state: NewsState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut backoff = 5u64;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { return; }
            }
        }
        if *stop.borrow() {
            return;
        }
        let cfg = read_cfg(&state.db);
        if !cfg.enabled || !cfg.realtime_enabled || cfg.api_key(&state.master_key).is_none() {
            continue;
        }
        let client = match client_for(&state, &cfg) {
            Ok(client) => client,
            Err(error) => {
                write_error(&state, &error);
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
                continue;
            }
        };
        let since = {
            let conn = state.db.lock();
            read_state(&conn, "news.last_id")
        };
        match client.open_stream(since).await {
            Ok(response) => {
                backoff = 5;
                if let Err(error) = read_stream(&state, response, &mut stop).await {
                    tracing::warn!(%error, "1ms.news SSE 断开");
                }
                if *stop.borrow() {
                    return;
                }
            }
            Err(error) => {
                write_error(&state, &error.to_string());
                let wait = error.retry_after_sec.max(backoff).min(60);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                backoff = (backoff * 2).min(60);
            }
        }
    }
}

async fn read_stream(
    state: &NewsState,
    mut response: reqwest::Response,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let mut buffer = String::new();
    while !*stop.borrow() {
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk,
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { return Ok(()); }
                continue;
            }
        };
        let Some(chunk) = chunk.map_err(|error| format!("SSE 读取失败: {error}"))? else {
            return Ok(());
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(position) = buffer.find("\n\n") {
            let block = buffer[..position].to_string();
            buffer = buffer[position + 2..].to_string();
            let Some((event, data)) = client::parse_sse_block(&block) else {
                continue;
            };
            handle_sse_event(state, &event, &data)?;
        }
    }
    Ok(())
}

fn handle_sse_event(state: &NewsState, event: &str, data: &str) -> Result<(), String> {
    let conn = state.db.lock();
    match event {
        "news" => {
            let item: NewsItem =
                serde_json::from_str(data).map_err(|error| format!("SSE 消息解析失败: {error}"))?;
            let stats = store::ingest(&conn, &[item])?;
            write_state(&conn, "news.last_sync_at", crate::now());
            if stats.max_id > 0 {
                write_state(&conn, "news.last_id", stats.max_id);
            }
        }
        "event_update" => {
            let value: Value =
                serde_json::from_str(data).map_err(|error| format!("SSE 事件解析失败: {error}"))?;
            store::upsert_event(&conn, &value)?;
            write_state(&conn, "news.last_sync_at", crate::now());
        }
        _ => {}
    }
    let _ = conn.execute("DELETE FROM engine_state WHERE key='news.last_error'", []);
    Ok(())
}

/// 资讯反向否决：做多遇负面、做空遇正面；返回可直接展示的拒绝原因。
pub(crate) fn veto_reason(
    tx: &rusqlite::Transaction<'_>,
    cfg: &NewsCfg,
    symbol: &str,
    side: &str,
) -> Option<String> {
    if !cfg.veto_enabled {
        return None;
    }
    let (expected, label) = match side {
        "long" => ("down", "负面事件否决"),
        "short" => ("up", "正面事件否决"),
        _ => return None,
    };
    let cutoff = crate::now_millis() - cfg.veto_window_min.max(1) * 60_000;
    let pattern = format!("%\"{}\"%", symbol.to_uppercase());
    let mut stmt = tx
        .prepare(
            "SELECT title,source_name,sentiment,importance FROM news_messages \
             WHERE sentiment=?1 AND ts>=?2 AND symbols LIKE ?3 ORDER BY ts DESC LIMIT 50",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![expected, cutoff, pattern], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .ok()?;
    let hits: Vec<(String, Option<String>, i64)> = rows
        .flatten()
        .filter(|(_, _, sentiment, importance)| {
            sentiment == expected && importance.unwrap_or(0) >= cfg.veto_min_importance
        })
        .map(|(title, source, _, importance)| (title, source, importance.unwrap_or(0)))
        .collect();
    if hits.is_empty() {
        return None;
    }
    let count = hits.len().min(cfg.veto_max_items.max(1) as usize);
    let (title, source, _) = &hits[0];
    Some(format!(
        "{label}：{title}（来源 {}，命中 {count} 条）",
        source.as_deref().unwrap_or("1ms.news")
    ))
}

/// 新闻事件策略：返回最近窗口内该标的方向、评分、标题、重要性与命中数。
/// 只有多空方向不冲突时才返回；调用方仍需做价格确认。
pub(crate) fn event_signal(
    tx: &rusqlite::Transaction<'_>,
    symbol: &str,
    window_min: i64,
    min_importance: i64,
) -> Option<(String, f64, String, i64, usize)> {
    let cutoff = crate::now_millis() - window_min.max(1) * 60_000;
    let pattern = format!("%\"{}\"%", symbol.to_uppercase());
    let mut stmt = tx
        .prepare(
            "SELECT sentiment, importance, title FROM news_messages \
             WHERE ts>=?1 AND sentiment IN ('up','down') AND importance>=?2 \
             AND symbols LIKE ?3 ORDER BY importance DESC, ts DESC LIMIT 50",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![cutoff, min_importance, pattern], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                row.get::<_, String>(2)?,
            ))
        })
        .ok()?;
    let mut up = 0usize;
    let mut down = 0usize;
    let mut best_up: Option<(i64, String)> = None;
    let mut best_down: Option<(i64, String)> = None;
    for (sentiment, importance, title) in rows.flatten() {
        if sentiment == "up" {
            up += 1;
            if best_up
                .as_ref()
                .is_none_or(|(current, _)| importance > *current)
            {
                best_up = Some((importance, title));
            }
        } else if sentiment == "down" {
            down += 1;
            if best_down
                .as_ref()
                .is_none_or(|(current, _)| importance > *current)
            {
                best_down = Some((importance, title));
            }
        }
    }
    if up == 0 && down == 0 {
        return None;
    }
    let (side, count, (importance, title)) = if up > down {
        ("long", up, best_up?)
    } else if down > up {
        ("short", down, best_down?)
    } else {
        return None;
    };
    let score = (0.45 + 0.15 * importance as f64 + 0.05 * count as f64).clamp(0.0, 0.9);
    Some((side.to_string(), score, title, importance, count))
}

/// 给 AI 复核/分析注入最近资讯。
pub(crate) fn digest_rows(db: &Db, symbol: Option<&str>, limit: i64) -> Vec<Value> {
    let Ok(conn) = db.read() else {
        return Vec::new();
    };
    store::digest_rows(&conn, symbol, limit).unwrap_or_default()
}

/// 前台首页/公开资讯用：36 小时情绪概览；表缺失时返回零值。
pub(crate) fn public_overview(db: &Db) -> Value {
    let empty = json!({
        "hours": 24,
        "total": 0,
        "events": 0,
        "sources": 0,
        "sentiment": {"up": 0, "down": 0, "neutral": 0},
        "sentiment_index": 0.0,
        "top_symbols": [],
    });
    let Ok(conn) = db.read() else {
        return empty;
    };
    store::overview(&conn, 24).unwrap_or(empty)
}

/// 公开资讯列表；失败返回空列表。
pub(crate) fn public_items(db: &Db, limit: i64, source: &str) -> Vec<Value> {
    let Ok(conn) = db.read() else {
        return Vec::new();
    };
    store::query(
        &conn,
        &QueryFilter {
            limit,
            before_id: None,
            sentiment: None,
            source: (!source.is_empty()).then(|| source.to_string()),
            symbol: None,
            hours: Some(48),
            event_id: None,
        },
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> NewsState {
        let path = std::env::temp_dir().join(format!("nq-news-{}.db", crate::now_millis()));
        let _ = std::fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER);
             CREATE TABLE engine_state(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER);",
        )
        .unwrap();
        crate::schema::migrate(&conn).unwrap();
        drop(conn);
        let db = Db::open(path.to_str().unwrap()).unwrap();
        NewsState::new(db, b"news-test-master-key".to_vec())
    }

    #[test]
    fn key_prefix_hides_secret_tail() {
        assert_eq!(prefix("1ms_live_abcdefghijklmnop"), "1ms_live_abc…");
    }

    #[test]
    fn opposite_news_vetoes_both_sides() {
        let state = state();
        let cfg = NewsCfg::default();
        let conn = state.db.lock();
        let now = crate::now_millis();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(1,?1,'bad','down',3,'[\"BTCUSDT\"]',?1)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO news_messages(id,ts,title,sentiment,importance,symbols,fetched_at) \
             VALUES(2,?1,'good','up',3,'[\"BTCUSDT\"]',?1)",
            [now],
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        assert!(veto_reason(&tx, &cfg, "BTCUSDT", "long")
            .unwrap()
            .contains("负面事件否决"));
        assert!(veto_reason(&tx, &cfg, "BTCUSDT", "short")
            .unwrap()
            .contains("正面事件否决"));
        assert!(veto_reason(&tx, &cfg, "ETHUSDT", "long").is_none());
        assert!(veto_reason(&tx, &cfg, "ETHUSDT", "short").is_none());
    }

    #[test]
    fn config_reads_new_keys_and_defaults() {
        let value = json!({"enabled": false, "poll_interval_sec": 120, "veto_min_importance": 1});
        let cfg = NewsCfg::from_value(&value);
        assert!(!cfg.enabled);
        assert_eq!(cfg.poll_interval_sec, 120);
        assert_eq!(cfg.veto_min_importance, 1);
        assert_eq!(cfg.base_url, "https://api.1ms.news");
    }
}
