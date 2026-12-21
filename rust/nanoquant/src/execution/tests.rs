use super::*;

fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE orders(id INTEGER PRIMARY KEY,ts INTEGER,symbol TEXT,side TEXT,order_type TEXT,qty REAL,price REAL,status TEXT,purpose TEXT,client_order_id TEXT,exchange_order_id TEXT,reduce_only INTEGER,mode TEXT,latency_ms INTEGER NOT NULL); CREATE TABLE positions(id INTEGER PRIMARY KEY,symbol TEXT,side TEXT,qty REAL,entry_price REAL,mark_price REAL,leverage REAL,margin REAL,sl_price REAL,tp_price REAL,peak_price REAL,trough_price REAL,initial_sl_price REAL,signal_score REAL,opened_at INTEGER,closed_at INTEGER,exit_price REAL,exit_reason TEXT,realized_pnl REAL,fees REAL,status TEXT,mode TEXT,venue_unrealized REAL,venue_ts INTEGER,partial_taken_at INTEGER,ai_confidence REAL DEFAULT 0,ai_reason TEXT DEFAULT ''); INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,status,mode,opened_at) VALUES(1,'BTCUSDT','long',0.25,100000,98500,'open','demo',1);") .unwrap();
    conn
}

#[test]
fn closing_fill_satisfies_production_trades_schema() {
    let conn = db();
    conn.execute_batch(
            "UPDATE positions SET leverage=5, signal_score=0.4, ai_confidence=0.6, ai_reason='test' WHERE id=1;
             CREATE TABLE trades(
               id INTEGER PRIMARY KEY, symbol TEXT NOT NULL, side TEXT NOT NULL, qty REAL NOT NULL,
               entry_price REAL NOT NULL, exit_price REAL NOT NULL, leverage REAL NOT NULL,
               notional REAL NOT NULL, pnl REAL NOT NULL, pnl_pct REAL NOT NULL, roi_pct REAL NOT NULL,
               fees REAL NOT NULL, opened_at INTEGER NOT NULL, closed_at INTEGER NOT NULL,
               hold_seconds INTEGER NOT NULL, exit_reason TEXT NOT NULL, ai_confidence REAL NOT NULL DEFAULT 0,
               ai_reason TEXT NOT NULL, signal_score REAL NOT NULL, slippage_bps REAL NOT NULL,
               mode TEXT NOT NULL, reviewed BOOLEAN NOT NULL, review_note TEXT NOT NULL,
               features JSON, ai_tuning_set_id INTEGER
             );",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("生产 schema 下平仓必须能写入成交");
    let (leverage, fees, pnl_pct, roi_pct, ai_reason): (f64, f64, f64, f64, String) = conn
        .query_row(
            "SELECT leverage,fees,pnl_pct,roi_pct,ai_reason FROM trades WHERE id=?1",
            [trade_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(leverage, 5.0);
    assert!((fees - 98_500.0 * 0.25 * 0.0005).abs() < 1e-9);
    assert!(pnl_pct < 0.0);
    assert!((roi_pct - pnl_pct * 5.0).abs() < 1e-9);
    assert_eq!(ai_reason, "test");
}

#[test]
fn closing_fill_carries_decision_id_into_trade() {
    // 成交继承开仓时的 decision_id，读模型才能从订单一路追到盈亏。
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let _ = conn.execute(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
        [],
    );
    conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,decision_id) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0,0,95,0,'demo','open',0,'demo:BTCUSDT:1:long');",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "nq-decision-close".into(),
        exchange_order_id: "e1".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price: 110.0,
        reduce_only: true,
        reason: "take_profit".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 10, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let stored: Option<String> = conn
        .query_row(
            "SELECT decision_id FROM trades WHERE id=?1",
            [trade_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some("demo:BTCUSDT:1:long"),
        "成交必须继承开仓决策 ID"
    );
}

#[test]

fn closing_fill_provides_latency_ms_for_strict_schemas() {
    // 夹具的 orders.latency_ms 是 NOT NULL 且没有默认值：漏列会让整轮平仓失败
    let conn = db();
    let fill = DemoFill {
        client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    assert!(apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap().0);
    let latency: i64 = conn
        .query_row("SELECT latency_ms FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(latency, 0);
}

#[test]
fn close_fill_is_reduce_only_at_mark_price() {
    let action = ManageAction::Close {
        reason: "stop_loss".into(),
    };
    let fill =
        demo_fill_for_manage("cycle-42", "BTCUSDT", "long", 0.25, 98_500.0, None, &action).unwrap();
    assert_eq!(fill.client_order_id, "demo-cycle-42-BTCUSDT-close");
    assert_eq!(fill.side, "SELL");
    assert_eq!(fill.qty, 0.25);
    assert_eq!(fill.price, 98_500.0);
    assert!(fill.reduce_only);
}

#[test]
fn partial_profit_uses_reverse_side_and_requested_qty() {
    let action = ManageAction::PartialTakeProfit { qty: 0.1 };
    let fill =
        demo_fill_for_manage("cycle-42", "ETHUSDT", "short", 0.5, 2_500.0, None, &action).unwrap();
    assert_eq!(fill.side, "BUY");
    assert_eq!(fill.qty, 0.1);
    assert_eq!(fill.reason, "partial_take_profit");
}

#[test]
fn protection_only_action_does_not_create_fill() {
    let action = ManageAction::MoveToBreakeven { new_sl: 100.04 };
    assert!(
        demo_fill_for_manage("cycle-42", "BTCUSDT", "long", 1.0, 101.0, None, &action).is_none()
    );
}

#[test]
fn fill_is_idempotent_and_reduces_position_atomically() {
    let conn = db();
    let fill = DemoFill {
        client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    assert!(apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap().0);
    assert!(!apply_demo_fill(&conn, "demo", 43, 0.0005, &fill).unwrap().0);
    let status: String = conn
        .query_row("SELECT status FROM positions WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let orders: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(orders, 1);
    let (closed_at, exit_reason, realized, fees): (i64, String, f64, f64) = conn
        .query_row(
            "SELECT closed_at, exit_reason, realized_pnl, fees FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(closed_at, 42);
    assert_eq!(exit_reason, "stop_loss");
    assert!((fees - 98500.0 * 0.25 * 0.0005).abs() < 1e-9);
    assert!(
        (realized - (-375.0 - fees)).abs() < 1e-9,
        "平仓盈亏要扣手续费"
    );
}

#[test]
fn fill_with_position_id_closes_only_the_requested_leg() {
    let conn = db();
    conn.execute_batch(
        "INSERT INTO positions(id,symbol,side,qty,entry_price,mark_price,status,mode,opened_at) \
         VALUES(2,'BTCUSDT','long',0.5,100000,98500,'open','demo',1);",
    )
    .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-cycle-43-BTCUSDT-partial-tp-2".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.1,
        price: 98_500.0,
        reduce_only: true,
        position_id: Some(2),
        reason: "partial_take_profit".into(),
        ..Default::default()
    };
    assert!(apply_demo_fill(&conn, "demo", 43, 0.0005, &fill).unwrap().0);
    let first: f64 = conn
        .query_row("SELECT qty FROM positions WHERE id=1", [], |row| row.get(0))
        .unwrap();
    let second: f64 = conn
        .query_row("SELECT qty FROM positions WHERE id=2", [], |row| row.get(0))
        .unwrap();
    assert!(
        (first - 0.25).abs() < 1e-9,
        "主仓不能被同标的另一条腿的成交减掉"
    );
    assert!((second - 0.4).abs() < 1e-9, "只应减指定腿的数量");
}

#[test]
fn closing_fill_copies_entry_snapshot_into_the_trade_record() {
    let conn = db();
    conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN features TEXT; \
             ALTER TABLE positions ADD COLUMN trade_id INTEGER DEFAULT 0; \
             CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, \
             exit_price REAL, pnl REAL, opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, \
             exit_reason TEXT, mode TEXT, features TEXT); \
             UPDATE positions SET features='{\"note\":\"keep\",\"ai_review\":{\"reviewed\":true,\"action\":\"open_long\",\"reason\":\"test\"}}' WHERE id=1;",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-cycle-42-BTCUSDT-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓成功要返回成交 id，供平仓后复盘使用");
    let (features, position_trade_id): (String, i64) = conn
        .query_row(
            "SELECT features, trade_id FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(position_trade_id, trade_id, "仓位要指向本次成交");
    let trade_features: String = conn
        .query_row(
            "SELECT features FROM trades WHERE id=?1",
            [trade_id],
            |row| row.get(0),
        )
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&trade_features).unwrap();
    assert_eq!(
        parsed["entry_snapshot"]["note"],
        serde_json::json!("keep"),
        "开仓现场快照必须随成交记录落库"
    );
    assert_eq!(
        parsed["entry_snapshot"]["ai_review"]["reviewed"],
        serde_json::json!(true),
        "开仓 AI 复核结论必须随成交记录落库，复盘时才能追溯: {trade_features}"
    );
    assert!(
        features.contains("note"),
        "仓位开仓现场快照本身不能被平仓证据覆盖"
    );
    assert!(
        trade_features.contains("\"ai_review\"") && trade_features.contains("\"reviewed\":true"),
        "开仓 AI 复核结论必须随成交记录落库，复盘时才能追溯: {trade_features}"
    );
}

fn seed_quality_position(conn: &Connection, side: &str, entry: f64, peak: f64, trough: f64) {
    let _ = conn.execute(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
        [],
    );
    conn.execute_batch(&format!(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,trough_price,opened_at,closed_at,exit_price,\
             exit_reason,realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,\
             initial_sl_price,partial_taken_at,mode,status,trade_id,features) \
             VALUES('BTCUSDT','{side}',1,{entry},{entry},0,0,5,20,95,110,{peak},{trough},1,0,0,'',0,0,\
             0,'',0,0,95,0,'demo','open',0,'{{\"rsi_1h\":55}}');"
        ))
        .unwrap();
}

fn closed_trade_features(conn: &Connection, price: f64, reason: &str) -> serde_json::Value {
    let fill = DemoFill {
        client_order_id: format!("quality-{reason}"),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price,
        reduce_only: true,
        reason: reason.into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let raw: String = conn
        .query_row(
            "SELECT features FROM trades WHERE id=?1",
            [trade_id],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn close_writes_exit_quality_features() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    seed_quality_position(&conn, "long", 100.0, 110.0, 95.0);
    let features = closed_trade_features(&conn, 105.0, "stop_loss");
    assert!(
        (features["mfe_pct"].as_f64().unwrap() - 10.0).abs() < 1e-9,
        "多头 MFE 应按最高价减开仓价计算: {features}"
    );
    assert!(
        (features["mae_pct"].as_f64().unwrap() - 5.0).abs() < 1e-9,
        "多头 MAE 应按开仓价减最低价计算: {features}"
    );
    assert_eq!(features["exit_cause"].as_str(), Some("hard_stop"));
    assert_eq!(features["exit_reason_source"].as_str(), Some("fill_reason"));
    assert_eq!(
        features["entry_snapshot"]["rsi_1h"].as_f64(),
        Some(55.0),
        "开仓现场快照必须随成交归档: {features}"
    );
    assert_eq!(features["rsi_1h"].as_f64(), Some(55.0));
}

#[test]
fn manual_close_writes_exit_evidence() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    seed_quality_position(&conn, "long", 100.0, 110.0, 95.0);
    let db = crate::db::Db {
        path: String::new(),
        conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
    };
    close_position(&db, 1, 105.0, "manual", false).unwrap();
    let raw: String = {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT features FROM trades ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    let features: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        (features["mfe_pct"].as_f64().unwrap() - 10.0).abs() < 1e-9,
        "手动平仓也要按峰值写 MFE: {features}"
    );
    assert!(
        (features["mae_pct"].as_f64().unwrap() - 5.0).abs() < 1e-9,
        "手动平仓也要按谷值写 MAE: {features}"
    );
    assert_eq!(features["exit_cause"].as_str(), Some("manual"));
    assert_eq!(features["exit_reason_source"].as_str(), Some("fill_reason"));
    assert_eq!(
        features["entry_snapshot"]["rsi_1h"].as_f64(),
        Some(55.0),
        "开仓现场快照必须随手动平仓归档: {features}"
    );
    assert_eq!(features["rsi_1h"].as_f64(), Some(55.0));
    let manual_exit_ts: String = {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM engine_state WHERE key='manual_exit_ts.demo.BTCUSDT'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(
        manual_exit_ts.parse::<i64>().unwrap_or(0) > 0,
        "手动平仓必须记录时间戳，供下一轮拒绝同 K 线旧信号"
    );
}

#[test]
fn short_close_swaps_mfe_and_mae_directions() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    seed_quality_position(&conn, "short", 100.0, 108.0, 94.0);
    let fill = DemoFill {
        client_order_id: "quality-short".into(),
        symbol: "BTCUSDT".into(),
        side: "BUY".into(),
        qty: 1.0,
        price: 96.0,
        reduce_only: true,
        reason: "take_profit".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let raw: String = conn
        .query_row(
            "SELECT features FROM trades WHERE id=?1",
            [trade_id],
            |row| row.get(0),
        )
        .unwrap();
    let features: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        (features["mfe_pct"].as_f64().unwrap() - 6.0).abs() < 1e-9,
        "空头 MFE 应按开仓价减最低价计算: {features}"
    );
    assert!(
        (features["mae_pct"].as_f64().unwrap() - 8.0).abs() < 1e-9,
        "空头 MAE 应按最高价减开仓价计算: {features}"
    );
    assert_eq!(features["exit_cause"].as_str(), Some("momentum_tp"));
}

fn production_trades_table(conn: &Connection) {
    conn.execute_batch(
            "CREATE TABLE trades(
               id INTEGER PRIMARY KEY, symbol TEXT NOT NULL, side TEXT NOT NULL, qty REAL NOT NULL,
               entry_price REAL NOT NULL, exit_price REAL NOT NULL, leverage REAL NOT NULL,
               notional REAL NOT NULL, pnl REAL NOT NULL, pnl_pct REAL NOT NULL, roi_pct REAL NOT NULL,
               fees REAL NOT NULL, opened_at INTEGER NOT NULL, closed_at INTEGER NOT NULL,
               hold_seconds INTEGER NOT NULL, exit_reason TEXT NOT NULL, ai_confidence REAL NOT NULL DEFAULT 0,
               ai_reason TEXT NOT NULL, signal_score REAL NOT NULL, slippage_bps REAL NOT NULL,
               mode TEXT NOT NULL, reviewed BOOLEAN NOT NULL, review_note TEXT NOT NULL,
               features JSON, ai_tuning_set_id INTEGER
             );",
        )
        .unwrap();
}

fn entry_fee_column(conn: &Connection, fee: f64) {
    conn.execute_batch(&format!(
        "ALTER TABLE positions ADD COLUMN entry_fee REAL NOT NULL DEFAULT 0; \
             UPDATE positions SET entry_fee={fee}, fees={fee} WHERE id=1;"
    ))
    .unwrap();
}

#[test]
fn closing_trade_inherits_ai_metadata_and_keeps_exit_reason_separate() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let _ = conn.execute(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
        [],
    );
    conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,ai_action,ai_scale,ai_reviewed,ai_provider,ai_model,\
             ai_prompt_profile,ai_latency_ms,entry_fee) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0.8,'AI 同意',0.7,0,95,0,\
             'demo','open',0,'open_long',0.7,1,'deepseek','deepseek-chat','full',1200,0.01);",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-ai-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price: 110.0,
        reduce_only: true,
        reason: "take_profit".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let (action, scale, reviewed, provider, model, profile, latency, ai_reason, exit_reason): (
        String,
        f64,
        i64,
        String,
        String,
        String,
        i64,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT ai_action,ai_scale,ai_reviewed,ai_provider,ai_model,ai_prompt_profile,\
                 ai_latency_ms,ai_reason,exit_reason FROM trades WHERE id=?1",
            [trade_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(action, "open_long");
    assert!((scale - 0.7).abs() < 1e-9);
    assert_eq!(reviewed, 1);
    assert_eq!(provider, "deepseek");
    assert_eq!(model, "deepseek-chat");
    assert_eq!(profile, "full");
    assert_eq!(latency, 1200);
    assert_eq!(ai_reason, "AI 同意", "ai_reason 只能用开仓 AI 结论");
    assert_eq!(exit_reason, "take_profit", "退出原因留在 exit_reason");
}

#[test]
fn closing_trade_inherits_strategy_context() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let _ = conn.execute(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
        [],
    );
    conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id,regime,sub_regime,strategy_type,regime_metrics) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0.7,0,95,0,\
             'demo','open',0,'range','volatile_range','nq_godkiller','{\"adx\":18.5,\"touch_count\":4}');",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-strategy-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price: 101.0,
        reduce_only: true,
        reason: "take_profit".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let (regime, sub_regime, strategy_type, metrics): (String, String, String, String) = conn
        .query_row(
            "SELECT regime,sub_regime,strategy_type,regime_metrics FROM trades WHERE id=?1",
            [trade_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(regime, "range");
    assert_eq!(sub_regime, "volatile_range");
    assert_eq!(strategy_type, "nq_godkiller");
    assert!(metrics.contains("\"adx\":18.5"));
}

#[test]
fn empty_ai_reason_is_not_replaced_by_exit_reason() {
    // 未复核或旧数据没有 AI 理由时保持为空，不能把 stop_loss 写成 ai_reason。
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let _ = conn.execute(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL DEFAULT 0",
        [],
    );
    conn.execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,venue_unrealized,venue_ts,\
             leverage,margin,sl_price,tp_price,peak_price,opened_at,closed_at,exit_price,exit_reason,\
             realized_pnl,fees,ai_confidence,ai_reason,signal_score,entry_slippage_bps,initial_sl_price,\
             partial_taken_at,mode,status,trade_id) \
             VALUES('BTCUSDT','long',1,100,100,0,0,5,20,95,0,100,1,0,0,'',0,0,0,'',0.7,0,95,0,\
             'demo','open',0);",
        )
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-no-ai-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price: 95.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let (ai_reason, exit_reason, ai_reviewed): (String, String, i64) = conn
        .query_row(
            "SELECT ai_reason,exit_reason,ai_reviewed FROM trades WHERE id=?1",
            [trade_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(ai_reason.is_empty(), "退出原因不得冒充 AI 理由");
    assert_eq!(exit_reason, "stop_loss");
    assert_eq!(ai_reviewed, 0, "未复核必须如实标记");
}

#[test]
fn closing_fill_charges_entry_and_exit_fee_in_net_pnl() {
    // 开仓费必须进入净盈亏：只扣平仓费会让统计偏乐观。
    let conn = db();
    production_trades_table(&conn);
    entry_fee_column(&conn, 1.0);
    let fill = DemoFill {
        client_order_id: "demo-fee-close".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    let trade_id = apply_demo_fill(&conn, "demo", 42, 0.0005, &fill)
        .unwrap()
        .1
        .expect("平仓应写入成交");
    let gross = (98_500.0 - 100_000.0) * 0.25;
    let exit_fee = 98_500.0 * 0.25 * 0.0005;
    let expected = gross - 1.0 - exit_fee;
    let (realized, fees): (f64, f64) = conn
        .query_row(
            "SELECT realized_pnl, fees FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        (realized - expected).abs() < 1e-9,
        "仓位净盈亏必须扣开仓费与平仓费: {realized} vs {expected}"
    );
    assert!(
        (fees - (1.0 + exit_fee)).abs() < 1e-9,
        "仓位费用累计应为开仓费 + 平仓费: {fees}"
    );
    let (trade_pnl, trade_fees): (f64, f64) = conn
        .query_row(
            "SELECT pnl, fees FROM trades WHERE id=?1",
            [trade_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!((trade_pnl - expected).abs() < 1e-9, "成交净盈亏口径一致");
    assert!(
        (trade_fees - (1.0 + exit_fee)).abs() < 1e-9,
        "成交费用口径一致"
    );
}

#[test]
fn strategy_cooldown_locks_strategy_after_stop_loss_streak() {
    // 策略级保护：窗口内止损达到上限时只冷却该策略，其他策略不受影响。
    let conn = db();
    production_trades_table(&conn);
    conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN strategy_type TEXT DEFAULT ''; \
             UPDATE positions SET strategy_type='trend' WHERE id=1; \
             ALTER TABLE positions ADD COLUMN regime TEXT DEFAULT ''; \
             ALTER TABLE positions ADD COLUMN sub_regime TEXT DEFAULT ''; \
             ALTER TABLE positions ADD COLUMN regime_metrics TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN strategy_type TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN regime TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN sub_regime TEXT DEFAULT ''; \
             ALTER TABLE trades ADD COLUMN regime_metrics TEXT DEFAULT ''; \
             CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY,until_ts INTEGER,reason TEXT,kind TEXT);",
        )
        .unwrap();
    let now = crate::now();
    {
        let mut stmt = conn
                .prepare(
                    "INSERT INTO trades(symbol,side,qty,entry_price,exit_price,leverage,notional,pnl,\
                     pnl_pct,roi_pct,fees,opened_at,closed_at,hold_seconds,exit_reason,ai_reason,\
                     signal_score,slippage_bps,mode,reviewed,review_note,strategy_type) \
                     VALUES('BTCUSDT','long',1,100000,99000,5,100,-1,-1,-5,0,?1,?2,1,'stop_loss','',\
                     0.5,0,'demo',0,'','trend')",
                )
                .unwrap();
        for (index, closed_at) in [now - 120, now - 60].into_iter().enumerate() {
            stmt.execute(rusqlite::params![now - 600 + index as i64, closed_at])
                .unwrap();
        }
    }
    let fill = DemoFill {
        client_order_id: "demo-strategy-cooldown".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.25,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    apply_demo_fill(&conn, "demo", now, 0.0005, &fill).unwrap();
    let (until, reason, kind): (i64, String, String) = conn
        .query_row(
            "SELECT until_ts,reason,kind FROM cooldowns WHERE symbol='strategy:trend'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("窗口内第 3 次止损应写入策略冷却");
    assert_eq!(kind, "strategy");
    assert!(until > now, "冷却应覆盖未来时间");
    assert!(reason.contains("止损"), "冷却原因应写明止损次数: {reason}");
    let other: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE kind='strategy' AND symbol!='strategy:trend'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other, 0, "其他策略不应被连带冷却");
}

#[test]
fn partial_close_prorates_entry_fee_and_accumulates_exit_fees() {
    // 部分平仓只能分摊开仓费，不能把整笔开仓费一次性扣掉。
    let conn = db();
    production_trades_table(&conn);
    entry_fee_column(&conn, 2.0);
    conn.execute("UPDATE positions SET qty=2 WHERE id=1", [])
        .unwrap();
    let fill = DemoFill {
        client_order_id: "demo-partial-fee".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 1.0,
        price: 98_500.0,
        reduce_only: true,
        reason: "partial_take_profit".into(),
        ..Default::default()
    };
    apply_demo_fill(&conn, "demo", 42, 0.0005, &fill).unwrap();
    let gross = (98_500.0 - 100_000.0) * 1.0;
    let exit_fee = 98_500.0 * 1.0 * 0.0005;
    let (qty, realized, fees, entry_fee): (f64, f64, f64, f64) = conn
        .query_row(
            "SELECT qty, realized_pnl, fees, entry_fee FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert!((qty - 1.0).abs() < 1e-9);
    assert!(
        (realized - (gross - 1.0 - exit_fee)).abs() < 1e-9,
        "部分平仓只分摊一半开仓费: {realized}"
    );
    assert!(
        (fees - (2.0 + exit_fee)).abs() < 1e-9,
        "累计费用保留完整开仓费并叠加平仓费: {fees}"
    );
    assert!((entry_fee - 2.0).abs() < 1e-9, "开仓费原值不能被子仓位抹掉");
}

#[test]
fn venue_sync_close_uses_supplied_reason_and_charges_fees() {
    let conn = db();
    production_trades_table(&conn);
    entry_fee_column(&conn, 0.5);
    let tx = conn.unchecked_transaction().unwrap();
    let closed = close_venue_position_tx(
        &tx,
        "demo",
        42,
        0.0005,
        "BTCUSDT",
        "long",
        98_500.0,
        "stop_loss",
    )
    .unwrap();
    tx.commit().unwrap();
    assert!(closed);
    let (exit_reason, realized): (String, f64) = conn
        .query_row(
            "SELECT exit_reason, realized_pnl FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(exit_reason, "stop_loss", "归因结果不能被写死成 venue_sync");
    let gross = (98_500.0 - 100_000.0) * 0.25;
    let exit_fee = 98_500.0 * 0.25 * 0.0005;
    assert!(
        (realized - (gross - 0.5 - exit_fee)).abs() < 1e-9,
        "对账平仓同样要扣开仓费与平仓费: {realized}"
    );
}

#[test]
fn venue_close_updates_consecutive_losses_and_global_cooldown() {
    // 交易所侧止损触发不经过主周期事务，连亏计数必须在这里落库。
    let conn = db();
    production_trades_table(&conn);
    conn.execute_batch(
            "CREATE TABLE engine_state(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER); \
             CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY,until_ts INTEGER,reason TEXT,kind TEXT); \
             CREATE TABLE app_settings(key TEXT PRIMARY KEY,value TEXT,updated_at INTEGER); \
             INSERT INTO app_settings VALUES('risk','{\"consecutive_loss_limit\":2,\"cooldown_minutes\":7}',0); \
             INSERT INTO engine_state VALUES('consecutive_losses','1',0);",
        )
        .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let closed = close_venue_position_tx(
        &tx,
        "demo",
        42,
        0.0005,
        "BTCUSDT",
        "long",
        98_500.0,
        "stop_loss",
    )
    .unwrap();
    tx.commit().unwrap();
    assert!(closed);
    let state: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='consecutive_losses'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "2", "亏损平仓必须累加连亏计数");
    let halt: i64 = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='loss_halt_until'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(halt, 42 + 7 * 60, "达到上限必须写入冷静期");
    let kind: String = conn
        .query_row(
            "SELECT kind FROM cooldowns WHERE symbol=?1",
            [GLOBAL_COOLDOWN_SYMBOL],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kind, "global", "亏损平仓必须写全局冷却");
}

#[test]
fn live_settlement_advances_the_reserved_order_and_clamps_overfill() {
    let conn = db();
    conn.execute("UPDATE positions SET mode='live' WHERE id=1", [])
        .unwrap();
    conn.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(1,'BTCUSDT','SELL','MARKET',0.25,0,'SUBMITTING','stop_loss','nq-1','',1,'live',0)",
            [],
        )
        .unwrap();
    // 交易所回报 0.4，本地只有 0.25：账本减到 0，不能写成负仓位。
    let fill = DemoFill {
        client_order_id: "nq-1".into(),
        exchange_order_id: "9001".into(),
        symbol: "BTCUSDT".into(),
        side: "SELL".into(),
        qty: 0.4,
        price: 98_500.0,
        reduce_only: true,
        reason: "stop_loss".into(),
        ..Default::default()
    };
    let tx = conn.unchecked_transaction().unwrap();
    assert!(
        apply_live_fill_tx(&tx, "live", 42, 0.0005, &fill)
            .unwrap()
            .0
    );
    tx.commit().unwrap();
    let (status, qty): (String, f64) = conn
        .query_row("SELECT status, qty FROM positions WHERE id=1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(qty, 0.0);
    let (count, order_qty, exchange_id, order_status): (i64, f64, String, String) = conn
        .query_row(
            "SELECT COUNT(*), MAX(qty), MAX(exchange_order_id), MAX(status) FROM orders",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(count, 1, "预留行必须被推进，而不是再插一条");
    assert_eq!(order_qty, 0.4, "订单记录交易所的真实成交量");
    assert_eq!(exchange_id, "9001");
    assert_eq!(order_status, "FILLED");

    // 同一笔再结算一次：状态已是 FILLED，不能再减仓。
    let tx = conn.unchecked_transaction().unwrap();
    assert!(
        !apply_live_fill_tx(&tx, "live", 43, 0.0005, &fill)
            .unwrap()
            .0
    );
    tx.commit().unwrap();
    let (realized, fees): (f64, f64) = conn
        .query_row(
            "SELECT realized_pnl, fees FROM positions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        (fees - 98_500.0 * 0.25 * 0.0005).abs() < 1e-9,
        "费用只计一次"
    );
    assert!(realized < 0.0);
}

#[test]
fn model_reduce_position_partial_close_keeps_remaining_qty() {
    let conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    seed_quality_position(&conn, "long", 100.0, 110.0, 95.0);
    let db = crate::db::Db {
        path: String::new(),
        conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
    };
    reduce_position(&db, 1, 0.4, 105.0, "model_reduce", false).unwrap();
    let guard = db.conn.lock().unwrap();
    let (qty, status): (f64, String) = guard
        .query_row("SELECT qty,status FROM positions WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!((qty - 0.6).abs() < 1e-9);
    assert_eq!(status, "open");
    let (trade_qty, reason): (f64, String) = guard
        .query_row(
            "SELECT qty,exit_reason FROM trades ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!((trade_qty - 0.4).abs() < 1e-9);
    assert_eq!(reason, "model_reduce");
}
