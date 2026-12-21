use super::*;
use rusqlite::Connection;

fn table() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, direction TEXT, \
             score REAL, features TEXT, ai_action TEXT, ai_reason TEXT, \
             decision TEXT, reject_reason TEXT, mode TEXT, repeats INTEGER); \
             CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, model TEXT, \
             purpose TEXT, ok INTEGER, latency_ms INTEGER, prompt_tokens INTEGER, completion_tokens INTEGER, \
             cost_usd REAL, error TEXT, raw_text TEXT);",
        )
        .unwrap();
    conn
}

fn insert_ai_call(conn: &Connection, ts: i64, provider: &str, latency_ms: i64) {
    conn.execute(
        "INSERT INTO ai_call_logs(ts, provider, latency_ms) VALUES(?1, ?2, ?3)",
        rusqlite::params![ts, provider, latency_ms],
    )
    .unwrap();
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM signals", [], |r| r.get(0))
        .unwrap()
}

fn repeats(conn: &Connection) -> i64 {
    conn.query_row("SELECT repeats FROM signals LIMIT 1", [], |r| r.get(0))
        .unwrap()
}

fn insert_signal(conn: &Connection, ts: i64, decision: &str, ai_action: &str, features: &str) {
    insert_signal_in(conn, "demo", ts, decision, ai_action, features);
}

fn insert_signal_in(
    conn: &Connection,
    mode: &str,
    ts: i64,
    decision: &str,
    ai_action: &str,
    features: &str,
) {
    conn.execute(
        "INSERT INTO signals(ts,symbol,direction,score,features,ai_action,\
             ai_reason,decision,reject_reason,mode,repeats) \
             VALUES(?1,'BTCUSDT','long',0.8,?2,?3,'',?4,'',?5,1)",
        rusqlite::params![ts, features, ai_action, decision, mode],
    )
    .unwrap();
}

#[test]
fn insight_is_merged_into_features_with_veto_source() {
    let row = AuditSignal::new("BTCUSDT")
        .with_direction("long")
        .with_score(-0.4)
        .with_ai("reject", "弱势")
        .with_decision("rejected")
        .with_stage("gate")
        .with_reject_reason("资金费率不利 0.1%");
    let features = row.features_with_meta();
    assert_eq!(features["insight"]["direction"], "long");
    assert_eq!(features["insight"]["magnitude"], 0.4);

    assert_eq!(features["insight"]["action"], "reject");
    assert_eq!(features["insight"]["vetoed_by"], "funding_veto");
    assert_eq!(features["insight"]["reason"], "资金费率不利 0.1%");
}

#[test]
fn half_ai_stats_reports_insight_coverage() {
    let conn = table();
    let now = 400_000;
    insert_signal(
        &conn,
        now - 10,
        "opened",
        "open_long",
        r#"{"insight":{"direction":"long","magnitude":0.8},"filter_trace":{"gate":"none"}}"#,
    );
    insert_signal(
        &conn,
        now - 20,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"ai_loss_signature"}}"#,
    );
    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["signals_total"], 2);
    assert_eq!(value["insight_coverage"], 0.5);
}

#[test]
fn half_ai_stats_counts_gates_and_scales() {
    let conn = table();
    let now = 100_000;
    insert_signal(
        &conn,
        now - 10,
        "opened",
        "open_long",
        r#"{"ai_scale":1.0,"filter_trace":{"gate":"none","decision":"opened"}}"#,
    );
    insert_signal(
        &conn,
        now - 20,
        "rejected",
        "open_long",
        r#"{"filter_trace":{"gate":"ai_fail_open"}}"#,
    );
    insert_signal(
        &conn,
        now - 30,
        "rejected",
        "reject",
        r#"{"ai_scale":0.5,"filter_trace":{"gate":"ai_loss_signature"}}"#,
    );
    insert_signal(
        &conn,
        now - 40,
        "rejected",
        "open_long",
        r#"{"ai_scale":0.75,"filter_trace":{"gate":"funding_veto"}}"#,
    );
    insert_signal(
        &conn,
        now - 50,
        "flat",
        "open_long",
        r#"{"filter_trace":{"gate":"none","skip":true}}"#,
    );
    insert_signal(
        &conn,
        now - 90_000,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"position_limit"}}"#,
    );

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["signals_total"], 5, "窗口外的信号不计入");
    assert_eq!(value["opened"], 1);
    assert_eq!(value["rejected"], 3);
    assert_eq!(
        value["ai_reviewed"], 3,
        "只算真正调用模型的复核：高分跳过与 fail-open 不计入"
    );
    assert_eq!(value["ai_fail_open"], 1);
    assert_eq!(value["high_score_skip"], 1);
    assert_eq!(value["scale_0_5"], 1);
    assert_eq!(value["scale_0_75"], 1);
    assert_eq!(value["scale_0_9_1"], 1);
    assert_eq!(value["scale_none"], 2);
    assert_eq!(value["gates"]["funding_veto"], 1);
    assert_eq!(value["gates"]["ai_loss_signature"], 1);
    assert_eq!(value["gates"]["ai_fail_open"], 1);
    assert_eq!(
        value["gates"]["none"], 0,
        "闸门分布只统计 rejected；opened/flat 不计入"
    );
    assert_eq!(value["gates"]["position_limit"], 0, "窗口外的闸门不应计数");
    assert_eq!(
        value["ai_veto_rate_pct"], 33.33,
        "仅 AI 主动否决计入: 1 / ai_reviewed 3"
    );
    assert_eq!(value["ai_latency_samples"], 0, "无 AI 调用样本");
    assert_eq!(value["ai_latency_p99_ms"], 0.0);
    assert_eq!(value["ai_latency_max_ms"], 0.0);
    assert_eq!(value["ai_latency_by_provider"], json!({}));
}

#[test]
fn half_ai_stats_counts_fail_open_from_trace() {
    let conn = table();
    let now = 320_000;
    // 真实 fail-open：gate 为 none，靠 filter_trace.fail_open 计入。
    insert_signal(
        &conn,
        now - 10,
        "opened",
        "open_long",
        r#"{"ai_scale":0.5,"filter_trace":{"gate":"none","decision":"opened","fail_open":true}}"#,
    );
    // 旧格式：gate 已是 ai_fail_open。
    insert_signal(
        &conn,
        now - 20,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"ai_fail_open"}}"#,
    );
    // gate 与 trace 同时命中同一条，不能重复计数。
    insert_signal(
        &conn,
        now - 30,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"ai_fail_open","fail_open":true}}"#,
    );
    // 正常满仓开仓不误计。
    insert_signal(
        &conn,
        now - 40,
        "opened",
        "open_long",
        r#"{"ai_scale":1.0,"filter_trace":{"gate":"none","decision":"opened"}}"#,
    );

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["signals_total"], 4);
    assert_eq!(
        value["ai_fail_open"], 3,
        "trace 标记 + gate 标记都要计入，且同一行不重复"
    );
    assert_eq!(value["gates"]["ai_fail_open"], 2);
    assert_eq!(
        value["gates"]["none"], 0,
        "正常开仓不属于 rejected，不进入闸门分布"
    );
}

#[test]
fn ai_disabled_scale_is_not_counted_as_fail_open() {
    let conn = table();
    let now = 330_000;
    // AI 总开关关闭：reason 不含 fail-open，reviewed=false，只是降 scale 开仓。
    insert_signal(
        &conn,
        now - 10,
        "opened",
        "open_long",
        r#"{"ai_scale":0.5,"ai_review":{"reviewed":false},"filter_trace":{"gate":"none"}}"#,
    );
    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["ai_fail_open"], 0, "AI 关闭不是 fail-open");
    assert_eq!(value["ai_reviewed"], 0, "AI 关闭不是复核");

    let mut row = AuditSignal::new("BTCUSDT")
        .with_decision("opened")
        .with_ai("open_long", "AI 复核未启用");
    row.scale = Some(0.5);
    row.provider = None;
    let features = row.features_with_meta();
    assert!(
        features["filter_trace"].get("fail_open").is_none(),
        "不能再用 scale<1 + provider 为空推断 fail-open: {features}"
    );
}

#[test]
fn ai_latency_only_counts_review_calls() {
    let conn = table();
    let now = 340_000;
    conn.execute(
            "INSERT INTO ai_call_logs(ts,provider,latency_ms,purpose) VALUES(?1,'alpha',100,'engine_review')",
            [now - 10],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO ai_call_logs(ts,provider,latency_ms,purpose) VALUES(?1,'alpha',9999,'global_review')",
            [now - 20],
        )
        .unwrap();
    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(
        value["ai_latency_samples"], 1,
        "全局复盘延迟不能污染复核延迟"
    );
    assert_eq!(value["ai_latency_max_ms"], 100.0);
}

#[test]
fn half_ai_stats_counts_prompt_profiles() {
    let conn = table();
    let now = 300_000;
    insert_signal(
        &conn,
        now - 10,
        "opened",
        "open_long",
        r#"{"ai_prompt_profile":"full","filter_trace":{"gate":"none"}}"#,
    );
    insert_signal(
        &conn,
        now - 20,
        "opened",
        "open_long",
        r#"{"ai_prompt_profile":"slim","filter_trace":{"gate":"none"}}"#,
    );
    insert_signal(
        &conn,
        now - 30,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"ai_loss_signature"}}"#,
    );

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["ai_prompt_full"], 1, "完整档位计数");
    assert_eq!(value["ai_prompt_slim"], 1, "瘦身档位计数");
}

#[test]
fn half_ai_stats_filters_by_mode() {
    let conn = table();
    let now = 200_000;
    insert_signal_in(
        &conn,
        "demo",
        now - 10,
        "opened",
        "open_long",
        r#"{"ai_scale":1.0,"filter_trace":{"gate":"none"}}"#,
    );
    insert_signal_in(
        &conn,
        "demo",
        now - 20,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"ai_loss_signature"}}"#,
    );
    insert_signal_in(
        &conn,
        "live",
        now - 15,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"position_limit"}}"#,
    );

    let demo = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(demo["signals_total"], 2, "只统计当前模式");
    assert_eq!(demo["opened"], 1);
    assert_eq!(demo["rejected"], 1);
    assert_eq!(demo["gates"]["ai_loss_signature"], 1);
    assert_eq!(demo["gates"]["position_limit"], 0, "live 信号不能混进 demo");

    let live = half_ai_stats(&conn, "live", now, 86_400);
    assert_eq!(live["signals_total"], 1);
    assert_eq!(live["gates"]["position_limit"], 1);
    assert_eq!(live["gates"]["none"], 0);
}

#[test]
fn ai_veto_rate_uses_ai_reviewed_denominator() {
    let conn = table();
    let now = 300_000;
    insert_signal_in(
        &conn,
        "demo",
        now - 10,
        "opened",
        "open_long",
        r#"{"filter_trace":{"gate":"none"}}"#,
    );
    insert_signal_in(
        &conn,
        "demo",
        now - 20,
        "rejected",
        "reject",
        r#"{"filter_trace":{"gate":"other"}}"#,
    );
    insert_signal_in(
        &conn,
        "demo",
        now - 30,
        "flat",
        "none",
        r#"{"filter_trace":{"gate":"none"}}"#,
    );
    insert_signal_in(
        &conn,
        "demo",
        now - 40,
        "flat",
        "",
        r#"{"filter_trace":{"gate":"none"}}"#,
    );

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["signals_total"], 4);
    assert_eq!(value["ai_reviewed"], 2, "none/空动作不算 AI 复核过");
    assert_eq!(
        value["ai_veto_rate_pct"], 50.0,
        "分母取 ai_reviewed，而不是全部信号"
    );
}

#[test]
fn half_ai_stats_scopes_ai_latency_by_mode_when_column_exists() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE ai_call_logs(id INTEGER PRIMARY KEY, ts INTEGER, provider TEXT, \
               latency_ms INTEGER, mode TEXT); \
             INSERT INTO ai_call_logs VALUES(1, 100, 'p', 50, 'demo'); \
             INSERT INTO ai_call_logs VALUES(2, 100, 'p', 400, 'live');",
    )
    .unwrap();

    let demo = half_ai_stats(&conn, "demo", 200, 1_000);
    assert_eq!(demo["ai_latency_scope"], "mode");
    assert_eq!(demo["ai_latency_samples"], 1);
    assert_eq!(demo["ai_latency_p95_ms"], 50.0);

    let live = half_ai_stats(&conn, "live", 200, 1_000);
    assert_eq!(live["ai_latency_samples"], 1);
    assert_eq!(live["ai_latency_p95_ms"], 400.0);
}

#[test]
fn half_ai_stats_handles_empty_window() {
    let conn = table();
    let value = half_ai_stats(&conn, "demo", 424_242, 86_400);
    assert_eq!(value["signals_total"], 0);
    assert_eq!(value["opened"], 0);
    assert_eq!(value["rejected"], 0);
    assert_eq!(value["ai_reviewed"], 0);
    assert_eq!(value["ai_veto_rate_pct"], 0.0);
    assert_eq!(value["scale_none"], 0);
    assert_eq!(value["ai_fail_open"], 0);
    assert_eq!(value["high_score_skip"], 0);
    assert_eq!(value["ai_latency_p50_ms"], 0.0);
    assert_eq!(value["ai_latency_p95_ms"], 0.0);
    assert_eq!(value["ai_latency_p99_ms"], 0.0);
    assert_eq!(value["ai_latency_max_ms"], 0.0);
    assert_eq!(value["ai_latency_samples"], 0);
    assert_eq!(value["ai_latency_by_provider"], json!({}));
    assert_eq!(value["gates"]["none"], 0);
    assert_eq!(value["gates"]["ai_loss_signature"], 0);
}

#[test]
fn half_ai_stats_includes_p99_and_max() {
    let conn = table();
    let now = 500_000;
    for latency in 1..=100 {
        insert_ai_call(&conn, now - 10, "alpha", latency);
    }
    insert_ai_call(&conn, now - 90_000, "alpha", 9_999);

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["ai_latency_samples"], 100, "只统计窗口内正延迟样本");
    assert_eq!(
        value["ai_latency_p50_ms"], 51.0,
        "nearest-rank: floor(100*0.5)"
    );
    assert_eq!(value["ai_latency_p95_ms"], 96.0);
    assert_eq!(value["ai_latency_p99_ms"], 100.0);
    assert_eq!(value["ai_latency_max_ms"], 100.0);
    assert_eq!(value["ai_latency_scope"], "all_modes");
    assert_eq!(value["ai_latency_by_provider"]["alpha"]["samples"], 100);
    assert_eq!(value["ai_latency_by_provider"]["alpha"]["p99_ms"], 100.0);
}

#[test]
fn half_ai_stats_groups_latency_by_provider() {
    let conn = table();
    let now = 600_000;
    insert_ai_call(&conn, now - 10, "alpha", 100);
    insert_ai_call(&conn, now - 20, "alpha", 200);
    insert_ai_call(&conn, now - 30, "alpha", 300);
    insert_ai_call(&conn, now - 40, "beta", 50);
    insert_ai_call(&conn, now - 50, "beta", 60);
    insert_ai_call(&conn, now - 60, "", 10);
    insert_ai_call(&conn, now - 70, "beta", 0);

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["ai_latency_samples"], 6, "零延迟不计入样本");
    let by_provider = &value["ai_latency_by_provider"];
    assert_eq!(by_provider["alpha"]["samples"], 3);
    assert_eq!(by_provider["alpha"]["p50_ms"], 200.0);
    assert_eq!(by_provider["alpha"]["p95_ms"], 300.0);
    assert_eq!(by_provider["alpha"]["p99_ms"], 300.0);
    assert_eq!(by_provider["beta"]["samples"], 2);
    assert_eq!(by_provider["beta"]["p95_ms"], 60.0);
    assert_eq!(
        by_provider["unknown"]["samples"], 1,
        "空 provider 归入 unknown"
    );
    assert_eq!(by_provider["unknown"]["p50_ms"], 10.0);
}

#[test]
fn half_ai_stats_reports_wall_and_queue_percentiles() {
    let conn = table();
    let now = 700_000;
    for (index, (wall, queue)) in [(100, 10), (200, 20), (300, 30), (400, 40), (500, 50)]
        .into_iter()
        .enumerate()
    {
        let features = json!({
            "ai_latency": {"wall_ms": wall, "provider_ms": 80, "queue_ms": queue},
            "filter_trace": {"gate": "none"},
        })
        .to_string();
        insert_signal_in(
            &conn,
            "demo",
            now - 10 - index as i64,
            "opened",
            "open_long",
            &features,
        );
    }

    let value = half_ai_stats(&conn, "demo", now, 86_400);
    assert_eq!(value["ai_wall_samples"], 5);
    assert_eq!(value["ai_wall_p50_ms"], 300.0, "nearest-rank: floor(5*0.5)");
    assert_eq!(value["ai_wall_p95_ms"], 500.0);
    assert_eq!(value["ai_wall_p99_ms"], 500.0);
    assert_eq!(value["ai_queue_samples"], 5);
    assert_eq!(value["ai_queue_p50_ms"], 30.0);
    assert_eq!(value["ai_queue_p95_ms"], 50.0);
    assert_eq!(value["ai_queue_p99_ms"], 50.0);
}

#[test]
fn half_ai_stats_reports_zero_when_latency_missing() {
    let conn = table();
    insert_signal(
        &conn,
        800_000,
        "opened",
        "open_long",
        r#"{"filter_trace":{"gate":"none"}}"#,
    );
    let value = half_ai_stats(&conn, "demo", 800_000, 86_400);
    assert_eq!(value["ai_wall_samples"], 0);
    assert_eq!(value["ai_wall_p95_ms"], 0.0);
    assert_eq!(value["ai_queue_samples"], 0);
    assert_eq!(value["ai_queue_p95_ms"], 0.0);
}

#[test]
fn percentile_handles_small_sample_without_panic() {
    assert_eq!(percentile(&[], 0.99), 0.0);
    assert_eq!(percentile(&[42.0], 0.99), 42.0);
    assert_eq!(percentile(&[42.0], 0.0), 42.0);
    assert_eq!(percentile(&[10.0, 20.0], 0.99), 20.0);
    assert_eq!(percentile(&[10.0, 20.0], 0.0), 10.0);
    assert_eq!(percentile(&[10.0, 20.0], 1.0), 20.0, "q=1 不越界");
}

#[test]
fn identical_signals_merge_and_keep_the_scan_count() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let row = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    record(&tx, "demo", 1000, &[row.clone()]).unwrap();
    record(&tx, "demo", 1015, &[row.clone()]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "相同信号只能留一行");
    assert_eq!(repeats(&conn), 2, "repeats 要记真实扫描次数");
}

#[test]
fn reasons_that_differ_only_by_numbers_still_merge() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    record(
        &tx,
        "demo",
        1000,
        &[AuditSignal::new("BTCUSDT")
            .with_decision("rejected")
            .with_reject_reason("波动率过低 0.030% < 0.050%")],
    )
    .unwrap();
    record(
        &tx,
        "demo",
        1015,
        &[AuditSignal::new("BTCUSDT")
            .with_decision("rejected")
            .with_reject_reason("波动率过低 0.040% < 0.050%")],
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "同一类原因不该每轮都插一行");
    assert_eq!(repeats(&conn), 2);
}

#[test]
fn different_reasons_are_kept_apart() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    record(
        &tx,
        "demo",
        1000,
        &[AuditSignal::new("BTCUSDT")
            .with_decision("rejected")
            .with_reject_reason("波动率过低")],
    )
    .unwrap();
    record(
        &tx,
        "demo",
        1001,
        &[AuditSignal::new("BTCUSDT")
            .with_decision("rejected")
            .with_reject_reason("量能不足")],
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 2, "原因不同就是不同的拒绝理由");
}

#[test]
fn rows_outside_the_merge_window_start_a_new_line() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let row = AuditSignal::new("ETHUSDT").with_decision("flat");
    record(&tx, "demo", 1000, &[row.clone()]).unwrap();
    record(&tx, "demo", 1000 + MERGE_WINDOW_SEC + 1, &[row]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 2);
}

#[test]
fn gate_stage_is_recorded_in_features() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    record(
        &tx,
        "demo",
        1000,
        &[AuditSignal::new("BTCUSDT")
            .with_stage("gate")
            .with_decision("rejected")
            .with_reject_reason("量能不足")],
    )
    .unwrap();
    tx.commit().unwrap();
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["stage"], "gate");
}

#[test]
fn audit_signal_persists_ai_meta_in_features() {
    let mut row = AuditSignal::new("BTCUSDT").with_ai("open_long", "趋势向上");
    row.data_quality = Some(0.77);
    row.rr_target = Some(1.6);
    row.valid_bars = Some(6);
    row.invalidation_price = Some(97.5);
    row.entry_price = Some(99.8);
    let features = row.features_with_meta();
    assert_eq!(features["ai_dq"], 0.77);
    assert_eq!(features["ai_rr"], 1.6);
    assert_eq!(features["ai_vb"], 6);
    assert_eq!(features["ai_ip"], 97.5);
    assert_eq!(features["ai_ep"], 99.8);
}

#[test]
fn audit_signal_persists_ai_latency_in_features() {
    let mut row = AuditSignal::new("BTCUSDT");
    row.provider_ms = Some(120);
    row.queue_ms = Some(30);
    row.wall_ms = Some(180);
    let features = row.features_with_meta();
    assert_eq!(features["ai_latency"]["wall_ms"], 180);
    assert_eq!(features["ai_latency"]["provider_ms"], 120);
    assert_eq!(features["ai_latency"]["queue_ms"], 30);
}

#[test]
fn review_latency_is_persisted_in_features() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let mut row = AuditSignal::new("ETHUSDT").with_decision("opened");
    row.provider_ms = Some(120);
    row.queue_ms = Some(30);
    row.wall_ms = Some(180);
    record(&tx, "demo", 1000, &[row]).unwrap();
    tx.commit().unwrap();
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["ai_latency"]["wall_ms"], 180);
    assert_eq!(value["ai_latency"]["provider_ms"], 120);
    assert_eq!(value["ai_latency"]["queue_ms"], 30);
}

#[test]
fn audit_signal_persists_ai_text_fields() {
    let mut row = AuditSignal::new("BTCUSDT").with_ai("open_long", "趋势向上");
    row.invalidation_text = Some("跌破 97.5 失效".to_string());
    row.risk_text = Some("高位放量；资金费率抬升".to_string());
    let features = row.features_with_meta();
    assert_eq!(features["ai_inv"], "跌破 97.5 失效");
    assert_eq!(features["ai_risk"], "高位放量；资金费率抬升");
}

#[test]
fn audit_signal_omits_empty_ai_text_fields() {
    let row = AuditSignal::new("BTCUSDT");
    let features = row.features_with_meta();
    assert!(
        features.get("ai_inv").is_none(),
        "无失效文本时不应写入 ai_inv: {features}"
    );
    assert!(
        features.get("ai_risk").is_none(),
        "无风险文本时不应写入 ai_risk: {features}"
    );
}

#[test]
fn record_persists_ai_meta_in_signals() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let mut row = AuditSignal::new("ETHUSDT").with_ai("open_long", "趋势向上");
    row.data_quality = Some(0.77);
    row.rr_target = Some(1.6);
    row.valid_bars = Some(6);
    row.invalidation_price = Some(97.5);
    row.entry_price = Some(99.8);
    record(&tx, "demo", 1000, &[row]).unwrap();
    tx.commit().unwrap();
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["ai_dq"], 0.77);
    assert_eq!(value["ai_rr"], 1.6);
    assert_eq!(value["ai_vb"], 6);
    assert_eq!(value["ai_ip"], 97.5);
    assert_eq!(value["ai_ep"], 99.8);
}

#[test]
fn merged_signal_keeps_previous_ai_meta_when_new_row_missing() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let mut first = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    first.data_quality = Some(0.8);
    record(&tx, "demo", 1000, &[first]).unwrap();
    // 第二轮模型没给 dq，合并后不能把旧值清空。
    let second = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    record(&tx, "demo", 1015, &[second]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "同类信号应合并成一行");
    assert_eq!(repeats(&conn), 2, "合并要累加扫描次数");
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["ai_dq"], 0.8, "新行缺 ai_dq 时要沿用旧值");
}

#[test]
fn merged_signal_drops_stale_ai_text_when_new_round_missing() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let mut first = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    first.data_quality = Some(0.8);
    first.invalidation_text = Some("跌破 EMA".to_string());
    first.risk_text = Some("上方套牢".to_string());
    record(&tx, "demo", 1000, &[first]).unwrap();
    // 第二轮同键但没有文本：数值沿用旧值，文本必须以最新一轮为准消失。
    let second = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    record(&tx, "demo", 1015, &[second]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "同类信号应合并成一行");
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(value["ai_dq"], 0.8, "数值字段新行缺失时仍沿用旧值");
    assert!(
        value.get("ai_inv").is_none(),
        "新行没给失效文本时不得残留旧值: {value}"
    );
    assert!(
        value.get("ai_risk").is_none(),
        "新行没给风险文本时不得残留旧值: {value}"
    );
}

#[test]
fn filter_trace_classifies_funding_veto() {
    let row = AuditSignal::new("BTCUSDT")
        .with_stage("gate")
        .with_decision("rejected")
        .with_reject_reason("资金费率不利 0.12%");
    let features = row.features_with_meta();
    assert_eq!(features["filter_trace"]["stage"], "gate");
    assert_eq!(features["filter_trace"]["decision"], "rejected");
    assert_eq!(features["filter_trace"]["gate"], "funding_veto");
    assert_eq!(
        features["filter_trace"]["reject_reason"],
        "资金费率不利 0.12%"
    );
}

#[test]
fn filter_trace_classifies_position_limit() {
    let row = AuditSignal::new("BTCUSDT")
        .with_stage("gate")
        .with_decision("rejected")
        .with_reject_reason("持仓数 2 已达上限 2");
    let features = row.features_with_meta();
    assert_eq!(features["filter_trace"]["gate"], "position_limit");
}

#[test]
fn filter_trace_classifies_ai_fail_open() {
    let row = AuditSignal::new("BTCUSDT")
        .with_decision("opened")
        .with_reject_reason("AI 复核失败，按 fail-open 降仓: timeout");
    let features = row.features_with_meta();
    assert_eq!(features["filter_trace"]["gate"], "ai_fail_open");
}

#[test]
fn filter_trace_marks_fail_open_scaled_open() {
    let mut row = AuditSignal::new("BTCUSDT")
        .with_ai("open_long", "AI 复核失败，按 fail-open 降仓: timeout")
        .with_decision("opened");
    row.scale = Some(0.5);
    let features = row.features_with_meta();
    assert_eq!(
        features["filter_trace"]["gate"], "none",
        "fail-open 是开仓 + 降 scale，不是拒单"
    );
    assert_eq!(features["filter_trace"]["fail_open"], true);
}

#[test]
fn filter_trace_does_not_infer_fail_open_from_unreviewed_scale() {
    let mut row = AuditSignal::new("BTCUSDT").with_decision("opened");
    row.scale = Some(0.5);
    assert!(row.provider.is_none(), "AI 关闭时同样没有复核供应商");
    let features = row.features_with_meta();
    assert!(
        features["filter_trace"].get("fail_open").is_none(),
        "AI 关闭降 scale 不能冒充 fail-open: {features}"
    );
}

#[test]
fn filter_trace_high_score_skip_is_not_fail_open() {
    let mut row = AuditSignal::new("BTCUSDT").with_ai("open_long", "ai_skip=high_score");
    row.scale = Some(1.0);
    let features = row.features_with_meta();
    assert_eq!(features["filter_trace"]["skip"], true);
    assert!(
        features["filter_trace"].get("fail_open").is_none(),
        "满仓高分跳过不是 fail-open: {features}"
    );
}

#[test]
fn filter_trace_persists_scale() {
    let mut row = AuditSignal::new("BTCUSDT").with_ai("open_long", "趋势向上");
    row.scale = Some(0.5);
    let features = row.features_with_meta();
    assert_eq!(features["ai_scale"], 0.5);
    assert_eq!(features["filter_trace"]["scale"], 0.5);
    assert_eq!(features["filter_trace"]["ai_action"], "open_long");
}

#[test]
fn filter_trace_marks_high_score_skip() {
    let mut row = AuditSignal::new("BTCUSDT").with_ai("open_long", "ai_skip=high_score");
    row.scale = Some(1.0);
    let features = row.features_with_meta();
    assert_eq!(features["filter_trace"]["gate"], "none");
    assert_eq!(features["filter_trace"]["skip"], true);
    assert_eq!(features["filter_trace"]["ai_action"], "open_long");
}

#[test]
fn classify_gate_covers_stable_prefixes() {
    assert_eq!(classify_gate("", "gate"), "none");
    assert_eq!(classify_gate("资金费率不利 0.1%", ""), "funding_veto");

    assert_eq!(classify_gate("持仓数 2 已达上限 2", ""), "position_limit");
    assert_eq!(classify_gate("已有持仓：BTCUSDT", ""), "position_limit");
    assert_eq!(
        classify_gate("AI 复核失败，按 fail-open 降仓: x", ""),
        "ai_fail_open"
    );
    assert_eq!(
        classify_gate("AI 命中败率特征拒: S1", ""),
        "ai_loss_signature"
    );
    assert_eq!(
        classify_gate("AI 引用未授权败率特征编号: X9", ""),
        "ai_loss_signature"
    );
    assert_eq!(
        classify_gate("AI 未批准开仓（hold），按 fail-closed 不开仓", ""),
        "ai_direction"
    );

    assert_eq!(classify_gate("方向不一致", ""), "ai_direction");
    assert_eq!(classify_gate("AI 方向为 short", ""), "ai_direction");
    assert_eq!(classify_gate("量能不足 0.79 < 0.8", ""), "volume_filter");
    assert_eq!(
        classify_gate("波动率过高 5.2% > 4%", ""),
        "volatility_filter"
    );
    assert_eq!(classify_gate("量能不足", ""), "volume_filter");
}

#[test]
fn merged_signal_keeps_latest_filter_trace() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    record(
        &tx,
        "demo",
        1000,
        &[AuditSignal::new("BTCUSDT")
            .with_stage("gate")
            .with_decision("rejected")
            .with_reject_reason("量能不足")],
    )
    .unwrap();
    record(
        &tx,
        "demo",
        1015,
        &[AuditSignal::new("BTCUSDT")
            .with_decision("rejected")
            .with_reject_reason("量能不足")],
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "同类信号应合并成一行");
    assert_eq!(repeats(&conn), 2);
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert_eq!(
        value["filter_trace"]["stage"], "",
        "合并后 filter_trace 必须是最新一轮"
    );
}

#[test]
fn merged_signal_drops_stale_ai_scale() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let mut first = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    first.scale = Some(0.8);
    record(&tx, "demo", 1000, &[first]).unwrap();
    // 第二轮同键但没有 scale：ai_scale 必须按轮次消失，不能沿用旧值。
    let second = AuditSignal::new("BTCUSDT")
        .with_decision("flat")
        .with_reject_reason("波动率过低");
    record(&tx, "demo", 1015, &[second]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 1, "同类信号应合并成一行");
    let features: String = conn
        .query_row("SELECT features FROM signals", [], |r| r.get(0))
        .unwrap();
    let value: Value = serde_json::from_str(&features).unwrap();
    assert!(
        value.get("ai_scale").is_none(),
        "新行没给 scale 时不得残留旧 ai_scale: {value}"
    );
    assert!(
        value["filter_trace"]["scale"].is_null(),
        "filter_trace.scale 应反映本轮无 scale: {value}"
    );
}

#[test]
fn modes_do_not_share_rows() {
    let mut conn = table();
    let tx = conn.transaction().unwrap();
    let row = AuditSignal::new("BTCUSDT").with_decision("flat");
    record(&tx, "demo", 1000, &[row.clone()]).unwrap();
    record(&tx, "live", 1001, &[row]).unwrap();
    tx.commit().unwrap();
    assert_eq!(count(&conn), 2);
}

#[test]
fn prediction_audit_columns_are_recorded_and_preserved_on_merge() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&conn).unwrap();
    let mut row = AuditSignal::new("BTCUSDT")
        .with_direction("long")
        .with_score(0.6)
        .with_ai("none", "")
        .with_decision("flat")
        .with_reject_reason("测试");
    row.p_up = 0.7;
    row.p_down = 0.2;
    row.p_flat = 0.1;
    row.expected_return = 0.0025;
    row.return_q10 = -0.001;
    row.return_q50 = 0.002;
    row.return_q90 = 0.005;
    row.prediction_path = "{\"model_action\":\"long\"}".into();
    row.inputs_hash = "abc123".into();
    {
        let tx = conn.transaction().unwrap();
        record(&tx, "demo", 1_000, &[row.clone()]).unwrap();
        tx.commit().unwrap();
    }
    let read = |conn: &Connection| -> (f64, f64, f64, f64, f64, String, String) {
        conn.query_row(
            "SELECT p_up, p_down, p_flat, expected_return, return_q90, prediction_path, inputs_hash \
             FROM signals WHERE symbol='BTCUSDT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
        )
        .unwrap()
    };
    let (p_up, p_down, p_flat, expected, q90, path, hash) = read(&conn);
    assert!(
        (p_up - 0.7).abs() < 1e-12 && (p_down - 0.2).abs() < 1e-12 && (p_flat - 0.1).abs() < 1e-12
    );
    assert!((expected - 0.0025).abs() < 1e-12 && (q90 - 0.005).abs() < 1e-12);
    assert_eq!(path, "{\"model_action\":\"long\"}");
    assert_eq!(hash, "abc123");

    // Merge without prediction data keeps previous audit values.
    let plain = AuditSignal::new("BTCUSDT")
        .with_direction("long")
        .with_score(0.61)
        .with_ai("none", "")
        .with_decision("flat")
        .with_reject_reason("测试");
    {
        let tx = conn.transaction().unwrap();
        record(&tx, "demo", 1_100, &[plain]).unwrap();
        tx.commit().unwrap();
    }
    let (p_up, _, _, expected, _, _, hash) = read(&conn);
    assert!((p_up - 0.7).abs() < 1e-12 && (expected - 0.0025).abs() < 1e-12 && hash == "abc123");

    // Merge with new prediction data overwrites values.
    let mut row2 = AuditSignal::new("BTCUSDT")
        .with_direction("long")
        .with_score(0.4)
        .with_ai("none", "")
        .with_decision("flat")
        .with_reject_reason("测试");
    row2.p_up = 0.2;
    row2.p_down = 0.7;
    row2.p_flat = 0.1;
    row2.expected_return = -0.001;
    row2.inputs_hash = "def456".into();
    {
        let tx = conn.transaction().unwrap();
        record(&tx, "demo", 1_200, &[row2]).unwrap();
        tx.commit().unwrap();
    }
    let (p_up, p_down, _, expected, _, _, hash) = read(&conn);
    assert!(
        (p_up - 0.2).abs() < 1e-12
            && (p_down - 0.7).abs() < 1e-12
            && (expected + 0.001).abs() < 1e-12
    );
    assert_eq!(hash, "def456");
}
