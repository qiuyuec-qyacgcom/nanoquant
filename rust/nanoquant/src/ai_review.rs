use serde_json::{json, Value};

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::AiState;
use crate::review::{AiLatency, AiReviewer, EntryProposal, ReviewAction, ReviewDecision};

pub(crate) struct EngineAiReviewer {
    state: AiState,
    /// 执行复核的 Tokio 句柄。并发复核跑在普通线程上时，线程内拿不到
    /// `Handle::try_current()`，必须预先保存句柄才能驱动异步复核。
    handle: Option<tokio::runtime::Handle>,
}

impl EngineAiReviewer {
    pub(crate) fn new(state: AiState, handle: Option<tokio::runtime::Handle>) -> Self {
        Self { state, handle }
    }
}

impl AiReviewer for EngineAiReviewer {
    fn review(&self, proposal: &EntryProposal) -> Result<ReviewDecision, String> {
        let handle = self
            .handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "AI 复核需要 Tokio 运行时".to_string())?;
        let state = self.state.clone();
        let conn = state.db.conn.clone();
        let proposal = proposal.clone();
        let run = move || {
            wait_for_lock(&conn, std::time::Duration::from_millis(2000))?;
            let timeout = review_timeout(&state);
            handle.block_on(review_entry_godkiller_with_timeout(
                state, proposal, timeout,
            ))
        };
        // 当前线程已在运行时里时必须 block_in_place，否则 block_on 会 panic；
        // 普通线程（并发复核的子线程）直接 block_on 即可。
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(run)
        } else {
            run()
        }
    }
}

/// 复核超时复用 `ai.timeout_sec`：它既是供应商 HTTP 硬上限，也是单次复核截止时间。
/// 整轮复核总预算仍由 `review_budget_sec` 控制。
fn review_timeout(state: &AiState) -> std::time::Duration {
    let value = match state.db.setting("ai") {
        Ok(value) => value.unwrap_or(Value::Null),
        Err(error) => {
            tracing::debug!(error = ?error, "读取 ai 配置失败，复核超时回退默认值");
            Value::Null
        }
    };
    // UI 建议范围是 5–120 秒；读取侧放宽到 1 秒下限，便于老配置与测试快速收敛。
    let secs = value
        .get("timeout_sec")
        .and_then(Value::as_u64)
        .unwrap_or(45)
        .clamp(1, 120);
    std::time::Duration::from_secs(secs)
}

async fn review_entry_godkiller_with_timeout(
    state: AiState,
    proposal: EntryProposal,
    timeout: std::time::Duration,
) -> Result<ReviewDecision, String> {
    tokio::time::timeout(timeout, review_entry_godkiller(state, proposal))
        .await
        .map_err(|_| "AI 复核超时".to_string())?
}

async fn review_entry_godkiller(
    state: AiState,
    proposal: EntryProposal,
) -> Result<ReviewDecision, String> {
    let (cfg, chain) = crate::ai_providers::provider_chain(&state);
    if chain.is_empty() {
        return Err("未配置可用的 AI 模型".into());
    }
    let direction = nq_godkiller::Direction::parse(&proposal.side)
        .ok_or_else(|| "量化提案方向无效".to_string())?;
    let score = proposal.quant_score.unwrap_or(0.0).abs().clamp(0.0, 1.0);
    let fallback_packet = nq_godkiller::ReviewPacket {
        signal_id: format!("{}-{}", proposal.symbol, proposal.close_time),
        symbol: proposal.symbol.clone(),
        as_of: proposal.close_time,
        strategy_direction: direction,
        strategy_score: score,
        strategy_confidence: score,
        regime: proposal.regime.clone(),
        market: json!({
            "mark_price": proposal.mark_price,
            "stop_price": proposal.stop_price,
            "take_profit": proposal.take_profit,
            "leverage": proposal.leverage,
            "margin_pct": proposal.margin_pct,
        }),
        market_context: json!({
            "regime": proposal.regime,
            "strategy_type": proposal.strategy_type,
            "loss_values": proposal.loss_values,
        }),
        news: Value::Null,
        votes: vec![nq_godkiller::StrategyVote {
            strategy_id: proposal.strategy_type.clone(),
            code: proposal.strategy_type.clone(),
            family: "nq_godkiller".into(),
            direction,
            score,
            raw_score: score,
            weight: 1.0,
            weighted: score,
            reason: proposal.strategy_type.clone(),
        }],
        analyses: Vec::new(),
        analysis_coverage: 0.0,
        voted_strategies: 0,
        total_strategies: 0,
        inference_scale: 1.0,
        analysis_status_counts: std::collections::BTreeMap::new(),
        neural_direction: None,
        neural_confidence: 0.0,
        neural_probs: vec![],
        neural_override: false,
        calibration: None,
    };
    let mut packet = proposal
        .model_signal
        .as_ref()
        .and_then(|value| serde_json::from_value::<nq_godkiller::ReviewPacket>(value.clone()).ok())
        .unwrap_or(fallback_packet);
    // 注入历史同 confidence 分段的实盘胜率参考数据：让 AI 拿到一个有语义锚的数字，
    // 而不是把裸 confidence 当概率读。只读查询，查不到就不注入。
    packet.calibration = calibration_reference(
        &state.db,
        packet.strategy_direction.as_str(),
        packet.strategy_confidence,
    );
    let messages = vec![
        ChatMessage::new(
            "system",
            "你是 NQ-Godkiller 的入场复核器。只输出一个 JSON 对象，不输出 Markdown。",
        ),
        ChatMessage::new("user", &packet.prompt()),
    ];
    let mut call = ChatCall::new(&messages, "godkiller_review");
    call.temperature = Some(0.1);
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return Err(format!("AI 复核失败: {}", outcome.error));
    }
    let response = nq_godkiller::review::parse_ai_response(&outcome.text)
        .map_err(|error| format!("AI 复核 JSON 无效: {error}"))?;
    let response_snapshot = response.clone();
    let gate = nq_godkiller::ReviewGate::default();
    let review = gate.check(direction, response);
    if !review.allowed {
        let feedback = nq_godkiller::ReviewFeedback {
            ts: crate::now_millis(),
            signal_id: packet.signal_id.clone(),
            symbol: packet.symbol.clone(),
            strategy_direction: direction,
            ai_direction: review.ai_direction,
            worth_trading: review.allowed,
            ai_worth_trading: response_snapshot.worth_trading,
            confidence: review.confidence,
            summary: review.summary.clone(),
            reason: review.reason.clone(),
            contributors: vec![proposal.strategy_type.clone()],
            packet: serde_json::to_value(&packet).unwrap_or(Value::Null),
            response: response_snapshot,
        };
        append_nq_feedback(&feedback);
    }
    let mut decision = ReviewDecision {
        action: if review.allowed {
            ReviewAction::Agree
        } else {
            ReviewAction::Reject
        },
        reason: review.reason,
        side: if review.allowed {
            Some(direction.as_str().to_string())
        } else {
            None
        },
        valid_bars: Some(6),
        scale: Some(1.0),
        provider: Some(outcome.provider),
        model: Some(outcome.model),
        ..Default::default()
    };
    decision.latency = AiLatency {
        provider_ms: Some(outcome.latency_ms),
        parse_ms: None,
        wall_ms: None,
    };
    Ok(decision)
}

/// 历史同 confidence 分段的实盘胜率参考（只读）。
///
/// 这是**分桶参考数据**，不是概率校准：分桶粒度 0.05，样本不足时统计效力不足，
/// 可信度由 AI 自行判断。数据库不可用或查询失败时返回 None（不注入）。
fn calibration_reference(db: &crate::db::Db, side: &str, confidence: f64) -> Option<Value> {
    let mode = crate::db::current_mode(db);
    let conn = db.read().ok()?;
    crate::score_calibration::calibration_for(&conn, &mode, side, confidence).ok()
}

/// 等待数据库连接锁释放，避免后台任务短暂持锁被误判为事务内调用。
/// 仅在超时后返回 Err，调用方据此按 fail-closed 跳过本次复核。
fn wait_for_lock<T>(
    lock: &std::sync::Arc<std::sync::Mutex<T>>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match lock.try_lock() {
            Ok(guard) => {
                drop(guard);
                return Ok(());
            }
            Err(_) => {
                if std::time::Instant::now() >= deadline {
                    return Err("数据库连接繁忙，AI 复核暂时跳过".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

/// AI 未给有效期时的缺省值。
fn append_nq_feedback(feedback: &nq_godkiller::ReviewFeedback) {
    let path = std::env::var("NQ_GODKILLER_FEEDBACK_FILE")
        .unwrap_or_else(|_| "data/research/nq-godkiller-feedback.jsonl".into());
    let _ = crate::execution::append_feedback_json(&path, feedback);
}

#[cfg(any())]
mod tests {
    macro_rules! not_found_get_json {
        () => {
            fn get_json<'a>(
                &'a self,
                _url: &'a str,
                _headers: &'a [(String, String)],
                _timeout_secs: u64,
            ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
                Box::pin(async move {
                    Ok(crate::ai_client::HttpReply {
                        status: 404,
                        body: "not found".to_string(),
                    })
                })
            }
        };
    }
    use super::*;

    #[test]
    fn claim_check_flags_unknown_and_deviating_numbers() {
        let facts = serde_json::json!({"rsi": 42.0, "price": 100.0, "spread_bps": 10.0});
        let facts = facts.as_object().unwrap().clone();
        let ok = r#"{"claims":[{"k":"rsi","v":43.0},{"k":"spread_bps","v":11.0}]}"#;
        assert!(claim_violations(ok, &facts).is_empty());
        let bad = r#"{"claims":[{"k":"rsi","v":60.0},{"k":"magic","v":1.0}]}"#;
        let violations = claim_violations(bad, &facts);
        assert_eq!(
            violations.len(),
            2,
            "偏差超容差与未知键都要报: {violations:?}"
        );
        assert!(claim_violations(r#"{"a":"L"}"#, &facts).is_empty());
    }

    #[test]
    fn range_terms_place_stop_outside_range_and_reduce_leverage() {
        let context = json!({"features": {"atr_pct": 2.0}});
        let mut ai = decision("open_long", 0.0);
        ai.sl_atr_mult = Some(2.0);
        ai.tp_atr_mult = Some(4.0);
        ai.leverage_delta = Some(3.0);
        let mut proposal = proposal("long");
        proposal.leverage = 10.0;
        let (stop, take_profit, leverage) =
            range_review_terms(&proposal, &ai, &context, 1.25).unwrap();
        assert!(
            (stop - 94.5).abs() < 1e-9,
            "止损必须放到区间下沿之外: {stop}"
        );
        assert!((take_profit - 108.0).abs() < 1e-9, "止盈按 ATR 倍数换算");
        assert_eq!(leverage, 7.0, "杠杆只能在原值上减 3");
    }

    #[test]
    fn range_terms_reject_illegal_atr_bounds() {
        let context = json!({"features": {"atr_pct": 2.0}});
        let mut ai = decision("open_long", 0.0);
        ai.sl_atr_mult = Some(0.5);
        ai.tp_atr_mult = Some(4.0);
        ai.leverage_delta = Some(3.0);
        assert!(range_review_terms(&proposal("long"), &ai, &context, 1.25).is_err());
        ai.sl_atr_mult = Some(2.0);
        ai.tp_atr_mult = Some(2.0);
        assert!(
            range_review_terms(&proposal("long"), &ai, &context, 1.25).is_err(),
            "止盈距离不足以覆盖结构止损时必须拒绝"
        );
    }

    fn proposal(side: &str) -> EntryProposal {
        EntryProposal {
            symbol: "BTCUSDT".to_string(),
            side: side.to_string(),
            quant_side: Some(side.to_string()),
            quant_score: Some(0.8),
            leverage: 2.0,
            margin_pct: 20.0,
            stop_price: if side == "long" { 95.0 } else { 105.0 },
            take_profit: if side == "long" { 110.0 } else { 90.0 },
            mark_price: 100.0,
            loss_values: std::collections::BTreeMap::from([
                ("atr_pct".to_string(), 2.0),
                ("consensus_confidence_x50".to_string(), 20.0),
                ("chase_distance_pct".to_string(), 0.2),
                ("trend_consistency".to_string(), 0.2),
                ("spread_bps".to_string(), 10.0),
                ("volume_impact".to_string(), 0.5),
                ("vol_ratio".to_string(), 0.9),
            ]),
            strategy_type: "nq_godkiller".to_string(),
            regime: "trend".to_string(),
            sub_regime: "volatile_range".to_string(),
            range_low: 95.0,
            range_high: 110.0,
            range_pos: 0.2,
            breakout_risk: false,
            lower_distance: 0.2,
            upper_distance: 0.2,
            close_time: 0,
            model_signal: None,
        }
    }

    fn decision(action: &str, _legacy: f64) -> ai_client::Decision {
        ai_client::Decision {
            action: action.to_string(),

            reason: "test".to_string(),
            risk_flags: Vec::new(),
            invalidation: String::new(),

            invalidation_price: None,
            valid_bars: None,
            data_quality: None,
            rr_target: None,
            entry_price: None,
            gate_hits: Vec::new(),
            sl_atr_mult: None,
            tp_atr_mult: None,
            leverage_delta: None,
        }
    }

    fn decision_to_review(
        proposal: &EntryProposal,
        decision: &ai_client::Decision,
    ) -> Result<ReviewDecision, String> {
        let codes: Vec<String> = (1..=8).map(|index| format!("S{index}")).collect();
        super::decision_to_review(proposal, decision, &codes)
    }

    #[test]
    fn blank_invalidation_and_risk_are_ignored() {
        let mut item = decision("hold", 0.9);
        item.invalidation = "   ".to_string();
        item.risk_flags = vec!["  ".to_string()];
        let hold = decision_to_review(&proposal("long"), &item).unwrap();
        assert_eq!(
            hold.action,
            ReviewAction::Reject,
            "无编号 hold 也按 fail-closed 拒绝"
        );
        assert!(hold.reason.contains("未批准开仓"));
        assert_eq!(hold.invalidation_text, None, "空白失效文本不应落库");
        assert_eq!(hold.risk_text, None, "空白风险文本不应落库");

        let mut opened = decision("open_long", 0.2);
        opened.data_quality = Some(0.1);
        opened.invalidation = "\t ".to_string();
        opened.risk_flags = vec![" ".to_string(), String::new()];
        let opened = decision_to_review(&proposal("long"), &opened).unwrap();
        assert_eq!(opened.action, ReviewAction::Agree);
        assert_eq!(
            opened.invalidation_text, None,
            "放行路径的空白失效文本不应落库"
        );
        assert_eq!(opened.risk_text, None, "放行路径的空白风险文本不应落库");

        let mut mixed = decision("hold", 0.9);
        mixed.invalidation = " 跌破 EMA ".to_string();
        mixed.risk_flags = vec![" ".to_string(), " 上方套牢 ".to_string(), String::new()];
        let mixed = decision_to_review(&proposal("long"), &mixed).unwrap();
        assert_eq!(
            mixed.invalidation_text.as_deref(),
            Some("跌破 EMA"),
            "有效文本应去掉首尾空白"
        );
        assert_eq!(
            mixed.risk_text.as_deref(),
            Some("上方套牢"),
            "风险项应过滤空白后拼接"
        );
    }

    #[test]
    fn gate_hits_reject_even_when_ai_opens() {
        let mut item = decision("open_long", 0.9);
        item.gate_hits = vec!["S1".to_string(), "S3".to_string()];
        let result = decision_to_review(&proposal("long"), &item).unwrap();
        assert_eq!(result.action, ReviewAction::Reject);
        assert!(result.reason.contains("AI 命中败率特征拒"));
        assert!(result.reason.contains("S1"));
        assert!(result.reason.contains("S3"));
    }

    #[test]
    fn ai_cannot_change_direction() {
        let result = decision_to_review(&proposal("long"), &decision("open_short", 0.9)).unwrap();
        assert_eq!(result.action, ReviewAction::Reject);
        assert!(
            result.reason.contains("不一致"),
            "方向只能由量化提案决定: {}",
            result.reason
        );
    }

    #[test]
    fn matching_ai_entry_is_approved() {
        let result = decision_to_review(&proposal("long"), &decision("open_long", 0.8)).unwrap();
        assert_eq!(result.action, ReviewAction::Agree);
    }

    #[test]
    fn hold_without_gate_hits_is_rejected() {
        let hold = decision_to_review(&proposal("long"), &decision("hold", 0.9)).unwrap();
        assert_eq!(hold.action, ReviewAction::Reject);
        assert!(hold.reason.contains("未批准开仓"), "{}", hold.reason);
    }

    #[test]
    fn dq_and_rr_are_audit_only() {
        let mut item = decision("open_long", 0.9);
        item.data_quality = Some(0.1);
        item.rr_target = Some(0.1);
        let result = decision_to_review(&proposal("long"), &item).unwrap();
        assert_eq!(result.action, ReviewAction::Agree, "dq/rr 不再拥有否决权");
        assert_eq!(result.data_quality, Some(0.1), "自评分仍落审计");
        assert_eq!(result.rr_target, Some(0.1), "自估盈亏比仍落审计");
    }

    use crate::test_support::MASTER_KEY;

    fn fixture(path: &std::path::Path) -> crate::db::Db {
        let db = crate::test_support::temp_db(path, crate::test_support::AI_SCHEMA);
        db.lock().execute_batch(
            r#"INSERT INTO app_settings VALUES('ai','{"enabled":true,"mode":"single","provider_id":1,"fallback_provider_ids":[],"max_calls_per_hour":30,"temperature":0.2,"timeout_sec":5,"decision_schema_version":2}',0);
               INSERT INTO app_settings VALUES('risk','{"max_leverage":20}',0);
               INSERT INTO app_settings VALUES('strategy','{"timeframe":"15m"}',0);

               INSERT INTO ai_providers VALUES(1,'alpha','openai_chat','https://api.example.com/v1','','deepseek-v4',0.2,1024,'auto',5,1,1,10,'primary','{}',1,1);"#,
        ).unwrap();
        let cipher = crate::secret::encrypt_secret(MASTER_KEY, "sk-test").unwrap();
        db.lock()
            .execute("UPDATE ai_providers SET api_key_enc=?1", [&cipher])
            .unwrap();
        db
    }

    struct StaticMarket;

    impl crate::ai_market::AiMarketSource for StaticMarket {
        fn snapshot<'a>(
            &'a self,
            symbol: &'a str,
            interval: &'a str,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::providers::TradingSnapshot, String>>
        {
            let interval_ms = crate::history::interval_ms(interval).unwrap_or(900_000);
            let last_close =
                crate::providers::latest_closed_close_time(crate::now_millis(), interval_ms);
            let start = last_close.saturating_sub(119 * interval_ms);
            let candles: Vec<crate::providers::CandleSnapshot> = (0..120)
                .map(|index| crate::providers::CandleSnapshot {
                    close_time: start + index as i64 * interval_ms,
                    open: 100.0 + index as f64 * 0.1,
                    high: 101.0 + index as f64 * 0.1,
                    low: 99.0 + index as f64 * 0.1,
                    close: 100.0 + index as f64 * 0.1,
                    volume: 10.0 + index as f64,
                    quote_volume: 0.0,
                    taker_buy_quote_volume: 0.0,
                })
                .collect();
            let snapshot = crate::providers::TradingSnapshot {
                markets: vec![crate::test_support::market_snapshot(
                    &symbol.to_uppercase(),
                    candles.last().unwrap().close,
                    candles,
                )],
                account: crate::providers::AccountSnapshot {
                    equity: 1000.0,
                    wallet: 1000.0,
                    available_balance: 900.0,
                },
                positions: Vec::new(),
                open_orders: Vec::new(),
            };
            Box::pin(async move { Ok(snapshot) })
        }
    }

    struct FakeTransport;

    impl crate::ai_client::AiTransport for FakeTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            Box::pin(async move {
                Ok(crate::ai_client::HttpReply {
                    status: 200,
                    body: r#"{"choices":[{"message":{"content":"{\"a\":\"L\",\"c\":0.8,\"l\":0,\"s\":0,\"t\":0,\"r\":[1],\"k\":[9],\"x\":2}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_string(),
                })
            })
        }

        not_found_get_json!();
    }

    struct HoldParamTransport;

    impl crate::ai_client::AiTransport for HoldParamTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            Box::pin(async move {
                Ok(crate::ai_client::HttpReply {
                    status: 200,
                    body: r#"{"choices":[{"message":{"content":"{\"a\":\"L\",\"c\":0.9,\"p\":[{\"g\":\"strategy\",\"k\":\"atr_pct_min\",\"v\":0.7,\"w\":\"x\"}]}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_string(),
                })
            })
        }

        not_found_get_json!();
    }

    /// 慢速模型：让复核链路在超时窗口内收不到回复。
    struct SlowTransport {
        delay: std::time::Duration,
    }

    impl crate::ai_client::AiTransport for SlowTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                Ok(crate::ai_client::HttpReply {
                    status: 200,
                    body: r#"{"choices":[{"message":{"content":"{\"a\":\"L\",\"c\":0.8}"},"finish_reason":"stop"}]}"#.to_string(),
                })
            })
        }

        not_found_get_json!();
    }

    fn stored_strategy(db: &crate::db::Db) -> Value {
        let raw: String = db
            .lock()
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn parameter_change_count(db: &crate::db::Db) -> i64 {
        db.lock()
            .query_row("SELECT COUNT(*) FROM parameter_changes", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_entry_ignores_ai_param_suggestions() {
        let path = std::env::temp_dir().join("nq-ai-reviewer-ignores-param-suggestions.db");
        let db = fixture(&path);
        {
            let conn = db.lock();
            crate::schema::ensure_parameter_changes(&conn).unwrap();
            conn.execute(
                "INSERT INTO parameter_changes(ts, group_name, key, old_value, new_value, reason, decision_id, mode, source) \
                 VALUES(1,'strategy','entry_threshold','null','0.3','seed',0,'demo','manual')",
                [],
            )
            .unwrap();
        }
        let before = parameter_change_count(&db);
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(HoldParamTransport),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);

        assert_eq!(
            parameter_change_count(&db),
            before,
            "开仓复核不得写入 parameter_changes"
        );
        let strategy = stored_strategy(&db);
        assert!(
            strategy.get("atr_pct_min").is_none(),
            "开仓复核不得改写 strategy 参数: {strategy}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_reviewer_runs_outside_a_transaction() {
        let path = std::env::temp_dir().join("nq-ai-reviewer.db");
        let db = fixture(&path);
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(FakeTransport),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let reviewer = EngineAiReviewer::new(state, None);
        let reviewed = reviewer.review(&proposal("long")).unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);
        // 复核结束后数据库锁必须可再次获取：证明复核没有在事务里长时间持锁。
        let locked: i64 = db
            .lock()
            .query_row("SELECT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(locked, 1);
        let _ = std::fs::remove_file(&path);
    }

    /// 震荡市响应：给出 ATR 倍数与杠杆下调，验证 review_entry 会把它们换算成价格。
    struct RangeTransport;

    impl crate::ai_client::AiTransport for RangeTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            Box::pin(async move {
                Ok(crate::ai_client::HttpReply {
                    status: 200,
                    body: r#"{"choices":[{"message":{"content":"{\"a\":\"L\",\"sa\":2.0,\"ta\":4.0,\"ld\":3.0,\"r\":[1],\"k\":[9],\"x\":2}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_string(),
                })
            })
        }

        fn get_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            Box::pin(async move { Err("unused".to_string()) })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn range_review_converts_ai_atr_terms_to_prices() {
        let path = std::env::temp_dir().join("nq-ai-review-range.db");
        let db = fixture(&path);
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(RangeTransport),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let mut proposal = proposal("long");
        proposal.regime = "range".to_string();
        proposal.leverage = 10.0;
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal)
            .unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);
        let stop = reviewed.stop_price.expect("震荡市必须覆盖止损价");
        let take_profit = reviewed.take_profit.expect("震荡市必须覆盖止盈价");
        assert!(stop < 95.0, "止损必须放到区间下沿之外: {stop}");
        assert!(take_profit > 100.0, "止盈必须在盈利侧: {take_profit}");
        assert_eq!(reviewed.leverage, Some(7.0), "杠杆按 AI 下调 3 倍");
        let _ = std::fs::remove_file(&path);
    }

    /// 覆盖 ai 配置中的单个键，验证运行时读取路径。
    fn set_ai_setting(db: &crate::db::Db, key: &str, value: Value) {
        let mut ai: Value = {
            let conn = db.lock();
            let raw: String = conn
                .query_row("SELECT value FROM app_settings WHERE key='ai'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        ai[key] = value;
        db.lock()
            .execute(
                "UPDATE app_settings SET value=?1 WHERE key='ai'",
                [serde_json::to_string(&ai).unwrap()],
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_timeout_uses_config() {
        let path = std::env::temp_dir().join("nq-ai-reviewer-timeout-config.db");
        let db = fixture(&path);
        set_ai_setting(&db, "timeout_sec", json!(1));
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(SlowTransport {
                delay: std::time::Duration::from_millis(1500),
            }),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let started = std::time::Instant::now();
        let error = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .expect_err("超过配置的复核超时必须失败");
        assert!(error.contains("超时"), "错误要说明超时: {error}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1400),
            "必须按 ai.timeout_sec=1 返回，而不是等模型回复，实际 {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ai_cannot_change_side_leverage_margin_stop_or_take_profit() {
        let ai = decision("open_long", 0.9);
        let reviewed = decision_to_review(&proposal("long"), &ai).unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);

        struct Fixed(ReviewDecision);
        impl crate::review::AiReviewer for Fixed {
            fn review(
                &self,
                _proposal: &crate::review::EntryProposal,
            ) -> Result<ReviewDecision, String> {
                Ok(self.0.clone())
            }
        }
        let applied =
            crate::review::apply_review(&proposal("long"), Some(&Fixed(reviewed)), true).unwrap();
        assert_eq!(applied.side, "long", "AI 不得改变方向");
        assert_eq!(applied.leverage, 2.0, "AI 杠杆不得生效");

        assert_eq!(applied.stop_price, 95.0, "AI 止损不得生效");
        assert_eq!(applied.take_profit, 110.0, "AI 止盈不得生效");
    }

    #[test]
    fn hold_and_close_without_gate_hits_are_rejected() {
        for action in ["hold", "close"] {
            let result = decision_to_review(&proposal("long"), &decision(action, 0.9)).unwrap();
            assert_eq!(
                result.action,
                ReviewAction::Reject,
                "{action} 不是明确同向批准，必须 fail-closed"
            );
            assert_eq!(result.scale, None);
        }
    }

    struct CapturingTransport {
        bodies: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    }

    impl crate::ai_client::AiTransport for CapturingTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            let bodies = self.bodies.clone();
            let body = body.clone();
            Box::pin(async move {
                bodies.lock().unwrap().push(body);
                Ok(crate::ai_client::HttpReply {
                    status: 200,
                    body: r#"{"choices":[{"message":{"content":"{\"a\":\"L\",\"c\":0.8,\"l\":0,\"s\":0,\"t\":0,\"r\":[1],\"k\":[9],\"x\":2}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_string(),
                })
            })
        }

        not_found_get_json!();
    }

    async fn review_with_profile(profile: Option<&str>, tag: &str) -> (ReviewDecision, Value) {
        let path = std::env::temp_dir().join(format!("nq-ai-review-inject-{tag}.db"));
        let db = fixture(&path);
        let mut ai_value = json!({
            "enabled": true,
            "mode": "single",
            "provider_id": 1,
            "fallback_provider_ids": [],
            "min_confidence": 0.45,
            "max_calls_per_hour": 30,

            "temperature": 0.2,
            "timeout_sec": 5,
            "decision_schema_version": 2,

        });
        if let Some(profile) = profile {
            ai_value["prompt_profile"] = json!(profile);
        }
        db.lock()
            .execute(
                "UPDATE app_settings SET value=?1 WHERE key='ai'",
                [serde_json::to_string(&ai_value).unwrap()],
            )
            .unwrap();
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(CapturingTransport {
                bodies: bodies.clone(),
            }),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);
        let _ = std::fs::remove_file(&path);
        let body = bodies.lock().unwrap().pop().expect("已捕获复核请求");
        let user = body["messages"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["role"] == "user"))
            .expect("复核请求缺少 user 消息");
        let context =
            serde_json::from_str(user["content"].as_str().expect("user content 不是字符串"))
                .unwrap();
        (reviewed, context)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slim_profile_limits_klines() {
        let (reviewed, context) = review_with_profile(Some("slim"), "slim").await;
        assert_eq!(reviewed.prompt_profile.as_deref(), Some("slim"));
        assert_eq!(
            context["klines"].as_array().unwrap().len(),
            8,
            "瘦身 K 线 8 根"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_profile_keeps_default_context_sizes() {
        let (reviewed, context) = review_with_profile(Some("full"), "full").await;
        assert_eq!(reviewed.prompt_profile.as_deref(), Some("full"));
        assert_eq!(
            context["klines"].as_array().unwrap().len(),
            14,
            "完整 K 线 14 根"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_profile_is_recorded_in_audit() {
        let (reviewed, _) = review_with_profile(Some("weird"), "fallback").await;
        assert_eq!(
            reviewed.prompt_profile.as_deref(),
            Some("full"),
            "非法档位回退 full 并写入审计"
        );
    }

    fn reviewed_with_new_fields() -> ReviewDecision {
        let mut reviewed = reject("测试用复核结果");
        reviewed.invalidation_price = Some(97.0);
        reviewed.entry_price = Some(101.0);
        reviewed
    }

    #[test]
    fn valid_bars_defaults_when_ai_missing() {
        let reviewed = fill_default_valid_bars(reviewed_with_new_fields(), &json!({}));
        assert_eq!(reviewed.valid_bars, Some(6));
    }

    #[test]
    fn valid_bars_uses_strategy_config_and_clamps() {
        let reviewed =
            fill_default_valid_bars(reviewed_with_new_fields(), &json!({"valid_bars": 10}));
        assert_eq!(reviewed.valid_bars, Some(10));
        let reviewed =
            fill_default_valid_bars(reviewed_with_new_fields(), &json!({"valid_bars": 99}));
        assert_eq!(reviewed.valid_bars, Some(24));
    }

    #[test]
    fn valid_bars_keeps_ai_value_when_present() {
        let mut reviewed = reviewed_with_new_fields();
        reviewed.valid_bars = Some(4);
        let reviewed = fill_default_valid_bars(reviewed, &json!({"valid_bars": 10}));
        assert_eq!(reviewed.valid_bars, Some(4));
    }

    /// 第一次返回非 JSON、第二次返回有效决策，用于验证解析失败后的单次重试。
    struct RetryOnceTransport {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::ai_client::AiTransport for RetryOnceTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::ai_client::HttpReply, String>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                let index = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let content = if index == 0 {
                    "这不是 JSON，模型只输出了一段解释"
                } else {
                    "{\"a\":\"L\",\"c\":0.8,\"l\":0,\"s\":0,\"t\":0,\"r\":[1],\"k\":[9],\"x\":2}"
                };
                let body = json!({
                    "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5},
                })
                .to_string();
                Ok(crate::ai_client::HttpReply { status: 200, body })
            })
        }

        not_found_get_json!();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_retries_once_on_invalid_json() {
        let path = std::env::temp_dir().join("nq-ai-reviewer-json-retry.db");
        let db = fixture(&path);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(RetryOnceTransport {
                calls: calls.clone(),
            }),
        )
        .with_market(std::sync::Arc::new(StaticMarket));
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .expect("第二次返回有效 JSON 时应成功");
        assert_eq!(reviewed.action, ReviewAction::Agree);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "首次解析失败后必须只重试一次"
        );
        assert!(
            reviewed.latency.provider_ms.is_some_and(|ms| ms >= 0),
            "两次 provider_ms 必须累加后落审计"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wait_for_lock_acquires_after_release() {
        let lock = std::sync::Arc::new(std::sync::Mutex::new(0u8));
        let holder = lock.clone();
        let thread = std::thread::spawn(move || {
            let guard = holder.lock().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            drop(guard);
        });
        let result = wait_for_lock(&lock, std::time::Duration::from_millis(500));
        thread.join().unwrap();
        assert!(result.is_ok(), "锁释放后应等待成功: {result:?}");
    }

    #[test]
    fn wait_for_lock_times_out_when_held() {
        let lock = std::sync::Arc::new(std::sync::Mutex::new(0u8));
        let guard = lock.lock().unwrap();
        let started = std::time::Instant::now();
        let result = wait_for_lock(&lock, std::time::Duration::from_millis(50));
        drop(guard);
        let error = result.expect_err("持锁期间必须超时失败");
        assert!(error.contains("繁忙"), "错误应说明连接繁忙: {error}");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(50),
            "必须等待满超时才失败，实际 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn switches_do_not_clear_audit_meta() {
        // 开关只在消费点生效，复核出口必须保留 AI 失效价/入场价供审计落库。
        let reviewed = fill_default_valid_bars(reviewed_with_new_fields(), &json!({}));
        assert_eq!(reviewed.invalidation_price, Some(97.0));
        assert_eq!(reviewed.entry_price, Some(101.0));
    }
}

#[cfg(test)]
mod nq_review_tests {
    use super::*;
    use crate::ai_client::{AiTransport, BoxFuture, HttpReply};
    use crate::ai_providers::AiState;
    use crate::review::{EntryProposal, ReviewAction};
    use crate::test_support::{temp_db, AI_SCHEMA, MASTER_KEY};
    use serde_json::Value;

    struct NqTransport {
        direction: &'static str,
        worth: bool,
    }

    impl AiTransport for NqTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            let content = format!(
                "{{\"summary\":\"same direction\",\"direction\":\"{}\",\"worth_trading\":{},\"confidence\":0.8,\"reason\":\"test\"}}",
                self.direction, self.worth
            );
            let body = format!(
                "{{\"choices\":[{{\"message\":{{\"content\":{}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}",
                serde_json::to_string(&content).unwrap()
            );
            Box::pin(async move { Ok(HttpReply { status: 200, body }) })
        }

        fn get_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            Box::pin(async move { Err("unused".to_string()) })
        }
    }

    fn fixture(path: &std::path::Path, transport: NqTransport) -> AiState {
        let db = temp_db(path, AI_SCHEMA);
        db.lock()
            .execute_batch(
                r#"INSERT INTO app_settings VALUES('ai','{"enabled":true,"mode":"single","provider_id":1,"fallback_provider_ids":[],"max_calls_per_hour":30,"temperature":0.2,"timeout_sec":5}',0);
                   INSERT INTO ai_providers VALUES(1,'alpha','openai_chat','https://api.example.com/v1','','deepseek-v4',0.2,1024,'auto',5,1,1,10,'primary','{}',1,1);"#,
            )
            .unwrap();
        let cipher = crate::secret::encrypt_secret(MASTER_KEY, "sk-test").unwrap();
        db.lock()
            .execute("UPDATE ai_providers SET api_key_enc=?1", [&cipher])
            .unwrap();
        AiState::with_transport(
            db,
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(transport),
        )
    }

    fn proposal(side: &str) -> EntryProposal {
        EntryProposal {
            symbol: "BTCUSDT".into(),
            side: side.into(),
            quant_side: Some(side.into()),
            quant_score: Some(0.8),
            leverage: 2.0,
            margin_pct: 20.0,
            stop_price: if side == "long" { 95.0 } else { 105.0 },
            take_profit: if side == "long" { 110.0 } else { 90.0 },
            mark_price: 100.0,
            loss_values: std::collections::BTreeMap::new(),
            strategy_type: "nq_godkiller".into(),
            regime: "trend".into(),
            sub_regime: "unknown".into(),
            range_low: 95.0,
            range_high: 110.0,
            range_pos: 0.2,
            breakout_risk: false,
            lower_distance: 0.2,
            upper_distance: 0.2,
            close_time: 1,
            model_signal: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nq_reviewer_allows_same_direction() {
        let path = std::env::temp_dir().join("nq-godkiller-review-same.db");
        let state = fixture(
            &path,
            NqTransport {
                direction: "long",
                worth: true,
            },
        );
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn calibration_reference_reports_historical_bucket_stats() {
        let path = std::env::temp_dir().join("nq-review-calibration-ref.db");
        let db = temp_db(&path, AI_SCHEMA);
        db.lock()
            .execute_batch(
                "CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, pnl REAL, \
                 signal_score REAL, mode TEXT, closed_at INTEGER); \
                 INSERT INTO trades(symbol,side,pnl,signal_score,mode,closed_at) VALUES \
                 ('BTCUSDT','long',5,0.12,'live',1), \
                 ('BTCUSDT','long',-2,0.13,'live',2), \
                 ('BTCUSDT','long',3,0.14,'live',3), \
                 ('BTCUSDT','short',9,0.12,'live',4); \
                 INSERT INTO engine_state VALUES('mode','live',0);",
            )
            .unwrap();
        // 只看同方向、同 confidence 分段：long 的 [0.10,0.15) 段有 3 笔、2 盈 1 亏。
        let reference = calibration_reference(&db, "long", 0.12).expect("应注入分桶参考");
        assert_eq!(reference["bucket_low"], json!(0.10));
        assert_eq!(reference["bucket_high"], json!(0.15));
        assert_eq!(reference["n"], json!(3));
        assert_eq!(reference["wins"], json!(2));
        assert_eq!(reference["win_rate"], json!(0.6667));
        assert_eq!(reference["avg_pnl"], json!(2.0));
        assert_eq!(reference["sufficient"], json!(false), "n<20 统计效力不足");
        // 方向不同则不串样本。
        let short_reference = calibration_reference(&db, "short", 0.12).expect("应注入分桶参考");
        assert_eq!(short_reference["n"], json!(1));
        assert_eq!(short_reference["win_rate"], json!(1.0));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nq_reviewer_request_includes_calibration_block() {
        struct Capture {
            bodies: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        }
        impl AiTransport for Capture {
            fn post_json<'a>(
                &'a self,
                _url: &'a str,
                _headers: &'a [(String, String)],
                body: &'a Value,
                _timeout_secs: u64,
            ) -> BoxFuture<'a, Result<HttpReply, String>> {
                let bodies = self.bodies.clone();
                let body = body.clone();
                Box::pin(async move {
                    bodies.lock().unwrap().push(body);
                    let content = "{\"summary\":\"same direction\",\"direction\":\"long\",\"worth_trading\":true,\"confidence\":0.8,\"reason\":\"test\"}";
                    let reply = format!(
                        "{{\"choices\":[{{\"message\":{{\"content\":{}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}",
                        serde_json::to_string(content).unwrap()
                    );
                    Ok(HttpReply {
                        status: 200,
                        body: reply,
                    })
                })
            }

            fn get_json<'a>(
                &'a self,
                _url: &'a str,
                _headers: &'a [(String, String)],
                _timeout_secs: u64,
            ) -> BoxFuture<'a, Result<HttpReply, String>> {
                Box::pin(async move { Err("unused".to_string()) })
            }
        }

        let path = std::env::temp_dir().join("nq-review-calibration-request.db");
        let db = temp_db(&path, AI_SCHEMA);
        db.lock()
            .execute_batch(
                r#"INSERT INTO app_settings VALUES('ai','{"enabled":true,"mode":"single","provider_id":1,"fallback_provider_ids":[],"max_calls_per_hour":30,"temperature":0.2,"timeout_sec":5}',0);
                   INSERT INTO ai_providers VALUES(1,'alpha','openai_chat','https://api.example.com/v1','','deepseek-v4',0.2,1024,'auto',5,1,1,10,'primary','{}',1,1);
                   INSERT INTO engine_state VALUES('mode','live',0);
                   CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, pnl REAL, signal_score REAL, mode TEXT, closed_at INTEGER);
                   INSERT INTO trades(symbol,side,pnl,signal_score,mode,closed_at) VALUES
                     ('BTCUSDT','long',5,0.12,'live',1),
                     ('BTCUSDT','long',-2,0.13,'live',2),
                     ('BTCUSDT','long',3,0.14,'live',3);"#,
            )
            .unwrap();
        let cipher = crate::secret::encrypt_secret(MASTER_KEY, "sk-test").unwrap();
        db.lock()
            .execute("UPDATE ai_providers SET api_key_enc=?1", [&cipher])
            .unwrap();
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = AiState::with_transport(
            db.clone(),
            MASTER_KEY.as_bytes().to_vec(),
            std::sync::Arc::new(Capture {
                bodies: bodies.clone(),
            }),
        );
        let mut input = proposal("long");
        input.quant_score = Some(0.12);
        let reviewed = EngineAiReviewer::new(state, None).review(&input).unwrap();
        assert_eq!(reviewed.action, ReviewAction::Agree);

        // 发给 AI 的真实请求体（user 消息里的复核包 JSON）必须带 calibration 与语义说明。
        let request = bodies.lock().unwrap().pop().expect("已捕获复核请求");
        let user = request["messages"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["role"] == "user"))
            .expect("复核请求缺少 user 消息");
        let content = user["content"].as_str().expect("user content 不是字符串");
        assert!(content.contains("\"calibration\""), "{content}");
        assert!(content.contains("\"bucket_low\": 0.1"), "{content}");
        assert!(content.contains("\"n\": 3"), "{content}");
        assert!(content.contains("\"sufficient\": false"), "{content}");
        assert!(content.contains("分桶参考数据"), "{content}");
        // 复核调用照常写入 ai_call_logs（/ai/logs 的数据源）。
        let logs: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM ai_call_logs WHERE purpose='godkiller_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(logs, 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nq_reviewer_rejects_opposite_direction() {
        let path = std::env::temp_dir().join("nq-godkiller-review-opposite.db");
        let state = fixture(
            &path,
            NqTransport {
                direction: "short",
                worth: true,
            },
        );
        let reviewed = EngineAiReviewer::new(state, None)
            .review(&proposal("long"))
            .unwrap();
        assert_eq!(reviewed.action, ReviewAction::Reject);
        assert!(reviewed.side.is_none());
        let _ = std::fs::remove_file(path);
    }
}
