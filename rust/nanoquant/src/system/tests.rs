use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use rusqlite::Connection;
use tower::ServiceExt;

fn test_auth() -> AuthState {
    use std::sync::Mutex;
    AuthState {
        security: std::sync::Arc::new(Mutex::new(auth::Security {
            username: "admin".into(),
            password_hash: String::new(),
            password_is_default: false,
            token_version: 1,
            session_ttl_hours: 12,
            master_key: b"master-key".to_vec(),
            salt: "salt".into(),
        })),
        throttle: std::sync::Arc::new(Mutex::new(auth::LoginThrottle::new(3, 60))),
        db: None,
    }
}

fn fixture(path: &std::path::Path) -> Db {
    let _ = std::fs::remove_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT); \
             INSERT INTO engine_events VALUES(1,100,'info','engine','启动'); \
             INSERT INTO engine_events VALUES(2,200,'warn','risk','回撤超限');",
        ).unwrap();
    drop(conn);
    Db::open(path.to_str().unwrap()).unwrap()
}

#[tokio::test]
async fn diagnostics_flags_undecryptable_credentials() {
    let path = std::env::temp_dir().join("nq-diagnostics-creds.db");
    let db = fixture(&path);
    db.lock()
        .execute(
            "INSERT INTO app_settings VALUES('data','{\"demo_api_key_enc\":\"invalid-token\"}',0)",
            [],
        )
        .unwrap();
    let state = SystemState::new(db, crate::now()).with_auth(test_auth());
    let app = routes().with_state(state);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/system/diagnostics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    let check = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "交易凭证")
        .unwrap();
    assert_eq!(check["ok"], false);
    assert!(check["detail"].as_str().unwrap().contains("无法解密"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn runtime_probe_summary_matches_legacy_fields_and_marks_gc_unsupported() {
    let probe = RuntimeProbe::new(100);
    probe.record(1.234);
    probe.record(21.0);
    probe.record(51.0);
    let summary = probe.summary(175);
    assert_eq!(summary["uptime_sec"], 75);
    assert_eq!(summary["samples"], 3);
    assert_eq!(summary["loop_lag_ms"]["p50"], 21.0);
    assert_eq!(summary["loop_lag_ms"]["p95"], 51.0);
    assert_eq!(summary["loop_lag_ms"]["p99"], 51.0);
    assert_eq!(summary["loop_lag_ms"]["max"], 51.0);
    assert_eq!(summary["gc"]["cycles"], 0);
    assert_eq!(summary["gc"]["supported"], false);
    assert_eq!(summary["blocked_over_20ms"], 2);
    assert_eq!(summary["blocked_over_50ms"], 1);
    assert!(summary["timer_note"].is_string());
}

#[test]
fn runtime_probe_caps_samples_and_clamps_negative_drift() {
    let probe = RuntimeProbe::new(0);
    probe.record(-2.0);
    for _ in 0..4001 {
        probe.record(1.0);
    }
    let summary = probe.summary(100);
    assert_eq!(summary["samples"], 4000);
    assert_eq!(summary["loop_lag_ms"]["p50"], 1.0);
    assert_eq!(summary["uptime_sec"], 0);
}

#[tokio::test]
async fn runtime_route_requires_a_valid_bearer_token() {
    let path = std::env::temp_dir().join("nq-runtime-auth.db");
    let auth = test_auth();
    let state = SystemState::new(fixture(&path), crate::now()).with_auth(auth);
    let app = Router::new().nest("/api/v1", routes()).with_state(state);
    let response = app
        .oneshot(
            Request::get("/api/v1/system/runtime")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn runtime_route_returns_the_legacy_compatible_summary() {
    let path = std::env::temp_dir().join("nq-runtime-response.db");
    let auth = test_auth();
    let started = crate::now() - 10;
    let state = SystemState::new(fixture(&path), started).with_auth(auth);
    let probe = state.runtime_probe.clone();
    state.start_runtime_probe();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    probe.record(12.5);
    let token = auth::issue_token("admin", 12, 1, b"master-key", "salt", crate::now()).0;
    let app = Router::new().nest("/api/v1", routes()).with_state(state);
    let response = app
        .oneshot(
            Request::get("/api/v1/system/runtime")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    for key in [
        "uptime_sec",
        "samples",
        "loop_lag_ms",
        "gc",
        "timer_note",
        "blocked_over_20ms",
        "blocked_over_50ms",
    ] {
        assert!(body.get(key).is_some(), "missing field {key}");
    }
    assert!(body["samples"].as_u64().unwrap() >= 1);
    assert!(body["loop_lag_ms"]["max"].as_f64().unwrap() >= 12.5);
    assert_eq!(body["gc"]["supported"], false);
    assert!(body["uptime_sec"].as_i64().unwrap() >= 10);
}

fn dead_fixture(path: &std::path::Path) -> Db {
    let _ = std::fs::remove_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT); \
             CREATE TABLE write_failures(id INTEGER PRIMARY KEY, ts INTEGER, kind TEXT, payload TEXT, error TEXT, \
             attempts INTEGER, auto_attempts INTEGER, resolved INTEGER); \
             CREATE TABLE orders(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, side TEXT, order_type TEXT, \
             qty REAL, price REAL, status TEXT, purpose TEXT, client_order_id TEXT, exchange_order_id TEXT, \
             reduce_only INTEGER, mode TEXT); \
             CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
             mark_price REAL, leverage REAL, margin REAL, sl_price REAL, tp_price REAL, peak_price REAL, \
             trough_price REAL, \
             initial_sl_price REAL, signal_score REAL, opened_at INTEGER, closed_at INTEGER, exit_price REAL, \
             exit_reason TEXT, realized_pnl REAL, fees REAL, status TEXT, mode TEXT, venue_unrealized REAL, \
             venue_ts INTEGER, partial_taken_at INTEGER); \
             CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
             exit_price REAL, pnl REAL, opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, \
             exit_reason TEXT, mode TEXT); \
             CREATE TABLE alert_logs(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, \
             message TEXT, channels TEXT, ok INTEGER, error TEXT); \
             CREATE TABLE settings_audit(id INTEGER PRIMARY KEY, ts INTEGER, user TEXT, group_name TEXT, \
             changes TEXT, ip TEXT); \
             CREATE TABLE ai_providers(id INTEGER PRIMARY KEY, name TEXT, protocol TEXT, base_url TEXT, \
             api_key_enc TEXT, model TEXT, temperature REAL, max_tokens INTEGER, reasoning_effort TEXT, \
             timeout_sec INTEGER, json_mode INTEGER, enabled INTEGER, priority INTEGER, role TEXT, \
             extra TEXT, created_at INTEGER, updated_at INTEGER); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, \
             available REAL, unrealized REAL, margin_used REAL, positions INTEGER); \
             CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, direction TEXT, \
             score REAL, ok INTEGER); \
             INSERT INTO orders VALUES(1,41,'BTCUSDT','SELL','MARKET',0.1,100,'FILLED','tp','cid-1','',1,'demo');",
        )
        .unwrap();
    let payload = json!({
        "mode": "demo",
        "fee_rate": 0.0005,
        "now": 42,
        "fill": {
            "client_order_id": "cid-1",
            "exchange_order_id": "",
            "symbol": "BTCUSDT",
            "side": "SELL",
            "qty": 0.1,
            "price": 100.0,
            "reduce_only": true,
            "reason": "tp",
        },
        "args": [{"client_order_id": "cid-1"}],
        "api_secret": "s3cret-value",
    });
    conn.execute(
        "INSERT INTO write_failures VALUES(1,30,'execution_demo_fill',?1,'write failed',0,0,0)",
        [serde_json::to_string(&payload).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO write_failures VALUES(2,31,'unknown_kind','{}','bad kind',0,0,0)",
        [],
    )
    .unwrap();
    drop(conn);
    Db::open(path.to_str().unwrap()).unwrap()
}

async fn request_json(app: Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, crate::test_support::response_json(response).await)
}

#[tokio::test]
async fn dead_letters_are_sanitized_and_replay_is_idempotent() {
    let path = std::env::temp_dir().join("nq-dead-letters.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    let (status, body) = request_json(
        app.clone(),
        "GET",
        "/api/v1/system/dead-letters?include_resolved=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let payload = &items.iter().find(|item| item["id"] == 1).expect("死信 #1")["payload"];
    assert_eq!(payload["api_secret"], "***", "载荷必须脱敏: {payload}");
    assert!(
        !body.to_string().contains("s3cret-value"),
        "明文密钥不能回显"
    );
    assert_eq!(body["summary"]["pending"], 2);
    assert_eq!(body["summary"]["by_kind"][0]["count"], 1);
    assert_eq!(body["summary"]["total"], 2, "历史累计失败数");
    assert_eq!(body["summary"]["resolved"], 0, "尚无已处理记录");
    assert_eq!(
        body["summary"]["history_by_kind"].as_array().unwrap().len(),
        2,
        "历史类型分布覆盖全部记录"
    );
    let errors = body["summary"]["error_breakdown"].as_array().unwrap();
    assert!(
        errors
            .iter()
            .any(|item| item["error"] == "write failed" && item["count"] == 1),
        "失败原因分布应包含原始错误: {errors:?}"
    );

    let (_, first) =
        request_json(app.clone(), "POST", "/api/v1/system/dead-letters/1/replay").await;
    assert_eq!(first["status"], "skipped", "{first}");
    let (_, second) =
        request_json(app.clone(), "POST", "/api/v1/system/dead-letters/1/replay").await;
    assert_eq!(
        second["status"], "resolved",
        "第二次必须返回已处理: {second}"
    );
    let (_, missing) = request_json(
        app.clone(),
        "POST",
        "/api/v1/system/dead-letters/999/replay",
    )
    .await;
    assert_eq!(missing["status"], "missing");

    let conn = db.lock();
    let orders: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(orders, 1, "幂等重放不得产生第二条业务记录");
    let resolved: i64 = conn
        .query_row("SELECT resolved FROM write_failures WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(resolved, 1);
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE category='db'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(events >= 1);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn replay_all_reports_each_status_and_ignore_marks_resolved() {
    let path = std::env::temp_dir().join("nq-dead-all.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    let (_, stats) = request_json(
        app.clone(),
        "POST",
        "/api/v1/system/dead-letters/replay-all",
    )
    .await;
    assert_eq!(stats["total"], 2);
    assert_eq!(stats["skipped"], 1, "{stats}");
    assert_eq!(stats["unsupported"], 1, "{stats}");
    let (_, ignored) =
        request_json(app.clone(), "POST", "/api/v1/system/dead-letters/2/ignore").await;
    assert_eq!(ignored["status"], "ignored");
    let (_, again) =
        request_json(app.clone(), "POST", "/api/v1/system/dead-letters/2/ignore").await;
    assert_eq!(again["status"], "ignored", "重复忽略仍标记为已处理");
    let conn = db.lock();
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM write_failures WHERE resolved=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    let _ = std::fs::remove_file(&path);
}

fn test_auth_valid_key() -> AuthState {
    let auth = test_auth();
    auth.security.lock().unwrap().master_key =
        b"MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDA=".to_vec();
    auth
}

async fn request_json_body(
    app: Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, crate::test_support::response_json(response).await)
}

async fn request_text(app: Router, uri: &str, token: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (status, crate::test_support::response_text(response).await)
}

#[tokio::test]
async fn write_health_shows_backlog_and_dead_letters() {
    let path = std::env::temp_dir().join("nq-write-health.db");
    let db = dead_fixture(&path);
    {
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO engine_state VALUES('write_total','20',0); \
                 INSERT INTO engine_state VALUES('write_slow_count','3',0); \
                 INSERT INTO engine_state VALUES('write_max_ms','50',0);",
        )
        .unwrap();
    }
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db, crate::now()));
    let (status, body) = request_json(app, "GET", "/api/v1/system/write-health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["queue"]["total"], 20);
    assert_eq!(body["queue"]["slow"], 3);
    assert_eq!(
        body["dead_letters"]["pending"], 2,
        "注入死信后积压可见: {body}"
    );
    assert!(body["verdict"].as_str().unwrap().contains("死信"));
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn archive_gzip_roundtrip_list_preview_and_traversal_guard() {
    let path = std::env::temp_dir().join("nq-archive.db");
    let db = dead_fixture(&path);
    let dir = std::env::temp_dir().join(format!("nq-archive-{}", crate::now_millis()));
    {
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO engine_events VALUES(1,100,'info','engine','旧一','{}'); \
                 INSERT INTO engine_events VALUES(2,200,'warn','risk','旧二','{}');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO engine_events VALUES(3,?1,'info','engine','新','{}')",
            [crate::now()],
        )
        .unwrap();
    }
    let (count, name) = archive_table(
        &db,
        "engine_events",
        "engine_events",
        crate::now() - 10,
        &dir,
    )
    .unwrap();
    assert_eq!(count, 2, "只归档过期行");
    assert!(name.starts_with("engine_events-") && name.ends_with(".jsonl.gz"));
    assert!(dir.join(&name).exists());
    let left: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM engine_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 1, "归档后原表减少");

    let state = SystemState::new(db, crate::now()).with_archives_dir(dir.clone());
    let app = Router::new().nest("/api/v1", routes()).with_state(state);
    let (status, list) = request_json(app.clone(), "GET", "/api/v1/system/archives").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["name"], name);

    let uri = format!("/api/v1/system/archives/{}?limit=1", name);
    let (status, preview) = request_json(app.clone(), "GET", &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["count"], 1);

    let (status, body) = request_json(
        app.clone(),
        "GET",
        "/api/v1/system/archives/%2E%2E%2Fsecret.jsonl.gz",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("不合法"));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn archive_deletes_only_the_rows_it_wrote() {
    let path = std::env::temp_dir().join("nq-archive-cap.db");
    let db = dead_fixture(&path);
    let dir = std::env::temp_dir().join(format!("nq-archive-cap-{}", crate::now_millis()));
    {
        let conn = db.lock();
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO engine_events(ts,level,category,message,payload) \
                         VALUES(?1,'info','engine','old','{}')",
                )
                .unwrap();
            for ts in 1..=5002i64 {
                stmt.execute([ts]).unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let (count, _) = archive_table(&db, "engine_events", "engine_events", 6000, &dir).unwrap();
    assert_eq!(count, 5000, "单次最多归档 5000 行");
    let (left, oldest): (i64, i64) = db
        .lock()
        .query_row("SELECT COUNT(*), MIN(ts) FROM engine_events", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(left, 2, "只删除实际写入归档的 5000 行");
    assert_eq!(oldest, 5001, "未归档的旧行必须保留");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn quiet_hours_and_cooldown_are_enforced() {
    assert!(in_quiet_hours("23:00-07:00", 23 * 60 + 30));
    assert!(in_quiet_hours("23:00-07:00", 2 * 60));
    assert!(!in_quiet_hours("23:00-07:00", 12 * 60));
    assert!(!in_quiet_hours("", 12 * 60));
    let mut last = std::collections::HashMap::new();
    assert!(alert_allowed(&mut last, "risk", 100, 120));
    assert!(
        !alert_allowed(&mut last, "risk", 101, 120),
        "冷却期内重复告警被拦截"
    );
    assert!(alert_allowed(&mut last, "risk", 221, 120));
}

/// 起一个只回 200 的本地 webhook，用来验证自动告警真的发出去了。
async fn fake_webhook() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0u8; 2048];
            let _ = socket.read(&mut buf).await;
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = "{}";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (port, hits)
}

fn alert_event() -> AlertEvent {
    AlertEvent {
        id: 1,
        ts: crate::now(),
        level: "warn".to_string(),
        category: "risk".to_string(),
        message: "回撤超限".to_string(),
    }
}

#[tokio::test]
async fn an_enabled_alert_is_pushed_to_the_webhook_and_written_to_the_log() {
    let (port, hits) = fake_webhook().await;
    let path = std::env::temp_dir().join("nq-auto-alert.db");
    let db = dead_fixture(&path);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({
                "alert_enabled": true,
                "alert_min_level": "warn",
                "alert_webhook_url": format!("http://127.0.0.1:{port}/hook"),
                "alert_cooldown_sec": 120
            })
            .to_string()],
        )
        .unwrap();
    let state = SystemState::new(db.clone(), crate::now());
    dispatch_alert(&state, &alert_event())
        .await
        .expect("推送应成功");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "启用后应真的发出一次 webhook"
    );
    let logged: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM alert_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(logged, 1, "推送结果应写入 alert_logs");

    // 冷却期内同类别不再推
    dispatch_alert(&state, &alert_event())
        .await
        .expect("冷却期静默跳过");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "冷却期内不重复推送"
    );
}

#[tokio::test]
async fn a_disabled_alert_never_leaves_the_process() {
    let (port, hits) = fake_webhook().await;
    let path = std::env::temp_dir().join("nq-auto-alert-off.db");
    let db = dead_fixture(&path);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({
                "alert_enabled": false,
                "alert_webhook_url": format!("http://127.0.0.1:{port}/hook")
            })
            .to_string()],
        )
        .unwrap();
    let state = SystemState::new(db.clone(), crate::now());
    dispatch_alert(&state, &alert_event())
        .await
        .expect("关闭时只是跳过，不该报错");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "总开关关闭时不应发出任何请求"
    );
    let logged: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM alert_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(logged, 0, "关闭时不写告警记录");
}

#[test]
fn digest_flushes_after_interval() {
    assert!(!digest_due(1_000, 1_000 + 59 * 60, 60), "未满间隔不发");
    assert!(digest_due(1_000, 1_000 + 60 * 60, 60), "满间隔该发");
    assert!(!digest_due(1_000, 1_000 + 60 * 60, 0), "0 分钟视为未启用");
}

#[test]
fn digest_cfg_reads_minutes() {
    let path = std::env::temp_dir().join("nq-digest-cfg.db");
    let db = dead_fixture(&path);
    {
        let conn = db.lock();
        let cfg = alert_cfg(&conn);
        assert!(!cfg.digest_enabled, "摘要默认关闭");
        assert_eq!(cfg.digest_minutes, 60, "摘要间隔缺省 60 分钟");
    }
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({"alert_digest_enabled": true, "alert_digest_minutes": 15}).to_string()],
        )
        .unwrap();
    {
        let conn = db.lock();
        let cfg = alert_cfg(&conn);
        assert!(cfg.digest_enabled);
        assert_eq!(cfg.digest_minutes, 15);
    }
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({"alert_digest_minutes": 100_000}).to_string()],
        )
        .unwrap();
    let clamped = {
        let conn = db.lock();
        alert_cfg(&conn).digest_minutes
    };
    assert_eq!(clamped, 1440, "超过上限应被夹到 1440");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn warn_is_buffered_when_digest_enabled() {
    let (port, hits) = fake_webhook().await;
    let path = std::env::temp_dir().join("nq-digest-buffer.db");
    let db = dead_fixture(&path);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({
                "alert_enabled": true,
                "alert_webhook_url": format!("http://127.0.0.1:{port}/hook"),
                "alert_digest_enabled": true,
                "alert_digest_minutes": 5
            })
            .to_string()],
        )
        .unwrap();
    let state = SystemState::new(db.clone(), crate::now());
    dispatch_alert(&state, &alert_event())
        .await
        .expect("缓冲不该报错");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "摘要模式下 warn 不应即时推送"
    );
    assert_eq!(
        state.alert_digest.lock().unwrap().len(),
        1,
        "warn 应进入摘要缓冲"
    );
    let logged: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM alert_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(logged, 0, "缓冲阶段不写 alert_logs");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn error_is_sent_immediately_when_digest_enabled() {
    let (port, hits) = fake_webhook().await;
    let path = std::env::temp_dir().join("nq-digest-error.db");
    let db = dead_fixture(&path);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({
                "alert_enabled": true,
                "alert_webhook_url": format!("http://127.0.0.1:{port}/hook"),
                "alert_digest_enabled": true,
                "alert_digest_minutes": 60
            })
            .to_string()],
        )
        .unwrap();
    let state = SystemState::new(db.clone(), crate::now());
    let event = AlertEvent {
        id: 2,
        ts: crate::now(),
        level: "error".to_string(),
        category: "risk".to_string(),
        message: "账户异常".to_string(),
    };
    dispatch_alert(&state, &event)
        .await
        .expect("error 应即时推送");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "摘要模式下 error 仍然即时推送"
    );
    assert!(state.alert_digest.lock().unwrap().is_empty());
    let logged: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM alert_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(logged, 1, "即时推送应写 alert_logs");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn digest_flush_sends_and_logs() {
    let (port, hits) = fake_webhook().await;
    let path = std::env::temp_dir().join("nq-digest-flush.db");
    let db = dead_fixture(&path);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings VALUES('system',?1,0)",
            [json!({
                "alert_enabled": true,
                "alert_webhook_url": format!("http://127.0.0.1:{port}/hook"),
                "alert_digest_enabled": true,
                "alert_digest_minutes": 5
            })
            .to_string()],
        )
        .unwrap();
    let state = SystemState::new(db.clone(), crate::now());
    state.alert_digest.lock().unwrap().push(AlertEvent {
        id: 9,
        ts: crate::now() - 6 * 60,
        level: "warn".to_string(),
        category: "risk".to_string(),
        message: "回撤超限".to_string(),
    });
    flush_digest(&state).await.expect("摘要应推送成功");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "到点应发出一次合并推送"
    );
    assert!(
        state.alert_digest.lock().unwrap().is_empty(),
        "推送后缓冲应清空"
    );
    let (category, message): (String, String) = db
        .lock()
        .query_row(
            "SELECT category, message FROM alert_logs ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(category, "digest");
    assert!(message.contains("warn 摘要 1 条"), "摘要标题应含条数");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_minimum_level_decides_what_gets_pushed() {
    assert!(level_at_least("error", "warn"));
    assert!(level_at_least("warn", "warn"));
    assert!(!level_at_least("info", "warn"));
    assert!(!level_at_least("weird", "warn"));
    assert!(level_at_least("info", "info"));
}

#[tokio::test]
async fn alert_test_without_channels_is_400_and_logs_are_readable() {
    let path = std::env::temp_dir().join("nq-alerts.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    let (status, body) =
        request_json(app.clone(), "POST", "/api/v1/system/alerts/test?level=warn").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("未配置"));
    db.lock()
        .execute(
            "INSERT INTO alert_logs VALUES(1,100,'warn','test','测试告警','webhook',1,'')",
            [],
        )
        .unwrap();
    let (status, logs) = request_json(app, "GET", "/api/v1/system/alerts/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(logs["items"][0]["channels"], "webhook");
    assert_eq!(logs["items"][0]["ok"], true);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn exec_endpoint_accepts_tcp_or_unix_socket() {
    assert_eq!(
        exec_endpoint_from(Some("127.0.0.1:9101".into()), Some("/tmp/x.sock".into())).as_deref(),
        Some("tcp:127.0.0.1:9101"),
        "TCP 优先"
    );
    assert_eq!(
        exec_endpoint_from(None, Some(" /run/nanoquant/exec.sock ".into())).as_deref(),
        Some("unix:/run/nanoquant/exec.sock"),
        "Linux 生产用 UDS 也必须被识别"
    );
    assert_eq!(exec_endpoint_from(Some("  ".into()), Some("".into())), None);
}

#[cfg(unix)]
#[test]
fn unix_socket_endpoint_is_probed() {
    let dir = std::env::temp_dir().join(format!("nq-exec-{}", crate::now_millis()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("exec.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert!(endpoint_reachable(&format!("unix:{}", path.display())));
    drop(listener);
    assert!(!endpoint_reachable("unix:/nonexistent/nq-exec.sock"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exec_core_status_self_test_and_reset() {
    let path = std::env::temp_dir().join("nq-exec-core.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    let (status, body) = request_json(app.clone(), "GET", "/api/v1/system/exec-core").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("trading_mode").is_some());
    assert!(body.get("counts").is_some());
    assert!(body.get("order_ledger").is_some());
    assert_eq!(body["connected"], json!(false));
    assert_eq!(body["configured"], json!(false));
    assert!(
        body["segments"].is_null(),
        "未连接时七段指标为 null: {body}"
    );
    let (_, tested) = request_json(app.clone(), "POST", "/api/v1/system/exec-core/self-test").await;
    assert!(
        tested.get("detail").is_some(),
        "自检必须给出逐项结论: {tested}"
    );
    // 默认执行内核为必选组件：未连接就是故障，不能再算通过
    assert_eq!(tested["ok"], json!(false), "未连接时自检必须失败: {tested}");
    assert_eq!(tested["outcome"], json!("error"));
    assert_eq!(tested["configured"], json!(false));
    let (_, after) = request_json(app.clone(), "GET", "/api/v1/system/exec-core").await;
    assert_eq!(
        after["counts"]["errors"],
        json!(1),
        "未连接的自检应计入失败: {after}"
    );
    let (_, reset) = request_json(app.clone(), "POST", "/api/v1/system/exec-core/reset").await;
    assert_eq!(reset["counts"]["checks"], 0);
    assert_eq!(reset["counts"]["errors"], 0);
    assert_eq!(reset["core_reset"], json!(false), "未连接时无内核可清零");
    let events: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE category='exec'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(events >= 1, "reset 必须写审计");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn the_diagnostics_heartbeat_follows_the_scan_interval() {
    let path = std::env::temp_dir().join("nq-diag-heartbeat.db");
    let db = dead_fixture(&path);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key, value, updated_at) VALUES('engine', ?1, 0)",
            [json!({"enabled": true, "cycle_interval_sec": 600}).to_string()],
        )
        .unwrap();
        conn.execute(
                "INSERT OR REPLACE INTO engine_state(key, value, updated_at) VALUES('enabled', 'true', 0)",
                [],
            )
            .unwrap();
        conn.execute(
                "INSERT OR REPLACE INTO engine_state(key, value, updated_at) VALUES('last_cycle_ts', ?1, 0)",
                [(crate::now() - 300).to_string()],
            )
            .unwrap();
    }
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    let (status, body) = request_json(app, "GET", "/api/v1/system/diagnostics").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let heartbeat = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "引擎心跳")
        .expect("诊断必须有引擎心跳项")
        .clone();
    assert_eq!(
        heartbeat["ok"],
        json!(true),
        "间歇期不该报心跳超时: {heartbeat}"
    );
    let detail = heartbeat["detail"].as_str().unwrap();
    assert!(detail.contains("判活阈值"), "{detail}");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn the_logs_endpoint_refuses_to_read_outside_the_log_directory() {
    let path = std::env::temp_dir().join("nq-logs-guard.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()));
    // 日志目录之外的文件一律拒绝：不然这个接口就是任意文件读取，
    // 拿到管理员口令的人能读 .master_key 和交易所密钥。
    for uri in [
        "/api/v1/system/logs?path=%2Fetc%2Fpasswd",
        "/api/v1/system/logs?path=..%2F..%2Fetc%2Fpasswd",
    ] {
        let (status, body) = request_json(app.clone(), "GET", uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} 不该被放行: {body}");
    }
    // 默认路径（服务自己的日志文件）不受影响。
    let (status, _) = request_json(app, "GET", "/api/v1/system/logs?lines=10").await;
    assert_eq!(status, StatusCode::OK);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn exec_stats_never_report_a_placeholder_as_a_measurement() {
    let mut stats = ExecStats::default();
    // 没有实测样本时必须是 null：前端据此显示「—」，不能显示 0ms
    let view = stats.latency_view();
    assert!(view["last"].is_null(), "无样本时 last 必须是 null: {view}");
    assert!(view["p50"].is_null());
    assert!(view["p95"].is_null());
    assert!(view["p99"].is_null());
    assert_eq!(view["samples"], 0);

    stats.observe_latency(Some(1.0));
    stats.observe_latency(Some(2.0));
    stats.observe_latency(Some(3.0));
    let view = stats.latency_view();
    assert_eq!(view["last"], json!(3.0), "最近一次是最后记的样本");
    assert_eq!(view["p50"], json!(2.0));
    assert_eq!(view["p95"], json!(3.0));
    assert_eq!(view["p99"], json!(3.0));
    assert_eq!(view["samples"], 3);

    // 样本上限：不能无限涨
    for _ in 0..(EXEC_LATENCY_SAMPLES + 10) {
        stats.observe_latency(Some(1.0));
    }
    assert_eq!(stats.latencies_ms.len(), EXEC_LATENCY_SAMPLES);

    // 计数语义：真失败记 errors，连通但没 Secret 记 skipped，其余记 ok
    let mut stats = ExecStats::default();
    stats.record_check(ExecCheck::Error);
    assert_eq!(stats.checks, 1);
    assert_eq!(stats.errors, 1);
    stats.record_check(ExecCheck::Skipped);
    assert_eq!(stats.skipped, 1, "连通但没配 Secret 记 skipped");
    stats.record_check(ExecCheck::Ok);
    assert_eq!(stats.ok, 1);
}

#[tokio::test]
async fn exchange_credentials_are_masked_and_deletable() {
    let path = std::env::temp_dir().join("nq-credentials.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()).with_auth(test_auth_valid_key()));
    let api_key = "a".repeat(64);
    let api_secret = "b".repeat(64);
    let masked = format!("{}******{}", &api_key[..4], &api_key[60..]);
    let (status, saved) = request_json_body(
        app.clone(),
        "POST",
        "/api/v1/settings/credentials/exchange",
        json!({"env": "demo", "api_key": &api_key, "api_secret": &api_secret}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["env"], "demo");
    let (status, view) =
        request_json(app.clone(), "GET", "/api/v1/settings/credentials/exchange").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["demo"]["configured"], true);
    assert_eq!(view["demo"]["api_key_masked"], masked);
    assert!(!view.to_string().contains(&api_key));
    assert!(!view.to_string().contains(&api_secret));
    let stored: String = db
        .lock()
        .query_row(
            "SELECT value FROM app_settings WHERE key='data'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored.contains(&api_key));
    assert!(!stored.contains(&api_secret));
    let (status, cleared) = request_json(
        app.clone(),
        "DELETE",
        "/api/v1/settings/credentials/exchange?env=demo",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["env"], "demo");
    let (_, view) = request_json(app, "GET", "/api/v1/settings/credentials/exchange").await;
    assert_eq!(view["demo"]["configured"], false);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn exchange_credentials_reject_key_with_leading_dot() {
    let path = std::env::temp_dir().join("nq-credentials-dot.db");
    let db = dead_fixture(&path);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db.clone(), crate::now()).with_auth(test_auth_valid_key()));
    let bad_key = format!(".{}", "a".repeat(64));
    let (status, body) = request_json_body(
        app.clone(),
        "POST",
        "/api/v1/settings/credentials/exchange",
        json!({"env": "demo", "api_key": bad_key, "api_secret": "b".repeat(64)}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("64 位字母数字"),
        "错误信息要说明 Key 格式: {body}"
    );
    let (_, view) = request_json(app, "GET", "/api/v1/settings/credentials/exchange").await;
    assert_eq!(view["demo"]["configured"], false, "坏 Key 不能写入");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn diagnostics_has_ten_timed_checks_and_isolates_credential_failure() {
    let path = std::env::temp_dir().join("nq-diagnostics-nine.db");
    let db = dead_fixture(&path);
    db.lock()
            .execute_batch(
                "DELETE FROM write_failures; \
                 INSERT INTO app_settings VALUES('data','{\"demo_api_key_enc\":\"invalid-token\"}',0);",
            )
            .unwrap();
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db, crate::now()).with_auth(test_auth_valid_key()));
    let (status, body) = request_json(app, "GET", "/api/v1/system/diagnostics").await;
    assert_eq!(status, StatusCode::OK);
    let checks = body["checks"].as_array().unwrap();
    assert!(checks.len() >= 9, "诊断项必须 ≥9: {}", checks.len());
    for check in checks {
        assert!(check["latency_ms"].is_number(), "每项都要有耗时: {check}");
    }
    let failed = checks
        .iter()
        .filter(|check| check["ok"] != true)
        .collect::<Vec<_>>();
    assert!(!failed.is_empty(), "凭证故障必须被诊断出来: {failed:?}");
    let credential = failed
        .iter()
        .find(|check| check["name"] == "交易凭证")
        .unwrap_or_else(|| panic!("缺少交易凭证失败项: {failed:?}"));
    assert!(credential["detail"].as_str().unwrap().contains("无法解密"));
    // 未连接执行内核是默认必选组件的故障，会同时让「交易通道」失败；
    // 除此之外不应有别的检查被凭证故障牵连。
    for check in &failed {
        let name = check["name"].as_str().unwrap_or("");
        assert!(
            ["交易凭证", "交易通道", "执行内核"].contains(&name),
            "凭证故障不应影响 {name}: {check}"
        );
    }
    let find = |name: &str| {
        checks
            .iter()
            .find(|check| check["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("缺少诊断项 {name}"))
    };
    assert_eq!(
        find("执行内核")["ok"],
        false,
        "默认执行内核未连接必须算异常"
    );
    assert!(
        !find("存储")["detail"]
            .as_str()
            .unwrap_or("")
            .contains("0 字节"),
        "剩余空间要显示真实值"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn metrics_hide_account_fields_without_token() {
    let path = std::env::temp_dir().join("nq-metrics-secret.db");
    let db = dead_fixture(&path);
    {
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO equity_points VALUES(1,100,'demo',12345,1000,0,0,1); \
                 INSERT INTO signals VALUES(1,100,'BTCUSDT','long',0.8,1); \
                 INSERT INTO positions(symbol,side,qty,entry_price,mark_price,status,mode) \
                 VALUES('BTCUSDT','long',1,100,100,'open','demo');",
        )
        .unwrap();
    }
    let auth = test_auth();
    let token = auth::issue_token("admin", 12, 1, b"master-key", "salt", crate::now()).0;
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db, crate::now()).with_auth(auth));
    let (status, public) = request_text(app.clone(), "/api/v1/metrics", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(public.contains("nanoquant_up 1"));
    assert!(!public.contains("nanoquant_account_equity_usdt"));
    assert!(!public.contains("12345"));
    let (status, authorized) = request_text(app, "/api/v1/metrics", Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(authorized.contains("nanoquant_account_equity_usdt 12345"));
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn info_exposes_runtime_facts_for_the_ops_page() {
    let path = std::env::temp_dir().join("nq-system-info-facts.db");
    let started = crate::now() - 600;
    let state = SystemState::new(fixture(&path), started);
    let app = Router::new().nest("/api/v1", routes()).with_state(state);
    let response = app
        .oneshot(
            Request::get("/api/v1/system/info")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    assert_eq!(
        body["started_at"].as_i64(),
        Some(started),
        "启动时间要给前端真实秒数，不能是空占位符"
    );
    assert!(
        body["uptime_sec"].as_i64().unwrap_or(0) >= 600,
        "运行时长按秒给出，前端不再自己猜字段名"
    );
    assert!(
        body["platform"].as_str().unwrap_or_default().contains('/'),
        "平台要给出 OS/架构"
    );
    assert!(
        body["paths"]["data"]
            .as_str()
            .unwrap_or_default()
            .ends_with("data"),
        "数据目录要可定位，省得运维再去服务器上找"
    );
}
#[tokio::test]
async fn diagnostics_flags_the_last_engine_error() {
    let path = std::env::temp_dir().join("nq-diagnostics-last-error.db");
    let db = fixture(&path);
    db.lock()
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             INSERT OR REPLACE INTO engine_state(key,value,updated_at) \
             VALUES('last_error','引擎循环异常: 全部标的行情不可用',0);",
        )
        .unwrap();
    let state = SystemState::new(db, crate::now());
    let app = Router::new().nest("/api/v1", routes()).with_state(state);
    let response = app
        .oneshot(
            Request::get("/api/v1/system/diagnostics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    let check = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "引擎最近一轮")
        .expect("缺少「引擎最近一轮」检查项");
    assert_eq!(
        check["ok"], false,
        "引擎上一轮报错时，这项必须判失败，不能仍然显示「全部正常」"
    );
    assert!(
        check["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("行情不可用"),
        "检查项要带上真实错误原因"
    );
}

#[tokio::test]
async fn diagnostics_flags_ai_failure_rate_and_latency() {
    let path = std::env::temp_dir().join("nq-diagnostics-ai-calls.db");
    let db = dead_fixture(&path);
    {
        let conn = db.lock();
        let now = crate::now();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, purpose TEXT, ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL, error TEXT, raw_text TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO app_settings VALUES('ai','{\"enabled\":true}',0) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ai_providers(id,name,protocol,base_url,api_key_enc,model,temperature,max_tokens,reasoning_effort,timeout_sec,json_mode,enabled,priority,role,extra,created_at,updated_at) \
             VALUES(1,'wb','openai_chat','https://api.example.com/v1','','m',0.2,3000,'auto',45,1,1,1,'primary','{}',0,0) \
             ON CONFLICT(id) DO UPDATE SET enabled=1",
            [],
        )
        .unwrap();
        for index in 0..25_i64 {
            conn.execute(
                "INSERT INTO ai_call_logs(ts,provider,model,purpose,ok,latency_ms,error) VALUES(?1,'wb','m','engine_review',?2,?3,?4)",
                (
                    now - 60 - index,
                    i64::from(index >= 2),
                    if index < 2 { 100 } else { 30_000 },
                    if index < 2 { "AI 复核超时" } else { "" },
                ),
            )
            .unwrap();
        }
    }
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(SystemState::new(db, crate::now()).with_auth(test_auth_valid_key()));
    let (status, body) = request_json(app, "GET", "/api/v1/system/diagnostics").await;
    assert_eq!(status, StatusCode::OK);
    let check = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "AI 调用")
        .expect("缺少 AI 调用检查项");
    assert_eq!(check["ok"], false, "AI 失败率/延迟异常必须被诊断出来");
    let detail = check["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("失败"), "detail 要带失败统计: {detail}");
    let _ = std::fs::remove_file(&path);
}
