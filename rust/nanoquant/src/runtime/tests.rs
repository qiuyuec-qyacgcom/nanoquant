use super::*;
use std::sync::Arc;

#[test]
fn reverse_entry_terms_mirror_stop_and_take_profit() {
    assert_eq!(
        reverse_entry_terms("long", 100.0, 98.0, 110.0),
        ("short".to_string(), 102.0, 90.0)
    );
    assert_eq!(
        reverse_entry_terms("short", 100.0, 102.0, 90.0),
        ("long".to_string(), 98.0, 110.0)
    );
    assert_eq!(
        reverse_entry_terms("long", 100.0, 98.0, 0.0),
        ("short".to_string(), 102.0, 0.0),
        "趋势仓没有止盈时必须保持 0，不能伪造目标价"
    );
    assert_eq!(
        reverse_entry_terms("flat", 100.0, 98.0, 110.0),
        ("flat".to_string(), 98.0, 110.0)
    );
}

#[test]
fn ai_review_is_always_required_when_enabled() {
    let cfg = crate::ai_client::AiConfig {
        enabled: true,
        ..crate::ai_client::AiConfig::default()
    };
    assert!(ai_review_required(&cfg), "AI 总开关开启时复核固定启用");

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    conn.execute(
        "INSERT INTO app_settings(key, value) VALUES('ai', ?1)",
        [r#"{"enabled":true,"require_agreement":false}"#],
    )
    .unwrap();
    let legacy = crate::ai_client::read_ai_config_conn(&conn);
    assert!(
        ai_review_required(&legacy),
        "旧配置的 require_agreement=false 不再生效，AI 开启即复核"
    );

    let disabled = crate::ai_client::AiConfig {
        enabled: false,
        ..crate::ai_client::AiConfig::default()
    };
    assert!(!ai_review_required(&disabled), "AI 总开关关闭时不进入复核");
}

#[test]
fn limit_entry_ignores_ai_price_when_switch_off() {
    // 限价委托在开关关闭时不采用 AI 入场价，直接回退买一/卖一。
    assert_eq!(crate::fast_risk::gate_ai_value(Some(101.0), false), None);
    assert_eq!(
        crate::fast_risk::gate_ai_value(Some(101.0), true),
        Some(101.0)
    );
}

#[test]

fn fast_risk_cycle_updates_mark_price_without_trigger() {
    // 快速风控每 0.5 秒查一次持仓，即便未命中任何止损/止盈分支，
    // 也必须把标记价和浮盈写回 positions，供权益面板展示。
    // fast_risk_cycle 内部固定走真实 Binance REST 取标记价，没有注入点，
    // 因此这里直接覆盖其 UPDATE 语句路径。
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 110.0,
        score: 0.8,
        invalidation_price: None,
    };
    EngineRuntime::insert_entry_position(
        &tx, "live", "BTCUSDT", "long", 2.0, 100.0, &terms, 0.0005, 1, None, None, None,
    )
    .unwrap();
    tx.commit().unwrap();
    let id: i64 = conn
        .query_row("SELECT id FROM positions WHERE symbol='BTCUSDT'", [], |r| {
            r.get(0)
        })
        .unwrap();

    let changed = crate::fast_risk::apply_position_mark(&conn, id, 105.0, 100.0, 2.0, 1.0).unwrap();
    assert_eq!(changed, 1);

    let (mark, unrealized, ts, status): (f64, f64, i64, String) = conn
        .query_row(
            "SELECT mark_price,venue_unrealized,venue_ts,status FROM positions WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(mark, 105.0);
    assert_eq!(unrealized, (105.0 - 100.0) * 2.0);
    assert!(ts > 0);
    assert_eq!(status, "open", "未触发风控时不得改变持仓状态");
}
#[tokio::test]
async fn mark_update_tracks_peak_and_trough() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    db.lock()
        .execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,trough_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,100,100,90,120,100,100,90,0,1,'open','demo'); \
                 INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,trough_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','short',0.5,110,110,120,90,110,110,120,0,1,'open','demo');",
        )
        .unwrap();
    let snapshot = DemoProvider::with_mark_price(105.0)
        .snapshot()
        .await
        .unwrap();

    let now_ms = snapshot.markets[0]
        .candles
        .last()
        .map(|candle| candle.close_time + 1)
        .unwrap_or_else(crate::now);
    let conn = db.lock();
    let tx = conn.unchecked_transaction().unwrap();
    let (_symbols, positions, _ids) =
        EngineRuntime::managed_positions(&tx, "demo", &snapshot, now_ms, 4 * 3_600_000, 1.0)
            .unwrap();
    assert_eq!(positions.len(), 2, "多空两个持仓都应参与标记");
    let mut stmt = tx
        .prepare("SELECT side,peak_price,COALESCE(trough_price,0) FROM positions ORDER BY id")
        .unwrap();
    let rows: Vec<(String, f64, f64)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows[0].0, "long");
    assert_eq!(rows[0].1, 105.0, "多头峰值应跟随标记价上移");
    assert_eq!(rows[0].2, 100.0, "多头谷值不应随标记价上移");
    assert_eq!(rows[1].0, "short");
    assert_eq!(rows[1].1, 105.0, "空头峰值应跟随标记价下移");
    assert_eq!(rows[1].2, 110.0, "空头谷值不应随标记价下移");
    drop(stmt);
    tx.rollback().unwrap();
}

#[test]

fn entry_position_persists_decision_id() {
    // 开仓落库要把确定性决策 ID 写进 positions，供读模型串联整条链路。
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 110.0,
        score: 0.8,
        invalidation_price: None,
    };
    EngineRuntime::insert_entry_position(
        &tx,
        "live",
        "BTCUSDT",
        "long",
        2.0,
        100.0,
        &terms,
        0.0005,
        1,
        None,
        Some("live:BTCUSDT:1700000000000:long"),
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    let stored: Option<String> = conn
        .query_row(
            "SELECT decision_id FROM positions WHERE symbol='BTCUSDT'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored.as_deref(), Some("live:BTCUSDT:1700000000000:long"));
}

#[test]
fn entry_position_persists_ai_metadata() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 0.0,
        score: 0.8,
        invalidation_price: None,
    };
    let ai = crate::review::AiEntryMeta {
        reviewed: true,
        action: "open_long".to_string(),
        scale: Some(0.7),
        reason: "AI 同意".to_string(),
        provider: Some("deepseek".to_string()),
        model: Some("deepseek-chat".to_string()),
        prompt_profile: Some("full".to_string()),
        latency_ms: 1200,
    };
    EngineRuntime::insert_entry_position(
        &tx,
        "live",
        "BTCUSDT",
        "long",
        2.0,
        100.0,
        &terms,
        0.0005,
        1,
        None,
        None,
        Some(&ai),
    )
    .unwrap();
    tx.commit().unwrap();
    let (action, scale, reviewed, provider, model, profile, latency, reason): (
        String,
        f64,
        i64,
        String,
        String,
        String,
        i64,
        String,
    ) = conn
        .query_row(
            "SELECT ai_action,ai_scale,ai_reviewed,ai_provider,ai_model,ai_prompt_profile,\
                 ai_latency_ms,ai_reason FROM positions WHERE symbol='BTCUSDT'",
            [],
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
    assert_eq!(reason, "AI 同意");
}

#[test]
fn entry_position_persists_strategy_context() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 105.0,
        score: 0.8,
        invalidation_price: None,
    };
    let features = r#"{"regime":"range","sub_regime":"volatile_range",
            "strategy_type":"nq_qxqy","regime_metrics":{"adx":18.5,"touch_count":4}}"#;
    EngineRuntime::insert_entry_position(
        &tx,
        "live",
        "BTCUSDT",
        "long",
        2.0,
        100.0,
        &terms,
        0.0005,
        1,
        Some(features),
        None,
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    let (regime, sub_regime, strategy_type, metrics): (String, String, String, Option<String>) =
        conn.query_row(
            "SELECT regime,sub_regime,strategy_type,regime_metrics FROM positions \
                 WHERE symbol='BTCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(regime, "range");
    assert_eq!(sub_regime, "volatile_range");
    assert_eq!(strategy_type, "nq_qxqy");
    assert!(metrics.unwrap_or_default().contains("\"adx\":18.5"));
}

#[test]
fn entry_position_persists_invalidation_price() {
    // 开仓落库必须把 AI 失效价写进 positions.invalidation_price。
    // 用真实迁移建表，避免手抄 DDL 与 schema 漂移造成假阳性。
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 110.0,
        score: 0.8,
        invalidation_price: Some(97.0),
    };
    EngineRuntime::insert_entry_position(
        &tx, "live", "BTCUSDT", "long", 2.0, 100.0, &terms, 0.0005, 1, None, None, None,
    )
    .unwrap();
    tx.commit().unwrap();
    let stored: Option<f64> = conn
        .query_row(
            "SELECT invalidation_price FROM positions WHERE symbol='BTCUSDT'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, Some(97.0));
}

#[test]
fn entry_position_persists_null_when_invalidation_missing() {
    // AI 未给失效价时应落 NULL，而非沿用旧值或写入哨兵值。
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let terms = EntryTerms {
        leverage: 5.0,
        stop: 95.0,
        take_profit: 110.0,
        score: 0.8,
        invalidation_price: None,
    };
    EngineRuntime::insert_entry_position(
        &tx, "live", "ETHUSDT", "short", 1.0, 200.0, &terms, 0.0005, 1, None, None, None,
    )
    .unwrap();
    tx.commit().unwrap();
    let stored: Option<f64> = conn
        .query_row(
            "SELECT invalidation_price FROM positions WHERE symbol='ETHUSDT'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, None);
}

#[test]
fn legacy_entry_terms_without_invalidation_price_still_deserialize() {
    // 升级前 engine_state 里存的是不含 invalidation_price 的 entry_terms，
    // reconcile_pending 反序列化必须照常成功，否则 pending 结算会持续报错。
    let legacy = r#"{"leverage":5.0,"stop":95.0,"take_profit":110.0,"score":0.8}"#;
    let terms: EntryTerms = serde_json::from_str(legacy).unwrap();
    assert_eq!(terms.invalidation_price, None);
    assert_eq!(terms.leverage, 5.0);
}

#[test]

fn scan_concurrency_falls_back_to_one_for_zero_or_invalid_values() {
    assert_eq!(
        EngineRuntime::scan_concurrency_of(&json!({"scan_concurrency": 0})),
        1,
        "0 不能当并发度，回退串行"
    );
    assert_eq!(
        EngineRuntime::scan_concurrency_of(&json!({"scan_concurrency": -3})),
        1
    );
    assert_eq!(
        EngineRuntime::scan_concurrency_of(&json!({"scan_concurrency": "fast"})),
        1
    );
    assert_eq!(EngineRuntime::scan_concurrency_of(&json!({})), 1);
    assert_eq!(
        EngineRuntime::scan_concurrency_of(&json!({"scan_concurrency": 3})),
        3
    );
    assert_eq!(
        EngineRuntime::scan_concurrency_of(&json!({"scan_concurrency": 99})),
        20,
        "并发度上限 20"
    );
}

#[test]
fn scan_concurrency_matches_serial_candidates_without_duplicates() {
    let candidates: Vec<crate::scan::Candidate> = (0..40)
        .map(|index| crate::scan::Candidate {
            symbol: format!("SYM{index:03}USDT"),
            data_ok: true,
            atr_pct: 1.0 + index as f64 * 0.01,
            vol_ratio: 1.0,
            quote_volume: 1e8,
            spread_bps: 2.0,
            funding_rate: 0.0,
            strength: index as f64 / 40.0,
            preview_side: None,
        })
        .collect();
    let serial = EngineRuntime::map_bounded(&candidates, 1, |candidate| candidate.symbol.clone());
    let parallel = EngineRuntime::map_bounded(&candidates, 4, |candidate| candidate.symbol.clone());
    assert_eq!(parallel, serial, "并发结果必须与串行完全一致且顺序不变");
    assert_eq!(
        serial,
        candidates
            .iter()
            .map(|candidate| candidate.symbol.clone())
            .collect::<Vec<_>>()
    );
    let unique: std::collections::BTreeSet<&String> = parallel.iter().collect();
    assert_eq!(unique.len(), parallel.len(), "并发扫描不能产生重复标的");
}

#[test]
fn the_liveness_threshold_follows_the_scan_interval() {
    // 扫描周期 10 分钟时，两轮之间的间歇期长达近 10 分钟：
    // 阈值必须跟着周期走，否则面板每 10 分钟有 7 分钟误报「引擎未运行」。
    assert_eq!(liveness_threshold_sec(600), 1260);
    // 短周期仍保底 180 秒
    assert_eq!(liveness_threshold_sec(15), 180);
    assert_eq!(liveness_threshold_sec(60), 180);
}

#[test]
fn order_type_limit_price_uses_top_of_book_and_falls_back_to_mark() {
    assert_eq!(
        EngineRuntime::limit_entry_price("BUY", 99.5, 100.5, 100.0),
        99.5,
        "买单挂买一"
    );
    assert_eq!(
        EngineRuntime::limit_entry_price("SELL", 99.5, 100.5, 100.0),
        100.5,
        "卖单挂卖一"
    );
    assert_eq!(
        EngineRuntime::limit_entry_price("BUY", 0.0, 0.0, 100.0),
        100.0,
        "没有盘口时退回标记价"
    );
    assert_eq!(
        EngineRuntime::limit_entry_price("SELL", f64::NAN, 0.0, 101.0),
        101.0,
        "盘口非有限值同样退回标记价"
    );

    assert_eq!(LiveOrderType::from_setting(None), LiveOrderType::Market);
    assert_eq!(
        LiveOrderType::from_setting(Some("market")),
        LiveOrderType::Market
    );
    assert_eq!(
        LiveOrderType::from_setting(Some("limit_post_only")),
        LiveOrderType::LimitPostOnly
    );
    assert_eq!(
        LiveOrderType::from_setting(Some("unknown")),
        LiveOrderType::Market,
        "未知配置按市价处理，不能发出不合法的订单类型"
    );
    assert_eq!(LiveOrderType::Market.as_str(), "MARKET");
    assert_eq!(LiveOrderType::LimitPostOnly.as_str(), "LIMIT");
}

#[test]
fn preferred_entry_price_used_only_when_valid() {
    // 只做 Maker 时，AI 建议价必须方向正确且贴近现价才采用；
    // 越界、反向、偏离超 0.5% 或非有限值一律回退宿主挂单价。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.8, 0.01),
        Some(99.8)
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 100.5, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("SELL", 100.0, 100.2, 0.01),
        Some(100.2)
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("SELL", 100.0, 99.8, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.0, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, f64::NAN, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", f64::NAN, 99.8, 0.01),
        None,
        "非有限的现价无法判定偏离，必须回退"
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("HOLD", 100.0, 99.9, 0.01),
        None,
        "未知方向不能采用 AI 建议价"
    );
    // 买单向下归整、卖单向上归整，保证挂单价不越过 AI 意图且符合 tick。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.984, 0.01),
        Some(99.98)
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("SELL", 100.0, 100.016, 0.01),
        Some(100.02)
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.8, 1.0),
        None,
        "归整后偏离超过 0.5% 必须回退"
    );
    // tick 不可信时保留原值，依赖下游 format_price 按小数位归整。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.8, 0.0),
        Some(99.8)
    );
    // 非有限或非正的 AI 建议价必须拒绝。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, f64::INFINITY, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 0.0, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, -0.0, 0.01),
        None
    );
    // 非有限或非正的现价无法判定偏离，也必须拒绝。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 0.0, 99.8, 0.01),
        None
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", f64::INFINITY, 99.8, 0.01),
        None
    );
    // 恰好 0.5% 的偏离不算超限；方向正确时放行，方向错误仍拒绝。
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 99.5, 0.01),
        Some(99.5),
        "恰好 0.5% 且方向正确的买单放行"
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("SELL", 100.0, 100.5, 0.01),
        Some(100.5),
        "恰好 0.5% 且方向正确的卖单放行"
    );
    assert_eq!(
        EngineRuntime::preferred_limit_price("BUY", 100.0, 100.5, 0.01),
        None,
        "恰好 0.5% 但方向错误的买单仍拒绝"
    );
}

#[test]
fn scan_gates_read_config_and_fallback_to_defaults() {
    let gates = EngineRuntime::scan_gates_of(&serde_json::json!({
        "max_spread_bps": 2.0,
        "atr_pct_min": 0.2,
    }));
    assert_eq!(gates.spread_bps_max, 2.0);
    assert_eq!(gates.atr_pct_min, 0.2);
    assert_eq!(gates.atr_pct_max, crate::scan::ATR_PCT_MAX);

    let fallback = EngineRuntime::scan_gates_of(&serde_json::json!({}));
    assert_eq!(fallback.spread_bps_max, crate::scan::SPREAD_BPS_MAX);
    let candidate = crate::scan::Candidate {
        symbol: "BTCUSDT".into(),
        data_ok: true,
        atr_pct: fallback.atr_pct_min + 0.1,
        vol_ratio: fallback.volume_ratio_min + 0.1,
        quote_volume: fallback.min_24h_quote_volume + 1.0,
        spread_bps: fallback.spread_bps_max + 1.0,
        funding_rate: 0.0,
        strength: 0.5,
        preview_side: None,
    };
    assert!(crate::scan::risk_gate(&candidate, &fallback).contains("盘口点差过大"));
}

fn test_runtime_with_bus(db: &Db, events: crate::events::EventBus) -> EngineRuntime {
    let lock = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    EngineRuntime::new(
        db.clone(),
        lock,
        crate::test_support::MASTER_KEY.as_bytes().to_vec(),
        events,
    )
    .with_reviewer(Arc::new(TestApproveReviewer::default()))
}

fn test_runtime(db: &Db) -> EngineRuntime {
    test_runtime_with_bus(db, crate::events::EventBus::new(None))
}

#[derive(Default)]
struct TestApproveReviewer(Option<f64>);

impl crate::review::AiReviewer for TestApproveReviewer {
    fn review(
        &self,
        proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        let Some(_side) = proposal.quant_side.clone() else {
            return Ok(crate::review::ReviewDecision {
                action: crate::review::ReviewAction::Reject,
                reason: "flat 候选不自动开仓".to_string(),
                ..Default::default()
            });
        };
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Agree,
            reason: "test approve".to_string(),
            entry_price: self.0,
            ..Default::default()
        })
    }
}

#[test]
fn runtime_wires_production_ai_reviewer() {
    let db = test_db();
    let runtime = test_runtime(&db);
    assert!(
        runtime.reviewer.is_some(),
        "生产 runtime 必须注入 AiReviewer，不能保持 None"
    );
}

#[cfg(unix)]
#[test]
fn engine_lock_rejects_second_owner_and_can_be_reacquired() {
    let dir = std::env::temp_dir().join(format!(
        "nanoquant-lock-{}-{}",
        std::process::id(),
        crate::now_millis()
    ));
    let first = acquire_lock(&dir).unwrap();
    assert!(acquire_lock(&dir).is_err());
    drop(first);
    drop(acquire_lock(&dir).unwrap());
    std::fs::remove_file(dir.join("engine.lock")).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[tokio::test]
async fn snapshot_records_scan_and_honors_halt_and_stale_candles() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    let runtime = test_runtime(&db);
    let mut snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    for candle in &mut snapshot.markets[0].candles {
        candle.high = 101.0;
        candle.low = 99.0;
    }
    let read_scan = || {
        let conn = db.lock();
        let raw: String = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key = 'cycle_preview.demo'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(read_scan()["skipped"], "引擎未启用");
    assert_eq!(read_scan()["scan_candidates"], serde_json::json!([]));
    db.lock()
        .execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"demo"}"#],
        )
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(
        read_scan()["scan_candidates"],
        serde_json::json!(["BTCUSDT"])
    );
    upsert_state(&db.lock(), "halted", "手动暂停").unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let preview = read_scan();
    assert_eq!(preview["scan_candidates"], serde_json::json!([]));
    assert!(preview["skipped"].as_str().unwrap().contains("熔断"));
    {
        let conn = db.lock();
        upsert_state(&conn, "halted", "").unwrap();
        upsert_state(
            &conn,
            "equity_peak",
            &(snapshot.account.equity * 3.0).to_string(),
        )
        .unwrap();
    }
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let preview = read_scan();
    assert_eq!(preview["scan_candidates"], serde_json::json!([]));
    assert!(preview["skipped"].as_str().unwrap().contains("最大回撤"));
    assert_eq!(preview["rejected"], serde_json::json!({}));
    {
        let conn = db.lock();
        upsert_state(&conn, "equity_peak", "0").unwrap();
    }
    for candle in &mut snapshot.markets[0].candles {
        candle.close_time -= 48 * 60 * 60 * 1_000;
    }
    let error = runtime.persist_snapshot("demo", &snapshot).unwrap_err();
    assert!(
        error.contains("K 线过期"),
        "过期 K 线必须整轮 fail-closed，不能继续扫描或写信号审计: {error}"
    );
}

#[tokio::test]
async fn snapshot_records_symbol_regime_without_market_regime_below_quorum() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    let runtime = test_runtime(&db);
    let mut snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    for candle in &mut snapshot.markets[0].candles {
        candle.high = 100.5;
        candle.low = 99.5;
    }
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let raw: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'symbol_regime.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let symbol_regimes: Value = serde_json::from_str(&raw).unwrap();
    let symbol_regime = symbol_regimes
        .get("BTCUSDT")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        matches!(symbol_regime, "trend" | "range" | "chaos"),
        "单标的 regime 必须是合法枚举值: {raw}"
    );
    let market_regime: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'market_regime.demo'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert!(
        market_regime.is_none(),
        "有效标的不足 6 个时不应写出 market_regime"
    );
}

#[tokio::test]
async fn record_regimes_writes_market_regime_with_full_quorum() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    let snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    let template = snapshot.markets[0].clone();
    let symbols = [
        "AAAUSDT", "BBBUSDT", "CCCUSDT", "DDDUSDT", "EEEUSDT", "FFFUSDT",
    ];
    let markets: Vec<_> = symbols
        .iter()
        .map(|symbol| {
            let mut market = template.clone();
            market.symbol = (*symbol).into();
            for candle in &mut market.candles {
                candle.high = 100.5;
                candle.low = 99.5;
            }
            market
        })
        .collect();
    let metrics: std::collections::BTreeMap<_, _> = markets
        .iter()
        .map(|market| {
            (
                market.symbol.as_str(),
                crate::providers::candle_metrics(&market.candles, crate::ai_analysis::ATR_PERIOD)
                    .unwrap(),
            )
        })
        .collect();
    let mut conn = db.lock();
    let tx = conn.transaction().unwrap();
    record_regimes(&tx, "demo", &markets, &metrics).unwrap();
    let market_regime: String = tx
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'market_regime.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        matches!(market_regime.as_str(), "trend" | "range" | "chaos"),
        "6 个有效标的应写出合法 market_regime: {market_regime}"
    );
    let raw: String = tx
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'symbol_regime.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let symbol_regimes: Value = serde_json::from_str(&raw).unwrap();
    for symbol in symbols {
        let value = symbol_regimes
            .get(symbol)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            matches!(value, "trend" | "range" | "chaos"),
            "{symbol} 的 regime 必须是合法枚举值: {raw}"
        );
    }
    tx.commit().unwrap();
}

#[tokio::test]
async fn single_symbol_persist_keeps_existing_market_regime() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    let runtime = test_runtime(&db);
    let mut snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    for candle in &mut snapshot.markets[0].candles {
        candle.high = 100.5;
        candle.low = 99.5;
    }
    upsert_state(&db.lock(), "market_regime.demo", "chaos").unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let value: String = db
        .lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'market_regime.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "chaos", "不足 quorum 不能覆盖上一轮 market_regime");
}

#[tokio::test]
async fn empty_symbol_regimes_keep_previous_values() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    let runtime = test_runtime(&db);
    let snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    upsert_state(&db.lock(), "symbol_regime.demo", r#"{"BTCUSDT":"range"}"#).unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let value: String = db
        .lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key = 'symbol_regime.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        value, r#"{"BTCUSDT":"range"}"#,
        "空 regime 映射不能清空历史记录"
    );
}

#[tokio::test]
async fn every_cycle_leaves_a_signal_audit_row() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let rows: Vec<(String, String, String, i64)> = conn
        .prepare("SELECT symbol, decision, reject_reason, repeats FROM signals WHERE mode='demo'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .flatten()
        .collect();
    assert!(!rows.is_empty(), "每轮扫描都必须留下信号审计行");
    assert!(
        rows.iter().any(|(_, decision, _, _)| decision == "opened"),
        "开仓那一刀要记成已开仓: {rows:?}"
    );
    assert!(
        rows.iter().all(|(_, _, reason, _)| !reason.is_empty()
            || rows.iter().any(|(_, decision, _, _)| decision == "opened")),
        "被拒的行必须写清楚原因: {rows:?}"
    );
}

#[tokio::test]
async fn net_edge_gate_blocks_and_writes_audit() {
    let (db, snapshot) = entry_fixture().await;
    db.lock()
        .execute(
            "UPDATE app_settings SET value=json_set(value,'$.min_expected_net_edge_bps',500.0) WHERE key='risk'",
            [],
        )
        .unwrap();
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let opened: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM signals WHERE mode='demo' AND decision='opened'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(opened, 0, "净边际门槛开启且高于预期时应阻止开仓");
    let (reason, features): (String, String) = conn
        .query_row(
            "SELECT reject_reason, features FROM signals \
             WHERE mode='demo' AND decision='rejected' AND reject_reason LIKE '%净边际不足%' LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(reason.contains("净边际不足"), "{reason}");
    assert!(
        features.contains("estimated_net_edge_after_cost_bps"),
        "审计特征必须包含扣成本后的净边际: {features}"
    );
}

#[tokio::test]
async fn gate_rejections_keep_preview_direction_score_and_stage() {
    let (db, mut snapshot) = entry_fixture().await;
    let market = &mut snapshot.markets[0];
    let len = market.candles.len();
    for candle in market.candles.iter_mut().take(len - 1).skip(len - 20) {
        candle.volume = 100.0;
    }
    market.candles.last_mut().unwrap().volume = 0.01;
    let symbol = market.symbol.clone();
    let state = serde_json::json!({
        "as_of": 0,
        "model_version": "nq-qxqy-1.0.0",
        "available": true,
        "reason": "",
        "signals": [{
            "symbol": symbol,
            "action": "long",
            "score": 0.8,
            "expected_edge_bps": 18.0,
            "horizon_bars": 8,
            "stop_distance_pct": 1.5,
            "invalidation_price": 98.0,
            "max_hold_minutes": 480,
            "factor_scores": [["trend", 0.6]]
        }]
    });
    {
        let conn = db.lock();
        conn.execute(
                "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES('model_signals.demo',?1,0)",
                [state.to_string()],
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let (direction, score, features): (String, f64, String) = conn
            .query_row(
                "SELECT direction, score, features FROM signals WHERE mode='demo' AND decision='rejected' \
                 AND reject_reason LIKE '%量能%' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert!(
        direction == "long" || direction == "short",
        "初筛拒绝行应保留预览方向: {direction}"
    );
    assert!(score.abs() > 0.0, "初筛拒绝行应保留预览评分: {score}");
    let value: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["stage"], "gate");
}

/// 模型专用测试：关闭多策略，隔离出单模型行为。
fn disable_ensemble(db: &Db) {
    db.lock()
            .execute(
                "INSERT INTO app_settings(key,value,updated_at) VALUES('strategy','{\"ensemble\":{\"enabled\":false}}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                [],
            )
            .unwrap();
}

#[tokio::test]
async fn flat_signal_never_reaches_ai_and_never_opens() {
    let (db, mut snapshot) = entry_fixture().await;
    disable_ensemble(&db);
    install_model_signal(&db, "demo", "BTCUSDT", "flat", 0.0);
    let market = &mut snapshot.markets[0];
    market.funding_rate = 0.0;
    market.open_interest_change_pct = 0.0;
    let reviewer = Arc::new(CountingReviewer::default());
    let runtime = test_runtime(&db).with_reviewer(reviewer.clone());
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(reviewer.calls(), 0, "无量化方向不得调用 AI");
    let conn = db.lock();
    let (direction, decision, reason, features, ai_action): (
        String,
        String,
        String,
        String,
        String,
    ) = conn
        .query_row(
            // 无入场信号时不得调用 AI、不得开仓，但仍要留 flat 审计。
            "SELECT direction, decision, reject_reason, features, ai_action \
                 FROM signals WHERE mode='demo' AND reject_reason LIKE '%多策略无入场信号%' \
                 ORDER BY id DESC LIMIT 1",
            [],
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
    assert_eq!(direction, "flat");
    assert_eq!(decision, "flat");
    assert_eq!(ai_action, "none");
    assert!(reason.contains("多策略无入场信号"), "拒绝原因: {reason}");
    let value: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["stage"], "model");
    assert_eq!(value["model_available"], true);
    assert_eq!(value["model_signal"], false);
    let positions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE mode='demo' AND status='open'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(positions, 0, "无量化方向不得开仓");
}

#[tokio::test]
async fn demo_signal_opens_once_with_sized_quantity_and_protection() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let (count, qty, leverage, sl, tp): (i64, f64, f64, f64, f64) = conn
            .query_row("SELECT COUNT(*),COALESCE(MAX(qty),0),COALESCE(MAX(leverage),0),COALESCE(MAX(sl_price),0),COALESCE(MAX(tp_price),0) FROM positions WHERE mode='demo' AND status='open' AND side='long'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))
            .unwrap();
    assert_eq!(count, 1);
    // 单仓保证金 10%：权益 10,000 × 10% × 5x / 价格 100 = 50。
    assert!((qty - 50.0).abs() < 1e-9, "qty={qty} leverage={leverage}");
    assert_eq!(leverage, 5.0);
    assert!(sl > 0.0 && sl < 100.0);
    assert!(tp > 100.0, "趋势仓开仓止盈价按 ATR 倍数预置");
    let orders: i64 = conn.query_row("SELECT COUNT(*) FROM orders WHERE purpose='entry' AND status='FILLED' AND reduce_only=0", [], |r| r.get(0)).unwrap();
    assert_eq!(orders, 1);
    let features: String = conn
        .query_row(
            "SELECT features FROM positions WHERE mode='demo' AND status='open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let features: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(
        features["ai_review"]["reviewed"], true,
        "开仓 AI 复核结论必须可追溯: {features}"
    );
    assert_eq!(features["ai_review"]["action"], "open_long");
    assert_eq!(
        features["ai_gate"]["loss_signature"], "passed",
        "开仓时必须记录通过的门禁快照: {features}"
    );
}

#[tokio::test]
async fn global_stop_not_used_at_entry() {
    // 仓位止盈止损率是运行时 ROI 预算，不应影响开仓时的 ATR 止损价。
    let (db_default, snapshot) = entry_fixture().await;
    let (db_high_stop, _) = entry_fixture().await;
    db_high_stop
            .lock()
            .execute(
                "UPDATE app_settings SET value=?1 WHERE key='risk'",
                [r#"{"min_leverage":10,"max_leverage":20,"margin_pct":10,"rsi_long_max":100.1,"global_stop_loss_pct":50,"global_take_profit_pct":80}"#],
            )
            .unwrap();
    for db in [&db_default, &db_high_stop] {
        let runtime = test_runtime(db);
        runtime.persist_snapshot("demo", &snapshot).unwrap();
    }
    let open_sl = |db: &Db| -> f64 {
        db.lock()
                .query_row(
                    "SELECT COALESCE(MAX(sl_price),0) FROM positions WHERE mode='demo' AND status='open'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
    };
    let default_sl = open_sl(&db_default);
    let high_stop_sl = open_sl(&db_high_stop);
    assert!(default_sl > 0.0, "默认配置应写入 ATR 止损价");
    assert_eq!(
        default_sl, high_stop_sl,
        "改 risk.global_stop_loss_pct 不应改变开仓止损价"
    );
}

#[tokio::test]
async fn live_entry_reconciles_after_restart_at_actual_fill_price() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.purpose, "entry");
    runtime
        .reserve_order(plan, "nq-entry-test", plan.qty)
        .unwrap();
    assert!(runtime
        .persist_snapshot("live", &snapshot)
        .unwrap()
        .is_empty());
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":42,"status":"FILLED","executedQty":"2","avgPrice":"100.1"}"#,
        ),
        (200, r#"{"algoId":12}"#),
        (200, r#"{"algoId":13}"#),
    ]);
    let restarted = test_runtime(&db);
    let failures = restarted
        .run_live_with(&live_creds(), &gateway, vec![])
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let urls = gateway.sent_urls();
    assert_eq!(
        urls.len(),
        4,
        "趋势仓同时挂止损与止盈腿：dualSide + entry + STOP_MARKET + TAKE_PROFIT_MARKET"
    );
    assert!(urls[0].contains("/fapi/v1/positionSide/dual"));
    assert!(urls[1].contains("origClientOrderId=nq-entry-test"));
    let conn = db.lock();
    let (stop_legs, tp_legs): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(SUM(purpose='stop_loss'),0), COALESCE(SUM(purpose='take_profit'),0) \
                 FROM orders WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((stop_legs, tp_legs), (1, 1));
    let position: (String, f64, f64, f64) = conn
        .query_row(
            "SELECT side,qty,entry_price,leverage FROM positions WHERE mode='live'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(position, ("long".into(), 2.0, 100.1, 5.0));
}

#[test]
fn live_order_type_fee_rate_uses_maker_only_for_post_only_entries() {
    let plan = |order_type: LiveOrderType, purpose: &str| LivePlan {
        symbol: "BTCUSDT".into(),
        position_side: "long".into(),
        side: "BUY".into(),
        qty: 1.0,
        purpose: purpose.into(),
        mark_price: 100.0,
        order_type,
        price: None,
        entry: None,
        features: None,
        decision_id: None,
    };
    assert_eq!(
        EngineRuntime::plan_fee_rate(&plan(LiveOrderType::LimitPostOnly, "entry"), 0.0005, 0.0002),
        0.0002,
        "maker 开仓成交用 maker 费率"
    );
    assert_eq!(
        EngineRuntime::plan_fee_rate(&plan(LiveOrderType::Market, "entry"), 0.0005, 0.0002),
        0.0005,
        "市价开仓仍用 taker 费率"
    );
    assert_eq!(
        EngineRuntime::plan_fee_rate(
            &plan(LiveOrderType::LimitPostOnly, "stop_loss"),
            0.0005,
            0.0002
        ),
        0.0005,
        "平仓始终是 taker，即使订单类型写着 LIMIT"
    );
}

#[tokio::test]
async fn live_order_type_limit_post_only_entry_waits_without_position_or_replan() {
    let (db, snapshot) = entry_fixture().await;
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1);
    let plan = plans[0].clone();
    assert_eq!(plan.order_type, LiveOrderType::LimitPostOnly);
    assert_eq!(plan.side, "BUY");
    let bid = snapshot.markets[0].bid;
    assert!(
        (plan.price.unwrap() - bid).abs() < 1e-9,
        "买单要挂在买一，拿到 {:?} 而非 {bid}",
        plan.price
    );

    let leverage = plan.entry.as_ref().unwrap().leverage.round() as i64;
    let leverage_body =
        Box::leak(format!(r#"{{"symbol":"BTCUSDT","leverage":{leverage}}}"#).into_boxed_str());
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, leverage_body),
        (
            200,
            r#"{"orderId":55,"status":"NEW","executedQty":"0","avgPrice":"0"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, vec![plan])
        .await
        .unwrap();
    assert!(failures.is_empty(), "挂单不是失败：{failures:?}");
    let urls = gateway.sent_urls();
    assert_eq!(urls.len(), 4, "挂单后同轮还会对账查询一次");
    assert_eq!(
        urls.iter().filter(|url| url.contains("type=LIMIT")).count(),
        1,
        "限价开仓只发一次，后续只是查询"
    );
    assert!(urls[2].contains("type=LIMIT"), "{}", urls[2]);
    assert!(urls[2].contains("timeInForce=GTX"), "{}", urls[2]);
    assert!(urls[2].contains("price=99.99"), "{}", urls[2]);
    assert!(urls[3].contains("origClientOrderId="), "{}", urls[3]);
    {
        let conn = db.lock();
        let (order_type, status): (String, String) = conn
            .query_row(
                "SELECT order_type,status FROM orders WHERE mode='live'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(order_type, "LIMIT", "reserve_order 不能继续写 MARKET");
        assert_eq!(status, "NEW");
        let positions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM positions WHERE mode='live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(positions, 0, "未成交的限价单不能当成已开仓");
    }
    let replanned = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert!(replanned.is_empty(), "挂单未完成时不能重复发单");
}

/// 用指定 AI 建议价跑一轮只做 Maker 的开仓规划，返回计划价与买一。
async fn limit_post_only_plan_with_ai_price(
    ai_entry_price: Option<f64>,
    use_entry_price: bool,
) -> (LivePlan, f64) {
    let (db, snapshot) = entry_fixture().await;
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    db.lock()
        .execute(
            "INSERT INTO app_settings(key,value,updated_at) VALUES('ai',?1,0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [format!(
                r#"{{"use_entry_price":{use_entry_price},"use_invalidation_price":false}}"#
            )],
        )
        .unwrap();
    let runtime = test_runtime(&db).with_reviewer(Arc::new(TestApproveReviewer(ai_entry_price)));
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1, "必须产出一张限价开仓计划");
    let bid = snapshot.markets[0].bid;
    (plans[0].clone(), bid)
}

#[tokio::test]
async fn live_limit_post_only_entry_uses_ai_entry_price_only_when_valid() {
    // 合法 AI 建议价要替代宿主买一挂单价，直接进入计划。
    let (plan, _) = limit_post_only_plan_with_ai_price(Some(99.95), true).await;
    assert_eq!(plan.order_type, LiveOrderType::LimitPostOnly);
    assert_eq!(plan.side, "BUY");
    assert_eq!(plan.price, Some(99.95), "合法 AI 建议价必须进入计划价");

    // 不在 tick 上的建议价按买单向下归整，归整后的价格进入计划。
    let (plan, _) = limit_post_only_plan_with_ai_price(Some(99.984), true).await;
    assert_eq!(plan.price, Some(99.98), "AI 建议价要按 tick 向下归整");

    // 高于现价（方向错误）与偏离超 0.5% 的建议价必须回退买一。
    let (plan, bid) = limit_post_only_plan_with_ai_price(Some(100.5), true).await;
    assert_eq!(plan.price, Some(bid), "反向建议价必须回退买一");
    let (plan, bid) = limit_post_only_plan_with_ai_price(Some(99.0), true).await;
    assert_eq!(plan.price, Some(bid), "偏离超限必须回退买一");
}

#[tokio::test]
async fn live_limit_post_only_ignores_ai_entry_price_when_switch_off() {
    // 开关关闭时即使 AI 建议价合法，也必须回退买一，保持旧行为。
    let (plan, bid) = limit_post_only_plan_with_ai_price(Some(99.95), false).await;
    assert_eq!(plan.price, Some(bid), "开关关闭必须回退买一");
}

#[tokio::test]
async fn live_order_type_limit_entry_rejection_is_not_resent() {
    let (db, snapshot) = entry_fixture().await;
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    let leverage = plans[0].entry.as_ref().unwrap().leverage.round() as i64;
    let leverage_body =
        Box::leak(format!(r#"{{"symbol":"BTCUSDT","leverage":{leverage}}}"#).into_boxed_str());
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, leverage_body),
        (
            400,
            r#"{"code":-2021,"msg":"Order would immediately match and take."}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(
        failures.iter().any(|failure| failure.contains("-2021")),
        "拒单原因必须上报：{failures:?}"
    );
    assert_eq!(gateway.sent_count(), 3, "挂单被拒必须放弃，不能追价改市价");
    let conn = db.lock();
    let (order_type, status): (String, String) = conn
        .query_row(
            "SELECT order_type,status FROM orders WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(order_type, "LIMIT");
    assert_eq!(status, "REJECTED");
    let positions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE mode='live'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(positions, 0);
}

#[tokio::test]
async fn live_order_type_unknown_entry_is_not_resent() {
    let (db, snapshot) = entry_fixture().await;
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    let leverage = plans[0].entry.as_ref().unwrap().leverage.round() as i64;
    let leverage_body =
        Box::leak(format!(r#"{{"symbol":"BTCUSDT","leverage":{leverage}}}"#).into_boxed_str());
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, leverage_body),
        (0, ""),
        (0, ""),
    ]);
    runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert_eq!(
        gateway.sent_count(),
        5,
        "未知结果只查询，绝不重发第二笔挂单"
    );
    let urls = gateway.sent_urls();
    assert_eq!(
        urls.iter().filter(|url| url.contains("type=LIMIT")).count(),
        1,
        "只有一笔真实的限价发单"
    );
    {
        let conn = db.lock();
        let status: String = conn
            .query_row("SELECT status FROM orders WHERE mode='live'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(status, "UNKNOWN");
        let positions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM positions WHERE mode='live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(positions, 0);
    }
    let replanned = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert!(replanned.is_empty(), "结果未知的挂单不能重复发单");
}

#[tokio::test]
async fn live_order_type_limit_fill_charges_the_maker_fee() {
    let (db, snapshot) = entry_fixture().await;
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    let leverage = plans[0].entry.as_ref().unwrap().leverage.round() as i64;
    let leverage_body =
        Box::leak(format!(r#"{{"symbol":"BTCUSDT","leverage":{leverage}}}"#).into_boxed_str());
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, leverage_body),
        (
            200,
            r#"{"orderId":66,"status":"FILLED","executedQty":"2","avgPrice":"99.5"}"#,
        ),
        (200, r#"{"algoId":101}"#),
        (200, r#"{"algoId":102}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let conn = db.lock();
    let (qty, entry_price, fees): (f64, f64, f64) = conn
        .query_row(
            "SELECT qty,entry_price,fees FROM positions WHERE mode='live' AND status='open'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((qty, entry_price), (2.0, 99.5));
    let expected = 2.0 * 99.5 * 0.0002;
    assert!(
        (fees - expected).abs() < 1e-12,
        "maker 成交手续费应为 {expected}，实际 {fees}"
    );
}

#[tokio::test]
async fn live_entry_requires_confirmed_leverage_before_sending_order() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, r#"{"symbol":"BTCUSDT","leverage":4}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(gateway.sent_count(), 2);
    assert!(gateway.sent_urls()[0].contains("/fapi/v1/positionSide/dual"));
    assert!(gateway.sent_urls()[1].contains("/fapi/v1/leverage"));
    let orders: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(orders, 0);
}

#[test]
fn leverage_limit_rejection_only_matches_limit_errors() {
    assert!(leverage_limit_rejection(
        &serde_json::json!({"code": -4028, "msg": "Leverage 12 is not valid for KITEUSDT"})
    )
    .is_some());
    assert!(leverage_limit_rejection(
        &serde_json::json!({"code": -2027, "msg": "Exceeded max position"})
    )
    .is_some());
    assert!(leverage_limit_rejection(
        &serde_json::json!({"code": -1003, "msg": "Too many requests"})
    )
    .is_none());
    assert!(leverage_limit_rejection(&serde_json::json!({})).is_none());
}

#[test]
fn leverage_fallback_prefers_exchange_cap_then_common_levels() {
    assert_eq!(
        leverage_fallback_candidates(12, Some(10)),
        vec![10, 5, 3, 1]
    );
    assert_eq!(leverage_fallback_candidates(4, Some(2)), vec![2, 1]);
    assert_eq!(leverage_fallback_candidates(12, None), vec![10, 5, 3, 1]);
    assert!(leverage_fallback_candidates(1, None).is_empty());
}

#[test]
fn leverage_downgrade_scales_qty_to_keep_margin() {
    assert!((scale_qty_for_leverage(3.0, 12, 10) - 2.5).abs() < 1e-12);
    assert_eq!(scale_qty_for_leverage(3.0, 10, 10), 3.0);
    assert_eq!(
        scale_qty_for_leverage(3.0, 5, 10),
        3.0,
        "交易所实际杠杆更高时不放大"
    );
}

#[test]
fn tiny_position_margin_is_rejected() {
    // KITE 13:55 的碎片仓：126 × 0.12626 / 10 = 1.59 USDT，目标 20.9 USDT。
    assert!(position_margin_too_small(126.0, 0.12626, 10.0, 104.5, 20.0));
    // AI 降仓到 50% 仍应放行：827 × 0.12626 / 10 ≈ 10.44 USDT。
    assert!(!position_margin_too_small(
        827.0, 0.12626, 10.0, 104.5, 20.0
    ));
    // 目标预算为 0 或参数非法时不拦截。
    assert!(!position_margin_too_small(1.0, 100.0, 10.0, 100.0, 0.0));
}

#[tokio::test]
async fn live_leverage_over_limit_downgrades_and_scales_qty() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime_with_events(&db);
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1);
    let target = plans[0].entry.as_ref().unwrap().leverage as i64;
    assert!(target > 2, "fixture 杠杆必须高于 2x，实际 {target}x");
    let original_qty = plans[0].qty;
    let scaled = scale_qty_for_leverage(original_qty, target, 2);
    let scaled = (scaled * 1000.0).floor() / 1000.0;
    let limit_body = Box::leak(
        format!(r#"{{"code":-4028,"msg":"Leverage {target} is not valid for BTCUSDT"}}"#)
            .into_boxed_str(),
    );
    let filled_body = Box::leak(
        format!(r#"{{"orderId":66,"status":"FILLED","executedQty":"{scaled}","avgPrice":"99.5"}}"#)
            .into_boxed_str(),
    );
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (400, limit_body),
        (
            200,
            r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":2}]}]"#,
        ),
        (200, r#"{"symbol":"BTCUSDT","leverage":2}"#),
        (200, filled_body),
        (200, r#"{"algoId":101}"#),
        (200, r#"{"algoId":102}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(
        failures.is_empty(),
        "降档成功不应记为执行失败: {failures:?}"
    );
    let urls = gateway.sent_urls();
    assert!(
        urls.iter()
            .any(|url| url.contains("/fapi/v1/leverageBracket")),
        "超限后必须查询交易所真实杠杆上限: {urls:?}"
    );
    let conn = db.lock();
    let (qty, leverage): (f64, f64) = conn
        .query_row(
            "SELECT qty, leverage FROM positions WHERE mode='live' AND status='open'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        (qty - scaled).abs() < 1e-9,
        "仓位必须按 2/{target} 缩量: qty={qty}, expected={scaled}"
    );
    assert!(
        (leverage - 2.0).abs() < 1e-9,
        "仓位杠杆必须是降档后的 2x: {leverage}"
    );
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE message LIKE '%已降至 2x%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(events > 0, "降档必须写事件");
}

fn seed_limit_entry_order(db: &Db, ts: i64, status: &str) {
    db.lock()
        .execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
                 client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
                 VALUES(?1,'BTCUSDT','BUY','LIMIT',1,99,?2,'entry','nq-entry-old','',0,'live',0)",
            (ts, status),
        )
        .unwrap();
}

#[tokio::test]
async fn limit_order_entry_is_canceled_after_timeout() {
    let db = test_db();
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    seed_limit_entry_order(&db, crate::now() - 300, "NEW");
    let runtime = test_runtime_with_events(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":9,"status":"NEW","executedQty":"0","avgPrice":"0"}"#,
        ),
        (
            200,
            r#"{"orderId":9,"status":"CANCELED","executedQty":"0","avgPrice":"0"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, vec![])
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        gateway.sent_count(),
        3,
        "超时后只查一次、撤一次，不能重发新单"
    );
    {
        let conn = db.lock();
        let status: String = conn
            .query_row(
                "SELECT status FROM orders WHERE client_order_id='nq-entry-old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "CANCELED", "超时未成交的 LIMIT 开仓必须标记撤销");
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM engine_events WHERE message LIKE '%已撤单%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(events > 0, "撤单必须写事件");
    }
    let inflight = {
        let mut conn = db.lock();
        let tx = conn.transaction().unwrap();
        EngineRuntime::live_entry_inflight(&tx, "BTCUSDT").unwrap()
    };
    assert!(!inflight, "撤单成功后同标的 inflight 必须解除");
}

#[tokio::test]
async fn limit_order_entry_is_not_canceled_before_timeout() {
    let db = test_db();
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    seed_limit_entry_order(&db, crate::now(), "NEW");
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":9,"status":"NEW","executedQty":"0","avgPrice":"0"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, vec![])
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(gateway.sent_count(), 2, "未超时不能发撤单请求");
    let status: String = db
        .lock()
        .query_row(
            "SELECT status FROM orders WHERE client_order_id='nq-entry-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "NEW");
}

#[tokio::test]
async fn limit_order_cancel_unknown_keeps_unknown_and_is_not_resent() {
    let db = test_db();
    set_engine_settings(
        &db,
        r#"{"enabled":true,"mode":"live","order_type":"limit_post_only"}"#,
    );
    seed_limit_entry_order(&db, crate::now() - 300, "NEW");
    let runtime = test_runtime_with_events(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":9,"status":"NEW","executedQty":"0","avgPrice":"0"}"#,
        ),
        (0, ""),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, vec![])
        .await
        .unwrap();
    assert!(
        failures.iter().any(|failure| failure.contains("撤单")),
        "撤单未知必须告警：{failures:?}"
    );
    assert_eq!(gateway.sent_count(), 3);
    assert!(
        gateway
            .sent_urls()
            .iter()
            .all(|url| !url.contains("type=LIMIT")),
        "撤单未知时绝不能重发开仓单"
    );
    let conn = db.lock();
    let status: String = conn
        .query_row(
            "SELECT status FROM orders WHERE client_order_id='nq-entry-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "UNKNOWN", "撤单未知时保持 UNKNOWN 等人工确认");
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE message LIKE '%保持 UNKNOWN%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(events > 0, "撤单未知必须写告警事件");
}

#[tokio::test]
async fn demo_entry_rejects_active_cooldown_and_existing_position() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    let now = crate::now();
    db.lock()
        .execute(
            "INSERT INTO cooldowns VALUES('BTCUSDT',?1,'loss','symbol')",
            [now + 60],
        )
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let entries = || {
        db.lock()
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE purpose='entry'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(entries(), 0);
    db.lock().execute_batch("UPDATE cooldowns SET until_ts=0; INSERT INTO positions(symbol,side,qty,entry_price,mark_price,mode,status) VALUES('BTCDOMUSDT','short',20,100,100,'demo','open');").unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(entries(), 0, "单仓模式下已有持仓必须拒绝新仓");
}

struct RejectReviewer;

impl crate::review::AiReviewer for RejectReviewer {
    fn review(
        &self,
        _proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Reject,
            reason: "test reject".to_string(),
            invalidation_price: Some(97.5),
            valid_bars: Some(6),
            data_quality: Some(0.3),
            rr_target: Some(0.5),
            entry_price: Some(99.8),
            invalidation_text: Some("跌破 97.5 失效".to_string()),
            risk_text: Some("高位放量；资金费率抬升".to_string()),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn ai_reject_prevents_entry_and_leaves_no_order() {
    let (db, snapshot) = entry_fixture().await;
    db.lock()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS ai_providers(id INTEGER PRIMARY KEY, enabled INTEGER); \
                 INSERT OR REPLACE INTO ai_providers(id,enabled) VALUES(1,1); \
                 INSERT INTO app_settings(key,value,updated_at) VALUES('ai','{\"enabled\":true}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at;",
            )
            .unwrap();
    let runtime = test_runtime(&db).with_reviewer(Arc::new(RejectReviewer));
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let orders: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE purpose='entry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(orders, 0, "AI 拒绝后不能产生订单");
    let (score, features): (f64, String) = db
        .lock()
        .query_row(
            "SELECT score, features FROM signals WHERE mode='demo' AND decision='rejected' \
                 ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(score > 0.0, "量化已过门槛时仍要保留真实评分: {score}");
    let value: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert!(
        value["stage"].is_null(),
        "量化已过门槛的行不能标成预评分: {value}"
    );
}

#[tokio::test]
async fn rejected_signal_persists_ai_meta_in_features() {
    let (db, snapshot) = entry_fixture().await;
    db.lock()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS ai_providers(id INTEGER PRIMARY KEY, enabled INTEGER); \
                 INSERT OR REPLACE INTO ai_providers(id,enabled) VALUES(1,1); \
                 INSERT INTO app_settings(key,value,updated_at) VALUES('ai','{\"enabled\":true}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at;",
            )
            .unwrap();
    let runtime = test_runtime(&db).with_reviewer(Arc::new(RejectReviewer));
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let features: String = db
        .lock()
        .query_row(
            "SELECT features FROM signals WHERE mode='demo' AND decision='rejected' \
                 ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["ai_dq"], 0.3, "拒单路径也要落 ai_dq: {value}");
    assert_eq!(value["ai_rr"], 0.5, "拒单路径也要落 ai_rr: {value}");
    assert_eq!(value["ai_vb"], 6, "拒单路径也要落 ai_vb: {value}");
    assert_eq!(value["ai_ip"], 97.5, "拒单路径也要落 ai_ip: {value}");
    assert_eq!(value["ai_ep"], 99.8, "拒单路径也要落 ai_ep: {value}");
    assert_eq!(
        value["ai_inv"], "跌破 97.5 失效",
        "拒单路径也要落 ai_inv: {value}"
    );
    assert_eq!(
        value["ai_risk"], "高位放量；资金费率抬升",
        "拒单路径也要落 ai_risk: {value}"
    );
}

#[tokio::test]
async fn demo_losing_close_starts_cooldown() {
    let (db, mut snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    snapshot.markets[0].mark_price = 95.0;
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let expiry: i64 = db
        .lock()
        .query_row(
            "SELECT until_ts FROM cooldowns WHERE symbol='BTCUSDT'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(expiry > crate::now());
}

fn risk_state(db: &Db, key: &str) -> Option<String> {
    db.lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .ok()
}

#[tokio::test]
async fn consecutive_losses_reach_limit_and_set_loss_halt() {
    let (db, mut snapshot) = entry_fixture().await;
    db.lock()
            .execute_batch(
                "UPDATE app_settings SET value=json_set(value,'$.consecutive_loss_limit',2,'$.cooldown_minutes',10) \
                 WHERE key='risk'; \
                 INSERT INTO engine_state(key,value) VALUES('consecutive_losses','1') \
                 ON CONFLICT(key) DO UPDATE SET value='1';",
            )
            .unwrap();
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    snapshot.markets[0].mark_price = 95.0;
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(
        risk_state(&db, "consecutive_losses").as_deref(),
        Some("2"),
        "亏损平仓必须累加连亏计数"
    );
    let until = risk_state(&db, "loss_halt_until")
        .and_then(|value| value.parse::<i64>().ok())
        .expect("达到连亏上限必须写冷静期截止时间");
    assert!(until > crate::now(), "冷静期必须指向未来");
}

#[tokio::test]
async fn profitable_close_resets_consecutive_losses() {
    let (db, mut snapshot) = entry_fixture().await;
    db.lock()
            .execute_batch(
                "UPDATE app_settings SET value=json_set(value,'$.consecutive_loss_limit',100,'$.cooldown_minutes',10) \
                 WHERE key='risk'; \
                 INSERT INTO engine_state(key,value) VALUES('consecutive_losses','3') \
                 ON CONFLICT(key) DO UPDATE SET value='3'; \
                 INSERT INTO engine_state(key,value) VALUES('loss_halt_until','9999999999') \
                 ON CONFLICT(key) DO UPDATE SET value='9999999999';",
            )
            .unwrap();
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    snapshot.markets[0].mark_price = 110.0;
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(
        risk_state(&db, "consecutive_losses").as_deref(),
        Some("0"),
        "盈利平仓必须清零连亏计数"
    );
    assert!(
        risk_state(&db, "loss_halt_until").is_none(),
        "盈利平仓必须清掉旧的冷静期"
    );
}

fn test_runtime_with_events(db: &Db) -> EngineRuntime {
    test_runtime_with_bus(db, crate::events::EventBus::new(Some(db.clone())))
}

/// 一笔已开仓的 demo 夹具：由标记价决定触发止损（亏损）还是止盈（盈利）。
/// 策略关掉部分止盈并把 ROI 门槛抬高，确保一轮里是一次整仓平仓。
async fn cooldown_position_fixture(mark: f64) -> (Db, crate::providers::TradingSnapshot) {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    db.lock()
            .execute_batch(
r#"ALTER TABLE positions ADD COLUMN ai_confidence REAL NOT NULL DEFAULT 0;
                ALTER TABLE positions ADD COLUMN ai_reason TEXT NOT NULL DEFAULT '';
                UPDATE app_settings SET value='{"enabled":true,"mode":"demo"}' WHERE key='engine';
                INSERT INTO app_settings VALUES('risk','{"cooldown_minutes":7,"symbol_cooldown_minutes":5,"consecutive_loss_limit":1}',0);
                INSERT INTO app_settings VALUES('strategy','{"partial_tp_at_r":0,"entry_threshold":2.0,"roi_table":[[0,1000]]}',0);
                INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,peak_price,initial_sl_price,signal_score,opened_at,status,mode)
                VALUES('BTCUSDT','long',0.5,100,100,95,105,100,95,0,1,'open','demo');"#,
            )
            .unwrap();
    let snapshot = DemoProvider::with_mark_price(mark)
        .snapshot()
        .await
        .unwrap();
    (db, snapshot)
}

#[tokio::test]
async fn losing_close_writes_global_cooldown_minutes() {
    let (db, snapshot) = cooldown_position_fixture(95.0).await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let now = crate::now();
    let conn = db.lock();
    let (until, kind): (i64, String) = conn
        .query_row(
            "SELECT until_ts, kind FROM cooldowns WHERE symbol='__global__'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(kind, "global");
    let remain = until - now;
    assert!(
        (7 * 60 - 10..=7 * 60).contains(&remain),
        "全局冷却应等于 risk.cooldown_minutes=7，实际剩余 {remain}s"
    );
    let (symbol_until, symbol_kind): (i64, String) = conn
        .query_row(
            "SELECT until_ts, kind FROM cooldowns WHERE symbol='BTCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(symbol_kind, "symbol");
    assert!(symbol_until > now, "symbol 冷却不能被全局冷却取代");
}

#[tokio::test]
async fn losing_close_below_consecutive_limit_does_not_freeze_other_symbols() {
    let (db, snapshot) = cooldown_position_fixture(95.0).await;
    db.lock()
            .execute(
                "UPDATE app_settings SET value='{\"cooldown_minutes\":7,\"symbol_cooldown_minutes\":5,\"consecutive_loss_limit\":4}' WHERE key='risk'",
                [],
            )
            .unwrap();
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let now = crate::now();
    let conn = db.lock();
    let global: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE kind='global'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(global, 0, "连亏未达上限时不能触发全局冷却");
    let symbol: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE symbol='BTCUSDT' AND kind='symbol' \
                 AND until_ts>?1",
            [now],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(symbol, 1, "亏损标的仍应进入单标的冷却");
    let consecutive: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='consecutive_losses'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(consecutive.as_deref(), Some("1"));
}

#[tokio::test]
async fn profitable_close_does_not_write_global_cooldown_minutes() {
    let (db, snapshot) = cooldown_position_fixture(110.0).await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let (status, reason): (String, String) = conn
        .query_row(
            "SELECT status, exit_reason FROM positions WHERE symbol='BTCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(reason, "take_profit", "本用例必须是一笔盈利的整仓平仓");
    let global: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE kind='global'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(global, 0, "盈利平仓不能触发全局冷却");
}

#[tokio::test]
async fn global_cooldown_minutes_blocks_entries_until_it_expires() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    db.lock()
        .execute(
            "INSERT INTO cooldowns VALUES('__global__',?1,'test','global')",
            [crate::now() + 600],
        )
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(entry_orders(&db), 0, "全局冷却内不能新开仓");
    db.lock()
        .execute(
            "UPDATE cooldowns SET until_ts=?1 WHERE kind='global'",
            [crate::now() - 1],
        )
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    assert_eq!(entry_orders(&db), 1, "全局冷却到期后必须恢复开仓");
}

#[tokio::test]
async fn global_cooldown_minutes_keeps_symbol_cooldown_independent() {
    let (db, snapshot) = cooldown_position_fixture(95.0).await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    {
        let conn = db.lock();
        conn.execute("UPDATE cooldowns SET until_ts=0 WHERE kind='global'", [])
            .unwrap();
    }
    // 下一轮会清掉过期的全局冷却；symbol 冷却仍在有效期内，不能被一起删掉。
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let global: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE kind='global'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(global, 0, "过期的全局冷却应被清理");
    let symbol: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cooldowns WHERE symbol='BTCUSDT' AND kind='symbol' \
                 AND until_ts>?1",
            [crate::now()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(symbol, 1, "symbol 冷却必须独立于全局冷却");
}

async fn halt_flatten_fixture(close_on_halt: bool) -> (Db, crate::providers::TradingSnapshot) {
    let (db, snapshot) = cooldown_position_fixture(100.0).await;
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [format!(
                r#"{{"enabled":true,"mode":"demo","close_on_halt":{close_on_halt}}}"#
            )],
        )
        .unwrap();
        // 回撤 66% 超过 50% 上限，稳定触发风控熔断。
        upsert_state(
            &conn,
            "equity_peak",
            &(snapshot.account.equity * 3.0).to_string(),
        )
        .unwrap();
    }
    (db, snapshot)
}

#[tokio::test]
async fn close_on_halt_flattens_positions_on_a_risk_halt() {
    let (db, snapshot) = halt_flatten_fixture(true).await;
    let runtime = test_runtime_with_events(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let (status, reason): (String, String) = conn
        .query_row(
            "SELECT status, exit_reason FROM positions WHERE symbol='BTCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "closed", "close_on_halt=true 必须平掉仓位");
    assert_eq!(reason, "halt_flatten");
    let purpose: String = conn
        .query_row(
            "SELECT purpose FROM orders WHERE mode='demo' AND reduce_only=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(purpose, "halt_flatten");
    let events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM engine_events WHERE message LIKE '%close_on_halt%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(events > 0, "熔断平仓必须写事件");
}

#[tokio::test]
async fn close_on_halt_false_leaves_positions_alone() {
    let (db, snapshot) = halt_flatten_fixture(false).await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let status: String = conn
        .query_row(
            "SELECT status FROM positions WHERE symbol='BTCUSDT'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open", "close_on_halt 默认 false 时不能动仓位");
    let closes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE purpose='halt_flatten'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(closes, 0);
}

#[tokio::test]
async fn close_on_halt_ignores_a_manual_halt() {
    let (db, snapshot) = halt_flatten_fixture(true).await;
    {
        let conn = db.lock();
        upsert_state(&conn, "equity_peak", "0").unwrap();
        upsert_state(&conn, "halted", "手动暂停").unwrap();
    }
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let status: String = conn
        .query_row(
            "SELECT status FROM positions WHERE symbol='BTCUSDT'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open", "手动熔断不能触发 close_on_halt");
    let raw: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='cycle_preview.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let preview: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(preview["halt_flatten"], false);
    assert!(
        preview["skipped"].as_str().unwrap().contains("熔断"),
        "手动熔断仍要拦扫描，只是不平仓"
    );
}

#[tokio::test]
async fn close_on_halt_dedupes_repeated_halts() {
    let (db, snapshot) = halt_flatten_fixture(true).await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    db.lock()
        .execute_batch(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,100,100,95,105,100,95,0,1,'open','demo');",
        )
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let closes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE purpose='halt_flatten'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(closes, 1, "同一段熔断期间只允许全平一次");
    let open: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE mode='demo' AND status='open'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open, 1, "去重后新仓不应被再次全平");
}

fn entry_qty(db: &Db) -> f64 {
    db.lock()
        .query_row(
            "SELECT qty FROM orders WHERE mode='demo' AND purpose='entry' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn ai_disabled_opens_quant_entry_with_half_scale() {
    let (base_db, base_snapshot) = entry_fixture().await;
    base_db
        .lock()
        .execute(
            "INSERT INTO app_settings(key,value,updated_at) \
                 VALUES('ai','{\"enabled\":true}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .unwrap();
    test_runtime(&base_db)
        .persist_snapshot("demo", &base_snapshot)
        .unwrap();
    let base_qty = entry_qty(&base_db);
    assert!(base_qty > 0.0, "AI 启用时应正常开仓");

    let (db, snapshot) = entry_fixture().await;
    db.lock()
        .execute(
            "INSERT INTO app_settings(key,value,updated_at) \
                 VALUES('ai','{\"enabled\":false}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .unwrap();
    test_runtime(&db)
        .persist_snapshot("demo", &snapshot)
        .unwrap();
    let qty = entry_qty(&db);
    assert!(qty > 0.0, "AI 关闭时量化信号必须照常开仓");
    assert!(
        (qty - base_qty).abs() < 1e-9,
        "AI 关闭时不再按 fail-open 降仓: base={base_qty}, qty={qty}"
    );
}

struct ErrorReviewer;

impl crate::review::AiReviewer for ErrorReviewer {
    fn review(
        &self,
        _proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        Err("timeout".to_string())
    }
}

#[tokio::test]
async fn ai_review_error_fails_closed() {
    let (db, snapshot) = entry_fixture().await;
    disable_ensemble(&db);
    test_runtime(&db)
        .with_reviewer(Arc::new(ErrorReviewer))
        .persist_snapshot("demo", &snapshot)
        .unwrap();
    let entry_count: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE mode='demo' AND purpose='entry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(entry_count, 0, "AI 复核失败必须 fail-closed 不开仓");
    let reason: String = db
        .lock()
        .query_row(
            "SELECT reject_reason FROM signals WHERE mode='demo' \
                 AND (reject_reason LIKE '%AI%' OR reject_reason LIKE '%fail-closed%') \
                 ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        reason.contains("AI 不可用") || reason.contains("fail-closed"),
        "拒绝原因要区分 AI 不可用: {reason}"
    );
}

#[derive(Default)]
struct CountingReviewer {
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingReviewer {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl crate::review::AiReviewer for CountingReviewer {
    fn review(
        &self,
        _proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Agree,
            reason: "counted approve".to_string(),
            ..Default::default()
        })
    }
}

fn score_draft(score: f64) -> EntryDraft {
    EntryDraft {
        symbol: "BTCUSDT".to_string(),
        side: "long".to_string(),
        quant_side: Some("long".to_string()),
        quant_score: Some(score),
        preview_side: Some("long".to_string()),
        preview_score: Some(score),
        quant_passed: true,
        leverage: 10.0,
        margin_pct: 10.0,
        stop_price: 95.0,
        take_profit: 110.0,

        regime: "unknown".to_string(),
        sub_regime: "unknown".to_string(),
        strategy_type: "trend".to_string(),
        regime_metrics: serde_json::json!({}),
        score,
        mark_price: 100.0,
        filter: crate::live::SymbolFilter::default(),
        features_text: "{}".to_string(),

        client_id: "test-entry".to_string(),
        decision_id: "demo:BTCUSDT:0:long".to_string(),

        gate_hits: serde_json::Value::Null,
        ai_side: String::new(),
        close_time: 0,
        model_signal: None,
    }
}

fn split_review(
    reviewer: &dyn crate::review::AiReviewer,
    drafts: Vec<EntryDraft>,
    cache: Option<&std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>>,
    now: i64,
) -> Vec<ReviewedDraft> {
    split_review_with_concurrency(reviewer, drafts, cache, now, 8)
}

fn split_review_with_concurrency(
    reviewer: &dyn crate::review::AiReviewer,
    drafts: Vec<EntryDraft>,
    cache: Option<&std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>>,
    now: i64,
    concurrency: usize,
) -> Vec<ReviewedDraft> {
    EngineRuntime::review_drafts(
        Some(reviewer),
        drafts,
        "demo",
        true,
        std::time::Duration::from_secs(120),
        cache,
        60,
        concurrency,
        now,
    )
}

/// 每个候选固定睡眠，用于验证中间区复核并发而不是串行等待。
struct SlowReviewer {
    calls: std::sync::atomic::AtomicUsize,
    delay: std::time::Duration,
    stagger: bool,
}

impl SlowReviewer {
    fn new(delay: std::time::Duration) -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            delay,
            stagger: false,
        }
    }

    fn staggered(delay: std::time::Duration) -> Self {
        Self {
            stagger: true,
            ..Self::new(delay)
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl crate::review::AiReviewer for SlowReviewer {
    fn review(
        &self,
        proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let delay = if self.stagger {
            // 序号越小睡得越久，完成顺序与输入顺序相反，便于校验还原。
            let rank = proposal
                .symbol
                .trim_start_matches("BTCUSDT")
                .parse::<u64>()
                .unwrap_or(0);
            self.delay * (3 - rank.min(3) as u32)
        } else {
            self.delay
        };
        std::thread::sleep(delay);
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Agree,
            reason: "slow approve".to_string(),
            ..Default::default()
        })
    }
}

fn labeled_drafts(count: usize, score: f64) -> Vec<EntryDraft> {
    (0..count)
        .map(|index| {
            let mut draft = score_draft(score);
            draft.symbol = format!("BTCUSDT{index}");
            draft.client_id = format!("draft-{index}");
            draft
        })
        .collect()
}

/// 交替快慢：偶数序号慢、奇数序号快，用于验证共享工作队列不会队头阻塞。
struct AlternatingReviewer;

impl crate::review::AiReviewer for AlternatingReviewer {
    fn review(
        &self,
        proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        let rank = proposal
            .symbol
            .trim_start_matches("BTCUSDT")
            .parse::<u64>()
            .unwrap_or(0);
        if rank % 2 == 0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Agree,
            reason: "alternating approve".to_string(),
            ..Default::default()
        })
    }
}

#[test]
fn work_queue_does_not_let_slow_bucket_block_fast_items() {
    let reviewer = AlternatingReviewer;
    let drafts = labeled_drafts(4, 0.6);
    let started = std::time::Instant::now();
    let reviewed = split_review_with_concurrency(&reviewer, drafts, None, 1_000, 2);
    let elapsed = started.elapsed();

    assert_eq!(reviewed.len(), 4);
    assert!(
        elapsed < std::time::Duration::from_millis(350),
        "共享队列应让快单先完成，而不是被 2 个慢单串成 400ms，实际 {elapsed:?}"
    );
}

#[test]
fn concurrent_review_does_not_serialize() {
    let reviewer = SlowReviewer::new(std::time::Duration::from_millis(50));
    let drafts = labeled_drafts(4, 0.6);
    let started = std::time::Instant::now();
    let reviewed = split_review_with_concurrency(&reviewer, drafts, None, 1_000, 4);
    let elapsed = started.elapsed();
    assert_eq!(reviewed.len(), 4);
    assert_eq!(reviewer.calls(), 4, "中间区每个候选都要真实复核");
    assert!(
        elapsed < std::time::Duration::from_millis(150),
        "4 个 50ms 复核应并发完成（而非 200ms 串行），实际 {elapsed:?}"
    );
}

#[test]
fn concurrent_review_keeps_order() {
    let reviewer = SlowReviewer::staggered(std::time::Duration::from_millis(10));
    let drafts = labeled_drafts(4, 0.6);
    let reviewed = split_review_with_concurrency(&reviewer, drafts, None, 1_000, 4);
    let order: Vec<String> = reviewed
        .iter()
        .map(|item| item.draft.client_id.clone())
        .collect();
    assert_eq!(
        order,
        vec!["draft-0", "draft-1", "draft-2", "draft-3"],
        "并发完成后必须按输入顺序还原"
    );
    assert!(reviewed.iter().all(|item| item.result.is_ok()));
}

#[test]
fn all_drafts_go_through_ai_review() {
    let reviewer = CountingReviewer::default();
    let reviewed = split_review(
        &reviewer,
        vec![score_draft(0.9), score_draft(0.2)],
        None,
        1_000,
    );
    assert_eq!(reviewer.calls(), 2, "评分不再决定是否跳过 AI");
    assert!(reviewed.iter().all(|item| item.result.is_ok()));
}

#[test]
fn review_budget_exhaustion_fails_closed_without_ai_calls() {
    let reviewer = CountingReviewer::default();
    // 预算为 0：进入 review_drafts 时已耗尽，所有候选都不得再发起 AI 调用。
    let reviewed = EngineRuntime::review_drafts(
        Some(&reviewer),
        vec![score_draft(0.6), score_draft(0.6)],
        "demo",
        true,
        std::time::Duration::ZERO,
        None,
        60,
        2,
        1_000,
    );
    assert_eq!(reviewer.calls(), 0, "预算耗尽后不得再调用 AI");
    assert_eq!(reviewed.len(), 2);
    for item in reviewed {
        let error = item.result.expect_err("预算耗尽必须 fail-closed");
        assert_eq!(error.action, "error");
        assert!(
            error.reason.contains("fail-closed"),
            "原因要能定位到 fail-closed: {}",
            error.reason
        );
    }
}

#[test]
fn shadow_mode_keeps_audit_but_discards_ai_execution() {
    let draft = score_draft(0.6);
    let proposal = draft.proposal();
    let mut ai = crate::review::apply_review(&proposal, None, false).unwrap();
    ai.reviewed = true;
    ai.action = "open_long".to_string();
    ai.reason = "AI 同意".to_string();
    ai.provider = Some("deepseek".to_string());
    ai.model = Some("deepseek-chat".to_string());
    ai.prompt_profile = Some("full".to_string());
    ai.scale = Some(0.5);
    ai.leverage = 3.0;
    ai.stop_price = 96.0;
    ai.invalidation_price = Some(97.0);
    let shadowed = EngineRuntime::shadow_reviews(vec![ReviewedDraft {
        draft,
        result: Ok(ai),
    }]);
    let entry = shadowed[0].result.as_ref().unwrap();
    assert_eq!(entry.side, "long");
    assert_eq!(entry.leverage, 10.0, "影子模式不得改杠杆");
    assert_eq!(entry.stop_price, 95.0, "影子模式不得改止损");
    assert_eq!(entry.scale, None, "影子模式不得缩仓");
    assert_eq!(entry.invalidation_price, None, "影子模式不得继承 AI 失效价");
    assert_eq!(entry.provider.as_deref(), Some("deepseek"));
}

#[test]
fn shadow_mode_opens_even_when_ai_rejects() {
    let draft = score_draft(0.6);
    let error = crate::review::ReviewError {
        reason: "AI 拒绝".to_string(),
        action: "reject".to_string(),
        invalidation_price: None,
        valid_bars: None,
        data_quality: None,
        rr_target: None,
        entry_price: None,
        invalidation_text: None,
        risk_text: None,
        scale: None,
        gate_hits: Vec::new(),
        latency: crate::review::AiLatency::default(),
        prompt_profile: Some("full".to_string()),
        provider: Some("deepseek".to_string()),
        model: Some("deepseek-chat".to_string()),
    };
    let shadowed = EngineRuntime::shadow_reviews(vec![ReviewedDraft {
        draft,
        result: Err(error),
    }]);
    let entry = shadowed[0].result.as_ref().unwrap();
    assert_eq!(entry.side, "long");
    assert_eq!(entry.action, "reject", "审计必须保留 AI 结论");
    assert!(entry.reason.contains("影子模式"));
    assert_eq!(entry.provider.as_deref(), Some("deepseek"));
}

#[test]

fn review_cache_hits_within_ttl() {
    let reviewer = CountingReviewer::default();
    let cache = std::sync::Mutex::new(std::collections::HashMap::new());
    let first = split_review(&reviewer, vec![score_draft(0.6)], Some(&cache), 1_000);
    assert!(first[0].result.is_ok(), "中区必须进入 AI 复核");
    assert_eq!(reviewer.calls(), 1, "首次中区必须调用 AI");
    let second = split_review(&reviewer, vec![score_draft(0.6)], Some(&cache), 1_030);
    assert!(second[0].result.is_ok());
    assert_eq!(reviewer.calls(), 1, "TTL 内命中缓存不再调用 AI");
}

#[test]
fn review_cache_expires_after_ttl() {
    let reviewer = CountingReviewer::default();
    let cache = std::sync::Mutex::new(std::collections::HashMap::new());
    split_review(&reviewer, vec![score_draft(0.6)], Some(&cache), 1_000);
    assert_eq!(reviewer.calls(), 1);
    let reviewed = split_review(&reviewer, vec![score_draft(0.6)], Some(&cache), 1_061);
    assert!(reviewed[0].result.is_ok());
    assert_eq!(reviewer.calls(), 2, "TTL 过期后必须重新调用 AI");
}

#[test]
fn review_cache_key_includes_mode() {
    assert_eq!(
        review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 1_700_000_000_000),
        "demo:BTCUSDT:long:12:100.0000:95.0000:110.0000:1700000000000",
        "评分按 0.05 粒度分桶并带价格/止损/止盈/信号 K 线"
    );
    assert_ne!(
        review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 1),
        review_cache_key("demo", "BTCUSDT", "long", 0.6, 101.0, 95.0, 110.0, 1),
        "价格变化后不得复用旧复核结论"
    );
    assert_ne!(
        review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 1),
        review_cache_key("live", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 1),
        "demo 与 live 不得共用缓存结论"
    );
    assert_ne!(
        review_cache_key("live", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 1),
        review_cache_key("live", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0, 2),
        "新 K 线必须重新复核，不能复用上一根 K 线的 AI 结论"
    );
}

#[test]
fn review_cache_symbol_clear_removes_only_that_symbol() {
    let cache: ReviewCacheMap = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let mut map = cache.lock().unwrap();
        for key in [
            "live:PONSUSDT:long:13:0.1461:0.1384:0.1557:1000",
            "live:BTCUSDT:long:13:100.0000:95.0000:110.0000:1000",
        ] {
            map.insert(
                key.to_string(),
                ReviewCache {
                    decision: crate::review::ReviewDecision::default(),
                    ts: 1,
                },
            );
        }
    }
    clear_review_cache_symbol(&cache, "ponsusdt");
    let map = cache.lock().unwrap();
    assert_eq!(map.len(), 1);
    assert!(map.keys().all(|key| key.contains("BTCUSDT")));
}

#[test]
fn trend_leverage_cap_covers_regime_switch_in_trend_only() {
    use crate::entry_strategies::StrategyKind;
    assert!(trend_leverage_cap_applies(
        StrategyKind::RegimeSwitch,
        &serde_json::json!({"regime": "trend"})
    ));
    assert!(!trend_leverage_cap_applies(
        StrategyKind::RegimeSwitch,
        &serde_json::json!({"regime": "range"})
    ));
    assert!(trend_leverage_cap_applies(
        StrategyKind::Breakout,
        &serde_json::json!({})
    ));
    assert!(!trend_leverage_cap_applies(
        StrategyKind::MeanReversion,
        &serde_json::json!({})
    ));
}

#[test]
fn overbought_chase_reason_rejects_extended_long_and_short() {
    let bands = Some((100.0, 5.0));
    let long = overbought_chase_reason("long", 108.0, 0.9, 0.75, bands, Some(74.0))
        .expect("价格越过布林上轨且高位超买应拒绝追多");
    assert!(long.contains("超买追多"), "{long}");
    assert_eq!(
        overbought_chase_reason("long", 108.0, 0.5, 0.75, bands, Some(74.0)),
        None,
        "区间位置不高时不算追高"
    );
    assert_eq!(
        overbought_chase_reason("long", 103.0, 0.9, 0.75, bands, Some(74.0)),
        None,
        "未越过布林上轨不触发"
    );
    let short = overbought_chase_reason("short", 92.0, 0.1, 0.75, bands, Some(25.0))
        .expect("价格跌破布林下轨且低位超卖应拒绝追空");
    assert!(short.contains("超卖追空"), "{short}");
}

#[test]
fn realtime_price_guard_rejects_large_drift() {
    assert!(realtime_price_guard_reason("PONSUSDT", 0.1460, 0.1470).is_some());
    assert!(realtime_price_guard_reason("PONSUSDT", 0.1460, 0.1458).is_none());
    assert!(realtime_price_guard_reason("PONSUSDT", 0.1460, 0.1460).is_none());
}

#[test]
fn manual_exit_block_requires_new_closed_bar() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); \
         INSERT INTO engine_state VALUES('manual_exit_ts.live.PONSUSDT','2000000000000',0);",
    )
    .unwrap();
    assert!(manual_exit_block_reason(
        &conn,
        "live",
        "PONSUSDT",
        1_999_999_000_000,
        2_000_010_000_000
    )
    .unwrap()
    .unwrap()
    .contains("新 K 线"));
    assert!(manual_exit_block_reason(
        &conn,
        "live",
        "PONSUSDT",
        2_000_000_000_000,
        2_000_010_000_000
    )
    .unwrap()
    .unwrap()
    .contains("新 K 线"));
    assert_eq!(
        manual_exit_block_reason(
            &conn,
            "live",
            "PONSUSDT",
            2_000_000_000_001,
            2_000_100_000_000
        )
        .unwrap(),
        None,
        "新 K 线收盘且过冷却窗口后放行"
    );
}

#[test]
fn loss_values_include_model_score_from_journal_snapshot() {
    let mut draft = score_draft(0.6);
    draft.features_text = serde_json::json!({
        "atr_pct": 2.6,
        "journal_snapshot": {"model_score": 0.6637}
    })
    .to_string();
    let values = draft.loss_values();
    assert_eq!(values.get("atr_pct"), Some(&2.6));
    assert_eq!(
        values.get("model_score"),
        Some(&0.6637),
        "败率条目的 model_score 必须从 journal_snapshot 展开"
    );
}

#[test]
fn review_event_message_classifies_rejections() {
    assert_eq!(
        EngineRuntime::review_event_message("败率特征门禁拒: 波动不足 atr_pct 0.5（阈值< 1.47）"),
        "败率特征门禁拒"
    );
    assert_eq!(
        EngineRuntime::review_event_message("AI 命中败率特征拒: #1"),
        "AI 命中败率特征拒"
    );
    assert_eq!(
        EngineRuntime::review_event_message("AI 不可用：复核预算已用完，按 fail-closed 不开仓"),
        "AI 不可用，按 fail-closed 跳过开仓"
    );
}

#[test]
fn exchange_rate_limit_is_not_reported_as_engine_panic() {
    assert!(is_exchange_rate_limit(
            "全部标的行情不可用：BTCUSDT: Unavailable(\"交易所 IP 被限流（HTTP 418，https://fapi.binance.com），900s 内暂停对外请求\")"
        ));
    assert!(is_exchange_rate_limit(
        "交易所请求失败 (/fapi/v1/premiumIndex, HTTP 418 I'm a teapot)"
    ));
    assert!(!is_exchange_rate_limit("交易所快照超时"));
}

struct ScaleReviewer {
    scale: Option<f64>,
}

impl crate::review::AiReviewer for ScaleReviewer {
    fn review(
        &self,
        _proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        Ok(crate::review::ReviewDecision {
            action: crate::review::ReviewAction::Agree,
            reason: "scale test".to_string(),
            scale: self.scale,
            ..Default::default()
        })
    }
}

async fn entry_with_scales(ai_scale: f64, vol_target_atr_pct: f64) -> (Db, f64, Value) {
    let (db, snapshot) = entry_fixture().await;
    db.lock()
        .execute(
            "INSERT INTO app_settings(key,value,updated_at) \
                 VALUES('ai','{\"enabled\":true}',0) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .unwrap();
    db.lock()
            .execute(
                "UPDATE app_settings SET value=?1 WHERE key='risk'",
                [format!(
                    r#"{{"min_leverage":10,"max_leverage":20,"margin_pct":10,"rsi_long_max":100.1,"vol_target_atr_pct":{vol_target_atr_pct}}}"#
                )],
            )
            .unwrap();
    test_runtime(&db)
        .with_reviewer(Arc::new(ScaleReviewer {
            scale: Some(ai_scale),
        }))
        .persist_snapshot("demo", &snapshot)
        .unwrap();
    let qty = entry_qty(&db);
    let features: String = db
        .lock()
        .query_row(
            "SELECT features FROM signals WHERE mode='demo' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    (db, qty, value)
}

#[tokio::test]
async fn margin_follows_risk_setting() {
    let (_base_db, base_qty, base_features) = entry_with_scales(1.0, 0.0).await;
    let (_boost_db, boost_qty, boost_features) = entry_with_scales(1.0, 1e9).await;
    assert_eq!(
        base_features["ai_review"]["margin_pct"],
        serde_json::json!(10.0),
        "保证金比例来自 risk.margin_pct"
    );
    assert_eq!(
        boost_features["ai_review"]["margin_pct"],
        serde_json::json!(10.0),
        "保证金不随 vol_target 或量化中枢放大"
    );
    assert_eq!(boost_qty, base_qty, "量化波动缩放不再改变下单数量");
}

#[tokio::test]
async fn ai_scale_only_affects_qty_not_margin_pct() {
    let (_full_db, full_qty, full_features) = entry_with_scales(1.0, 0.0).await;
    let (_half_db, half_qty, half_features) = entry_with_scales(0.5, 0.0).await;
    assert!(full_qty > 0.0 && half_qty > 0.0);
    assert!(
        (half_qty - full_qty * 0.5).abs() < 1e-9,
        "AI scale 必须只缩放下单数量: full={full_qty}, half={half_qty}"
    );
    assert_eq!(
        full_features["ai_review"]["margin_pct"],
        serde_json::json!(10.0),
        "保证金比例来自 risk.margin_pct"
    );
    assert_eq!(
        half_features["ai_review"]["margin_pct"],
        serde_json::json!(10.0),
        "AI scale 不得作用于 margin_pct"
    );
    assert_eq!(half_features["ai_review"]["scale"], serde_json::json!(0.5));
}

fn entry_orders(db: &Db) -> i64 {
    db.lock()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE mode='demo' AND purpose='entry'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn set_engine_settings(db: &Db, value: &str) {
    db.lock()
        .execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [value],
        )
        .unwrap();
}

fn install_model_signal(db: &Db, mode: &str, symbol: &str, action: &str, score: f64) {
    let signals = if action == "flat" {
        serde_json::json!([])
    } else {
        serde_json::json!([{
            "symbol": symbol,
            "action": action,
            "score": score,
            "expected_edge_bps": 18.0,
            "horizon_bars": 8,
            "stop_distance_pct": 1.5,
            "invalidation_price": 98.0,
            "max_hold_minutes": 480,
            "factor_scores": [["trend", 0.6]]
        }])
    };
    let state = serde_json::json!({
        "as_of": 0,
        "model_version": "nq-qxqy-1.0.0",
        "available": true,
        "reason": "",
        "signals": signals
    });
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES(?1,?2,0)",
            rusqlite::params![format!("model_signals.{mode}"), state.to_string()],
        )
        .unwrap();
}

async fn entry_fixture() -> (Db, crate::providers::TradingSnapshot) {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    db.lock().execute_batch(
            r#"            UPDATE app_settings SET value='{"enabled":true,"mode":"demo","max_positions":1}' WHERE key='engine';
            UPDATE engine_state SET value='true' WHERE key='enabled';
            ALTER TABLE positions ADD COLUMN ai_reason TEXT NOT NULL DEFAULT '';
            ALTER TABLE positions ADD COLUMN entry_slippage_bps REAL NOT NULL DEFAULT 0;
            INSERT OR IGNORE INTO app_settings(key,value,updated_at) VALUES('strategy','{"loss_signature":{"enabled":false}}',0);
            UPDATE app_settings SET value=json_set(value,'$.loss_signature.enabled',false) WHERE key='strategy';
            INSERT INTO app_settings VALUES('risk','{"min_leverage":10,"max_leverage":20,"margin_pct":10,"rsi_long_max":100.1}',0);
            CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY,enabled INTEGER,max_leverage INTEGER,tick_sz TEXT,min_sz TEXT,min_notional REAL);
            INSERT INTO trading_symbols VALUES('BTCUSDT',1,5,'0.01','0.001',5);
            CREATE TABLE IF NOT EXISTS cooldowns(symbol TEXT PRIMARY KEY,until_ts INTEGER,reason TEXT,kind TEXT);"#,
        ).unwrap();

    let mut snapshot = DemoProvider::with_mark_price(100.0)
        .snapshot()
        .await
        .unwrap();
    let market = &mut snapshot.markets[0];
    market.funding_rate = -0.001;
    market.open_interest_change_pct = 5.0;
    let len = market.candles.len();
    for (i, candle) in market.candles.iter_mut().enumerate() {
        let price = 100.0 - (len - i - 1) as f64 * 0.15;
        candle.open = price;
        candle.close = price;
        candle.high = price + 0.05;
        candle.low = price - 0.05;
    }
    install_model_signal(&db, "demo", "BTCUSDT", "long", 0.6);
    install_model_signal(&db, "live", "BTCUSDT", "long", 0.6);
    (db, snapshot)
}

#[tokio::test]
async fn run_blocking_review_works_on_current_thread_runtime() {
    assert_eq!(run_blocking_review(|| 42), 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_blocking_review_offloads_the_worker_on_multi_thread_runtime() {
    assert_eq!(run_blocking_review(|| 7), 7);
}

#[test]
fn unknown_order_backoff_is_short_and_increasing() {
    assert_eq!(RESOLVE_BACKOFF_MS, [150, 300, 600]);
    assert!(
        RESOLVE_BACKOFF_MS.iter().sum::<u64>() <= 1_050,
        "最坏等待必须远小于旧的 1.2s × 3"
    );
}

#[test]
fn flush_cycle_phases_writes_a_ring_sample_and_clears_buffers() {
    let db = test_db();
    let runtime = test_runtime(&db);
    runtime.set_cycle_mode("demo");
    runtime.begin_cycle_phases();
    runtime.record_phase("cycle", 12.5);
    runtime.record_phase("review", 3.0);
    runtime.flush_cycle_phases();

    let raw: String = db
        .lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key='cycle_phases.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let rows: Vec<Value> = serde_json::from_str(&raw).unwrap();
    assert_eq!(rows.last().unwrap()["cycle"], 12.5);
    assert_eq!(rows.last().unwrap()["review"], 3.0);
    assert!(
        runtime.cycle_phases.lock().unwrap().is_empty(),
        "落库后必须清空本轮缓冲"
    );
}

#[test]
fn venue_setup_cache_skips_repeated_leverage_but_not_changes() {
    let db = test_db();
    let runtime = test_runtime(&db);

    assert!(!runtime.leverage_cached("BTCUSDT", 10));
    runtime.mark_leverage("BTCUSDT", 10);
    assert!(runtime.leverage_cached("BTCUSDT", 10), "相同杠杆应命中缓存");
    assert!(
        !runtime.leverage_cached("BTCUSDT", 20),
        "杠杆变化必须重新设置"
    );
    runtime.forget_leverage("BTCUSDT");
    assert!(!runtime.leverage_cached("BTCUSDT", 10), "失败后必须失效");

    assert!(!runtime.isolated_cached("BTCUSDT"));
    runtime.mark_isolated("BTCUSDT");
    assert!(runtime.isolated_cached("BTCUSDT"));
}

#[tokio::test]
async fn persist_snapshot_writes_market_candles_and_metrics() {
    let (db, snapshot) = entry_fixture().await;
    let runtime = test_runtime(&db);
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let rows: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM market_candles", [], |r| r.get(0))
        .unwrap();
    assert!(rows > 0, "快照里的 K 线必须落库");
    let (metric_rows, funding): (i64, f64) = db
        .lock()
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(CASE WHEN symbol='BTCUSDT' THEN funding_rate END), 0) \
                 FROM market_metrics",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(metric_rows > 0, "资金费/OI/盘口快照必须落库");
    assert!(
        (funding + 0.001).abs() < 1e-12,
        "落库资金费率必须与快照一致"
    );
}

#[tokio::test]
async fn demo_cycle_closes_stop_loss_once_and_reports_the_fill() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL NOT NULL DEFAULT 0; \
                 ALTER TABLE positions ADD COLUMN ai_reason TEXT NOT NULL DEFAULT '';",
        )
        .unwrap();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"demo"}"#],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,51000,50000,60000,51000,50000,0.0,1,'open','demo');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    // 标记价跌破硬止损，管仓必须当轮平掉，不能等下一轮。
    let snapshot = DemoProvider::with_mark_price(50_000.0)
        .snapshot()
        .await
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    {
        let conn = db.lock();
        let (status, exit_reason, qty): (String, String, f64) = conn
            .query_row(
                "SELECT status, exit_reason, qty FROM positions WHERE symbol='BTCUSDT'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "closed");
        assert_eq!(exit_reason, "stop_loss");
        assert_eq!(qty, 0.0);
        let (purpose, reduce_only, price): (String, i64, f64) = conn
            .query_row(
                "SELECT purpose, reduce_only, price FROM orders WHERE mode='demo'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(purpose, "stop_loss");
        assert_eq!(reduce_only, 1);
        assert_eq!(price, 50_000.0);
    }
    let raw: String = db
        .lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key='cycle_preview.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let preview: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        preview["executed"][0]["reason"], "stop_loss",
        "预览里必须能看出当轮真的成交了"
    );
    // 同一份快照再跑一轮：仓位已平，不能重复下单。
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let orders: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM orders WHERE mode='demo'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(orders, 1, "已平的仓不能再产生第二笔平仓单");
}

#[tokio::test]
async fn demo_cycle_skips_stale_quotes() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"demo"}"#],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,51000,50000,60000,51000,50000,0.0,1,'open','demo');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let mut snapshot = DemoProvider::with_mark_price(50_000.0)
        .snapshot()
        .await
        .unwrap();
    // 停更行情上的标记价不是当前价，用它触发止损等于赌运气。
    for candle in &mut snapshot.markets[0].candles {
        candle.close_time -= 48 * 60 * 60 * 1_000;
    }
    let error = runtime.persist_snapshot("demo", &snapshot).unwrap_err();
    assert!(
        error.contains("K 线过期"),
        "过期 K 线必须整轮拒绝，不能拿旧标记价撮合: {error}"
    );
    let status: String = db
        .lock()
        .query_row("SELECT status FROM positions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "open", "停更行情上不能撮合");
}

struct FakeLiveGateway {
    replies: std::sync::Mutex<Vec<crate::live::GatewayReply>>,
    sent: std::sync::Mutex<Vec<String>>,
}

impl FakeLiveGateway {
    /// `(0, "")` 表示传输失败，其余按状态码+正文回包。
    fn new(replies: Vec<(u16, &str)>) -> Self {
        Self {
            replies: std::sync::Mutex::new(
                replies
                    .into_iter()
                    .map(|(status, body)| crate::live::GatewayReply {
                        status,
                        body: body.to_string(),
                        transport_failed: status == 0,
                    })
                    .collect(),
            ),
            sent: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    fn sent_urls(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }
}

impl crate::live::Gateway for FakeLiveGateway {
    fn send<'a>(
        &'a self,
        request: &'a crate::submit::PreparedRequest,
    ) -> crate::live::GatewayFuture<'a> {
        self.sent.lock().unwrap().push(request.url.clone());
        let mut replies = self.replies.lock().unwrap();
        let reply = if replies.is_empty() {
            crate::live::GatewayReply {
                status: 0,
                body: String::new(),
                transport_failed: true,
            }
        } else {
            replies.remove(0)
        };
        Box::pin(async move { reply })
    }
}

fn live_creds() -> LiveCreds {
    LiveCreds {
        base: "https://example.invalid".into(),
        api_key: "key".into(),
        secret: "secret".into(),
        recv_window_ms: 5_000,
    }
}

fn seed_live_position(db: &Db) {
    let conn = db.lock();
    // test_db 的持仓夹具早于 trades 生产 schema 字段，补齐 record_trade 读取的列。
    conn.execute_batch(
        "ALTER TABLE positions ADD COLUMN ai_confidence REAL NOT NULL DEFAULT 0; \
             ALTER TABLE positions ADD COLUMN ai_reason TEXT NOT NULL DEFAULT '';",
    )
    .unwrap();
    conn.execute(
        "UPDATE app_settings SET value=?1 WHERE key='engine'",
        [r#"{"enabled":true,"mode":"live"}"#],
    )
    .unwrap();
    conn.execute("UPDATE engine_state SET value='live' WHERE key='mode'", [])
        .unwrap();
    conn.execute_batch(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
             peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
             VALUES('BTCUSDT','long',0.5,51000,49000,49000,60000,51000,49000,0.0,1,'open','live');",
    )
    .unwrap();
}

async fn live_snapshot() -> crate::providers::TradingSnapshot {
    use crate::providers::{DemoProvider, PositionSnapshot, SnapshotProvider};
    let mut snapshot = DemoProvider::with_mark_price(49_000.0)
        .snapshot()
        .await
        .unwrap();
    // 交易所侧确实有这个仓：否则会被判成 venue_sync 直接关掉。
    snapshot.positions.push(PositionSnapshot {
        symbol: "BTCUSDT".into(),
        side: "long".into(),
        qty: 0.5,
        entry_price: 51_000.0,
    });
    snapshot
}

#[tokio::test]
async fn hedge_opposite_side_closes_the_missing_local_side() {
    use crate::providers::{DemoProvider, PositionSnapshot, SnapshotProvider};
    let db = test_db();
    seed_live_position(&db);
    let mut snapshot = DemoProvider::with_mark_price(49_000.0)
        .snapshot()
        .await
        .unwrap();
    snapshot.positions.clear();
    snapshot.positions.push(PositionSnapshot {
        symbol: "BTCUSDT".into(),
        side: "short".into(),
        qty: 0.5,
        entry_price: 49_000.0,
    });
    let conn = db.lock();
    let tx = conn.unchecked_transaction().unwrap();
    let closed = EngineRuntime::close_missing_positions(&tx, "live", &snapshot).unwrap();
    assert!(
        closed.is_empty(),
        "首次缺失只登记归因窗口，避免抢在 15s 成交归因前按标记价结算"
    );
    // 模拟 60 秒归因窗口已过仍无本地仓位。
    tx.execute(
        "UPDATE engine_state SET value=?1 WHERE key='venue_missing.live.BTCUSDT.long'",
        [(crate::now() - 61).to_string()],
    )
    .unwrap();
    let closed = EngineRuntime::close_missing_positions(&tx, "live", &snapshot).unwrap();
    assert_eq!(closed.len(), 1, "交易所有空头不代表本地的多头还在");
    assert_eq!(closed[0]["side"], "long");
    let marker: Option<String> = tx
        .query_row(
            "SELECT value FROM engine_state WHERE key='venue_missing.live.BTCUSDT.long'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert!(marker.is_none(), "结算成功后必须清理归因标记");
    let status: String = tx
        .query_row(
            "SELECT status FROM positions WHERE mode='live'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "closed");
    tx.rollback().unwrap();
}

#[tokio::test]
async fn a_position_missing_at_the_venue_is_closed_locally_with_a_trade() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    seed_live_position(&db);
    let runtime = test_runtime(&db);
    // 保护单在交易所被触发：快照里已经没有这个仓位。
    let snapshot = DemoProvider::with_mark_price(49_000.0)
        .snapshot()
        .await
        .unwrap();
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert!(plans.is_empty(), "交易所已无此仓，不能再发平仓单");
    // 首次只登记归因窗口：给 15s 归因任务按真实成交价平仓的机会。
    {
        let conn = db.lock();
        let status: String = conn
            .query_row(
                "SELECT status FROM positions WHERE mode='live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "open", "归因窗口内不能立即按标记价结算");
        conn.execute(
            "UPDATE engine_state SET value=?1 WHERE key='venue_missing.live.BTCUSDT.long'",
            [(crate::now() - 61).to_string()],
        )
        .unwrap();
    }
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert!(plans.is_empty(), "交易所已无此仓，不能再发平仓单");
    let conn = db.lock();
    let (status, exit_reason, exit_price): (String, String, f64) = conn
        .query_row(
            "SELECT status, exit_reason, exit_price FROM positions WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(exit_reason, "venue_sync");
    assert_eq!(exit_price, 49_000.0, "拿不到成交价时按标记价结算");
    let order_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(order_rows, 0, "交易所触发的平仓不该伪造委托");
    drop(conn);
    let raw: String = db
        .lock()
        .query_row(
            "SELECT value FROM engine_state WHERE key='cycle_preview.live'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let preview: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(preview["venue_closed"][0]["reason"], "venue_sync");
}

#[tokio::test]
async fn a_live_stop_is_submitted_settled_and_not_replanned() {
    let db = test_db();
    seed_live_position(&db);
    let runtime = test_runtime(&db);
    let snapshot = live_snapshot().await;
    let plans = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert_eq!(plans.len(), 1, "跌破硬止损必须产生平仓计划");
    assert_eq!(plans[0].side, "SELL");
    assert_eq!(plans[0].purpose, "stop_loss");

    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":77,"status":"FILLED","executedQty":"0.5","avgPrice":"49000"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(gateway.sent_count(), 2);
    assert!(gateway.sent_urls()[1].contains("reduceOnly=true"));
    assert!(!gateway.sent_urls()[1].contains("positionSide="));
    {
        let conn = db.lock();
        let (status, qty): (String, f64) = conn
            .query_row(
                "SELECT status, qty FROM positions WHERE mode='live'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "closed");
        assert_eq!(qty, 0.0);
        let (orders, order_status, exchange_id): (i64, String, String) = conn
                .query_row(
                    "SELECT COUNT(*), MAX(status), MAX(exchange_order_id) FROM orders WHERE mode='live'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
        assert_eq!(orders, 1, "预留行要被推进，不能插出第二条");
        assert_eq!(order_status, "FILLED");
        assert_eq!(exchange_id, "77");
    }
    // 仓位已平：同一份快照不会再生成计划，重复周期不会重复下单。
    let replanned = runtime.persist_snapshot("live", &snapshot).unwrap();
    assert!(replanned.is_empty(), "已平的仓不能再出平仓计划");
}

#[tokio::test]
async fn an_unknown_live_fill_is_confirmed_by_query_instead_of_resent() {
    let db = test_db();
    seed_live_position(&db);
    let runtime = test_runtime(&db);
    let plans = runtime
        .persist_snapshot("live", &live_snapshot().await)
        .unwrap();
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (0, ""),
        (
            200,
            r#"{"orderId":88,"status":"FILLED","executedQty":"0.5","avgPrice":"48990"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let urls = gateway.sent_urls();
    assert_eq!(urls.len(), 3, "写请求只发一次，之后是查询");
    assert!(urls[0].contains("/fapi/v1/positionSide/dual"));
    assert!(urls[1].contains("/fapi/v1/order?"));
    assert!(urls[2].contains("origClientOrderId="));
    let (status, exchange_id): (String, String) = db
        .lock()
        .query_row(
            "SELECT status, exchange_order_id FROM orders WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "FILLED");
    assert_eq!(exchange_id, "88");
}

#[tokio::test]
async fn a_rejected_live_order_keeps_the_position_and_reports_the_code() {
    let db = test_db();
    seed_live_position(&db);
    let runtime = test_runtime(&db);
    let plans = runtime
        .persist_snapshot("live", &live_snapshot().await)
        .unwrap();
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (400, r#"{"code":-2019,"msg":"Margin is insufficient."}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap();
    assert!(
        failures.iter().any(|failure| failure.contains("-2019")),
        "拒单原因必须上报：{failures:?}"
    );
    let conn = db.lock();
    let status: String = conn
        .query_row(
            "SELECT status FROM positions WHERE mode='live'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open", "被拒的平仓单不能改本地仓位");
    let order_status: String = conn
        .query_row("SELECT status FROM orders WHERE mode='live'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(order_status, "REJECTED");
}

#[tokio::test]
async fn protection_for_multiple_positions_is_sent_in_parallel_and_all_recorded() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"live"}"#],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,50500,49000,60000,51000,49000,0.0,1,'open','live'); \
                 INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('ETHUSDT','long',1.0,3000,2950,2800,3500,3000,2800,0.0,1,'open','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','BUY','MARKET',0.5,51000,'FILLED','entry','nq-btc','',0,'live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'ETHUSDT','BUY','MARKET',1.0,3000,'FILLED','entry','nq-eth','',0,'live');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, r#"{"orderId":201,"status":"NEW"}"#),
        (200, r#"{"orderId":202,"status":"NEW"}"#),
        (200, r#"{"orderId":203,"status":"NEW"}"#),
        (200, r#"{"orderId":204,"status":"NEW"}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let conn = db.lock();
    let (stop, take): (i64, i64) = conn
        .query_row(
            "SELECT SUM(purpose='stop_loss'), SUM(purpose='take_profit') \
                 FROM orders WHERE mode='live' AND status='ACCEPTED'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((stop, take), (2, 2), "两仓四条保护腿都要留痕");
}

#[tokio::test]
async fn protection_failure_is_reported_but_the_filled_leg_is_recorded() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"live"}"#],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,50500,49000,60000,51000,49000,0.0,1,'open','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','BUY','MARKET',0.5,51000,'FILLED','entry','nq-entry','',0,'live');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, r#"{"orderId":101,"status":"NEW"}"#),
        (400, r#"{"code":-2019,"msg":"Margin is insufficient."}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(
        failures.iter().any(|failure| failure.contains("保护单")),
        "止盈挂不上必须让调用方看到：{failures:?}"
    );
    let conn = db.lock();
    let (stop, take): (i64, i64) = conn
            .query_row(
                "SELECT SUM(purpose='stop_loss'), SUM(purpose='take_profit') FROM orders WHERE mode='live'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!(stop, 1, "挂上的那条腿要留痕");
    assert_eq!(take, 1, "失败的腿要留痕");
    let take_status: String = conn
        .query_row(
            "SELECT status FROM orders WHERE purpose='take_profit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(take_status, "REJECTED", "失败的腿不能记成已挂");
}

#[tokio::test]
async fn missing_take_profit_is_rearmed_even_when_stop_loss_is_accepted() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"live"}"#],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,50500,49000,60000,51000,49000,0.0,1,'open','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','BUY','MARKET',0.5,51000,'FILLED','entry','nq-entry','',0,'live');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let first = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, r#"{"orderId":101,"status":"NEW"}"#),
        (400, r#"{"code":-2019,"msg":"Margin is insufficient."}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &first, Vec::new())
        .await
        .unwrap();
    assert!(failures.iter().any(|failure| failure.contains("保护单")));

    // 第二轮只应补缺失的止盈腿；止损腿已 ACCEPTED，不能重复挂。
    let retry = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (200, r#"{"orderId":102,"status":"NEW"}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &retry, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        retry.sent_count(),
        2,
        "第二轮应只发「持仓模式 + 止盈」两条请求，实际 {:?}",
        retry.sent_urls()
    );
    let conn = db.lock();
    let (stop, take): (i64, i64) = conn
        .query_row(
            "SELECT SUM(purpose='stop_loss' AND status='ACCEPTED'), \
                 SUM(purpose='take_profit' AND status='ACCEPTED') \
                 FROM orders WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((stop, take), (1, 1), "止损只保留一条，止盈必须补挂成功");
}

#[tokio::test]
async fn an_unknown_close_is_reconciled_by_the_next_cycle() {
    let db = test_db();
    seed_live_position(&db);
    db.lock()
            .execute(
                "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
                 client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','SELL','MARKET',0.5,0,'UNKNOWN','stop_loss','nq-prev','',1,'live')",
                [],
            )
            .unwrap();
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":55,"status":"FILLED","executedQty":"0.5","avgPrice":"48800"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(gateway.sent_count(), 2, "先查模式，再查未知单，不重发");
    let conn = db.lock();
    let (status, exit_price): (String, f64) = conn
        .query_row(
            "SELECT status, exit_price FROM positions WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(exit_price, 48_800.0, "按交易所成交价结算");
    let (orders, order_status): (i64, String) = conn
        .query_row(
            "SELECT COUNT(*), MAX(status) FROM orders WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(orders, 1, "对账只推进原订单");
    assert_eq!(order_status, "FILLED");
}

#[tokio::test]
async fn reconciling_a_close_for_an_already_closed_position_only_updates_the_order() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,closed_at,exit_price,exit_reason,\
                 realized_pnl,fees,status,mode) \
                 VALUES('BTCUSDT','long',0,51000,49000,49000,60000,51000,49000,0.0,1,2,49000,'venue_sync',\
                 -100.0,0.5,'closed','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,\
                 exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','SELL','MARKET',0.5,0,'UNKNOWN','stop_loss','nq-prev','',1,'live');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (
            200,
            r#"{"orderId":66,"status":"FILLED","executedQty":"0.5","avgPrice":"49000"}"#,
        ),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let conn = db.lock();
    let (status, realized, fees): (String, f64, f64) = conn
        .query_row(
            "SELECT status, realized_pnl, fees FROM positions WHERE mode='live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "closed");
    assert_eq!(realized, -100.0, "已结算过的仓位不能再记一次盈亏");
    assert_eq!(fees, 0.5);
    let order_status: String = conn
        .query_row("SELECT status FROM orders WHERE mode='live'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(order_status, "FILLED");
}

#[tokio::test]
async fn an_inflight_close_blocks_a_second_plan_for_the_same_symbol() {
    let db = test_db();
    seed_live_position(&db);
    db.lock()
            .execute(
                "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
                 client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','SELL','MARKET',0.5,0,'UNKNOWN','stop_loss','nq-old','',1,'live')",
                [],
            )
            .unwrap();
    let runtime = test_runtime(&db);
    let plans = runtime
        .persist_snapshot("live", &live_snapshot().await)
        .unwrap();
    assert!(
        plans.is_empty(),
        "上一轮的平仓单还没结论，这轮再发就是重复平仓"
    );
}

#[tokio::test]
async fn an_unknown_protection_leg_is_recorded_and_never_rearmed() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) \
                 VALUES('BTCUSDT','long',0.5,51000,50500,49000,60000,51000,49000,0.0,1,'open','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) \
                 VALUES(1,'BTCUSDT','BUY','MARKET',0.5,51000,'FILLED','entry','nq-entry','',0,'live');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":false}"#),
        (0, ""),
        (0, ""),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(
        failures.iter().any(|failure| failure.contains("未知")),
        "{failures:?}"
    );
    let unknown: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE mode='live' AND status='UNKNOWN' \
                 AND purpose IN ('stop_loss','take_profit')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unknown, 2, "两条腿都要留下未知痕迹");

    let retry = FakeLiveGateway::new(vec![(200, r#"{"dualSidePosition":false}"#)]);
    let failures = runtime
        .run_live_with(&live_creds(), &retry, Vec::new())
        .await
        .unwrap();
    assert_eq!(retry.sent_count(), 1, "只查模式，未知保护腿不能重挂");
    assert!(retry.sent_urls()[0].contains("/fapi/v1/positionSide/dual"));
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn an_unreadable_position_mode_sends_no_orders() {
    let db = test_db();
    seed_live_position(&db);
    let runtime = test_runtime(&db);
    let plans = runtime
        .persist_snapshot("live", &live_snapshot().await)
        .unwrap();
    assert!(!plans.is_empty(), "没有计划就测不到停单");
    let gateway = FakeLiveGateway::new(vec![(500, r#"{"code":-1000}"#)]);
    let error = runtime
        .run_live_with(&live_creds(), &gateway, plans)
        .await
        .unwrap_err();
    assert!(error.contains("持仓模式"), "{error}");
    assert_eq!(gateway.sent_count(), 1);
    let orders: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(orders, 0, "模式不明不能发单");
}

#[tokio::test]
async fn hedge_mode_protects_each_side_of_the_same_symbol() {
    let db = test_db();
    db.lock()
            .execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode) VALUES \
                 ('BTCUSDT','long',0.5,51000,50500,49000,60000,51000,49000,0.0,1,'open','live'), \
                 ('BTCUSDT','short',0.4,50000,50500,52000,47000,50000,52000,0.0,1,'open','live'); \
                 INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode) VALUES \
                 (1,'BTCUSDT','BUY','MARKET',0.5,51000,'FILLED','entry','nq-long','',0,'live'), \
                 (1,'BTCUSDT','SELL','MARKET',0.4,50000,'FILLED','entry','nq-short','',0,'live');",
            )
            .unwrap();
    let runtime = test_runtime(&db);
    let gateway = FakeLiveGateway::new(vec![
        (200, r#"{"dualSidePosition":true}"#),
        (200, r#"{"algoId":1}"#),
        (200, r#"{"algoId":2}"#),
        (200, r#"{"algoId":3}"#),
        (200, r#"{"algoId":4}"#),
    ]);
    let failures = runtime
        .run_live_with(&live_creds(), &gateway, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let urls = gateway.sent_urls();
    assert_eq!(urls.len(), 5, "一次模式查询加四条保护腿");
    let long_legs = urls
        .iter()
        .filter(|url| url.contains("positionSide=LONG"))
        .count();
    let short_legs = urls
        .iter()
        .filter(|url| url.contains("positionSide=SHORT"))
        .count();
    assert_eq!((long_legs, short_legs), (2, 2));
    assert!(urls.iter().all(|url| !url.contains("reduceOnly=")));
    let recorded: i64 = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE purpose IN ('stop_loss','take_profit')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 4);

    let again = FakeLiveGateway::new(vec![(200, r#"{"dualSidePosition":true}"#)]);
    let failures = runtime
        .run_live_with(&live_creds(), &again, Vec::new())
        .await
        .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(again.sent_count(), 1, "两侧都已挂上，不能再补");
}

#[test]
fn reads_engine_interval_with_minimum_floor() {
    let db = test_db();
    let config = RuntimeConfig::from_db(&db);
    assert_eq!(config.interval_sec, MIN_INTERVAL_SEC as u64);
    assert!(!config.enabled);
}

#[tokio::test]
async fn disabled_tick_updates_heartbeat_and_clears_error() {
    let db = test_db();
    let runtime = test_runtime(&db);
    assert!(runtime.tick(&RuntimeConfig::from_db(&db)).await.is_ok());
    let conn = db.lock();
    let ts: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM engine_state WHERE key='last_cycle_ts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ts > 0);
    let error: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='last_error'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(error.is_empty());
}

#[tokio::test]
async fn enabled_tick_refuses_to_fake_cycle_and_records_error() {
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"live","cycle_interval_sec":15}"#],
        )
        .unwrap();
        conn.execute_batch("INSERT OR REPLACE INTO engine_state VALUES ('mode','live',0); INSERT INTO engine_state VALUES ('last_cycle_ts','123',0), ('last_cycle_ms','7',0);").unwrap();
    }
    let runtime = test_runtime(&db);
    assert!(runtime.tick(&RuntimeConfig::from_db(&db)).await.is_err());
    let conn = db.lock();
    let error: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='last_error'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(error.contains("未配置实盘"), "实际错误: {error}");
    let successful_ts: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='last_cycle_ts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successful_ts, "123");
    let previous_ms: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='last_cycle_ms'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(previous_ms, "7", "失败的一轮不能刷新成功周期耗时");
}

#[tokio::test]
async fn snapshot_is_persisted_without_marking_execution_successful() {
    let db = test_db();
    let runtime = test_runtime(&db);
    runtime
        .refresh_snapshot("demo", &crate::providers::DemoProvider::new())
        .await
        .unwrap();
    let conn = db.lock();
    let raw: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='snapshot.demo'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let snapshot: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(snapshot["markets"][0]["symbol"], "BTCUSDT");
    assert_eq!(snapshot["account"]["equity"], 10_000.0);
    assert_eq!(snapshot["positions"], serde_json::json!([]));
    let raw_metrics: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='candle_metrics.demo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let metrics: Value = serde_json::from_str(&raw_metrics).unwrap();
    assert_eq!(metrics["BTCUSDT"]["atr_pct"], 0.0);
    assert_eq!(metrics["BTCUSDT"]["vol_ratio"], 1.0);
    assert!(conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='last_cycle_ts'",
            [],
            |r| r.get::<_, String>(0)
        )
        .is_err());
}

#[tokio::test]
async fn position_differences_are_scoped_to_mode_symbol_and_side() {
    let db = test_db();
    db.lock()
            .execute_batch(
                "INSERT INTO positions(symbol, side, qty, mode, status) VALUES ('BTCUSDT','long',2,'demo','open'),
                 ('BTCUSDT','short',1,'demo','open'), ('ETHUSDT','long',4,'live','open'),
                 ('SOLUSDT','short',1,'demo','closed');",
            )
            .unwrap();
    let runtime = test_runtime(&db);
    use crate::providers::{DemoProvider, PositionSnapshot, SnapshotProvider};
    let mut snapshot = DemoProvider::new().snapshot().await.unwrap();
    snapshot.positions.push(PositionSnapshot {
        symbol: "BTCUSDT".into(),
        side: "short".into(),
        qty: 1.0,
        entry_price: 100.0,
    });
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    let conn = db.lock();
    let raw: String = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='position_differences.demo'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["differences"],
        serde_json::json!([
            {"symbol":"BTCUSDT","side":"long","local_qty":2.0,"venue_qty":0.0}
        ])
    );
    let rows: u32 = conn
        .query_row(
            "SELECT COUNT(*) FROM positions WHERE status='open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 3);
}

#[tokio::test]
async fn rejected_snapshot_timestamp_rolls_back_snapshot() {
    let db = test_db();
    db.lock()
            .execute_batch(
                "INSERT INTO positions(symbol, side, qty, mode, status) VALUES ('BTCUSDT','long',-1,'demo','open');
             CREATE TRIGGER reject_timestamp BEFORE INSERT ON engine_state
             WHEN NEW.key = 'snapshot_ts.demo' BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
            )
            .unwrap();
    let runtime = test_runtime(&db);
    assert!(runtime
        .refresh_snapshot("demo", &crate::providers::DemoProvider::new())
        .await
        .is_err());
    let exists: bool = db
        .lock()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_state WHERE key='snapshot.demo')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!exists);
}

#[tokio::test]
async fn stop_signal_interrupts_the_interval_wait() {
    let db = test_db();
    let (tx, rx) = stop_channel();
    let task = tokio::spawn(test_runtime(&db).run(rx));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let has_tick = db
                .lock()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM engine_state WHERE key='last_cycle_ts')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap();
            if has_tick {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("首次停用 tick 应及时写入心跳");
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("停止信号应打断周期等待")
        .unwrap();
}

#[tokio::test]
async fn already_stopped_worker_does_not_write_a_tick() {
    let db = test_db();
    let (tx, rx) = stop_channel();
    tx.send(true).unwrap();
    test_runtime(&db).run(rx).await;
    let writes: i64 = db.lock().query_row("SELECT count(*) FROM engine_state WHERE key IN ('last_cycle_ts', 'last_cycle_ms', 'last_error')", [], |r| r.get(0)).unwrap();
    assert_eq!(writes, 0, "收到停止信号后不能执行新的周期");
}

#[tokio::test]
async fn closing_a_demo_trade_triggers_review_and_preserves_features() {
    use crate::providers::{DemoProvider, SnapshotProvider};
    let db = test_db();
    {
        let conn = db.lock();
        conn.execute_batch(
            "ALTER TABLE positions ADD COLUMN ai_confidence REAL NOT NULL DEFAULT 0; \
                 ALTER TABLE positions ADD COLUMN ai_reason TEXT NOT NULL DEFAULT '';",
        )
        .unwrap();
        conn.execute(
            "UPDATE app_settings SET value=?1 WHERE key='engine'",
            [r#"{"enabled":true,"mode":"demo"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO app_settings VALUES('evolution',\
                 '{\"enabled\":true,\"review_on_close\":true}',0)",
            [],
        )
        .unwrap();
        conn.execute_batch(
                "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,sl_price,tp_price,\
                 peak_price,initial_sl_price,signal_score,opened_at,status,mode,features) \
                 VALUES('BTCUSDT','long',0.5,51000,51000,50000,60000,51000,50000,0.0,1,'open','demo',\
                 '{\"note\":\"keep\"}');",
            )
            .unwrap();
    }
    let runtime = test_runtime(&db);
    let snapshot = DemoProvider::with_mark_price(50_000.0)
        .snapshot()
        .await
        .unwrap();
    runtime.persist_snapshot("demo", &snapshot).unwrap();
    {
        let conn = db.lock();
        let (features, trade_id): (String, i64) = conn
            .query_row(
                "SELECT features, trade_id FROM positions WHERE symbol='BTCUSDT'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(trade_id > 0, "平仓成交必须回填到仓位");
        let trade_features: String = conn
            .query_row(
                "SELECT features FROM trades WHERE id=?1",
                [trade_id],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&trade_features).unwrap();
        assert_eq!(parsed["entry_snapshot"]["note"], serde_json::json!("keep"));
        assert!(
            features.contains("note"),
            "仓位开仓现场快照本身不能被平仓证据覆盖"
        );
    }
    let mut seen = false;
    for _ in 0..100 {
        {
            let conn = db.lock();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM engine_events WHERE category='evolution'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if count > 0 {
                seen = true;
            }
        }
        if seen {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        seen,
        "平仓提交后必须触发复盘并留下事件（样本不足时记录跳过原因）"
    );
}

fn combo_db(positions: &[(&str, &str, f64, f64)]) -> Db {
    let db = test_db();
    {
        let conn = db.lock();
        for (symbol, side, qty, mark) in positions {
            conn.execute(
                    "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,status,mode) VALUES(?1,?2,?3,?4,?4,'open','demo')",
                    (symbol, side, qty, mark),
                )
                .unwrap();
        }
    }
    db
}

fn combo_snapshot() -> crate::providers::TradingSnapshot {
    crate::providers::TradingSnapshot {
        markets: Vec::new(),
        account: crate::providers::AccountSnapshot {
            equity: 10_000.0,
            wallet: 10_000.0,
            available_balance: 10_000.0,
        },
        positions: Vec::new(),
        open_orders: Vec::new(),
    }
}

fn combo_check(db: &Db, symbol: &str, side: &str) -> Result<Option<String>, String> {
    let mut conn = db.lock();
    let tx = conn.transaction().unwrap();
    EngineRuntime::entry_allowed(&tx, "demo", &combo_snapshot(), symbol, side, 1_000)
}

#[test]
fn entry_allowed_reads_max_positions_from_engine_settings() {
    let db = combo_db(&[("ETHUSDT", "long", 1.0, 1_000.0)]);
    db.lock()
        .execute(
            "UPDATE app_settings SET value=json_set(value,'$.max_positions',2) WHERE key='engine'",
            [],
        )
        .unwrap();
    let reason = combo_check(&db, "SOLUSDT", "short").unwrap();
    assert!(reason.is_none(), "上限 2 时 1 个持仓应放行: {reason:?}");
    let reason = combo_check(&db, "ETHUSDT", "short").unwrap();
    assert!(
        reason.unwrap_or_default().contains("已有持仓"),
        "同一标的不得重复开仓"
    );
}

#[test]
fn local_day_bounds_follow_engine_timezone() {
    let now = 1_800_000_000_i64;
    let (start, end) = local_day_bounds(now, 8);
    assert_eq!(end - start, 86_400);
    assert!(start <= now && now < end);
    assert_eq!((start + 8 * 3_600).rem_euclid(86_400), 0);
    let (start_utc, _) = local_day_bounds(now, 0);
    assert_eq!(start_utc, now.div_euclid(86_400) * 86_400);
    assert!((end - now) <= 86_400);
}

#[test]
fn entry_allowed_enforces_daily_entry_limit_by_local_day() {
    let db = combo_db(&[]);
    db.lock()
        .execute(
            "INSERT OR REPLACE INTO app_settings(key,value,updated_at) \
             VALUES('risk','{\"max_daily_entries\":2}',0)",
            [],
        )
        .unwrap();
    let now = 1_800_000_000_i64;
    let (local_day_start, _) = local_day_bounds(now, 8);
    {
        let conn = db.lock();
        let insert = |ts: i64, status: &str, purpose: &str, mode: &str| {
            conn.execute(
                "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
                 client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
                 VALUES(?1,'BTCUSDT','BUY','MARKET',1,100,?2,?3,?4,'',0,?5,0)",
                (ts, status, purpose, format!("c-{ts}-{status}"), mode),
            )
            .unwrap();
        };
        // 仅统计同一 mode 下、当天、entry 目的且未失败/撤销的订单。
        insert(now - 30, "FILLED", "entry", "demo");
        insert(now - 20, "FILLED", "entry", "demo");
        insert(now - 10, "REJECTED", "entry", "demo");
        insert(now - 40, "CANCELED", "entry", "demo");
        insert(local_day_start - 60, "FILLED", "entry", "demo");
        insert(now - 5, "FILLED", "entry", "live");
        insert(now - 5, "FILLED", "close", "demo");
    }
    let mut conn = db.lock();
    let tx = conn.transaction().unwrap();
    let reason =
        EngineRuntime::entry_allowed(&tx, "demo", &combo_snapshot(), "SOLUSDT", "short", now)
            .unwrap();
    assert!(
        reason
            .as_deref()
            .unwrap_or_default()
            .contains("今日开仓 2 笔已达每日上限 2"),
        "达到当日上限必须拒绝开仓: {reason:?}"
    );
}

#[test]
fn max_positions_limit_rejects_when_full() {
    let db = combo_db(&[
        ("ETHUSDT", "long", 1.0, 1_000.0),
        ("BTCUSDT", "long", 1.0, 1_000.0),
    ]);
    let reason = combo_check(&db, "SOLUSDT", "short").unwrap();
    assert!(
        reason.unwrap_or_default().contains("持仓数"),
        "达到最大持仓数时必须拒绝新仓"
    );
}

#[tokio::test]
async fn live_leg_plans_build_loss_and_profit_hedge_orders() {
    let (db, mut snapshot) = entry_fixture().await;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,sl_price,tp_price,\
         status,mode,opened_at) VALUES('BTCUSDT','long',1.0,100,91,10,90,110,'open','live',?1)",
        [crate::now()],
    )
    .unwrap();
    snapshot.markets[0].mark_price = 91.0;
    let loss_cfg = serde_json::json!({
        "loss_hedge_enabled": true,
        "loss_hedge_trigger_ratio": 0.2,
        "loss_hedge_ratio": 0.5,
        "loss_hedge_stop_r": 0.5,
    });
    let tx = conn.unchecked_transaction().unwrap();
    let plans = EngineRuntime::live_leg_plans(&tx, &loss_cfg, &snapshot).unwrap();
    tx.commit().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].purpose, "loss_hedge");
    assert_eq!(plans[0].position_side, "short");
    assert_eq!(plans[0].side, "SELL");
    assert!((plans[0].qty - 0.5).abs() < 1e-9);
    // 主仓 entry 100 / sl 90 => R = 10；子腿以 91 开空：tp = 90，sl = 91 + 0.5×10。
    let entry = plans[0].entry.as_ref().unwrap();
    assert!((entry.take_profit - 90.0).abs() < 1e-9);
    assert!((entry.stop - 96.0).abs() < 1e-9);

    snapshot.markets[0].mark_price = 119.0;
    conn.execute(
        "UPDATE positions SET mark_price=119,tp_price=120 WHERE mode='live' AND status='open'",
        [],
    )
    .unwrap();
    let hedge_cfg = serde_json::json!({
        "loss_hedge_enabled": false,
        "profit_hedge_enabled": true,
        "profit_hedge_trigger_ratio": 0.2,
        "profit_hedge_ratio": 0.5,
    });
    let tx = conn.unchecked_transaction().unwrap();
    let plans = EngineRuntime::live_leg_plans(&tx, &hedge_cfg, &snapshot).unwrap();
    tx.commit().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].purpose, "profit_hedge");
    assert_eq!(plans[0].position_side, "short");
    assert_eq!(plans[0].side, "SELL");
    assert!((plans[0].qty - 0.5).abs() < 1e-9);
    // 主仓 entry 100 / sl 90 / tp 120 => 止损 10%、止盈 20%，
    // 子腿以标记价 119 反向开仓：sl = 119×1.10，tp = 119×0.80。
    let entry = plans[0].entry.as_ref().unwrap();
    assert!((entry.stop - 130.9).abs() < 1e-9);
    assert!((entry.take_profit - 95.2).abs() < 1e-9);
}

#[tokio::test]
async fn live_hedge_fill_recomputes_levels_at_actual_price() {
    let (db, _snapshot) = entry_fixture().await;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,sl_price,tp_price,\
         status,mode,opened_at) VALUES('BTCUSDT','long',1.0,100,119,10,90,120,'open','live',?1)",
        [crate::now()],
    )
    .unwrap();
    let parent_id = conn.last_insert_rowid();
    let terms = EntryTerms {
        leverage: 10.0,
        stop: 128.7,
        take_profit: 93.6,
        score: 0.0,
        invalidation_price: None,
    };
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,0)",
        (
            "entry_terms.cid-hedge",
            serde_json::to_string(&terms).unwrap(),
        ),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,0)",
        (
            "entry_features.cid-hedge",
            crate::rescue::leg_features("hedge", parent_id),
        ),
    )
    .unwrap();
    drop(conn);

    let plan = LivePlan {
        symbol: "BTCUSDT".into(),
        position_side: "short".into(),
        side: "SELL".into(),
        qty: 0.5,
        purpose: "profit_hedge".into(),
        mark_price: 117.0,
        order_type: LiveOrderType::Market,
        price: None,
        entry: Some(terms),
        features: Some(crate::rescue::leg_features("hedge", parent_id)),
        decision_id: None,
    };
    let runtime = test_runtime(&db);
    runtime
        .settle_live(
            &plan,
            "cid-hedge",
            0.5,
            0.0005,
            &crate::live::Reply::Filled {
                order_id: "2".into(),
                executed_qty: 0.5,
                avg_price: 118.0,
            },
            5,
        )
        .unwrap();

    let (sl, tp): (f64, f64) = db
        .lock()
        .query_row(
            "SELECT sl_price,tp_price FROM positions WHERE id!=?1 AND mode='live'",
            [parent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    // 主仓 10% 止损 / 20% 止盈，按真实成交价 118 重算，而不是计划价 117。
    assert!((sl - 129.8).abs() < 1e-9);
    assert!((tp - 94.4).abs() < 1e-9);
}

#[tokio::test]
async fn live_loss_hedge_fill_recomputes_levels_at_actual_price() {
    let (db, _snapshot) = entry_fixture().await;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,sl_price,tp_price,\
         status,mode,opened_at) VALUES('BTCUSDT','long',1.0,100,91,10,90,110,'open','live',?1)",
        [crate::now()],
    )
    .unwrap();
    let parent_id = conn.last_insert_rowid();
    // 计划按标记价 91 估算：主仓 R=10、stop_r=0.5 => sl = 96、tp = 90。
    let terms = EntryTerms {
        leverage: 10.0,
        stop: 96.0,
        take_profit: 90.0,
        score: 0.0,
        invalidation_price: None,
    };
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,0)",
        (
            "entry_terms.cid-loss-hedge",
            serde_json::to_string(&terms).unwrap(),
        ),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,0)",
        (
            "entry_features.cid-loss-hedge",
            crate::rescue::leg_features("hedge", parent_id),
        ),
    )
    .unwrap();
    drop(conn);

    let plan = LivePlan {
        symbol: "BTCUSDT".into(),
        position_side: "short".into(),
        side: "SELL".into(),
        qty: 0.5,
        purpose: "loss_hedge".into(),
        mark_price: 91.0,
        order_type: LiveOrderType::Market,
        price: None,
        entry: Some(terms),
        features: Some(crate::rescue::leg_features("hedge", parent_id)),
        decision_id: None,
    };
    let runtime = test_runtime(&db);
    runtime
        .settle_live(
            &plan,
            "cid-loss-hedge",
            0.5,
            0.0005,
            &crate::live::Reply::Filled {
                order_id: "3".into(),
                executed_qty: 0.5,
                avg_price: 92.0,
            },
            5,
        )
        .unwrap();

    let (sl, tp): (f64, f64) = db
        .lock()
        .query_row(
            "SELECT sl_price,tp_price FROM positions WHERE id!=?1 AND mode='live'",
            [parent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    // 按真实成交价 92 重放 stop_r=0.5：sl = 92 + 5 = 97；止盈仍在主仓止损价 90。
    assert!((sl - 97.0).abs() < 1e-9);
    assert!((tp - 90.0).abs() < 1e-9);
}

#[test]
fn hedge_leg_does_not_consume_position_slot() {
    let db = combo_db(&[("ETHUSDT", "long", 1.0, 1_000.0)]);
    {
        let conn = db.lock();
        let parent_id: i64 = conn
            .query_row("SELECT id FROM positions LIMIT 1", [], |row| row.get(0))
            .unwrap();
        let features = crate::rescue::leg_features("hedge", parent_id);
        conn.execute(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,status,mode,features) \
             VALUES('ETHUSDT','long',0.3,1000,1000,'open','demo',?1)",
            [features],
        )
        .unwrap();
        conn.execute(
            "UPDATE app_settings SET value=json_set(value,'$.max_positions',2) WHERE key='engine'",
            [],
        )
        .unwrap();
    }
    let reason = combo_check(&db, "SOLUSDT", "short").unwrap();
    assert!(reason.is_none(), "对冲腿不能占用主仓名额: {reason:?}");
}

#[tokio::test]
async fn demo_loss_hedge_opens_when_near_stop_loss() {
    let (db, mut snapshot) = entry_fixture().await;
    snapshot.markets[0].mark_price = 91.0;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,sl_price,tp_price,\
         status,mode,opened_at) VALUES('BTCUSDT','long',0.01,100,91,10,90,110,'open','demo',?1)",
        [crate::now()],
    )
    .unwrap();
    let parent_id = conn.last_insert_rowid();
    let strategy = serde_json::json!({
        "loss_hedge_enabled": true,
        "loss_hedge_trigger_ratio": 0.2,
        "loss_hedge_ratio": 0.5,
        "loss_hedge_stop_r": 0.5,
        "qty_step": 0.001,
        "min_qty": 0.001,
    });
    let tx = conn.unchecked_transaction().unwrap();
    let opened =
        EngineRuntime::maybe_open_demo_legs(&tx, "demo", &strategy, &snapshot, true).unwrap();
    tx.commit().unwrap();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0]["action"], "loss_hedge");
    assert_eq!(opened[0]["side"], "short");

    let (side, qty, sl, tp, features): (String, f64, f64, f64, String) = conn
        .query_row(
            "SELECT side,qty,sl_price,tp_price,features FROM positions \
             WHERE id!=?1 AND json_extract(features,'$.leg_type')='hedge'",
            [parent_id],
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
    let meta: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert_eq!(side, "short");
    assert!((qty - 0.005).abs() < 1e-9);
    // 主仓 entry 100 / sl 90 => R = 10；子腿以 91 开空：tp = 90，sl = 91 + 0.5×10。
    assert!((tp - 90.0).abs() < 1e-9);
    assert!((sl - 96.0).abs() < 1e-9);
    assert_eq!(meta["parent_position_id"], parent_id);
}

#[tokio::test]
async fn demo_profit_hedge_leg_opens_near_take_profit() {
    let (db, mut snapshot) = entry_fixture().await;
    snapshot.markets[0].mark_price = 119.0;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,sl_price,tp_price,\
         status,mode,opened_at) VALUES('BTCUSDT','long',0.01,100,119,10,90,120,'open','demo',?1)",
        [crate::now()],
    )
    .unwrap();
    let parent_id = conn.last_insert_rowid();
    let strategy = serde_json::json!({
        "profit_hedge_enabled": true,
        "profit_hedge_trigger_ratio": 0.2,
        "profit_hedge_ratio": 0.5,
        "qty_step": 0.001,
        "min_qty": 0.001,
    });
    let tx = conn.unchecked_transaction().unwrap();
    let opened =
        EngineRuntime::maybe_open_demo_legs(&tx, "demo", &strategy, &snapshot, true).unwrap();
    tx.commit().unwrap();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0]["action"], "profit_hedge");
    assert_eq!(opened[0]["side"], "short");

    let (side, qty, sl, tp, features): (String, f64, f64, f64, String) = conn
        .query_row(
            "SELECT side,qty,sl_price,tp_price,features FROM positions \
             WHERE id!=?1 AND json_extract(features,'$.leg_type')='hedge'",
            [parent_id],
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
    let meta: serde_json::Value = serde_json::from_str(&features).unwrap();
    assert_eq!(side, "short");
    assert!((qty - 0.005).abs() < 1e-9);
    // 主仓 entry 100 / sl 90 / tp 120 => 止损 10%、止盈 20%，
    // 子腿以 119 开仓：tp = 119×0.80 = 95.2，sl = 119×1.10 = 130.9。
    assert!((tp - 95.2).abs() < 1e-9);
    assert!((sl - 130.9).abs() < 1e-9);
    assert_eq!(meta["parent_position_id"], parent_id);
}

#[test]
fn funding_percentile_from_history_uses_normalized_fixed_window() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE funding_history(\
         symbol TEXT NOT NULL, ts INTEGER NOT NULL, rate REAL NOT NULL, PRIMARY KEY(symbol, ts));",
    )
    .unwrap();
    let hour = 3_600_000_i64;
    let as_of = 10_000 * hour;
    {
        let mut stmt = conn
            .prepare("INSERT INTO funding_history(symbol,ts,rate) VALUES('BTCUSDT',?1,?2)")
            .unwrap();
        // 31 天前的一期不得进入 30 天时间窗（否则会拉低分位）。
        stmt.execute((as_of - 31 * 24 * hour, 0.00001_f64)).unwrap();
        // 4h 结算的 31 期，raw 0.0002 → 8h 0.0004。
        for index in 0..31_i64 {
            let ts = as_of - (30 - index) * 4 * hour;
            stmt.execute((ts, 0.0002_f64)).unwrap();
        }
    }
    let percentile = funding_percentile_from_history(&conn, "BTCUSDT", 0.0005, as_of).unwrap();
    assert!(
        (percentile - 1.0).abs() < 1e-9,
        "当前 0.0005 高于全部 8h 归一历史 0.0004"
    );
    assert!(
        funding_percentile_from_history(&conn, "BTCUSDT", 0.0003, as_of)
            .unwrap()
            .abs()
            < 1e-12,
        "当前 0.0003 低于全部 8h 归一历史 0.0004"
    );
    // 窗口内只留 29 期：更早的不能凑数，返回 None。
    conn.execute(
        "DELETE FROM funding_history WHERE symbol='BTCUSDT' AND ts < ?1",
        [as_of - 28 * 4 * hour],
    )
    .unwrap();
    assert!(funding_percentile_from_history(&conn, "BTCUSDT", 0.0005, as_of).is_none());
}

#[test]
fn funding_roi_estimate_adds_cross_slot_cost_to_journal_snapshot() {
    let hour = 3_600_000_i64;
    let now_ms = 10 * 24 * hour + 6 * hour;
    let mut points = Vec::new();
    for day in 8..=9_i64 {
        let base = day * 24 * hour;
        points.push(crate::funding::FundingPoint {
            ts: base,
            rate: 0.0012,
        });
        points.push(crate::funding::FundingPoint {
            ts: base + 8 * hour,
            rate: 0.00084,
        });
        points.push(crate::funding::FundingPoint {
            ts: base + 16 * hour,
            rate: 0.00071,
        });
    }
    points.push(crate::funding::FundingPoint {
        ts: 10 * 24 * hour,
        rate: 0.0012,
    });
    let profile = crate::funding::slot_profile(&points, now_ms);
    let market = crate::providers::MarketSnapshot {
        symbol: "BTCUSDT".into(),
        funding_rate: 0.0005,
        next_funding_time_ms: 10 * 24 * hour + 8 * hour,
        funding_interval_ms: 8 * hour,
        ..Default::default()
    };
    let mut signal = crate::quant::EntrySignal {
        side: "long".into(),
        score: 0.5,
        quant_side: None,
        quant_score: None,
        preview_side: None,
        preview_score: None,
        quant_passed: true,
        reason: None,
        leverage: 5.0,
        margin_pct: 20.0,
        stop_price: 0.0,
        take_profit: 0.0,
        scale: 1.0,
        journal_snapshot: json!({
            "expected_edge_bps": 20.0,
            "horizon_bars": 4,
            "max_hold_minutes": 720
        }),
    };
    apply_funding_roi_estimate(&mut signal, &market, &profile, hour, now_ms);
    assert_eq!(signal.journal_snapshot["estimated_funding_slots"], 2);
    assert_eq!(signal.journal_snapshot["holding_horizon_minutes"], 720.0);
    assert!(
        (signal.journal_snapshot["estimated_funding_cost_bps"]
            .as_f64()
            .unwrap()
            - 15.5)
            .abs()
            < 1e-9
    );
    assert!(
        (signal.journal_snapshot["estimated_net_edge_bps"]
            .as_f64()
            .unwrap()
            - 4.5)
            .abs()
            < 1e-9
    );
}

#[test]
fn adl_guard_reduces_once_per_cooldown_and_records_alert() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);\
         CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let symbols = vec!["BTCUSDT".to_string()];
    let positions = vec![crate::manage::ManagedPosition {
        side: "long".into(),
        entry_price: 100.0,
        mark_price: 108.0,
        peak_price: 108.0,
        sl_price: 90.0,
        initial_sl: 90.0,
        tp_price: 120.0,
        qty: 1.0,
        partial_taken: false,
        score: 0.0,
        age_sec: 0,
        leverage: 10.0,
        held_minutes: 0.0,
    }];
    let ids = vec![7_i64];
    let mut actions = vec![crate::manage::ManageAction::AdlReduce { qty: 0.25 }];
    enforce_adl_guard(
        &tx,
        "live",
        &symbols,
        &positions,
        &ids,
        &mut actions,
        60.0,
        80.0,
        0.25,
        1_000,
    )
    .unwrap();
    assert_eq!(actions, vec![crate::manage::ManageAction::AdlReduce { qty: 0.25 }]);
    let (level, category, message, payload): (String, String, String, String) = tx
        .query_row(
            "SELECT level,category,message,payload FROM engine_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(level, "warn");
    assert_eq!(category, "risk");
    assert!(message.contains("ADL"));
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["position_id"], 7);
    assert!((payload["adl_score_pct"].as_f64().unwrap() - 80.0).abs() < 1e-9);

    // 冷却期内不重复减仓、不重复告警。
    actions[0] = crate::manage::ManageAction::AdlReduce { qty: 0.25 };
    enforce_adl_guard(
        &tx,
        "live",
        &symbols,
        &positions,
        &ids,
        &mut actions,
        60.0,
        80.0,
        0.25,
        1_010,
    )
    .unwrap();
    assert_eq!(actions, vec![crate::manage::ManageAction::Hold]);
    let count: i64 = tx
        .query_row("SELECT COUNT(*) FROM engine_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);

    // 冷却结束后允许再次减仓并补新告警。
    actions[0] = crate::manage::ManageAction::AdlReduce { qty: 0.25 };
    enforce_adl_guard(
        &tx,
        "live",
        &symbols,
        &positions,
        &ids,
        &mut actions,
        60.0,
        80.0,
        0.25,
        1_000 + 3_601,
    )
    .unwrap();
    assert_eq!(actions, vec![crate::manage::ManageAction::AdlReduce { qty: 0.25 }]);
    let count: i64 = tx
        .query_row("SELECT COUNT(*) FROM engine_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

fn feature_build() -> crate::signal_model::feature_store::FrameBuild {
    use crate::signal_model::feature_store::SymbolInput;
    let mut input = SymbolInput::new("BTCUSDT");
    input.spread_bps = Some(2.0);
    crate::signal_model::feature_store::build_frame(
        1_000_000,
        "replay",
        vec![input],
        nanoquant_model_sdk::MarketContext {
            regime: "unknown".into(),

            universe_size: 1,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn feature_frames_are_persisted_once_per_decision_bar() {
    let db = test_db();
    crate::schema::ensure_signal_model(&db.lock()).unwrap();
    let runtime = test_runtime(&db);
    let build = feature_build();
    runtime.persist_feature_frame("demo", &build, 1_800_000_000_000);
    runtime.persist_feature_frame("demo", &build, 1_800_000_000_000);
    let frames: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM feature_frames", [], |row| row.get(0))
        .unwrap();
    assert_eq!(frames, 1, "同一根决策 bar 只能落一帧");
    runtime.persist_feature_frame("demo", &build, 1_800_000_900_000);
    let frames: i64 = db
        .lock()
        .query_row("SELECT COUNT(*) FROM feature_frames", [], |row| row.get(0))
        .unwrap();
    assert_eq!(frames, 2);
}

#[test]
fn model_metrics_accumulate_lifetime_counts() {
    let db = test_db();
    crate::schema::ensure_signal_model(&db.lock()).unwrap();
    let id = {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO model_versions(model_name,version,source_sha256,source_path,\
                 binary_path,manifest_json,status,created_at,build_log,trigger,metrics_json) \
                 VALUES('nq-qxqy','1.0.0','sha','/tmp','/tmp/bin','{}','active',0,'','test','{}')",
            [],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let runtime = test_runtime(&db);
    let state = ModelSignalState {
        as_of: 0,
        model_version: "nq-qxqy-1.0.0".into(),
        available: true,
        reason: String::new(),
        signals: Vec::new(),
    };
    runtime.record_model_metrics(id, 12, &state, None);
    let failed = ModelSignalState {
        available: false,
        reason: "boom".into(),
        ..state
    };
    runtime.record_model_metrics(id, 30, &failed, None);
    let raw: String = db
        .lock()
        .query_row(
            "SELECT metrics_json FROM model_versions WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    let metrics: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(metrics["lifetime_evaluations"], 2);
    assert_eq!(metrics["lifetime_failures"], 1);
    assert_eq!(metrics["last_available"], false);
    assert_eq!(metrics["last_latency_ms"], 30);
}

fn test_db() -> Db {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY, until_ts INTEGER, reason TEXT, kind TEXT); CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, mark_price REAL, leverage REAL, margin REAL, sl_price REAL, tp_price REAL, peak_price REAL, trough_price REAL, initial_sl_price REAL, signal_score REAL, opened_at INTEGER, closed_at INTEGER, exit_price REAL, exit_reason TEXT, realized_pnl REAL, fees REAL, status TEXT, mode TEXT, venue_unrealized REAL, venue_ts INTEGER, partial_taken_at INTEGER, features TEXT, trade_id INTEGER DEFAULT 0, invalidation_price REAL); CREATE TABLE orders(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, side TEXT, order_type TEXT, qty REAL, price REAL, status TEXT, purpose TEXT, client_order_id TEXT, exchange_order_id TEXT, reduce_only INTEGER, mode TEXT, latency_ms INTEGER NOT NULL DEFAULT 0); CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT); CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, exit_price REAL, leverage REAL, notional REAL, pnl REAL, pnl_pct REAL, roi_pct REAL, fees REAL, opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, exit_reason TEXT, ai_confidence REAL, ai_reason TEXT, signal_score REAL, slippage_bps REAL, mode TEXT, reviewed INTEGER, review_note TEXT, features TEXT); CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, direction TEXT, score REAL, features TEXT, ai_action TEXT, ai_confidence REAL, ai_reason TEXT, decision TEXT, reject_reason TEXT, mode TEXT, repeats INTEGER); CREATE TABLE evolution_runs(id INTEGER PRIMARY KEY, ts INTEGER, kind TEXT, input_count INTEGER, produced INTEGER, replaced INTEGER, ok INTEGER, summary TEXT, raw TEXT); INSERT INTO app_settings VALUES('engine','{\"enabled\":false,\"cycle_interval_sec\":0,\"mode\":\"demo\"}',0); INSERT INTO engine_state VALUES('enabled','false',0); INSERT INTO engine_state VALUES('mode','demo',0);").unwrap();
    Db {
        path: String::new(),
        conn: Arc::new(std::sync::Mutex::new(conn)),
    }
}
