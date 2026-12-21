use super::*;
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

#[test]
fn model_status_thresholds_expose_only_confidence_and_coverage() {
    let thresholds = thresholds_json();
    let object = thresholds.as_object().expect("thresholds 必须是对象");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["min_analysis_coverage", "min_confidence"],
        "伪边际门槛 min_edge_bps 必须从生效阈值里消失: {thresholds}"
    );
}

#[tokio::test]
async fn strategies_endpoint_exposes_catalog_and_neural_features() {
    let path = std::env::temp_dir().join("nq-strategies-catalog.db");
    let db = seed(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/strategies")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    assert_eq!(body["available"], true, "{body}");
    assert_eq!(body["counts"]["total"], 8);
    assert_eq!(body["counts"]["enabled"], 8);
    assert_eq!(body["counts"]["archived"], 15);
    let strategies = body["strategies"]
        .as_array()
        .expect("strategies 必须是数组");
    assert_eq!(strategies.len(), 8);
    assert!(strategies.iter().any(|item| item["code"] == "BBRSI"));
    assert!(strategies
        .iter()
        .all(|item| item["effective_weight"].as_f64().is_some()));
    assert_eq!(body["thresholds"]["min_confidence"], 0.12);
    assert_eq!(body["thresholds"]["min_analysis_coverage"], 0.1);
    assert_eq!(body["thresholds"]["ai_veto_penalty_min_confidence"], 0.18);
    assert_eq!(body["neural"]["available"], true, "{body}");
    assert_eq!(body["neural"]["feature_count"], 59);
    assert_eq!(body["neural"]["features"].as_array().unwrap().len(), 59);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cached_value_reuses_within_ttl_and_recomputes_for_zero_ttl() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let key = format!("nq-test-cache:{}", std::process::id());
    let first = cached_value(key.clone(), 60, || {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        json!(1)
    });
    let second = cached_value(key.clone(), 60, || {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        json!(2)
    });
    assert_eq!(first, json!(1));
    assert_eq!(second, json!(1), "TTL 内必须复用第一次结果");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    let third = cached_value(key, 0, || {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        json!(3)
    });
    assert_eq!(third, json!(3), "TTL=0 必须重新计算");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn account_view_prefers_fresh_live_wallet() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let now = crate::now();
    conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT); \
             CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, mark_price REAL, margin REAL, venue_unrealized REAL, venue_ts INTEGER, \
             status TEXT, mode TEXT); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, available REAL); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
        )
        .unwrap();
    conn.execute(
            "INSERT INTO engine_state VALUES('account.live',?1)",
            [json!({"ts": now, "equity": 102.0, "wallet": 100.0, "available": 90.0, "unrealized": 2.0}).to_string()],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO engine_state VALUES('snapshot.live',?1)",
        [
            json!({"account": {"equity": 105.0, "wallet": 95.0, "available_balance": 85.0}})
                .to_string(),
        ],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,margin,venue_unrealized,venue_ts,status,mode) \
             VALUES('BTCUSDT','long',1,100,102,20,2.0,?1,'open','live')",
            [now],
        )
        .unwrap();
    let view = account_view(&conn, "live");
    assert_eq!(view["source"], "live");
    assert_eq!(view["wallet"], json!(100.0));
    assert_eq!(view["available"], json!(90.0));
    assert_eq!(view["unrealized"], json!(2.0));
    assert_eq!(view["equity"], json!(102.0));
    assert_eq!(view["margin_used"], json!(20.0));
    assert_eq!(view["positions"], json!(1));
}

#[test]
fn account_view_prefers_live_account_snapshot_over_position_marks() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let now = crate::now();
    conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT); \
             CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, mark_price REAL, margin REAL, venue_unrealized REAL, venue_ts INTEGER, \
             status TEXT, mode TEXT); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, available REAL); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
        )
        .unwrap();
    conn.execute(
        "INSERT INTO engine_state VALUES('account.live',?1)",
        [json!({
            "ts": now,
            "equity": 110.0,
            "wallet": 100.0,
            "available": 90.0,
            "unrealized": 10.0
        })
        .to_string()],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,margin,venue_unrealized,venue_ts,status,mode) \
             VALUES('BTCUSDT','long',1,100,102,20,2.0,?1,'open','live')",
            [now],
        )
        .unwrap();
    let view = account_view(&conn, "live");
    assert_eq!(view["source"], "live");
    assert_eq!(view["equity"], json!(110.0), "权益必须直接取交易所账户快照");
    assert_eq!(view["wallet"], json!(100.0));
    assert_eq!(view["unrealized"], json!(10.0));
    assert_eq!(view["stale"], json!(false));
}

#[test]
fn account_view_marks_stale_snapshot_instead_of_pretending_it_is_live() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT); \
             CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, mark_price REAL, margin REAL, venue_unrealized REAL, venue_ts INTEGER, \
             status TEXT, mode TEXT); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, available REAL); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
        )
        .unwrap();
    conn.execute(
        "INSERT INTO engine_state VALUES('snapshot.live',?1)",
        [json!({
            "account": {"equity": 105.0, "wallet": 95.0, "available_balance": 85.0}
        })
        .to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO engine_state VALUES('account.live.error',?1)",
        [json!({"ts": 1, "error": "HTTP 401"}).to_string()],
    )
    .unwrap();
    let view = account_view(&conn, "live");
    assert_eq!(view["source"], "snapshot");
    assert_eq!(view["equity"], json!(105.0));
    assert_eq!(view["wallet"], json!(95.0));
    assert_eq!(view["unrealized"], json!(10.0));
    assert_eq!(view["stale"], json!(true), "快照必须明确标记为陈旧");
    assert_eq!(
        view["error"],
        json!("实时账户快照不可用: HTTP 401"),
        "回退到旧快照时必须展示真实的刷新失败原因"
    );
}

#[tokio::test]
async fn stats_and_status_share_the_same_trade_window() {
    let path = std::env::temp_dir().join("nq-stats-window.db");
    let db = seed(&path);
    {
        let conn = db.lock();
        for index in 0..60 {
            conn.execute(
                "INSERT INTO trades(symbol,pnl,closed_at,exit_reason,mode) \
                     VALUES('BTCUSDT',?1,?2,'manual','demo')",
                (if index % 2 == 0 { 1.0 } else { -1.0 }, index),
            )
            .unwrap();
        }
    }

    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (_, stats) = get(app.clone(), "/api/v1/engine/stats").await;
    let (_, status) = get(app, "/api/v1/engine/status").await;
    assert_eq!(stats["trades"], json!(60), "{stats}");
    assert_eq!(
        stats["trades"], status["stats"]["trades"],
        "概览与统计页必须使用同一个成交窗口: stats={stats} status={status}"
    );
    assert_eq!(stats["trades_window"], json!(200), "{stats}");
    let _ = std::fs::remove_file(&path);
}

async fn post(app: Router, uri: &str, payload: &str) -> (StatusCode, Value) {
    crate::test_support::request_json(
        app,
        axum::http::Method::POST,
        uri,
        Some(payload.to_string()),
    )
    .await
}

#[test]
fn order_rtt_stats_reports_percentiles() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orders(ts INTEGER, mode TEXT, purpose TEXT, latency_ms INTEGER); \
             INSERT INTO orders VALUES(1,'live','entry',100); \
             INSERT INTO orders VALUES(2,'live','entry',200); \
             INSERT INTO orders VALUES(3,'live','entry',300); \
             INSERT INTO orders VALUES(4,'live','entry',400); \
             INSERT INTO orders VALUES(5,'live','entry',500); \
             INSERT INTO orders VALUES(6,'live','close',9999); \
             INSERT INTO orders VALUES(7,'demo','entry',9999);",
    )
    .unwrap();
    let value = order_rtt_stats(&conn, "live");
    assert_eq!(value["samples"], 5);
    assert_eq!(value["p50"], 300.0);
    assert_eq!(value["p95"], 500.0);
    assert_eq!(value["p99"], 500.0);
    assert_eq!(value["max"], 500.0);
    assert_eq!(
        order_rtt_stats(&conn, "missing")["samples"],
        0,
        "无样本时不能凭空造延迟"
    );
}

#[tokio::test]
async fn execution_without_kernel_returns_nulls_instead_of_zeroes() {
    let path = std::env::temp_dir().join("nq-execution.db");
    let db = seed(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/execution")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: Value = crate::test_support::response_json(response).await;
    assert_eq!(body["count"], 0);
    assert!(
        body["latency_ms"]["p50"].is_null(),
        "没有内核样本时不能用 0 冒充: {body}"
    );
    assert!(body["latency_ms"]["p95"].is_null());
    assert!(body["latency_ms"]["p99"].is_null());
    assert!(body["latency_ms"]["max"].is_null());
    assert!(body["segments"].is_null());
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]

async fn live_switch_requires_confirm_and_persists_both_stores() {
    let path = std::env::temp_dir().join("nq-engine.db");
    let db = seed(&path);
    let app = || {
        Router::new()
            .nest("/api/v1", routes())
            .with_state(db.clone())
    };

    let (status, body) = post(app(), "/api/v1/engine/control", r#"{"mode":"live"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "缺确认短语应拒绝: {body}");

    let (status, body) = post(
        app(),
        "/api/v1/engine/control",
        r#"{"mode":"live","confirm":"LIVE","enabled":true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"]["enabled"], true);
    assert_eq!(body["status"]["mode"], "live");

    let persisted = db.setting("engine").unwrap().unwrap();
    assert_eq!(persisted["mode"], "live", "engine 配置组应同步更新");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn status_returns_a_success_payload_for_the_current_mode() {
    let path = std::env::temp_dir().join("nq-status.db");
    let db = seed(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.is_object());
    assert_eq!(body["enabled"], false);
    assert!(
        body.get("last_cycle_ts").is_some(),
        "状态里要能看到周期心跳: {body}"
    );
    // 总览页直接读这份状态：权益、持仓、统计缺一个就会显示 0 或空表。
    assert!(
        body["account"]["equity"].as_f64().unwrap_or(0.0) > 0.0,
        "账户权益不能是 0: {body}"
    );
    assert!(body["account"]["wallet"].is_number(), "{body}");
    assert!(body["account"]["available"].is_number(), "{body}");
    assert!(body["positions"].is_array(), "{body}");
    let position_unrealized: f64 = body["positions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|position| position["unrealized"].as_f64().unwrap_or(0.0))
        .sum();
    let position_margin: f64 = body["positions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|position| position["margin"].as_f64().unwrap_or(0.0))
        .sum();
    assert!(
        (position_unrealized - body["account"]["unrealized"].as_f64().unwrap_or(0.0)).abs() < 1e-6,
        "账户浮盈必须等于持仓浮盈之和: {body}"
    );
    assert!(
        (position_margin - body["account"]["margin_used"].as_f64().unwrap_or(0.0)).abs() < 1e-6,
        "账户占用保证金必须等于持仓保证金之和: {body}"
    );
    assert!(body["stats"]["trades"].is_number(), "{body}");
    assert!(body["stats"]["win_rate"].is_number(), "{body}");
}

#[tokio::test]

async fn engine_stats_cover_only_the_current_mode() {
    let path = std::env::temp_dir().join("nq-stats.db");
    let db = seed(&path);
    db.lock()
            .execute_batch(
                "INSERT INTO trades(symbol,pnl,hold_seconds,exit_reason,mode,closed_at) VALUES \
             ('BTCUSDT',10,100,'tp','demo',300), \
             ('ETHUSDT',-4,50,'sl','demo',200), \
             ('BTCUSDT',90,80,'tp','live',400); \
             INSERT OR REPLACE INTO engine_state VALUES \
             ('cycle_phases.demo','[{\"cycle\":10.0,\"snapshot\":5.0},{\"cycle\":30.0,\"snapshot\":7.0}]',0);",
            )
            .unwrap();
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = crate::test_support::response_json(response).await;
    assert_eq!(body["trades"], 2);
    assert_eq!(body["wins"], 1);
    assert_eq!(body["losses"], 1);
    assert_eq!(body["win_rate"], 50.0);
    assert_eq!(body["pnl"], 6.0);
    assert_eq!(body["profit_factor"], 2.5);
    for key in ["sharpe", "sortino", "calmar"] {
        assert!(
            body[key].is_number(),
            "统计必须带风险调整指标 {key}: {body}"
        );
    }
    assert_eq!(body["by_symbol"]["BTCUSDT"]["n"], 1);
    assert_eq!(body["engine"]["mode"], "demo");
    assert_eq!(body["cycle_phases"]["cycle"]["samples"], 2);
    assert_eq!(body["cycle_phases"]["cycle"]["p95_ms"], 30.0);
    assert_eq!(body["cycle_phases"]["snapshot"]["max_ms"], 7.0);
    let _ = std::fs::remove_file(&path);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn stale_venue_snapshot_falls_back_to_estimate_and_skips_closed() {
    let path = std::env::temp_dir().join("nq-positions.db");
    let db = seed(&path);
    let conn = db.lock();
    // 多头：标记价 110、开仓价 100、数量 2 → 估算浮盈 20；快照时间戳为 0，应视为过期。
    conn.execute(
        "INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,leverage,margin,\
             sl_price,tp_price,opened_at,status,mode,venue_unrealized,venue_ts,partial_taken_at) \
             VALUES(1,'BTCUSDT','long',2,100,110,10,20,90,130,200,'open','demo',999,0,0)",
        [],
    )
    .unwrap();
    // 已平仓，默认列表不应出现。
    conn.execute(
        "INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,leverage,margin,\
             sl_price,tp_price,opened_at,status,mode,venue_unrealized,venue_ts,partial_taken_at) \
             VALUES(2,'ETHUSDT','short',1,100,100,10,10,0,0,100,'closed','demo',0,0,0)",
        [],
    )
    .unwrap();
    drop(conn);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/positions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "已平仓位不应出现");
    assert_eq!(
        items[0]["unrealized_source"], "estimated",
        "过期快照应回退估算"
    );
    assert_eq!(items[0]["unrealized"], 20.0);
    assert_eq!(items[0]["roi_pct"], 100.0);
    // 10 倍杠杆多头强平价 ≈ 100 * (1 - 0.1 + 0.005) = 90.5
    assert_eq!(items[0]["liquidation_price"], 90.5);
    let _ = std::fs::remove_file(&path);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn orders_only_list_entries_scoped_to_current_mode_newest_first() {
    let path = std::env::temp_dir().join("nq-orders.db");
    let db = seed(&path);
    let conn = db.lock();
    conn.execute(
            "INSERT INTO orders VALUES(1,100,'BTCUSDT','BUY','MARKET',1,100,'FILLED','entry','c1','e1',0,'demo')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO orders VALUES(2,300,'BTCUSDT','SELL','MARKET',1,110,'FILLED','entry','c2','e2',1,'demo')",
            [],
        )
        .unwrap();
    // 实盘单，当前模式是 demo，不应混入。
    conn.execute(
            "INSERT INTO orders VALUES(3,400,'ETHUSDT','BUY','LIMIT',1,90,'NEW','entry','c3','e3',0,'live')",
            [],
        )
        .unwrap();
    // 保护单不属于开仓流水，同样不应出现。
    conn.execute(
            "INSERT INTO orders VALUES(4,200,'BTCUSDT','SELL','MARKET',1,95,'NEW','stop_loss','c4','e4',1,'demo')",
            [],
        )
        .unwrap();
    drop(conn);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/orders")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "实盘订单与保护单不应出现在开仓流水");
    assert_eq!(items[0]["ts"], 300, "应按时间倒序");
    assert_eq!(items[0]["reduce_only"], true);
    assert_eq!(body["source"], "local");
    let _ = std::fs::remove_file(&path);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn decisions_join_orders_positions_and_trades_by_decision_id() {
    let path = std::env::temp_dir().join("nq-decisions.db");
    let db = seed(&path);
    let conn = db.lock();
    conn.execute_batch(
            "ALTER TABLE orders ADD COLUMN decision_id TEXT; \
             ALTER TABLE positions ADD COLUMN decision_id TEXT; \
             ALTER TABLE trades ADD COLUMN decision_id TEXT; \
             INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,\
             exchange_order_id,reduce_only,mode,decision_id) \
             VALUES(100,'BTCUSDT','BUY','MARKET',1,100,'FILLED','entry','demo-entry-1-BTCUSDT','e1',0,'demo','demo:BTCUSDT:1:long'); \
             INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,\
             exchange_order_id,reduce_only,mode,decision_id) \
             VALUES(100,'BTCUSDT','BUY','LIMIT',1,100,'FILLED','entry','demo-entry-1-BTCUSDT-s1','e2',0,'demo','demo:BTCUSDT:1:long'); \
             INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,\
             exchange_order_id,reduce_only,mode,decision_id) \
             VALUES(90,'ETHUSDT','SELL','MARKET',1,200,'FILLED','entry','demo-entry-0-ETHUSDT','e3',0,'demo',NULL); \
             INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,leverage,margin,\
             sl_price,tp_price,opened_at,status,mode,venue_unrealized,venue_ts,partial_taken_at,decision_id) \
             VALUES(1,'BTCUSDT','long',2,100,100,10,10,0,0,1,'closed','demo',0,0,0,'demo:BTCUSDT:1:long'); \
             INSERT INTO trades(symbol,side,qty,entry_price,exit_price,pnl,mode,closed_at,decision_id) \
             VALUES('BTCUSDT','long',2,100,110,20,'demo',200,'demo:BTCUSDT:1:long');",
        )
        .unwrap();
    drop(conn);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/decisions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    assert_eq!(
        body["count"], 1,
        "没有 decision_id 的旧订单不进入读模型: {body}"
    );
    let item = &body["items"][0];
    assert_eq!(item["decision_id"], "demo:BTCUSDT:1:long");
    assert_eq!(item["order"]["orders"], 2, "拆单要聚合到同一个决策");
    assert_eq!(item["order"]["qty"], 2.0);
    assert_eq!(item["position"]["id"], 1);
    assert_eq!(item["trade"]["pnl"], 20.0);
    let _ = std::fs::remove_file(&path);
}

fn ledger(path: &std::path::Path) -> Db {
    let db = seed(path);
    let conn = db.lock();
    conn.execute_batch(
            "CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, direction TEXT, score REAL, \
             features TEXT, ai_action TEXT, ai_confidence REAL, ai_reason TEXT, decision TEXT, reject_reason TEXT, \
mode TEXT, repeats INTEGER, regime TEXT, sub_regime TEXT, strategy_type TEXT, regime_metrics JSON); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, available REAL, \
             unrealized REAL, margin_used REAL, positions INTEGER); \
             INSERT INTO trades VALUES(1,'BTCUSDT','long',1,100,110,10,100,10,10,100,0.2,1000,2000,1000,'tp',0.8,'ok',0.7,'demo',0,'','open_long',0.7,1,'deepseek','deepseek-chat','full',1200,'range','volatile_range','mean_reversion',NULL); \
             INSERT INTO trades VALUES(2,'ETHUSDT','short',1,100,105,5,100,-5,-5,-25,0.1,1100,2100,1000,'sl',0.4,'bad',0.3,'demo',1,'note','',0,0,'','','',0,'unknown','unknown','trend',NULL); \
             INSERT INTO trades VALUES(3,'BTCUSDT','long',1,100,120,10,100,20,20,200,0.1,1200,2200,1000,'tp',0.9,'ok',0.8,'live',0,'','open_long',1.0,1,'openai','gpt','slim',800,'unknown','unknown','trend',NULL); \
             INSERT INTO signals VALUES(1,100,'BTCUSDT','long',0.8,'{}','open',0.7,'r','rejected','波动过大','demo',2,'range','volatile_range','mean_reversion',NULL); \
             INSERT INTO signals VALUES(2,200,'ETHUSDT','flat',0.1,'{}','','0','','flat','','demo',1,'range','quiet_range','trend',NULL); \
             INSERT INTO signals VALUES(3,300,'BTCUSDT','long',0.9,'{}','open',0.9,'r','opened','','live',1,'unknown','unknown','trend',NULL); \
             INSERT INTO equity_points VALUES(1,strftime('%s','now')-1000,'demo',1000,800,20,200,1); \
             INSERT INTO equity_points VALUES(2,strftime('%s','now')-100,'demo',1010,810,10,200,1); \
             INSERT INTO equity_points VALUES(3,strftime('%s','now')-500,'live',5000,4000,0,0,0);",
        )
        .unwrap();
    drop(conn);
    db
}

#[tokio::test]
async fn trades_stay_in_current_mode_and_stats_ignore_the_other() {
    let path = std::env::temp_dir().join("nq-trades.db");
    let db = ledger(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/trades")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "实盘成交不能混进模拟盘");
    assert_eq!(items[0]["closed_at"], 2100, "应按平仓时间倒序");
    assert_eq!(items[0]["reviewed"], true);
    assert_eq!(body["stats"]["trades"], 2);
    assert_eq!(body["stats"]["wins"], 1);
    assert_eq!(body["stats"]["pnl"], 5.0);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn signals_tolerates_null_features_on_legacy_rows() {
    let path = std::env::temp_dir().join("nq-signals-null-features.db");
    let db = ledger(&path);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO signals(id,ts,symbol,direction,score,features,ai_action,ai_confidence,\
                 ai_reason,decision,reject_reason,mode,repeats,regime,sub_regime,strategy_type,\
                 regime_metrics) \
                 VALUES(4,400,'SOLUSDT','long',0.6,NULL,'','0','','rejected','','demo',1,\
                 'unknown','unknown','trend',NULL)",
            [],
        )
        .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/signals?limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "旧行 NULL features 不能丢行或 panic");
    let legacy = items.iter().find(|item| item["id"] == 4).unwrap();
    assert_eq!(legacy["features"], json!({}), "NULL features 回退为空对象");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn signals_summary_weights_repeats_and_filters_decision() {
    let path = std::env::temp_dir().join("nq-signals.db");
    let db = ledger(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/signals?decision=rejected")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = crate::test_support::response_json(response).await;
    assert_eq!(
        body["items"].as_array().unwrap().len(),
        1,
        "列表按 decision 过滤"
    );
    assert_eq!(
        body["summary"]["total"], 2,
        "汇总仍按当前环境，不受列表过滤影响"
    );
    assert_eq!(body["summary"]["scans"], 3, "扫描次数按 repeats 累加");
    assert_eq!(body["summary"]["top_reasons"][0]["reason"], "波动过大");
    assert_eq!(body["summary"]["top_reasons"][0]["count"], 2);
    assert_eq!(
        body["summary"]["by_hour"].as_array().unwrap().len(),
        24,
        "近 7 天应按小时铺满 24 桶"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn signals_hide_noise_and_report_real_flat_reasons() {
    let path = std::env::temp_dir().join("nq-signals-noise.db");
    let db = ledger(&path);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO signals VALUES(5,500,'BTCUSDT','flat',0.0,'{}','','0','','flat',\
             '多策略无入场信号，按 fail-closed 不开仓','demo',4,'range','quiet_range','trend',NULL)",
            [],
        )
        .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/signals?limit=10&hide_noise=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert!(
        !items.iter().any(|item| item["id"] == 5),
        "默认隐藏多策略无入场信号噪音"
    );
    assert_eq!(body["summary"]["total"], 3, "汇总仍计入全部平盘记录");
    assert_eq!(
        body["summary"]["flat_reasons"][0]["reason"],
        "多策略无入场信号，按 fail-closed 不开仓"
    );
    assert_eq!(body["summary"]["flat_reasons"][0]["count"], 4);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/signals?limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = crate::test_support::response_json(response).await;
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == 5),
        "关闭隐藏后可以查看全量信号"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn equity_points_are_oldest_first_and_scoped_to_mode() {
    let path = std::env::temp_dir().join("nq-equity.db");
    let db = ledger(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/engine/equity?hours=72")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = crate::test_support::response_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "实盘采样点不应出现");
    assert!(
        items[0]["ts"].as_i64().unwrap() < items[1]["ts"].as_i64().unwrap(),
        "曲线按时间正序"
    );
    assert_eq!(items[1]["wallet"], 1010.0);
    assert_eq!(body["hours"], 72);
    let _ = std::fs::remove_file(&path);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn resetting_anchors_clears_a_stale_drawdown_halt() {
    let path = std::env::temp_dir().join("nq-anchors.db");
    let db = seed(&path);
    let conn = db.lock();
    conn.execute(
        "INSERT INTO engine_state VALUES('day_start_equity','100',0)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO engine_state VALUES('equity_peak','500',0)", [])
        .unwrap();
    conn.execute(
        "INSERT INTO engine_state VALUES('halted','最大回撤触发熔断',0)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO engine_state VALUES('equity','250.5',0)", [])
        .unwrap();
    drop(conn);
    let app = Router::new()
        .nest("/api/v1", routes())
        .with_state(db.clone());
    let (status, body) = post(app, "/api/v1/engine/reset-anchors", "{}").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["equity"], 250.5);
    assert!(
        body["cleared_halt"].as_str().unwrap().contains("回撤"),
        "回撤熔断应被解除"
    );
    let conn = db.lock();
    let peak: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='equity_peak'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(peak, "250.50000000", "峰值应改写为当前权益");
    let halted: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='halted'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(halted, "", "熔断标记应清空");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn zero_equity_cannot_become_the_anchor() {
    let path = std::env::temp_dir().join("nq-anchors-zero.db");
    let db = seed(&path);
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = post(app, "/api/v1/engine/reset-anchors", "{}").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "权益为 0 时不能当基准: {body}"
    );
    let _ = std::fs::remove_file(&path);
}

fn control_db(name: &str) -> Db {
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
             CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, enabled INTEGER, max_leverage INTEGER, \
             tick_sz TEXT, min_sz TEXT, min_notional REAL); \
             CREATE TABLE positions(symbol TEXT, side TEXT, status TEXT, mode TEXT); \
             CREATE TABLE ai_providers(id INTEGER PRIMARY KEY, enabled INTEGER); \
             CREATE TABLE model_versions(id INTEGER PRIMARY KEY, model_name TEXT NOT NULL, version TEXT NOT NULL, \
             source_sha256 TEXT NOT NULL, source_path TEXT NOT NULL, binary_path TEXT NOT NULL, \
             manifest_json TEXT NOT NULL, status TEXT NOT NULL, created_at INTEGER NOT NULL, \
             activated_at INTEGER, retired_at INTEGER, rollback_reason TEXT, \
             build_log TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL, \
             metrics_json TEXT NOT NULL DEFAULT '{}', UNIQUE(model_name, version)); \
             CREATE TABLE model_active(model_name TEXT PRIMARY KEY, version_id INTEGER NOT NULL, \
             previous_version_id INTEGER, updated_at INTEGER NOT NULL); \
             INSERT INTO model_versions VALUES(1,'nq-godkiller','1.0.0','test','source','binary','{}','active',0,0,NULL,NULL,'','builtin','{}'); \
             INSERT INTO model_active VALUES('nq-godkiller',1,NULL,0); \
             INSERT INTO engine_state VALUES('enabled','true',0),('mode','demo',0); \
             INSERT INTO app_settings VALUES('engine','{\"enabled\":true,\"mode\":\"demo\",\"trading_windows\":[\"00:00-24:00\"],\"timezone_offset\":8}',0); \
             INSERT INTO app_settings VALUES('risk','{\"margin_pct\":50,\"min_leverage\":10,\"max_leverage\":20,\"min_equity_usdt\":0.5,\"min_notional_buffer\":1.05,\"consecutive_loss_limit\":4}',0); \
             INSERT INTO app_settings VALUES('strategy','{\"timeframe\":\"15m\",\"entry_threshold\":0.3}',0); \
             INSERT INTO app_settings VALUES('ai','{\"enabled\":false}',0); \
             INSERT INTO app_settings VALUES('data','{\"demo_api_key_enc\":\"configured\",\"demo_api_secret_enc\":\"configured\"}',0); \
             INSERT INTO trading_symbols VALUES('BTCUSDT',1,50,'0.01','0.001',5); \
             INSERT INTO engine_state VALUES('snapshot.demo','{\"account\":{\"equity\":100,\"available_balance\":80},\"markets\":[{\"symbol\":\"BTCUSDT\",\"mark_price\":100,\"quote_volume\":100000000}]}',0);",
        )
        .unwrap();
    drop(conn);
    Db::open(path.to_str().unwrap()).unwrap()
}

async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
    crate::test_support::request_json(app, axum::http::Method::GET, uri, None).await
}

#[tokio::test]
async fn admission_uses_the_local_snapshot_and_marks_a_tradeable_symbol() {
    let db = control_db("nq-admission.db");
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/admission").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["blocking"], json!([]), "{body}");
    assert_eq!(body["mode"], "demo");
    assert_eq!(body["account"]["equity"], 100.0);
    assert_eq!(body["tradeable_count"], 1);
    assert_eq!(body["symbols"][0]["symbol"], "BTCUSDT");
    assert_eq!(body["symbols"][0]["tradeable"], true);
    assert!(body["can_open"].as_bool().unwrap());
    let steps = body["steps"].as_array().unwrap();
    assert!(steps
        .iter()
        .any(|step| step["key"] == "symbols" && step["ok"] == true));
}

#[tokio::test]
async fn admission_score_drops_when_only_part_of_the_pool_is_tradeable() {
    let db = control_db("nq-admission-partial.db");
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO trading_symbols VALUES('ETHUSDT',1,50,'0.01','0.001',100000)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE engine_state SET value=?1 WHERE key='snapshot.demo'",
            [json!({
                "account": {"equity": 100, "available_balance": 80},
                "markets": [
                    {"symbol": "BTCUSDT", "mark_price": 100, "quote_volume": 100000000},
                    {"symbol": "ETHUSDT", "mark_price": 100, "quote_volume": 100000000},
                ]
            })
            .to_string()],
        )
        .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/admission").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tradeable_count"], 1);
    assert!(
        body["can_open"].as_bool().unwrap(),
        "仍有可交易标的时可开仓"
    );
    assert!(
        body["score"].as_f64().unwrap() < 1.0,
        "部分标的不可交易时不能是 100%"
    );
    let symbols_step = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["key"] == "symbols")
        .expect("准入检查必须有可交易标的项");
    assert_eq!(symbols_step["ok"], json!(false), "{symbols_step}");
    assert_eq!(symbols_step["level"], "warn", "不阻塞开仓但需提示");
    assert!(
        symbols_step["detail"]
            .as_str()
            .unwrap()
            .contains("1/2 个标的"),
        "{symbols_step}"
    );
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "symbols"));
}

#[tokio::test]
async fn admission_blocks_when_signal_model_is_not_active() {
    let db = control_db("nq-admission-no-model.db");
    {
        let conn = db.lock();
        conn.execute("DELETE FROM model_active", []).unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/admission").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["can_open"], false, "{body}");
    assert!(
        body["blocking"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "model"),
        "模型未激活必须阻塞开仓: {body}"
    );
    let model_step = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["key"] == "model")
        .expect("准入检查必须有信号模型项")
        .clone();
    assert_eq!(model_step["ok"], json!(false), "{model_step}");
    assert!(
        model_step["detail"]
            .as_str()
            .unwrap()
            .contains("没有 active 模型版本"),
        "{model_step}"
    );
}

#[tokio::test]
async fn admission_blocks_when_credentials_and_snapshot_are_missing() {
    let db = control_db("nq-admission-blocked.db");
    {
        let conn = db.lock();
        conn.execute_batch(
            "DELETE FROM engine_state WHERE key='snapshot.demo'; \
                 DELETE FROM app_settings WHERE key='data';",
        )
        .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/admission").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["can_open"], false);
    assert!(body["blocking"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "channel" || key == "funds"));
    assert_eq!(body["tradeable_count"], 0);
}

#[tokio::test]
async fn the_engine_stays_running_between_two_long_scans() {
    // 回归：扫描周期 10 分钟时，两轮之间的间歇期长达近 10 分钟。
    // 判活阈值写死 180 秒的话，面板每 10 分钟有 7 分钟误报「引擎未运行」。
    let db = control_db("nq-status-long-interval.db");
    {
        let conn = db.lock();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key, value, updated_at) VALUES('engine', ?1, 0)",
            [json!({
                "enabled": true,
                "mode": "demo",
                "cycle_interval_sec": 600,
                "trading_windows": ["00:00-24:00"],
                "timezone_offset": 8
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
                "INSERT OR REPLACE INTO engine_state(key, value, updated_at) VALUES('last_cycle_ts', ?1, 0)",
                [(crate::now() - 300).to_string()],
            )
            .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cycle_interval_sec"], json!(600));
    assert_eq!(body["liveness_threshold_sec"], json!(1260));
    assert_eq!(
        body["running"],
        json!(true),
        "间歇期不该被判成未运行: {body}"
    );
    let age = body["heartbeat_age"].as_i64().unwrap();
    assert!((299..=302).contains(&age), "心跳年龄应约等于 300: {body}");
}

#[tokio::test]
async fn the_admission_reports_a_missing_heartbeat_instead_of_claiming_the_engine_runs() {
    let db = control_db("nq-admission-no-heartbeat.db");
    {
        let conn = db.lock();
        conn.execute(
            "INSERT OR REPLACE INTO app_settings(key, value, updated_at) VALUES('engine', ?1, 0)",
            [json!({
                "enabled": true,
                "mode": "demo",
                "cycle_interval_sec": 600,
                "trading_windows": ["00:00-24:00"],
                "timezone_offset": 8
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
                "INSERT OR REPLACE INTO engine_state(key, value, updated_at) VALUES('last_cycle_ts', ?1, 0)",
                [(crate::now() - 5000).to_string()],
            )
            .unwrap();
    }
    let app = Router::new().nest("/api/v1", routes()).with_state(db);
    let (status, body) = get(app, "/api/v1/engine/admission").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let engine_step = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["key"] == "engine")
        .expect("准入检查必须有引擎项")
        .clone();
    assert_eq!(engine_step["ok"], json!(false), "{engine_step}");
    let detail = engine_step["detail"].as_str().unwrap();
    assert!(detail.contains("没有心跳"), "必须说清楚没有心跳: {detail}");
    // 只是提示，不能把人工开仓也堵死。
    assert!(
        !body["blocking"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "engine"),
        "心跳问题只能提示，不能拦开仓: {body}"
    );
}

#[test]
fn leg_meta_defaults_to_main_and_reads_rescue_parent() {
    assert_eq!(super::leg_meta(""), ("main".to_string(), 0));
    assert_eq!(
        super::leg_meta(r#"{"leg_type":"rescue","parent_position_id":7}"#),
        ("rescue".to_string(), 7)
    );
}

#[test]
fn account_view_reports_the_configured_position_limit() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT); \
             CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, mark_price REAL, margin REAL, venue_unrealized REAL, venue_ts INTEGER, \
             status TEXT, mode TEXT); \
             CREATE TABLE equity_points(id INTEGER PRIMARY KEY, ts INTEGER, mode TEXT, wallet REAL, available REAL); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
        )
        .unwrap();
    conn.execute(
        "INSERT INTO app_settings VALUES('engine','{\"max_positions\":3}',0)",
        [],
    )
    .unwrap();
    let view = account_view(&conn, "live");
    assert_eq!(
        view["max_positions"],
        json!(3),
        "持仓上限必须来自 engine.max_positions，仪表盘不能拿默认值冒充"
    );

    conn.execute("DELETE FROM app_settings WHERE key='engine'", [])
        .unwrap();
    let fallback = account_view(&conn, "live");
    assert_eq!(
        fallback["max_positions"],
        json!(2),
        "配置缺失时沿用引擎缺省值 2"
    );
}
