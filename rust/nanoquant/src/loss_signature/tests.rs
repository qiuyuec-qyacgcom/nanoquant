use super::*;

fn values() -> BTreeMap<String, f64> {
    BTreeMap::from([
        ("atr_pct".to_string(), 2.0),
        ("expected_edge_bps".to_string(), 88.2),
        ("chase_distance_pct".to_string(), 5.0),
        ("trend_consistency".to_string(), 0.8),
        ("spread_bps".to_string(), 2.0),
        ("volume_impact".to_string(), 1.5),
        ("vol_ratio".to_string(), 0.9),
    ])
}

fn signature(code: &str, feature_key: &str, operator: &str, threshold: f64) -> LossSignature {
    LossSignature {
        id: 1,
        code: code.to_string(),
        name: feature_key.to_string(),
        category: "test".to_string(),
        feature_key: feature_key.to_string(),
        operator: operator.to_string(),
        threshold,
        unit: String::new(),
        description: String::new(),
        evidence: json!({}),
        status: "active".to_string(),
        enabled: true,
        version: 1,
        source: SEED_SOURCE.to_string(),
        scope_side: String::new(),
        scope_regime: String::new(),
        scope_symbol: String::new(),
        scope_timeframe: String::new(),
    }
}

#[test]
fn null_scope_columns_read_as_empty() {
    let conn = Connection::open_in_memory().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT 1,'S1','n','c','atr_pct','gt',1.0,'','','{}','active',1,1,'',\
                 NULL,NULL,NULL,NULL",
        )
        .unwrap();
    let rule = stmt.query_row([], row_to_signature).unwrap();
    assert_eq!(rule.scope_side, "");
    assert_eq!(rule.scope_regime, "");
    assert_eq!(rule.scope_symbol, "");
    assert_eq!(rule.scope_timeframe, "");
}

#[test]
fn ensure_tables_backfills_null_scope_columns() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE loss_signatures(\
             id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, name TEXT NOT NULL, \
             category TEXT NOT NULL, rule_kind TEXT NOT NULL, operator TEXT NOT NULL DEFAULT 'gt', \
             threshold REAL NOT NULL, unit TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '', \
             evidence_json TEXT NOT NULL DEFAULT '{}', status TEXT NOT NULL DEFAULT 'active', \
             enabled INTEGER NOT NULL DEFAULT 1, version INTEGER NOT NULL DEFAULT 1, \
             source TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
             scope_side TEXT, scope_regime TEXT, scope_symbol TEXT, scope_timeframe TEXT); \
             INSERT INTO loss_signatures(id,code,name,category,rule_kind,threshold,created_at,updated_at,\
             scope_side,scope_regime,scope_symbol,scope_timeframe) \
             VALUES(999,'SX','x','c','atr_pct',1.0,0,0,NULL,NULL,NULL,NULL);",
        )
        .unwrap();
    ensure_tables(&conn).unwrap();
    let scopes: (String, String, String, String) = conn
        .query_row(
            "SELECT scope_side,scope_regime,scope_symbol,scope_timeframe \
                 FROM loss_signatures WHERE id=999",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        scopes,
        (String::new(), String::new(), String::new(), String::new())
    );
    let loaded = load_all(&conn).unwrap();
    assert_eq!(
        loaded
            .iter()
            .find(|rule| rule.code == "SX")
            .unwrap()
            .scope_side,
        ""
    );
}

#[test]
fn ensure_tables_tolerates_legacy_decision_index_with_null_rows() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
            "CREATE TABLE loss_signature_hits(\
             id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, trade_id INTEGER, symbol TEXT NOT NULL, \
             direction TEXT NOT NULL, phase TEXT NOT NULL, code TEXT NOT NULL, \
             actual_value REAL NOT NULL, threshold REAL NOT NULL, created_at INTEGER NOT NULL, \
             decision_id TEXT); \
             CREATE UNIQUE INDEX ux_loss_signature_hits_decision \
             ON loss_signature_hits(decision_id, code, phase); \
             INSERT INTO loss_signature_hits(ts,symbol,direction,phase,code,actual_value,threshold,created_at,decision_id) \
             VALUES(1,'BTCUSDT','long','gate','S1',1.0,0.0,1,NULL), \
                   (2,'BTCUSDT','long','gate','S1',1.0,0.0,2,NULL);",
        )
        .unwrap();
    // 旧库的去重索引不带 WHERE，多行 decision_id=NULL 不能回填成空串。
    ensure_tables(&conn).unwrap();
    let (null_count, empty_id): (i64, String) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MIN(decision_id),'') FROM loss_signature_hits",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(null_count, 2, "历史命中记录不能被回填丢弃");
    assert_eq!(empty_id, "", "读取侧应把 NULL 当空串");
}

#[test]
fn side_scoped_rule_only_fires_for_matching_side() {
    let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
    rule.scope_side = "long".to_string();
    let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
    assert_eq!(
        evaluate_library_values_scoped(
            &[rule.clone()],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "",
            "",
            ""
        )
        .len(),
        1
    );
    assert!(
        evaluate_library_values_scoped(
            &[rule],
            &LossSignatureOverride::default(),
            &sample,
            "short",
            "",
            "",
            ""
        )
        .is_empty(),
        "long-only 规则不得在 short 上命中"
    );
}

#[test]
fn regime_scoped_rule_only_fires_for_matching_regime() {
    let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
    rule.scope_regime = "range".to_string();
    let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
    assert_eq!(
        evaluate_library_values_scoped(
            &[rule.clone()],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "range",
            "",
            ""
        )
        .len(),
        1
    );
    assert!(
        evaluate_library_values_scoped(
            &[rule],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "trend",
            "",
            ""
        )
        .is_empty(),
        "range-only 规则不得在 trend 上命中"
    );
}

#[test]
fn symbol_and_timeframe_scoped_rule_only_fires_in_scope() {
    let mut rule = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
    rule.scope_symbol = "BTCUSDT".to_string();
    rule.scope_timeframe = "1h".to_string();
    let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
    assert_eq!(
        evaluate_library_values_scoped(
            &[rule.clone()],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "",
            "BTCUSDT",
            "1h"
        )
        .len(),
        1
    );
    assert!(
        evaluate_library_values_scoped(
            &[rule.clone()],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "",
            "ETHUSDT",
            "1h"
        )
        .is_empty(),
        "BTCUSDT-only 规则不得在 ETHUSDT 上命中"
    );
    assert!(
        evaluate_library_values_scoped(
            &[rule],
            &LossSignatureOverride::default(),
            &sample,
            "long",
            "",
            "BTCUSDT",
            "4h"
        )
        .is_empty(),
        "1h-only 规则不得在 4h 上命中"
    );
}

#[test]
fn seeded_library_accepts_clean_candidate() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let signatures: Vec<_> = load_all(&conn)
        .unwrap()
        .into_iter()
        .map(|mut row| {
            row.status = "active".to_string();
            row.enabled = true;
            row
        })
        .collect();
    let hits = evaluate_library_values(&signatures, &LossSignatureOverride::default(), &values());
    assert!(
        hits.is_empty(),
        "{:?}",
        hits.iter()
            .map(|hit| (
                &hit.code,
                &hit.feature_key,
                &hit.operator,
                hit.value,
                hit.threshold
            ))
            .collect::<Vec<_>>()
    );
}

#[test]
fn any_feature_key_and_direction_can_be_evaluated() {
    let mut sample = BTreeMap::new();
    sample.insert("custom_metric".to_string(), 12.0);
    let above = signature("X1", "custom_metric", OPERATOR_GT, 10.0);
    assert_eq!(
        evaluate_library_values(&[above], &LossSignatureOverride::default(), &sample).len(),
        1
    );
    let below = signature("X2", "custom_metric", OPERATOR_LT, 10.0);
    assert!(
        evaluate_library_values(&[below], &LossSignatureOverride::default(), &sample).is_empty()
    );
    sample.insert("custom_metric".to_string(), 8.0);
    assert_eq!(
        evaluate_library_values(
            &[signature("X2", "custom_metric", OPERATOR_LT, 10.0)],
            &LossSignatureOverride::default(),
            &sample
        )
        .len(),
        1
    );
}

#[test]
fn override_by_code_can_only_loosen_or_disable() {
    let atr = signature("S1", "atr_pct", OPERATOR_LT, 1.47);
    let mut config = LossSignatureOverride::from_strategy(&json!({
        "loss_signature": {"overrides": {"S1": 0.5}}
    }));
    assert_eq!(
        config.effective_threshold(&atr),
        Some(0.5),
        "lt 阈值降低属于放宽，应允许"
    );
    config = LossSignatureOverride::from_strategy(&json!({
        "loss_signature": {"overrides": {"S1": 2.0}}
    }));
    assert_eq!(
        config.effective_threshold(&atr),
        Some(1.47),
        "lt 阈值提高属于收紧，必须回退到库值"
    );
    let spread = signature("S5", "spread_bps", OPERATOR_LT, 6.36);
    config = LossSignatureOverride::from_strategy(&json!({
        "loss_signature": {"overrides": {"S5": 5.0}}
    }));
    assert_eq!(
        config.effective_threshold(&spread),
        Some(5.0),
        "lt 阈值降低属于放宽，应允许"
    );
    config = LossSignatureOverride::from_strategy(&json!({
        "loss_signature": {"overrides": {"S1": {"enabled": false}}}
    }));
    assert!(config.effective_threshold(&atr).is_none());
    config = LossSignatureOverride::from_strategy(&json!({
        "loss_signature": {"enabled": false}
    }));
    assert!(config.effective_threshold(&atr).is_none());
}

#[test]
fn all_seeded_rules_fire_with_extreme_values() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let signatures: Vec<_> = load_all(&conn)
        .unwrap()
        .into_iter()
        .map(|mut row| {
            row.status = "active".to_string();
            row.enabled = true;
            row
        })
        .collect();
    let extreme = BTreeMap::from([
        ("atr_pct".to_string(), 0.5),
        ("expected_edge_bps".to_string(), 30.0),
        ("chase_distance_pct".to_string(), 0.3),
        ("trend_consistency".to_string(), 0.1),
        ("spread_bps".to_string(), 20.0),
        ("volume_impact".to_string(), 0.3),
        ("vol_ratio".to_string(), 1.5),
    ]);
    let hits = evaluate_library_values(&signatures, &LossSignatureOverride::default(), &extreme);
    let codes: HashSet<String> = hits.iter().map(|hit| hit.code.clone()).collect();
    for code in ["S1", "S2", "S3", "S4", "S5", "S6"] {
        assert!(codes.contains(code), "种子 {code} 应被命中");
    }
}

#[test]
fn seed_rows_match_forensics_and_are_pending() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let all = load_all(&conn).unwrap();
    assert_eq!(all.len(), 6);
    assert!(
        all.iter()
            .all(|row| row.status == "pending" && !row.enabled),
        "标定完成前种子不得自动生效"
    );
    let s1 = all.iter().find(|row| row.code == "S1").unwrap();
    assert_eq!(s1.feature_key, "atr_pct");
    assert_eq!(s1.operator, OPERATOR_LT);
    assert_eq!(s1.threshold, 1.47);
    assert_eq!(s1.evidence["n"], 72);
    assert_eq!(s1.evidence["loss_rate"], 83.3);
    assert_eq!(s1.evidence["lift_pp"], 38.8);
    let s5 = all.iter().find(|row| row.code == "S5").unwrap();
    assert_eq!(s5.feature_key, "spread_bps");
    assert_eq!(s5.operator, OPERATOR_GT, "点差高才应命中");
    for (code, operator) in [
        ("S2", OPERATOR_LT),
        ("S3", OPERATOR_LT),
        ("S4", OPERATOR_LT),
        ("S6", OPERATOR_LT),
    ] {
        assert_eq!(
            all.iter().find(|row| row.code == code).unwrap().operator,
            operator,
            "{code} 方向必须与取证口径一致"
        );
    }
    assert!(
        !all.iter().any(|row| row.code == "S7"),
        "vol_ratio 在该总体无有效信号，S7 种子必须移除"
    );
}

#[test]
fn historical_opened_medians_are_not_blocked_by_corrected_rules() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    // 全部修正后的种子（S7 已移除）不得命中历史好仓中位数。
    let signatures: Vec<_> = load_all(&conn)
        .unwrap()
        .into_iter()
        .map(|mut row| {
            row.status = "active".to_string();
            row.enabled = true;
            row
        })
        .collect();
    let opened_medians = BTreeMap::from([
        ("atr_pct".to_string(), 2.32),
        ("expected_edge_bps".to_string(), 88.2),
        ("chase_distance_pct".to_string(), 5.0),
        ("trend_consistency".to_string(), 0.8),
        ("spread_bps".to_string(), 2.37),
        ("volume_impact".to_string(), 1.5),
        ("vol_ratio".to_string(), 3.41),
    ]);
    let hits = evaluate_library_values(
        &signatures,
        &LossSignatureOverride::default(),
        &opened_medians,
    );
    assert!(
        hits.is_empty(),
        "历史开仓样本中位数不得被修正后的门禁命中: {:?}",
        hits.iter().map(|hit| &hit.code).collect::<Vec<_>>()
    );
}

#[test]
fn historical_opened_samples_match_recorded_hits() {
    let samples: Vec<Value> =
        serde_json::from_str(include_str!("../../tests/fixtures/opened_samples.json")).unwrap();
    assert_eq!(samples.len(), 22, "回归夹具必须是 22 条真实 opened 样本");
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let signatures: Vec<_> = load_all(&conn)
        .unwrap()
        .into_iter()
        .map(|mut row| {
            row.status = "active".to_string();
            row.enabled = true;
            row
        })
        .collect();
    for (index, sample) in samples.iter().enumerate() {
        let values: BTreeMap<String, f64> = sample["values"]
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(key, value)| value.as_f64().map(|value| (key.clone(), value)))
            .collect();
        let hits = evaluate_library_values(&signatures, &LossSignatureOverride::default(), &values);
        let mut actual: Vec<&str> = hits.iter().map(|hit| hit.code.as_str()).collect();
        actual.sort_unstable();
        let mut expected: Vec<&str> = sample["expected"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "第 {index} 条真实 opened 样本命中集合发生变化: {values:?}"
        );
    }
}

#[test]
fn candidate_rows_never_enter_active_gate_until_approved() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    conn.execute(
        "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,threshold,\
             source_observation_ids,sample_n,loss_rate,status,note,created_at) \
             VALUES(1,'S8','新特征','spread_bps_max',3.0,'[1]',1,100.0,'pending','',1)",
        [],
    )
    .unwrap();
    let active = load_active(&conn).unwrap();
    assert!(
        !active.iter().any(|row| row.code == "S8"),
        "candidate 绝不能自动进入 active 硬门禁"
    );
}

#[test]
fn candidates_accumulate_evidence_but_stay_pending() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let active = vec![signature("S1", "atr_pct", OPERATOR_GT, 1.47)];
    let config = ObservationConfig {
        enabled: true,
        daily_budget: 20,
        // 配置低于硬下限时，仍应等到 MIN_CANDIDATE_SAMPLES 条一致样本。
        min_evidence_n: 2,
        cooldown_hours: 24,
    };
    for index in 0..MIN_CANDIDATE_SAMPLES {
        let mut features = BTreeMap::new();
        features.insert(
            "novel_metric".to_string(),
            (
                80.0 + index as f64,
                "边缘不足".to_string(),
                OPERATOR_GT.to_string(),
            ),
        );
        seed_candidates(&conn, index + 1, &features, &active, config).unwrap();
        let (sample_n, status): (i64, String) = conn
            .query_row(
                "SELECT sample_n,status FROM loss_signature_candidates LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sample_n, index + 1);
        if index + 1 < MIN_CANDIDATE_SAMPLES {
            assert_eq!(status, "watching", "未到硬下限前只能观察");
        } else {
            assert_eq!(status, "pending", "达到硬下限后才进入待审");
        }
    }
    let (code, ids, note): (String, String, String) = conn
        .query_row(
            "SELECT code,source_observation_ids,note \
                 FROM loss_signature_candidates LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(code, "S7");
    let ids: Value = serde_json::from_str(&ids).unwrap();
    assert_eq!(
        ids.as_array().unwrap().len(),
        MIN_CANDIDATE_SAMPLES as usize
    );
    assert!(note.contains("达到最少证据门槛"));
    assert!(
        !load_active(&conn)
            .unwrap()
            .iter()
            .any(|row| row.code == "S7"),
        "候选必须人工批准后才能进入硬门禁"
    );
}

#[test]
fn leaky_feature_keys_are_rejected() {
    for key in [
        "roi_pct",
        "exit_reason_venue_sync",
        "exit_entry_price_gap_usdt",
        "entry_price",
        "mark_price",
        "qty",
        "notional_usdt",
        "direction_short",
        "adverse_slippage_bps",
        "mae_pct",
        "mfe_pct",
    ] {
        assert!(!entry_feature_allowed(key), "{key} 不应作为入场判据");
    }
    for key in [
        "atr_pct",
        "expected_edge_bps",
        "trend_consistency",
        "chase_distance_pct",
        "spread_bps",
        "vol_ratio",
        "range_pos_24h",
    ] {
        assert!(entry_feature_allowed(key), "{key} 应允许");
    }
}

#[test]
fn cleanup_rejects_leaky_candidates() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    conn.execute(
        "DELETE FROM engine_state WHERE key='migration.loss_signature_candidates_cleanup_v1'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
             sample_n,status,note,created_at) \
             VALUES(1,'S90','roi','roi_pct','gt',1,1,'watching','',1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
             sample_n,status,note,created_at) \
             VALUES(1,'S91','novel','novel_metric','gt',1,1,'watching','',1)",
        [],
    )
    .unwrap();
    cleanup_leaky_candidates_v1(&conn).unwrap();
    let roi_status: String = conn
        .query_row(
            "SELECT status FROM loss_signature_candidates WHERE code='S90'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let novel_status: String = conn
        .query_row(
            "SELECT status FROM loss_signature_candidates WHERE code='S91'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(roi_status, "rejected");
    assert_eq!(novel_status, "watching");
}

#[test]
fn known_feature_loss_directions_are_forced() {
    assert_eq!(
        loss_operator_for("chase_distance_pct", OPERATOR_GT),
        OPERATOR_LT
    );
    assert_eq!(
        loss_operator_for("trend_consistency", OPERATOR_GT),
        OPERATOR_LT
    );
    assert_eq!(
        loss_operator_for("expected_edge_bps", OPERATOR_GT),
        OPERATOR_LT
    );
    assert_eq!(loss_operator_for("spread_bps", OPERATOR_LT), OPERATOR_GT);
    assert!(!loss_direction_is_valid("chase_distance_pct", OPERATOR_GT));
    assert!(loss_direction_is_valid("chase_distance_pct", OPERATOR_LT));
    assert!(loss_direction_is_valid("vol_ratio", OPERATOR_GT));
}

#[test]
fn cleanup_v2_rejects_leaky_and_inverted_candidates() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    conn.execute(
        "DELETE FROM engine_state WHERE key='migration.loss_signature_candidates_cleanup_v2'",
        [],
    )
    .unwrap();
    for (code, key, operator) in [
        ("S92", "mae_pct", OPERATOR_GT),
        ("S93", "chase_distance_pct", OPERATOR_GT),
        ("S94", "chase_distance_pct", OPERATOR_LT),
    ] {
        conn.execute(
            "INSERT INTO loss_signature_candidates(ts,code,name,rule_kind,operator,threshold,\
                 sample_n,status,note,created_at) \
                 VALUES(1,?1,?2,?3,?4,1,1,'watching','',1)",
            params![code, key, key, operator],
        )
        .unwrap();
    }
    cleanup_invalid_candidates_v2(&conn).unwrap();
    let status = |code: &str| -> String {
        conn.query_row(
            "SELECT status FROM loss_signature_candidates WHERE code=?1",
            [code],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(status("S92"), "rejected", "mae/mfe 属于结果泄漏");
    assert_eq!(status("S93"), "rejected", "chase_distance 的 gt 是反向规则");
    assert_eq!(status("S94"), "watching");
}

#[test]
fn shadow_refresh_updates_evidence_without_changing_status() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    crate::shadow_backtest::ensure_table(&conn).unwrap();
    conn.execute(
        "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
             3.0,8,'loss',-2.0,1.0,3.0,1.5)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
             leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct) \
             VALUES(2,'2026-12-01','BTCUSDT','long','candidate','[]',\
             3.0,8,'win',2.0,1.0,3.0,1.5)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE loss_signatures SET status='active', enabled=1 WHERE code='S1'",
        [],
    )
    .unwrap();
    refresh_evidence_from_shadow(&conn).unwrap();
    let all = load_all(&conn).unwrap();
    let s1 = all.iter().find(|row| row.code == "S1").unwrap();
    assert_eq!(s1.evidence["shadow"]["n"], 1);
    assert_eq!(s1.evidence["shadow"]["control_n"], 1);
    assert_eq!(s1.evidence["shadow"]["loss_rate"], 100.0);
    assert_eq!(s1.evidence["shadow"]["lift_pp"], 100.0);
    assert_eq!(s1.evidence["stale"], false);
    assert_eq!(s1.status, "active", "刷新证据不得自动改状态");
}

#[test]
fn degenerate_shadow_evidence_auto_pauses_active_gate() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    crate::shadow_backtest::ensure_table(&conn).unwrap();
    conn.execute(
        "UPDATE loss_signatures SET status='active', enabled=1 WHERE code='S1'",
        [],
    )
    .unwrap();
    for ts in 1..=20 {
        conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(?1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
                 8.0,8,'loss',-2.0,1.0,3.0,1.5,'1h_tp2.50_sl2.00',2)",
                [ts],
            )
            .unwrap();
    }
    for ts in 100..150 {
        conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(?1,'2026-12-01','BTCUSDT','long','candidate','[]',\
                 8.0,8,'loss',-2.0,1.0,3.0,1.5,'1h_tp2.50_sl2.00',2)",
                [ts],
            )
            .unwrap();
    }
    refresh_evidence_from_shadow(&conn).unwrap();
    let (status, enabled): (String, i64) = conn
        .query_row(
            "SELECT status,enabled FROM loss_signatures WHERE code='S1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "stale", "退化证据必须自动停用 active 规则");
    assert_eq!(enabled, 0);
}

#[test]
fn shadow_evidence_dedups_one_signal_across_parameters() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    crate::shadow_backtest::ensure_table(&conn).unwrap();
    for (leverage, stop, outcome) in [
        (5.0, "1.60", "loss"),
        (8.0, "1.60", "win"),
        (8.0, "2.00", "win"),
    ] {
        conn.execute(
                "INSERT INTO shadow_records(ts,trade_date,symbol,direction,source,gate_hits,\
                 leverage,horizon_bars,outcome,roi,atr_pct,tp_pct,sl_pct,params_hash,method_version) \
                 VALUES(1,'2026-12-01','BTCUSDT','long','gate_rejected','[{\"code\":\"S1\"}]',\
                 ?1,8,?2,0.0,1.0,3.0,1.5,?3,2)",
                params![leverage, outcome, format!("1h_tp2.50_sl{stop}")],
            )
            .unwrap();
    }
    let (n, losses) = shadow_signature_stats(&conn, "S1");
    assert_eq!(n, 1, "同一信号只能计一次");
    assert_eq!(losses, 0, "canonical 应优先 sl2.00 + 8x 的 win");
}

#[test]
fn gate_hits_are_written_with_phase_and_values() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
    let hits = evaluate_library_values(
        &[signature("S1", "atr_pct", OPERATOR_LT, 1.47)],
        &LossSignatureOverride::default(),
        &sample,
    );
    assert_eq!(hits.len(), 1);
    record_hits(
        &conn,
        None,
        "BTCUSDT",
        "long",
        "gate",
        "test-decision",
        &hits,
    )
    .unwrap();
    let (code, phase, value, threshold): (String, String, f64, f64) = conn
        .query_row(
            "SELECT code,phase,actual_value,threshold FROM loss_signature_hits LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(code, "S1");
    assert_eq!(phase, "gate");
    assert_eq!(value, 1.0);
    assert_eq!(threshold, 1.47);
}

#[test]
fn repeated_hits_for_same_decision_are_ignored() {
    let conn = Connection::open_in_memory().unwrap();
    ensure_tables(&conn).unwrap();
    let sample = BTreeMap::from([("atr_pct".to_string(), 1.0)]);
    let hits = evaluate_library_values(
        &[signature("S1", "atr_pct", OPERATOR_LT, 1.47)],
        &LossSignatureOverride::default(),
        &sample,
    );
    record_hits(&conn, None, "BTCUSDT", "long", "gate", "d1", &hits).unwrap();
    record_hits(&conn, None, "BTCUSDT", "long", "gate", "d1", &hits).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM loss_signature_hits", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1, "同一 decision_id 只应记一次");
    record_hits(&conn, None, "BTCUSDT", "long", "gate", "d2", &hits).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM loss_signature_hits", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 2, "不同 decision_id 应分别计数");
}
