use super::*;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use serde_json::json;

fn memory_db(settings: &[(&str, serde_json::Value)]) -> crate::db::Db {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
             CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);",
    )
    .unwrap();
    for (key, value) in settings {
        conn.execute(
            "INSERT INTO app_settings(key,value,updated_at) VALUES(?1,?2,0)",
            (key, value.to_string()),
        )
        .unwrap();
    }
    crate::db::Db {
        path: ":memory:".to_string(),
        conn: Arc::new(Mutex::new(conn)),
    }
}

#[test]
fn first_run_is_delayed_until_interval_elapsed() {
    let now = 1_000_000;
    assert!(!due(0, now, 3));
    assert!(due(now - 3 * 3600, now, 3));
    assert!(!due(now - 2 * 3600, now, 3));
    assert!(due(now - 3600, now, 1));
    assert!(!due(now - 3600, now, 2));
    assert!(due(now - 3600, now, -1));
    assert!(due(now - 3600, now, 0));
    assert!(!due(-100, now, 3));
    assert!(!due(now, now - 100, 3));
}

#[test]
fn record_event_writes_symbol_scan_warning() {
    let db = memory_db(&[]);
    {
        let conn = db.lock();
        conn.execute_batch(
                "CREATE TABLE engine_events(ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT);",
            )
            .unwrap();
    }
    record_event(
        &db,
        "warn",
        "自动换池失败",
        json!({"error": "network down"}),
    );
    let conn = db.lock();
    let row: (String, String, String, String) = conn
        .query_row(
            "SELECT level, category, message, payload FROM engine_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(row.0, "warn");
    assert_eq!(row.1, "symbol_scan");
    assert_eq!(row.2, "自动换池失败");
    let payload: Value = serde_json::from_str(&row.3).unwrap();
    assert_eq!(payload["error"], "network down");
}

fn contract_with(symbol: &str, contract_type: &str, status: &str, quote: &str) -> Value {
    crate::test_support::contract_json(symbol, contract_type, status, quote)
}

fn contract(symbol: &str) -> Value {
    contract_with(symbol, "PERPETUAL", "TRADING", "USDT")
}

#[test]
fn apply_plan_keeps_held_symbols_and_replaces_the_rest() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
             CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, name TEXT, tier TEXT,
               enabled INTEGER, max_leverage INTEGER, precision INTEGER, tick_sz TEXT, min_sz TEXT,
               min_notional REAL, ct_val REAL, min_score REAL, note TEXT, sort_order INTEGER,
               created_at INTEGER, updated_at INTEGER);
             CREATE TABLE positions(symbol TEXT, status TEXT, mode TEXT);
             INSERT INTO app_settings VALUES('risk','{\"max_leverage\":50}',0);
             INSERT INTO trading_symbols(symbol,name,tier,enabled,max_leverage,precision,tick_sz,min_sz,min_notional,ct_val,min_score,note,sort_order,created_at,updated_at)
               VALUES('AAAUSDT','AAA','tier_2_momentum',1,20,3,'0.001','0.001',5.0,1.0,0.0,'',1,1,1);
             INSERT INTO trading_symbols(symbol,name,tier,enabled,max_leverage,precision,tick_sz,min_sz,min_notional,ct_val,min_score,note,sort_order,created_at,updated_at)
               VALUES('BBBUSDT','BBB','tier_2_momentum',1,20,3,'0.001','0.001',5.0,1.0,0.0,'',2,1,1);
             INSERT INTO positions VALUES('BBBUSDT','open','live');",
        )
        .unwrap();
    let plan = ScanPlan {
        keep: vec!["BBBUSDT".into()],
        delete: vec!["AAAUSDT".into()],
        add: vec!["CCCUSDT".into()],
        held: vec!["BBBUSDT".into()],
        suspended: vec![],
        candidates: vec!["CCCUSDT".into()],
        delete_reasons: vec![("AAAUSDT".into(), "盘口点差过大".into())],
        blocked: vec![("AAAUSDT".into(), "盘口点差过大".into())],
        ..ScanPlan::default()
    };
    let contracts = vec![contract("CCCUSDT")];
    let applied = apply_plan(&conn, "live", &plan, &contracts).unwrap();
    assert_eq!(applied.deleted, vec!["AAAUSDT"]);
    assert_eq!(applied.added, vec!["CCCUSDT"]);
    assert!(applied.skipped.is_empty());
    assert!(applied.add_skipped.is_empty());
    let symbols: Vec<String> = conn
        .prepare("SELECT symbol FROM trading_symbols ORDER BY sort_order, symbol")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(symbols, vec!["BBBUSDT", "CCCUSDT"]);
    let spec: (String, i64, String, String, f64, i64) = conn
        .query_row(
            "SELECT tier, max_leverage, tick_sz, min_sz, min_notional, precision \
                 FROM trading_symbols WHERE symbol='CCCUSDT'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        spec,
        (
            "tier_2_momentum".to_string(),
            50,
            "0.010".to_string(),
            "0.0010".to_string(),
            5.0,
            3
        ),
        "新增标的的规格必须按合约表写入"
    );
}

#[test]
fn apply_plan_skips_existing_symbols_without_overwrite() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
             CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, name TEXT, tier TEXT,
               enabled INTEGER, max_leverage INTEGER, precision INTEGER, tick_sz TEXT, min_sz TEXT,
               min_notional REAL, ct_val REAL, min_score REAL, note TEXT, sort_order INTEGER,
               created_at INTEGER, updated_at INTEGER);
             CREATE TABLE positions(symbol TEXT, status TEXT, mode TEXT);
             INSERT INTO app_settings VALUES('risk','{\"max_leverage\":50}',0);
             INSERT INTO trading_symbols(symbol,name,tier,enabled,max_leverage,precision,tick_sz,min_sz,min_notional,ct_val,min_score,note,sort_order,created_at,updated_at)
               VALUES('CCCUSDT','CCC','tier_1_bluechip',0,20,2,'0.1','0.01',10.0,1.0,0.0,'手动禁用',5,1,1);",
        )
        .unwrap();
    let plan = ScanPlan {
        keep: vec![],
        delete: vec![],
        add: vec!["CCCUSDT".into()],
        held: vec![],
        suspended: vec![],
        candidates: vec!["CCCUSDT".into()],
        delete_reasons: vec![],
        blocked: vec![],
        ..ScanPlan::default()
    };
    let applied = apply_plan(&conn, "live", &plan, &[contract("CCCUSDT")]).unwrap();
    assert!(applied.added.is_empty(), "已存在的标的不能重复写入");
    assert_eq!(applied.add_skipped, vec!["CCCUSDT"]);
    assert!(applied.deleted.is_empty(), "删除跳过与新增跳过不能混用");
    assert!(applied.skipped.is_empty(), "删除跳过与新增跳过不能混用");

    let (enabled, tier, note, count): (i64, String, String, i64) = conn
        .query_row(
            "SELECT enabled, tier, note, (SELECT COUNT(*) FROM trading_symbols) \
                 FROM trading_symbols WHERE symbol='CCCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(enabled, 0, "不能自动重新启用用户手动禁用的标的");
    assert_eq!(tier, "tier_1_bluechip");
    assert_eq!(note, "手动禁用");
    assert_eq!(count, 1, "最终池不变");
}

#[test]
fn apply_plan_skips_delete_when_position_is_open() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, enabled INTEGER NOT NULL);
             CREATE TABLE positions(symbol TEXT, status TEXT, mode TEXT);
             INSERT INTO trading_symbols VALUES('AAAUSDT',1);
             INSERT INTO trading_symbols VALUES('BBBUSDT',1);
             INSERT INTO positions VALUES('AAAUSDT','open','live');",
    )
    .unwrap();
    let plan = ScanPlan {
        keep: vec![],
        delete: vec!["AAAUSDT".into()],
        add: vec![],
        held: vec!["AAAUSDT".into()],
        suspended: vec![],
        candidates: vec![],
        delete_reasons: vec![("AAAUSDT".into(), "盘口点差过大".into())],
        blocked: vec![("AAAUSDT".into(), "盘口点差过大".into())],
        ..ScanPlan::default()
    };
    let applied = apply_plan(&conn, "live", &plan, &[]).unwrap();
    assert!(applied.deleted.is_empty(), "有持仓的标的实际未删除");
    assert_eq!(applied.skipped, vec!["AAAUSDT"]);
    assert!(applied.add_skipped.is_empty(), "删除跳过与新增跳过不能混用");
    let symbols: Vec<String> = conn
        .prepare("SELECT symbol FROM trading_symbols ORDER BY symbol")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        symbols,
        vec!["AAAUSDT", "BBBUSDT"],
        "有持仓的标的不能被二次检查删除"
    );
}

#[test]
fn apply_plan_skips_disabled_and_missing_symbols_on_delete() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE trading_symbols(symbol TEXT PRIMARY KEY, enabled INTEGER NOT NULL);
             CREATE TABLE positions(symbol TEXT, status TEXT, mode TEXT);
             INSERT INTO trading_symbols VALUES('AAAUSDT',0);
             INSERT INTO trading_symbols VALUES('BBBUSDT',1);",
    )
    .unwrap();
    let plan = ScanPlan {
        keep: vec!["BBBUSDT".into()],
        delete: vec!["AAAUSDT".into(), "MISSINGUSDT".into()],
        add: vec![],
        held: vec![],
        suspended: vec![],
        candidates: vec![],
        delete_reasons: vec![
            ("AAAUSDT".into(), "盘口点差过大".into()),
            ("MISSINGUSDT".into(), "缺少行情数据".into()),
        ],
        blocked: vec![
            ("AAAUSDT".into(), "盘口点差过大".into()),
            ("MISSINGUSDT".into(), "缺少行情数据".into()),
        ],
        ..ScanPlan::default()
    };
    let applied = apply_plan(&conn, "live", &plan, &[]).unwrap();
    assert!(
        applied.deleted.is_empty(),
        "禁用或不存在的行不能被计入已删除"
    );
    assert_eq!(applied.skipped, vec!["AAAUSDT", "MISSINGUSDT"]);

    let symbols: Vec<String> = conn
        .prepare("SELECT symbol FROM trading_symbols ORDER BY symbol")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(symbols, vec!["AAAUSDT", "BBBUSDT"], "禁用标的必须保留");
    let enabled: i64 = conn
        .query_row(
            "SELECT enabled FROM trading_symbols WHERE symbol='AAAUSDT'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(enabled, 0, "保留用户自定义的禁用状态");
}

#[test]
fn merge_applied_result_aligns_reasons_and_keeps_skipped() {
    let plan = ScanPlan {
        keep: vec!["BBBUSDT".into()],
        delete: vec!["AAAUSDT".into(), "DDDUSDT".into()],
        add: vec!["CCCUSDT".into()],
        held: vec!["BBBUSDT".into()],
        suspended: vec![],
        candidates: vec!["CCCUSDT".into()],
        delete_reasons: vec![
            ("AAAUSDT".into(), "盘口点差过大".into()),
            ("DDDUSDT".into(), "缺少行情数据".into()),
        ],
        blocked: vec![
            ("AAAUSDT".into(), "盘口点差过大".into()),
            ("DDDUSDT".into(), "缺少行情数据".into()),
        ],
        ..ScanPlan::default()
    };
    let applied = AppliedPlan {
        deleted: vec!["AAAUSDT".into()],
        added: vec!["CCCUSDT".into()],
        skipped: vec!["DDDUSDT".into()],
        add_skipped: vec!["EEEUSDT".into()],
    };
    let result = merge_applied_result(plan_result(&plan, 4, true), &plan, &applied);
    assert_eq!(result["delete"], json!(["AAAUSDT"]));
    assert_eq!(result["delete_skipped"], json!(["DDDUSDT"]));
    assert_eq!(
        result["add_skipped"],
        json!(["EEEUSDT"]),
        "新增跳过与删除跳过必须分开呈现"
    );
    assert_eq!(
        result["delete_reasons"],
        json!([{"symbol": "AAAUSDT", "reason": "盘口点差过大"}]),
        "删除原因必须与实际的 delete 一一对应"
    );
    let keep: Vec<String> = serde_json::from_value(result["keep"].clone()).unwrap();
    assert_eq!(keep, vec!["BBBUSDT", "DDDUSDT"], "跳过的标的不再丢失");
    assert_eq!(result["add"], json!(["CCCUSDT"]));
    assert_eq!(result["applied"], json!(true));
}

#[test]
fn busy_guard_rejects_concurrent_acquisition_and_releases_on_drop() {
    let first = BusyGuard::acquire().expect("首次应获取");
    assert!(BusyGuard::acquire().is_none(), "执行中不能重复获取");
    drop(first);
    assert!(BusyGuard::acquire().is_some(), "释放后应可再次获取");
}

#[test]
fn tradable_and_suspended_contracts_align_with_pool_rules() {
    let contracts = vec![
        contract_with("AAAUSDT", "PERPETUAL", "TRADING", "USDT"),
        contract_with("NVDAUSDT", "TRADIFI_PERPETUAL", "BREAK", "USDT"),
        contract_with("ETHUSDT", "PERPETUAL", "BREAK", "USDT"),
        contract_with("BADUSDT", "PERPETUAL", "TRADING", "BUSD"),
        contract_with("NVDLUSDT", "TRADIFI_PERPETUAL", "TRADING", "USDT"),
    ];

    let tradable = tradable_symbols(&contracts);
    assert!(tradable.contains("AAAUSDT"));
    assert!(
        tradable.contains("NVDAUSDT"),
        "休市的股票类永续仍属可交易（本轮保留）"
    );
    assert!(tradable.contains("NVDLUSDT"));
    assert!(
        !tradable.contains("ETHUSDT"),
        "非 TRADIFI 的 BREAK 合约不可交易"
    );
    assert!(!tradable.contains("BADUSDT"), "非 USDT 报价不可交易");

    let suspended = suspended_symbols(&contracts);
    let mut suspended_list: Vec<&str> = suspended.iter().map(String::as_str).collect();
    suspended_list.sort();
    assert_eq!(
        suspended_list,
        vec!["NVDAUSDT"],
        "只有 TRADIFI_PERPETUAL + BREAK 算休市"
    );

    // 休市标的没有 K 线，但 suspended 优先保留，不依赖 held。
    let current = vec!["NVDAUSDT".to_string()];
    let suspended_set: HashSet<String> = suspended.clone();
    let no_data = plan(&current, &HashSet::new(), &suspended_set, &[], &gates(), 12);
    assert_eq!(no_data.keep, vec!["NVDAUSDT"]);
    assert_eq!(no_data.suspended, vec!["NVDAUSDT"]);
    assert!(no_data.held.is_empty(), "休市不等于持仓");
    assert!(no_data.delete.is_empty(), "休市标的不能被替换");
}

#[test]
fn suspended_is_limited_to_current_pool() {
    let contracts = vec![
        contract_with("NVDAUSDT", "TRADIFI_PERPETUAL", "BREAK", "USDT"),
        contract_with("NVDLUSDT", "TRADIFI_PERPETUAL", "BREAK", "USDT"),
        contract_with("ETHUSDT", "PERPETUAL", "TRADING", "USDT"),
    ];
    let current: HashSet<String> = ["ETHUSDT".to_string(), "NVDAUSDT".to_string()]
        .into_iter()
        .collect();
    assert_eq!(
        suspended_in_pool(&contracts, &current),
        vec!["NVDAUSDT"],
        "全市场休市集合只保留当前池内的标的"
    );
}

#[test]
fn eligible_tickers_filters_untradable_suspended_and_thin() {
    let tickers = vec![
        crate::providers::ExchangeTicker {
            symbol: "NVDAUSDT".into(),
            quote_volume: 1e12,
        },
        crate::providers::ExchangeTicker {
            symbol: "AAAUSDT".into(),
            quote_volume: 2e8,
        },
        crate::providers::ExchangeTicker {
            symbol: "BADUSDT".into(),
            quote_volume: 3e8,
        },
        crate::providers::ExchangeTicker {
            symbol: "THINUSDT".into(),
            quote_volume: 1e6,
        },
    ];
    let tradable: HashSet<String> = ["NVDAUSDT", "AAAUSDT", "THINUSDT"]
        .into_iter()
        .map(String::from)
        .collect();
    let suspended: HashSet<String> = ["NVDAUSDT"].into_iter().map(String::from).collect();
    let books: HashMap<String, f64> = ["NVDAUSDT", "AAAUSDT", "THINUSDT"]
        .into_iter()
        .map(|symbol| (symbol.to_string(), 0.02))
        .collect();
    let empty = HashSet::new();
    let rules = Eligibility {
        tradable: &tradable,
        suspended: &suspended,
        listing_short: &empty,
        blocked: &empty,
        tradfi: &empty,
        skip_tradfi: false,
        gates: &gates(),
        books: &books,
        max_scan: 10,
    };
    let ranked = eligible_tickers(&tickers, &rules);
    assert_eq!(ranked.len(), 1, "休市、不可交易与成交额不足都不进候选");
    assert_eq!(
        ranked[0].symbol, "AAAUSDT",
        "休市标的即使成交额最高也不能被新增进池"
    );
}

#[test]
fn blocked_symbols_are_excluded_from_candidates() {
    let blocked: HashSet<String> = ["CCCUSDT".to_string()].into_iter().collect();
    let rows = vec![scanned("AAAUSDT", 1.0), scanned("CCCUSDT", 3.0)];
    let kept = exclude_blocked(rows, &blocked);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].symbol, "AAAUSDT");

    let current = owned(&["AAAUSDT"]);
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &kept,
        &gates(),
        2,
    );
    assert!(plan.candidates.is_empty(), "禁用标的不能成为候选");
    assert!(plan.add.is_empty(), "禁用标的不能被新增");
}

#[test]
fn load_config_uses_defaults_when_groups_are_missing() {
    let db = memory_db(&[]);
    let cfg = load_config(&db).unwrap();
    assert!(cfg.enabled);
    assert_eq!(cfg.interval_hours, 3);
    assert_eq!(cfg.max_scan_symbols, 0, "默认全市场扫描");
    assert_eq!(
        cfg.target, 20,
        "未配置 target_pool_size 时回落到池上限默认值"
    );
    assert_eq!(cfg.concurrency, 8);
    assert_eq!(cfg.kline_limit, 200);
    assert_eq!(cfg.atr_period, 14);
    assert_eq!(cfg.speed.take_profit_mult, 2.5);
    assert_eq!(cfg.speed.stop_mult, 2.0);
    assert_eq!(cfg.speed.max_hold_bars, 3, "4h 周期下 12h 上限 = 3 根");
    assert_eq!(cfg.speed.stale_bars, 2, "8h 时间止损 = 2 根");
    // SOR 门控后样本只有「过热 bar」的入场：默认下限相应下调。
    assert_eq!(cfg.floors.min_resolved, 10);
    assert_eq!(cfg.floors.min_tp_hits, 2);
    assert_eq!(cfg.floors.min_sor_entries, 3);
    assert!(cfg.speed.short_only, "生产模型只做短向");
    assert!(cfg.speed.sor_filter.is_some(), "回放必须带模型入场过滤");
    assert_eq!(cfg.gates.spread_pct_max, 0.08);
    assert_eq!(cfg.base_url, "https://testnet.binancefuture.com");
}

#[test]
fn load_config_clamps_and_follows_mode() {
    let db = memory_db(&[
        (
            "symbol_scan",
            json!({
                "enabled": false,
                "interval_hours": 99,
                "max_scan_symbols": 999,
                "min_tp_hit_rate": 2.0,
                "max_timeout_rate": -1.0,
            }),
        ),
        (
            "engine",
            json!({"mode": "live", "max_symbols_per_cycle": 200, "scan_concurrency": 0}),
        ),
        (
            "strategy",
            json!({"atr_period": 20, "max_spread_pct": 0.05, "entry_threshold": 0.5}),
        ),
        (
            "data",
            json!({"kline_limit": 1000, "live_base_url": "https://example.test"}),
        ),
    ]);
    let cfg = load_config(&db).unwrap();
    assert!(!cfg.enabled);
    assert_eq!(cfg.interval_hours, 24);
    assert_eq!(cfg.max_scan_symbols, 800);
    assert_eq!(cfg.floors.min_tp_rate, 1.0);
    assert_eq!(cfg.floors.max_timeout_rate, 0.0);
    assert_eq!(cfg.target, 20, "目标池大小必须受缺省标的池上限约束");
    assert_eq!(cfg.concurrency, 1);
    assert_eq!(cfg.kline_limit, 500);
    assert_eq!(cfg.atr_period, 20);
    assert_eq!(cfg.timeframe, "4h", "缺省周期回退 4h");
    assert_eq!(cfg.gates.spread_pct_max, 0.05);

    assert_eq!(cfg.base_url, "https://example.test");
}

#[test]
fn load_config_reads_gate_keys() {
    let db = memory_db(&[(
        "strategy",
        json!({"spread_pct_max": 0.06, "max_spread_pct": 0.02, "min_24h_quote_volume": 5000000.0}),
    )]);
    let gates = load_config(&db).unwrap().gates;
    assert_eq!(gates.spread_pct_max, 0.02);
    assert_eq!(gates.min_24h_quote_volume, 5000000.0);
}

#[test]
fn load_config_follows_strategy_timeframe_with_fallback() {
    let db = memory_db(&[("strategy", json!({"timeframe": "5m"}))]);
    assert_eq!(load_config(&db).unwrap().timeframe, "15m");

    let db = memory_db(&[("strategy", json!({"timeframe": "1h"}))]);
    assert_eq!(load_config(&db).unwrap().timeframe, "1h");

    let db = memory_db(&[("strategy", json!({"timeframe": "1d"}))]);
    assert_eq!(
        load_config(&db).unwrap().timeframe,
        "1d",
        "1d 主周期不能被回退成 4h"
    );

    let db = memory_db(&[("strategy", json!({"timeframe": "2w"}))]);
    assert_eq!(
        load_config(&db).unwrap().timeframe,
        "4h",
        "非法周期必须回退 4h"
    );
}

#[test]
fn load_config_target_pool_size_is_independent_of_cycle_budget() {
    // 每轮扫描预算不再影响池子大小：只配 engine.max_symbols_per_cycle 时，池子取池上限。
    let db = memory_db(&[
        ("engine", json!({"max_symbols_per_cycle": 50})),
        ("data", json!({"max_pool_size": 20})),
    ]);
    assert_eq!(
        load_config(&db).unwrap().target,
        20,
        "未配置 target_pool_size 时回落到手动添加的标的池上限"
    );

    // 显式目标池大小生效，且仍受池上限约束。
    let db = memory_db(&[
        ("symbol_scan", json!({"target_pool_size": 8})),
        ("engine", json!({"max_symbols_per_cycle": 50})),
        ("data", json!({"max_pool_size": 20})),
    ]);
    assert_eq!(load_config(&db).unwrap().target, 8);

    let db = memory_db(&[
        ("symbol_scan", json!({"target_pool_size": 50})),
        ("data", json!({"max_pool_size": 20})),
    ]);
    assert_eq!(
        load_config(&db).unwrap().target,
        20,
        "目标池大小不能超过手动添加的标的池上限"
    );
}

fn contract_listed(symbol: &str, onboard_ms: Option<i64>) -> Value {
    let mut row = contract(symbol);
    if let Some(ms) = onboard_ms {
        row["onboardDate"] = json!(ms);
    }
    row
}

#[test]
fn listing_short_symbols_respects_onboard_age() {
    let now = 1_800_000_000i64;
    let day = 86_400i64;
    let contracts = vec![
        contract_listed("OLDUSDT", Some((now - 31 * day) * 1000)),
        contract_listed("BOUNDUSDT", Some((now - 30 * day) * 1000)),
        contract_listed("NEWUSDT", Some((now - 29 * day) * 1000)),
        contract_listed("FUTUREUSDT", Some((now + day) * 1000)),
        contract_listed("MISSUSDT", None),
        contract_with("BREAKUSDT", "PERPETUAL", "BREAK", "USDT"),
    ];
    let short = listing_short_symbols(&contracts, now, 30);
    assert!(!short.contains("OLDUSDT"));
    assert!(!short.contains("BOUNDUSDT"), "恰好满 30 天应放行");
    assert!(short.contains("NEWUSDT"));
    assert!(short.contains("FUTUREUSDT"), "未来上线时间视为未满");
    assert!(!short.contains("MISSUSDT"), "缺失日期按未知放行");
    assert!(!short.contains("BREAKUSDT"), "非可交易合约不参与");
    assert!(
        listing_short_symbols(&contracts, now, 0).is_empty(),
        "0 关闭限制"
    );
}

#[test]
fn plan_with_listing_replaces_new_listing_and_keeps_held() {
    let current = owned(&["NEWUSDT"]);
    let rows = vec![scanned("NEWUSDT", 2.0), scanned("OLDUSDT", 1.5)];
    let short: HashSet<String> = ["NEWUSDT".to_string()].into_iter().collect();
    let plan = plan_with_listing(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
        &short,
        30,
    );
    assert_eq!(plan.delete, owned(&["NEWUSDT"]));
    assert_eq!(plan.add, owned(&["OLDUSDT"]));
    assert!(plan
        .delete_reasons
        .iter()
        .any(|(symbol, reason)| symbol.as_str() == "NEWUSDT" && reason.contains("上线未满 30 天")));

    let held: HashSet<String> = ["NEWUSDT".to_string()].into_iter().collect();
    let kept = plan_with_listing(
        &current,
        &held,
        &HashSet::new(),
        &rows,
        &gates(),
        2,
        &short,
        30,
    );
    assert_eq!(kept.keep, owned(&["NEWUSDT"]));
    assert_eq!(kept.held, owned(&["NEWUSDT"]));
    assert!(kept
        .blocked
        .iter()
        .any(|(symbol, reason)| symbol.as_str() == "NEWUSDT"
            && reason.contains("持仓保留；上线未满 30 天")));
    assert!(kept.delete.is_empty());
}

#[test]
fn plan_with_listing_never_adds_new_listing_candidate() {
    let rows = vec![scanned("NEWUSDT", 5.0), scanned("OLDUSDT", 1.0)];
    let short: HashSet<String> = ["NEWUSDT".to_string()].into_iter().collect();
    let plan = plan_with_listing(
        &[],
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
        &short,
        30,
    );
    assert_eq!(plan.add, owned(&["OLDUSDT"]));
    assert!(!plan.add.contains(&"NEWUSDT".to_string()));
}

fn gates() -> ScanGates {
    crate::test_support::scan_gates(3_000_000.0, 0.08)
}

fn speed_with(score: f64, median: f64) -> crate::symbol_speed::TpSpeed {
    crate::symbol_speed::TpSpeed {
        tp_hits: 10,
        sl_hits: 5,
        breakeven_hits: 0,
        timeouts: 5,
        resolved: 20,
        tp_rate: 0.5,
        timeout_rate: 0.25,
        median_bars_to_tp: median,
        speed_score: score,
        sor_entries: 20,
        efficiency_ratio: 0.5,
        wick_ratio: 0.3,
    }
}

fn scanned(symbol: &str, vol: f64) -> ScannedSymbol {
    ScannedSymbol {
        symbol: symbol.to_string(),
        data_ok: true,
        vol_ratio: vol,
        atr_pct: 1.0,
        quote_volume: 1e8,
        spread_pct: 0.02,
        speed: Some(speed_with(vol, 1.0)),
    }
}

/// 构造不达标的扫描行：速度分照常给，但点差过大被闸门拒绝。
fn gate_failing(symbol: &str, score: f64) -> ScannedSymbol {
    let mut row = scanned(symbol, score);
    row.spread_pct = 0.2;
    row
}

fn scanned_with_speed(symbol: &str, score: f64, median: f64) -> ScannedSymbol {
    let mut row = scanned(symbol, 1.0);
    row.speed = Some(speed_with(score, median));
    row
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn all_current_pass_keeps_everything_without_replacements() {
    let current = owned(&["AAAUSDT", "BBBUSDT"]);
    let rows = vec![scanned("AAAUSDT", 1.5), scanned("BBBUSDT", 2.0)];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
    );

    assert_eq!(plan.keep, owned(&["AAAUSDT", "BBBUSDT"]));
    assert!(plan.delete.is_empty(), "全部通过不应删除任何标的");
    assert!(plan.add.is_empty(), "全部通过不应新增任何标的");
    assert!(plan.held.is_empty());
    assert!(plan.candidates.is_empty(), "原池标的不能算候选");
}

#[test]
fn failing_current_symbols_are_replaced_by_top_candidates() {
    let current = owned(&["AAAUSDT", "BBBUSDT"]);
    let rows = vec![
        scanned("AAAUSDT", 1.5),
        gate_failing("BBBUSDT", 0.5),
        scanned("CCCUSDT", 1.0),
        scanned("DDDUSDT", 2.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
    );

    assert_eq!(plan.keep, owned(&["AAAUSDT"]));
    assert_eq!(plan.delete, owned(&["BBBUSDT"]));
    assert_eq!(plan.add, owned(&["DDDUSDT"]), "应补入速度最快的候选");
    assert_eq!(plan.candidates, owned(&["DDDUSDT", "CCCUSDT"]));
    assert!(plan.held.is_empty());
}

#[test]
fn held_symbols_are_kept_even_when_they_fail_the_gate() {
    let current = owned(&["AAAUSDT", "BBBUSDT"]);
    let rows = vec![scanned("AAAUSDT", 1.5), scanned("BBBUSDT", 0.5)];
    let held: HashSet<String> = ["BBBUSDT".to_string()].into_iter().collect();
    let plan = plan(&current, &held, &HashSet::new(), &rows, &gates(), 2);

    assert_eq!(plan.keep, owned(&["AAAUSDT", "BBBUSDT"]));
    assert_eq!(plan.held, owned(&["BBBUSDT"]));
    assert!(plan.delete.is_empty(), "持仓标的永不删除");
    assert!(plan.add.is_empty());
}

#[test]
fn blocked_lists_every_gate_failure_even_when_nothing_can_be_replaced() {
    let current = owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]);
    let held: HashSet<String> = ["AAAUSDT".to_string()].into_iter().collect();
    let rows = vec![
        gate_failing("AAAUSDT", 0.5),
        gate_failing("BBBUSDT", 0.5),
        scanned("CCCUSDT", 1.5),
    ];
    // 没有任何可替换候选：old 实现会把 BBB 并回 keep 且丢掉原因。
    let blocked_plan = plan(&current, &held, &HashSet::new(), &rows, &gates(), 3);
    assert!(blocked_plan.delete.is_empty());
    assert_eq!(
        blocked_plan.blocked.len(),
        2,
        "持仓保留与普通不达标都要出现: {blocked_plan:?}"
    );
    assert!(
        blocked_plan.blocked[0].0 == "AAAUSDT"
            && blocked_plan.blocked[0]
                .1
                .starts_with("持仓保留；盘口点差过大"),
        "持仓标的要带上保留前缀: {blocked_plan:?}"
    );
    assert!(
        blocked_plan.blocked[1].0 == "BBBUSDT"
            && blocked_plan.blocked[1].1.starts_with("盘口点差过大"),
        "没有候选时也必须保留不达标原因: {blocked_plan:?}"
    );

    // 有候选时 BBB 被替换，但 blocked 仍保留完整原因，供面板对照。
    let rows = vec![
        gate_failing("AAAUSDT", 0.5),
        gate_failing("BBBUSDT", 0.5),
        scanned("CCCUSDT", 1.5),
        scanned("DDDUSDT", 2.0),
    ];
    let replaced_plan = plan(&current, &held, &HashSet::new(), &rows, &gates(), 3);
    assert_eq!(replaced_plan.delete, owned(&["BBBUSDT"]));
    assert_eq!(replaced_plan.add, owned(&["DDDUSDT"]));
    assert_eq!(replaced_plan.blocked.len(), 2);
    assert!(replaced_plan
        .blocked
        .iter()
        .any(|(symbol, _)| symbol == "BBBUSDT"));
}

#[test]
fn suspended_symbols_are_kept_without_counting_as_held() {
    let current = owned(&["AAAUSDT", "NVDAUSDT"]);
    let held: HashSet<String> = ["AAAUSDT".to_string(), "NVDAUSDT".to_string()]
        .into_iter()
        .collect();
    let suspended: HashSet<String> = ["NVDAUSDT".to_string()].into_iter().collect();
    let plan = plan(&current, &held, &suspended, &[], &gates(), 2);

    assert_eq!(plan.keep, owned(&["AAAUSDT", "NVDAUSDT"]));
    assert_eq!(plan.held, owned(&["AAAUSDT"]), "休市标的不能混入 held");
    assert_eq!(plan.suspended, owned(&["NVDAUSDT"]));
    assert!(plan.delete.is_empty());
}

#[test]
fn short_pool_is_filled_to_target_from_candidates() {
    let current = owned(&["AAAUSDT"]);
    let rows = vec![
        scanned("AAAUSDT", 1.5),
        scanned("BBBUSDT", 2.0),
        scanned("CCCUSDT", 1.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        3,
    );

    assert_eq!(plan.keep, owned(&["AAAUSDT"]));
    assert!(plan.delete.is_empty());
    assert_eq!(plan.add, owned(&["BBBUSDT", "CCCUSDT"]));
    assert_eq!(plan.candidates, owned(&["BBBUSDT", "CCCUSDT"]));
}

#[test]
fn insufficient_candidates_only_replace_what_is_available() {
    let current = owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]);
    let rows = vec![
        gate_failing("AAAUSDT", 0.5),
        gate_failing("BBBUSDT", 0.5),
        gate_failing("CCCUSDT", 0.5),
        scanned("DDDUSDT", 1.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        3,
    );

    assert_eq!(plan.keep, owned(&["BBBUSDT", "CCCUSDT"]));
    assert_eq!(plan.delete, owned(&["AAAUSDT"]));
    assert_eq!(plan.add, owned(&["DDDUSDT"]));
    assert_eq!(plan.candidates, owned(&["DDDUSDT"]));
    assert!(
        !plan.delete.contains(&"BBBUSDT".to_string())
            && !plan.delete.contains(&"CCCUSDT".to_string()),
        "候选不足时剩余不达标标的不应进入删除"
    );
}

#[test]
fn oversized_passing_pool_is_not_trimmed() {
    let current = owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]);
    let rows = vec![
        scanned("AAAUSDT", 1.0),
        scanned("BBBUSDT", 1.0),
        scanned("CCCUSDT", 1.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
    );

    assert_eq!(plan.keep, owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]));
    assert!(plan.delete.is_empty());
    assert!(plan.add.is_empty());
}

#[test]
fn full_gate_applies_to_pool_and_candidates() {
    let current = owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]);
    let mut too_wide = scanned("AAAUSDT", 1.0);
    too_wide.spread_pct = 0.13;
    let mut thin = scanned("BBBUSDT", 1.0);
    thin.quote_volume = 2_000_000.0;
    let mut wide = scanned("CCCUSDT", 1.0);
    wide.spread_pct = 0.09;
    let mut bad_candidate = scanned("EEEUSDT", 5.0);
    bad_candidate.spread_pct = 0.09;
    let rows = vec![too_wide, thin, wide, scanned("DDDUSDT", 1.0), bad_candidate];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        3,
    );

    assert_eq!(plan.keep, owned(&["BBBUSDT", "CCCUSDT"]));
    assert_eq!(plan.delete, owned(&["AAAUSDT"]));
    assert_eq!(plan.add, owned(&["DDDUSDT"]));
    assert_eq!(
        plan.candidates,
        owned(&["DDDUSDT"]),
        "点差过大的候选必须被剔除"
    );
}

#[test]
fn missing_scanned_symbol_is_deleted_with_reason() {
    let current = owned(&["AAAUSDT"]);
    let rows = vec![scanned("DDDUSDT", 1.0)];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        1,
    );

    assert!(plan.keep.is_empty());
    assert_eq!(plan.delete, owned(&["AAAUSDT"]));
    assert_eq!(
        plan.delete_reasons,
        vec![("AAAUSDT".to_string(), "缺少行情数据".to_string())]
    );
    assert_eq!(plan.add, owned(&["DDDUSDT"]));
}

#[test]
fn delete_reasons_capture_all_gate_failures() {
    let current = owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]);
    let mut too_wide = scanned("AAAUSDT", 1.0);
    too_wide.spread_pct = 0.13;
    let mut thin = scanned("BBBUSDT", 1.0);
    thin.quote_volume = 2_000_000.0;
    let mut wide = scanned("CCCUSDT", 1.0);
    wide.spread_pct = 0.09;
    let rows = vec![
        too_wide,
        thin,
        wide,
        scanned("DDDUSDT", 3.0),
        scanned("EEEUSDT", 2.0),
        scanned("FFFUSDT", 1.5),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        3,
    );

    assert_eq!(plan.delete, owned(&["AAAUSDT", "BBBUSDT", "CCCUSDT"]));
    assert_eq!(plan.delete_reasons.len(), 3);
    assert!(
        plan.delete_reasons[0].1.contains("盘口点差过大"),
        "实际原因: {:?}",
        plan.delete_reasons[0].1
    );
    assert_eq!(plan.delete_reasons[1].1, "24h 成交额偏低");
    assert!(
        plan.delete_reasons[2].1.contains("盘口点差过大"),
        "实际原因: {:?}",
        plan.delete_reasons[2].1
    );
    assert_eq!(plan.add, owned(&["DDDUSDT", "EEEUSDT", "FFFUSDT"]));
}

#[test]
fn duplicate_scanned_symbols_are_deduplicated() {
    let current = owned(&["AAAUSDT"]);
    let rows = vec![
        scanned("BBBUSDT", 1.0),
        scanned("BBBUSDT", 2.0),
        scanned("CCCUSDT", 3.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        3,
    );

    assert_eq!(plan.candidates, owned(&["CCCUSDT", "BBBUSDT"]));
    assert_eq!(plan.add, owned(&["CCCUSDT", "BBBUSDT"]));
    let unique: HashSet<&String> = plan.candidates.iter().collect();
    assert_eq!(unique.len(), plan.candidates.len(), "候选不得重复");
}

#[test]
fn duplicate_current_symbols_are_deduplicated() {
    let current = owned(&["AAAUSDT", "AAAUSDT", "BBBUSDT"]);
    let rows = vec![
        gate_failing("AAAUSDT", 0.5),
        scanned("BBBUSDT", 1.5),
        scanned("CCCUSDT", 1.8),
        scanned("DDDUSDT", 2.0),
    ];
    let deduped = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        2,
    );

    assert_eq!(deduped.keep, owned(&["BBBUSDT"]));
    assert_eq!(deduped.delete, owned(&["AAAUSDT"]), "AAA 只能删除一次");
    assert_eq!(deduped.delete_reasons.len(), 1);
    assert_eq!(deduped.delete_reasons[0].0, "AAAUSDT");
    assert_eq!(deduped.add, owned(&["DDDUSDT"]));

    // 全部通过时，重复的原池标的在 keep 中同样只出现一次。
    let current = owned(&["AAAUSDT", "AAAUSDT"]);
    let rows = vec![scanned("AAAUSDT", 1.0)];
    let all_pass = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        1,
    );
    assert_eq!(all_pass.keep, owned(&["AAAUSDT"]));
}

#[test]
fn candidates_are_sorted_by_speed_score_desc() {
    let current = owned(&["AAAUSDT"]);
    let rows = vec![
        scanned("AAAUSDT", 1.0),
        scanned("BBBUSDT", 1.2),
        scanned("CCCUSDT", 3.0),
        scanned("DDDUSDT", 2.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        5,
    );

    assert_eq!(plan.keep, owned(&["AAAUSDT"]));
    assert_eq!(plan.candidates, owned(&["CCCUSDT", "DDDUSDT", "BBBUSDT"]));
    assert_eq!(plan.add, owned(&["CCCUSDT", "DDDUSDT", "BBBUSDT"]));
}

#[test]
fn empty_input_and_zero_target_are_handled() {
    let first = plan(&[], &HashSet::new(), &HashSet::new(), &[], &gates(), 0);
    assert!(first.keep.is_empty());
    assert!(first.delete.is_empty());
    assert!(first.add.is_empty());
    assert!(first.held.is_empty());
    assert!(first.candidates.is_empty());
    assert!(first.delete_reasons.is_empty());

    // target = 0 且全部通过时不裁减合格标的。
    let current = owned(&["AAAUSDT"]);
    let rows = vec![scanned("AAAUSDT", 1.0)];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        0,
    );
    assert_eq!(plan.keep, owned(&["AAAUSDT"]));
    assert!(plan.delete.is_empty());
    assert!(plan.add.is_empty());
}

fn plan_custom(
    current: &[String],
    scanned: &[ScannedSymbol],
    target: usize,
    floors: &SpeedFloors,
    depth_ok: Option<&HashSet<String>>,
) -> ScanPlan {
    let tradfi = HashSet::new();
    plan_custom_tradfi(
        current,
        &HashSet::new(),
        &HashSet::new(),
        scanned,
        target,
        floors,
        depth_ok,
        &tradfi,
    )
}

/// 带 TradFi 占比上限的换池计划：用于验证「股票/商品类永续最多占整池 1/3」。
#[allow(clippy::too_many_arguments)]
fn plan_custom_tradfi(
    current: &[String],
    held: &HashSet<String>,
    suspended: &HashSet<String>,
    scanned: &[ScannedSymbol],
    target: usize,
    floors: &SpeedFloors,
    depth_ok: Option<&HashSet<String>>,
    tradfi: &HashSet<String>,
) -> ScanPlan {
    let gates = gates();
    let listing_short = HashSet::new();
    plan_with_speed(&PlanInput {
        current,
        held,
        suspended,
        scanned,
        gates: &gates,
        target,
        listing_short: &listing_short,
        min_listing_days: 0,
        floors,
        depth_ok,
        tradfi,
    })
}

#[test]
fn candidates_are_ranked_by_speed() {
    let current = owned(&["AAAUSDT"]);
    let rows = vec![
        scanned("AAAUSDT", 1.0),
        scanned_with_speed("CCCUSDT", 0.9, 1.0),
        scanned_with_speed("BBBUSDT", 0.4, 3.0),
    ];
    let plan = plan(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        &gates(),
        4,
    );
    assert_eq!(
        plan.candidates,
        owned(&["CCCUSDT", "BBBUSDT"]),
        "候选必须按速度分排序"
    );
    assert_eq!(plan.add, owned(&["CCCUSDT", "BBBUSDT"]));
}

#[test]
fn missing_depth_candidate_is_skipped() {
    let floors = SpeedFloors::default();
    let depth_ok: HashSet<String> = ["AAAUSDT".to_string()].into_iter().collect();
    let rows = vec![
        scanned_with_speed("AAAUSDT", 0.5, 1.0),
        scanned_with_speed("BBBUSDT", 1.0, 1.0),
    ];
    let plan = plan_custom(&[], &rows, 1, &floors, Some(&depth_ok));
    assert_eq!(
        plan.candidates,
        owned(&["AAAUSDT"]),
        "深度不达标的候选不能进池"
    );
    assert_eq!(plan.add, owned(&["AAAUSDT"]));
}

#[test]
fn relaxed_fills_when_strict_floors_fail() {
    let mut row = scanned_with_speed("BBBUSDT", 1.0, 1.0);
    row.speed = Some(crate::symbol_speed::TpSpeed {
        tp_rate: 0.01,
        timeout_rate: 0.99,
        ..speed_with(1.0, 1.0)
    });
    let floors = SpeedFloors {
        min_resolved: 20,
        min_tp_hits: 5,
        min_tp_rate: 0.5,
        max_timeout_rate: 0.5,
        min_sor_entries: 0,
    };
    let plan = plan_custom(&[], &[row], 1, &floors, None);
    assert_eq!(plan.add, owned(&["BBBUSDT"]), "达标不足时按速度补位");
    assert!(plan.relaxed, "补位必须标记 relaxed");
}

#[test]
fn replacement_is_immediate_and_uses_speed_order() {
    let current = owned(&["AAAUSDT", "BBBUSDT"]);
    let rows = vec![
        gate_failing("AAAUSDT", 0.5),
        gate_failing("BBBUSDT", 0.5),
        scanned_with_speed("DDDUSDT", 0.5, 1.0),
        scanned_with_speed("CCCUSDT", 1.0, 1.0),
    ];
    let plan = plan_custom(&current, &rows, 2, &SpeedFloors::default(), None);
    assert_eq!(plan.delete, owned(&["AAAUSDT", "BBBUSDT"]));
    assert_eq!(plan.add, owned(&["CCCUSDT", "DDDUSDT"]));
}

#[test]
fn replacement_prefers_slowest_incumbent() {
    let current = owned(&["AAAUSDT", "BBBUSDT"]);
    let mut rows = vec![
        scanned_with_speed("AAAUSDT", 0.1, 3.0),
        scanned_with_speed("BBBUSDT", 0.1, 2.0),
        scanned_with_speed("CCCUSDT", 0.5, 1.0),
    ];
    rows[0].spread_pct = 0.2;
    rows[1].spread_pct = 0.2;
    let plan = plan_custom(&current, &rows, 2, &SpeedFloors::default(), None);
    assert_eq!(plan.delete, owned(&["AAAUSDT"]), "最慢的原池标的优先被替换");
    assert_eq!(plan.add, owned(&["CCCUSDT"]));
    assert_eq!(plan.keep, owned(&["BBBUSDT"]));
}

#[test]
fn tradfi_candidates_are_capped_at_one_third_of_pool() {
    let tradfi: HashSet<String> = ["NVDAUSDT", "NVDLUSDT", "TSLAUSDT"]
        .into_iter()
        .map(String::from)
        .collect();
    let rows = vec![
        scanned_with_speed("NVDAUSDT", 3.0, 1.0),
        scanned_with_speed("NVDLUSDT", 2.0, 1.0),
        scanned_with_speed("TSLAUSDT", 1.0, 1.0),
        scanned_with_speed("AAAUSDT", 0.9, 1.0),
        scanned_with_speed("BBBUSDT", 0.8, 1.0),
        scanned_with_speed("CCCUSDT", 0.7, 1.0),
        scanned_with_speed("DDDUSDT", 0.6, 1.0),
    ];
    let plan = plan_custom_tradfi(
        &[],
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        6,
        &SpeedFloors::default(),
        None,
        &tradfi,
    );
    assert_eq!(plan.tradfi_cap, 2, "6 个位置最多 2 个股票/商品类永续");
    let added_tradfi = plan
        .add
        .iter()
        .filter(|symbol| tradfi.contains(*symbol))
        .count();
    assert_eq!(added_tradfi, 2, "新增的股票/商品类永续不能超过上限");
    assert_eq!(plan.add.len(), 6, "其余位置由加密标的补满");
    assert!(!plan.add.contains(&"TSLAUSDT".to_string()));
    assert!(
        plan.cap_skipped.contains(&"TSLAUSDT".to_string()),
        "被上限跳过的候选要留下原因供面板解释"
    );
}

#[test]
fn existing_tradfi_over_cap_is_evicted_slowest_first() {
    let tradfi: HashSet<String> = ["NVDAUSDT", "NVDLUSDT", "TSLAUSDT"]
        .into_iter()
        .map(String::from)
        .collect();
    let current = owned(&[
        "NVDAUSDT", "NVDLUSDT", "TSLAUSDT", "AAAUSDT", "BBBUSDT", "CCCUSDT",
    ]);
    let rows = vec![
        scanned_with_speed("NVDAUSDT", 1.0, 1.0),
        scanned_with_speed("NVDLUSDT", 1.0, 2.0),
        scanned_with_speed("TSLAUSDT", 1.0, 3.0),
        scanned_with_speed("AAAUSDT", 1.0, 1.0),
        scanned_with_speed("BBBUSDT", 1.0, 1.0),
        scanned_with_speed("CCCUSDT", 1.0, 1.0),
        scanned_with_speed("DDDUSDT", 2.0, 1.0),
    ];
    let plan = plan_custom_tradfi(
        &current,
        &HashSet::new(),
        &HashSet::new(),
        &rows,
        6,
        &SpeedFloors::default(),
        None,
        &tradfi,
    );
    assert_eq!(plan.tradfi_cap, 2);
    assert_eq!(
        plan.delete,
        owned(&["TSLAUSDT"]),
        "超限的股票/商品类永续按最慢优先剔除"
    );
    assert_eq!(plan.add, owned(&["DDDUSDT"]));
    assert_eq!(
        plan.keep,
        owned(&["NVDAUSDT", "NVDLUSDT", "AAAUSDT", "BBBUSDT", "CCCUSDT"])
    );
    assert!(
        plan.blocked
            .iter()
            .any(|(symbol, reason)| symbol == "TSLAUSDT" && reason.contains("1/3")),
        "剔除原因要写明占比上限"
    );
}

#[test]
fn held_and_suspended_tradfi_are_never_evicted() {
    let tradfi: HashSet<String> = ["NVDAUSDT", "NVDLUSDT", "TSLAUSDT", "EEEUSDT"]
        .into_iter()
        .map(String::from)
        .collect();
    let current = owned(&[
        "NVDAUSDT", "NVDLUSDT", "TSLAUSDT", "AAAUSDT", "BBBUSDT", "CCCUSDT",
    ]);
    let held: HashSet<String> = ["NVDAUSDT"].into_iter().map(String::from).collect();
    let suspended: HashSet<String> = ["NVDLUSDT"].into_iter().map(String::from).collect();
    let rows = vec![
        scanned_with_speed("NVDAUSDT", 1.0, 1.0),
        scanned_with_speed("NVDLUSDT", 1.0, 1.0),
        scanned_with_speed("TSLAUSDT", 1.0, 3.0),
        scanned_with_speed("AAAUSDT", 1.0, 1.0),
        scanned_with_speed("BBBUSDT", 1.0, 1.0),
        scanned_with_speed("CCCUSDT", 1.0, 1.0),
        scanned_with_speed("DDDUSDT", 2.0, 1.0),
        scanned_with_speed("EEEUSDT", 1.5, 1.0),
        scanned_with_speed("FFFUSDT", 1.0, 1.0),
    ];
    let plan = plan_custom_tradfi(
        &current,
        &held,
        &suspended,
        &rows,
        8,
        &SpeedFloors::default(),
        None,
        &tradfi,
    );
    assert_eq!(plan.tradfi_cap, 2, "8 个位置最多 2 个股票/商品类永续");
    assert_eq!(
        plan.delete,
        owned(&["TSLAUSDT"]),
        "持仓与休市的股票/商品类永续不能被剔除"
    );
    assert!(plan.keep.contains(&"NVDAUSDT".to_string()));
    assert!(plan.keep.contains(&"NVDLUSDT".to_string()));
    assert_eq!(plan.add, owned(&["DDDUSDT", "FFFUSDT"]));
    assert!(
        plan.cap_skipped.contains(&"EEEUSDT".to_string()),
        "名额已被持仓/休市占满时，新 TradFi 候选必须跳过"
    );
}

#[test]
fn low_model_opportunity_symbol_is_replaced_and_never_preferred() {
    // SOR 触发机会不足：标的到不了模型入场状态。原池内的要被替换；
    // 作为候选时只在严格达标者不足时才允许放宽补位。
    let floors = SpeedFloors {
        min_resolved: 10,
        min_tp_hits: 2,
        min_tp_rate: 0.5,
        max_timeout_rate: 0.5,
        min_sor_entries: 3,
    };
    let mut slow = scanned_with_speed("SLOWUSDT", 0.24, 2.0);
    slow.speed = Some(crate::symbol_speed::TpSpeed {
        tp_hits: 10,
        sl_hits: 2,
        breakeven_hits: 0,
        timeouts: 2,
        resolved: 14,
        tp_rate: 0.71,
        timeout_rate: 0.14,
        median_bars_to_tp: 2.0,
        speed_score: 0.24,
        sor_entries: 1,
        efficiency_ratio: 0.5,
        wick_ratio: 0.3,
    });

    // 原池内 + 有合格替换候选：触发机会不足 → 被替换并写明原因。
    // （无候选时不达标标的留在池里：绝不无替换缩池。）
    let mut fast = scanned_with_speed("FASTUSDT", 0.5, 2.0);
    fast.speed = Some(crate::symbol_speed::TpSpeed {
        sor_entries: 8,
        ..slow.speed.clone().unwrap()
    });
    let plan = plan_custom(
        &["SLOWUSDT".to_string()],
        &[slow.clone(), fast],
        1,
        &floors,
        None,
    );
    assert!(plan.delete.contains(&"SLOWUSDT".to_string()));
    assert!(
        plan.delete_reasons
            .iter()
            .any(|(symbol, reason)| symbol == "SLOWUSDT" && reason.contains("模型触发机会不足")),
        "删除原因必须写明是模型触发机会不足：{:?}",
        plan.delete_reasons
    );

    // 候选路径：严格达标者优先占位，触发机会不足者不补位。
    let mut fast = scanned_with_speed("FASTUSDT", 0.5, 2.0);
    fast.speed = Some(crate::symbol_speed::TpSpeed {
        sor_entries: 8,
        ..slow.speed.clone().unwrap()
    });
    let plan = plan_custom(&[], &[fast, slow], 1, &floors, None);
    assert_eq!(
        plan.add,
        owned(&["FASTUSDT"]),
        "严格达标者优先，放宽者不占位"
    );
    assert!(!plan.relaxed, "有严格达标候选时不得标记放宽");
}
