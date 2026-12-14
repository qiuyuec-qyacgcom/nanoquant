use serde_json::{json, Value};

use crate::ai_client::{self, ChatCall};
use crate::ai_providers::{provider_chain, AiState};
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
            handle.block_on(review_entry_with_timeout(state, proposal, timeout))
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

async fn review_entry_with_timeout(
    state: AiState,
    proposal: EntryProposal,
    timeout: std::time::Duration,
) -> Result<ReviewDecision, String> {
    tokio::time::timeout(timeout, review_entry(state, proposal))
        .await
        .map_err(|_| "AI 复核超时".to_string())?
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

async fn review_entry(state: AiState, proposal: EntryProposal) -> Result<ReviewDecision, String> {
    let strategy_cfg = match state.db.setting("strategy") {
        Ok(value) => value.unwrap_or(Value::Null),
        Err(error) => {
            tracing::debug!(error = ?error, "读取 strategy 配置失败，复核门槛回退默认值");
            Value::Null
        }
    };
    let interval = strategy_cfg
        .get("timeframe")
        .and_then(Value::as_str)
        .unwrap_or("15m")
        .to_string();
    let snapshot = state
        .market
        .snapshot(&proposal.symbol, &interval)
        .await
        .map_err(|error| format!("AI 复核行情不可用: {error}"))?;
    let market = snapshot
        .markets
        .iter()
        .find(|market| market.symbol.eq_ignore_ascii_case(&proposal.symbol))
        .ok_or_else(|| format!("{} 行情不可用", proposal.symbol))?;
    if market.candles.len() < 30 {
        return Err("K 线不足，无法复核".to_string());
    }
    // 行情对齐：复核侧快照不得落后于本轮信号所用的 K 线，否则 AI 看到的是旧行情。
    let last_close = market.candles.last().map(|candle| candle.close_time).unwrap_or(0);
    if proposal.close_time > 0 && last_close < proposal.close_time {
        return Err(format!(
            "AI 复核行情快照落后于本轮信号 K 线（{last_close} < {}）",
            proposal.close_time
        ));
    }
    let features = crate::ai_analysis::feature_snapshot(
        market,
        &interval,
        crate::ai_analysis::rsi_period_of(&strategy_cfg),
        crate::ai_analysis::atr_period_of(&strategy_cfg),
        crate::ai_analysis::ema_periods_of(&strategy_cfg),
    );
    let risk = state
        .db
        .setting("risk")
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    let (cfg, chain) = provider_chain(&state);
    if !cfg.enabled {
        return Err("AI 已禁用".to_string());
    }
    if chain.is_empty() {
        return Err("未配置可用的 AI 模型".to_string());
    }
    // 瘦身档位只压缩注入上下文，不改 prompt 文本与输出上限。
    let slim = cfg.prompt_profile == "slim";
    let news = if cfg.inject_news {
        crate::news::digest_rows(&state.db, Some(&proposal.symbol), if slim { 4 } else { 8 })
    } else {
        Vec::new()
    };
    let overrides = crate::loss_signature::LossSignatureOverride::from_strategy(&strategy_cfg);
    let signatures = {
        let conn = state
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        crate::loss_signature::ensure_tables(&conn)
            .map_err(|error| format!("败率特征库不可用: {error}"))?;
        crate::loss_signature::load_active(&conn)
            .map_err(|error| format!("败率特征库不可用: {error}"))?
    };
    let loss_items: Vec<Value> = if overrides.enabled {
        let timeframe = strategy_cfg
            .get("timeframe")
            .and_then(Value::as_str)
            .unwrap_or("");
        signatures
            .iter()
            .filter(|signature| {
                signature.applies_to(
                    &proposal.side,
                    &proposal.regime,
                    &proposal.symbol,
                    timeframe,
                )
            })
            .filter_map(|signature| {
                overrides.effective_threshold(signature).map(|threshold| {
                    json!({
                        "code": signature.code,
                        "name": signature.name,
                        "feature_key": signature.feature_key,
                        "operator": signature.operator,
                        "threshold": threshold,
                        "unit": signature.unit,
                        "meaning": signature.description,
                    })
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let loss_codes: Vec<String> = loss_items
        .iter()
        .filter_map(|item| item.get("code").and_then(Value::as_str).map(str::to_string))
        .collect();
    let loss_signature_rubric = json!({
        "enabled": overrides.enabled,
        "items": loss_items,
        "rule": "只依据 loss_metrics 与条目阈值判断；指标缺失的条目不得判定命中；命中任一 active 条目才允许 hold/reject，并在 gate_hits 中列出条目 code；未命中必须输出与 proposal.side 同向的 open_long/open_short，不得改变方向。"
    });

    let quant_signal = proposal.quant_side.as_ref().map(|side| {
        json!({
            "side": side,
            // 方向分对空头是负数；AI 只应看到 0~1 的强度，方向由 side 表达。
            "score": proposal.quant_score.map(f64::abs),
            "stop_price": proposal.stop_price,
            "take_profit": proposal.take_profit,
            "mark_price": proposal.mark_price,
        })
    });
    // 单仓保证金来自量化提案的 risk.margin_pct，AI 不可调整。
    let margin_base = proposal.margin_pct.clamp(0.0, 100.0);
    let margin_min = margin_base;
    let margin_max = margin_base;
    let mut context = json!({
        "analysis_order": [
            "loss_signature",
            "symbol_analysis",
            "model_signal",
            "oi",
            "news_sentiment",
            "quant_signal"
        ],
        "loss_signature_rubric": loss_signature_rubric,
        "loss_metrics": proposal.loss_values,
        "symbol": proposal.symbol,
        "regime": proposal.regime,
        "range": {
            "low": proposal.range_low,
            "high": proposal.range_high,
            "pos_24h": proposal.range_pos,
            "breakout_risk": proposal.breakout_risk,
        },
        "price": market.mark_price,
        "score": features["ema_gap_pct"].as_f64().map(|value| value / 0.22).unwrap_or(0.0),
        "side_hint": proposal.quant_side.clone().unwrap_or_else(|| "flat".to_string()),
        "quant_reasons": ["ema_gap_pct", "rsi", "vol_ratio", "funding", "oi_change_pct", "oi_regime", "atr_pct"],
        "features": features,
        "oi": {
            "change_pct": features["oi_change_pct"],
            "regime": features["oi_regime"],
        },
        "oi_regime_hint": "价涨+OI增=上升趋势确认；价涨+OI减=反弹不牢；价跌+OI增=下降趋势确认；价跌+OI减=趋势可能尾声",
        "klines": crate::ai_analysis::recent_bars(&market.candles, if slim { 8 } else { 14 }),
        "funding": market.funding_rate,
        "change_24h": features["change_24h"],
        "quote_volume": market.quote_volume,
        "account": {
            "equity": snapshot.account.equity,
            "available": snapshot.account.available_balance,
            "open_positions": snapshot.positions.len(),
        },
        "constraints": {
            // risk 组缺失或损坏时回落默认值（100）：回落 50 会在提示词里把杠杆上限悄悄砍半。
            "max_leverage": risk.get("max_leverage").and_then(Value::as_f64).unwrap_or_else(|| {
                crate::settings_api::defaults_of("risk")["max_leverage"]
                    .as_f64()
                    .unwrap_or(100.0)
            }),
            "min_leverage": risk.get("min_leverage").and_then(Value::as_f64).unwrap_or(1.0),
            "margin_pct": margin_base,
            "margin_min_pct": margin_min,
            "margin_max_pct": margin_max,

        },

        "news": news,
        "model_signal": proposal.model_signal.clone(),
        "quant_signal": quant_signal,
        "proposal": {
            "side": proposal.side,
            "leverage": proposal.leverage,
            "stop_price": proposal.stop_price,
            "mark_price": proposal.mark_price,
        },
        "position_context": {

            "review_focus": "这是 NQ-QXQY 量化模型信号：只按败率特征清单复核；命中任一条才允许否决并给出编号。\
    未命中时必须输出最终方向；普通行情不得修改止损止盈。\
    只有 regime=range 时，才允许用 sl_atr/tp_atr 给出以 ATR 为单位的止损止盈，并用 ld 下调 1–8 倍杠杆；\
    止损必须放在区间边界之外，否则会被上下扫打掉；给出的每个价格都必须是可执行的合理价格。",
        },
    });
    crate::ai_analysis::gate_injected_context(&mut context, cfg.inject_news);
    // 确定性事实表：复核结论里的每个数字都必须能在这里找到出处，
    // 解析后由 claim 校验逐项比对，避免 AI 编造指标值。
    let facts = build_facts(&context);
    if let Some(object) = context.as_object_mut() {
        object.insert("facts".to_string(), Value::Object(facts.clone()));
    }
    let messages = crate::ai_analysis::decision_messages_for_mode(&context);
    let build_call = || {
        let mut call = ChatCall::new(&messages, "engine_review");
        call.max_tokens = Some(16000);
        call.min_max_tokens = true;
        // 复核只做事实判断，温度上限压到 0.2，避免同类信号给出漂移结论。
        call.temperature = Some(cfg.temperature.clamp(0.0, 0.2));
        call
    };
    let outcome = ai_client::chat_with_fallback(
        state.transport.as_ref(),
        &state.db,
        &chain,
        build_call(),
        &cfg,
    )
    .await;
    if !outcome.ok {
        return Err(format!("AI 复核失败: {}", outcome.error));
    }
    let mut provider_ms = outcome.latency_ms;
    let parse_started = std::time::Instant::now();
    let first = ai_client::parse_decision(&outcome.text, Some(&context));
    let mut parse_ms = parse_started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let (outcome, decision) = match first {
        Ok(decision) => (outcome, decision),
        Err(error) => {
            // 模型偶发返回非 JSON：同一 messages 再请求一次，仍失败才向上报错。
            tracing::warn!(
                error = %error,
                symbol = %proposal.symbol,
                "AI 复核结果不是有效 JSON，重试一次"
            );
            let retry = ai_client::chat_with_fallback(
                state.transport.as_ref(),
                &state.db,
                &chain,
                build_call(),
                &cfg,
            )
            .await;
            if !retry.ok {
                return Err(format!("AI 复核失败: {}", retry.error));
            }
            provider_ms = provider_ms.saturating_add(retry.latency_ms);
            let retry_parse_started = std::time::Instant::now();
            let decision = ai_client::parse_decision(&retry.text, Some(&context))
                .map_err(|error| format!("AI 复核结果无效: {error}"))?;
            parse_ms = parse_ms.saturating_add(
                retry_parse_started
                    .elapsed()
                    .as_millis()
                    .min(i64::MAX as u128) as i64,
            );
            (retry, decision)
        }
    };
    // AI 新协议字段照常落在审计里；`use_invalidation_price` / `use_entry_price`
    // 只在消费点（快速风控、限价开仓）决定是否采用，复核出口不得清空。
    let mut reviewed = decision_to_review(&proposal, &decision, &loss_codes)?;
    let violations = claim_violations(&outcome.text, &facts);
    if !violations.is_empty() {
        tracing::warn!(
            symbol = %proposal.symbol,
            ?violations,
            "AI 复核数值引用与事实表不一致，按 fail-closed 拒绝"
        );
        reviewed = reject_with(
            format!("AI 数值依据不实: {}", violations.join("；")),
            &decision,
            &[],
        );
    }
    // 震荡市：AI 用 ATR 倍数决定止损止盈，并下调杠杆；引擎负责换算与合理性校验。
    if matches!(reviewed.action, ReviewAction::Agree)
        && proposal.regime.eq_ignore_ascii_case("range")
    {
        let min_rr = risk
            .get("min_reward_risk_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(1.25);
        match range_review_terms(&proposal, &decision, &context, min_rr) {
            Ok((stop, take_profit, leverage)) => {
                reviewed.stop_price = Some(stop);
                reviewed.take_profit = Some(take_profit);
                reviewed.leverage = Some(leverage);
            }
            Err(reason) => {
                tracing::warn!(
                    symbol = %proposal.symbol,
                    %reason,
                    "震荡市 AI 止盈止损无效，拒绝开仓"
                );
                reviewed = reject_with(format!("震荡市参数无效: {reason}"), &decision, &[]);
            }
        }
    }
    reviewed.latency = AiLatency {
        provider_ms: Some(provider_ms),
        parse_ms: Some(parse_ms),
        wall_ms: None,
    };
    reviewed.prompt_profile = Some(cfg.prompt_profile.clone());
    reviewed.provider = Some(outcome.provider.clone());
    reviewed.model = Some(outcome.model.clone());
    Ok(fill_default_valid_bars(reviewed, &strategy_cfg))
}

/// AI 未给有效期时的缺省值。
const VALID_BARS_DEFAULT: i64 = 6;

/// AI 未给有效期时回退 strategy.valid_bars，未配置则默认 6 根；越界夹到 1..=24。
fn fill_default_valid_bars(mut reviewed: ReviewDecision, strategy_cfg: &Value) -> ReviewDecision {
    if reviewed.valid_bars.is_none() {
        reviewed.valid_bars = strategy_cfg
            .get("valid_bars")
            .and_then(Value::as_i64)
            .map(|v| v.clamp(1, 24))
            .or(Some(VALID_BARS_DEFAULT));
    }
    reviewed
}

/// 从复核上下文里抽取确定性数值事实：键必须是模型可见、可逐字引用的稳定名称。
fn build_facts(context: &Value) -> serde_json::Map<String, Value> {
    let mut facts = serde_json::Map::new();
    for (key, value) in [
        ("price", context.get("price")),
        ("funding", context.get("funding")),
        ("change_24h", context.get("change_24h")),
        ("quote_volume", context.get("quote_volume")),
        ("score", context.get("score")),
    ] {
        if let Some(number) = value.and_then(Value::as_f64).filter(|n| n.is_finite()) {
            facts.insert(key.to_string(), json!(number));
        }
    }
    // 指标类字段以 features 为准；loss_metrics 只补 features 没有的键，
    // 避免同一键在两份快照里取值不同导致误判。
    if let Some(object) = context.get("features").and_then(Value::as_object) {
        for (key, value) in object {
            if let Some(number) = value.as_f64().filter(|n| n.is_finite()) {
                facts.insert(key.clone(), json!(number));
            }
        }
    }
    if let Some(object) = context.get("loss_metrics").and_then(Value::as_object) {
        for (key, value) in object {
            if facts.contains_key(key) {
                continue;
            }
            if let Some(number) = value.as_f64().filter(|n| n.is_finite()) {
                facts.insert(key.clone(), json!(number));
            }
        }
    }
    for source in ["proposal", "quant_signal"] {
        let Some(object) = context.get(source).and_then(Value::as_object) else {
            continue;
        };
        for key in ["leverage", "stop_price", "take_profit", "mark_price"] {
            if let Some(number) = object
                .get(key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
            {
                facts.insert(key.to_string(), json!(number));
            }
        }
    }
    // 区间边界也是模型判断“止损放在哪里”的事实来源。
    for (fact_key, range_key) in [
        ("range_low", "low"),
        ("range_high", "high"),
        ("range_pos", "pos_24h"),
    ] {
        if let Some(number) = context
            .get("range")
            .and_then(|range| range.get(range_key))
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
        {
            facts.insert(fact_key.to_string(), json!(number));
        }
    }
    // 模型信号：扁平 `model_*` 键，AI 可逐字引用，数值必须与上下文一致。
    if let Some(object) = context.get("model_signal").and_then(Value::as_object) {
        for (key, value) in object {
            if let Some(number) = value.as_f64().filter(|n| n.is_finite()) {
                facts.insert(key.clone(), json!(number));
            }
        }
    }
    facts
}

/// 数值引用容差：价格类 5%，bps 类 20%，资金费率 50%，其余 10%。
fn claim_tolerance(key: &str) -> f64 {
    let key = key.trim().to_ascii_lowercase();
    if key.contains("price") {
        0.05
    } else if key.contains("bps") {
        0.20
    } else if key.contains("funding") {
        0.50
    } else {
        0.10
    }
}

/// 校验模型自报的数值引用：未知键或偏差超容差都算数值依据不实。
/// 没有 claims 字段时不做判定，避免把「未自报」当成编造。
fn claim_violations(text: &str, facts: &serde_json::Map<String, Value>) -> Vec<String> {
    let Ok(data) = ai_client::extract_json(text) else {
        return Vec::new();
    };
    let claims = data
        .get("claims")
        .or_else(|| data.get("cl"))
        .and_then(Value::as_array);
    let Some(claims) = claims else {
        return Vec::new();
    };
    let mut violations = Vec::new();
    for claim in claims.iter().take(8) {
        let Some(key) = claim
            .get("k")
            .or_else(|| claim.get("key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        let Some(value) = claim
            .get("v")
            .or_else(|| claim.get("value"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        let Some(expected) = facts.get(key).and_then(Value::as_f64) else {
            violations.push(format!("{key} 不在 facts 中"));
            continue;
        };
        let deviation = if expected.abs() < 1e-9 {
            value.abs()
        } else {
            (value - expected).abs() / expected.abs()
        };
        if !deviation.is_finite() || deviation > claim_tolerance(key) {
            violations.push(format!("{key} 引用 {value}，事实表为 {expected}"));
        }
    }
    violations
}

/// 震荡市 AI 战术参数换算：AI 只给 ATR 倍数与杠杆下调幅度，
/// 引擎负责换算价格、检查方向、区间结构与最低盈亏比。
fn range_review_terms(
    proposal: &EntryProposal,
    decision: &ai_client::Decision,
    context: &Value,
    min_rr: f64,
) -> Result<(f64, f64, f64), String> {
    let atr_pct = context
        .get("features")
        .and_then(|features| features.get("atr_pct"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| "ATR% 缺失，无法换算止盈止损".to_string())?;
    let sl_atr = decision
        .sl_atr_mult
        .filter(|value| value.is_finite())
        .ok_or_else(|| "未给出 sl_atr".to_string())?;
    let tp_atr = decision
        .tp_atr_mult
        .filter(|value| value.is_finite())
        .ok_or_else(|| "未给出 tp_atr".to_string())?;
    let delta = decision
        .leverage_delta
        .filter(|value| value.is_finite())
        .ok_or_else(|| "未给出杠杆下调幅度".to_string())?;
    if !(1.0..=4.0).contains(&sl_atr) {
        return Err(format!("sl_atr {sl_atr} 超出 1–4"));
    }
    if !(1.0..=8.0).contains(&tp_atr) {
        return Err(format!("tp_atr {tp_atr} 超出 1–8"));
    }
    if !(1.0..=8.0).contains(&delta) {
        return Err(format!("杠杆下调 {delta} 超出 1–8"));
    }
    let mark = proposal.mark_price;
    if !mark.is_finite() || mark <= 0.0 {
        return Err("开仓价无效".to_string());
    }
    let atr_dist = mark * atr_pct / 100.0;
    if atr_dist <= 0.0 {
        return Err("ATR 距离为 0".to_string());
    }
    let mut stop_dist = sl_atr * atr_dist;
    let tp_dist = tp_atr * atr_dist;
    // 结构检查：止损必须落在区间边界之外 0.25×ATR，避免和区间内的扫针挤在一起。
    let buffer = 0.25 * atr_dist;
    match proposal.side.as_str() {
        "long" if proposal.range_low > 0.0 && proposal.range_low < mark => {
            stop_dist = stop_dist.max(mark - (proposal.range_low - buffer));
        }
        "short" if proposal.range_high > 0.0 && proposal.range_high > mark => {
            stop_dist = stop_dist.max((proposal.range_high + buffer) - mark);
        }
        _ => {}
    }
    // 结构止损最多放宽到 4×ATR，再宽说明区间本身不适合交易。
    let max_stop_dist = 4.0 * atr_dist;
    if stop_dist > max_stop_dist * 1.000_001 {
        return Err(format!(
            "结构止损 {:.2}% 超过 4×ATR {:.2}%",
            stop_dist / mark * 100.0,
            max_stop_dist / mark * 100.0
        ));
    }
    let rr = tp_dist / stop_dist;
    let floor = min_rr.max(1.0);
    if !rr.is_finite() || rr < floor {
        return Err(format!("止盈/止损比 {rr:.2} 低于最低 {floor:.2}"));
    }
    let (stop, take_profit) = if proposal.side == "long" {
        (mark - stop_dist, mark + tp_dist)
    } else {
        (mark + stop_dist, mark - tp_dist)
    };
    if !stop.is_finite() || stop <= 0.0 || !take_profit.is_finite() {
        return Err("换算后的止盈止损价格无效".to_string());
    }
    let leverage = (proposal.leverage - delta).max(1.0);
    Ok((stop, take_profit, leverage))
}

fn reject(reason: impl Into<String>) -> ReviewDecision {
    ReviewDecision {
        action: ReviewAction::Reject,
        side: None,
        reason: reason.into(),
        invalidation_price: None,
        valid_bars: None,
        data_quality: None,
        rr_target: None,
        entry_price: None,
        invalidation_text: None,
        risk_text: None,
        scale: None,
        gate_hits: Vec::new(),
        stop_price: None,
        take_profit: None,
        leverage: None,
        latency: AiLatency::default(),
        prompt_profile: None,
        provider: None,
        model: None,
    }
}

/// AI 文本字段规范化：去首尾空白，空内容不落库。
fn text_fields(decision: &ai_client::Decision) -> (Option<String>, Option<String>) {
    let invalidation = decision.invalidation.trim();
    let risk = decision
        .risk_flags
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("；");
    (
        (!invalidation.is_empty()).then(|| invalidation.to_string()),
        (!risk.is_empty()).then_some(risk),
    )
}

/// 拒单时必须把 AI 自评字段一并带出，否则审计层拿不到 dq/rr。
fn reject_with(
    reason: impl Into<String>,
    decision: &ai_client::Decision,
    gate_hits: &[String],
) -> ReviewDecision {
    let (invalidation_text, risk_text) = text_fields(decision);
    ReviewDecision {
        action: ReviewAction::Reject,
        side: None,
        invalidation_price: decision.invalidation_price,
        valid_bars: decision.valid_bars,
        data_quality: decision.data_quality,
        rr_target: decision.rr_target,
        entry_price: decision.entry_price,
        invalidation_text,
        risk_text,
        gate_hits: gate_hits.to_vec(),
        ..reject(reason)
    }
}

/// 把 AI 输出收敛为「只批准/否决」：
/// - 引用库内 active code → 拒绝并结构化落 gate_hits；
/// - 引用库外 code → 拒绝（fail-closed），不信任模型自造编号；
/// - 仅当 action 为与量化提案同向的 open_long/open_short 时同意，方向永远取提案；
/// - hold/reject/空动作 → 拒绝（fail-closed）。
fn decision_to_review(
    proposal: &EntryProposal,
    decision: &ai_client::Decision,
    allowed_codes: &[String],
) -> Result<ReviewDecision, String> {
    let known: Vec<String> = decision
        .gate_hits
        .iter()
        .filter(|code| allowed_codes.iter().any(|allowed| allowed == *code))
        .cloned()
        .collect();
    let unknown: Vec<String> = decision
        .gate_hits
        .iter()
        .filter(|code| !allowed_codes.iter().any(|allowed| allowed == *code))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Ok(reject_with(
            format!("AI 引用未授权败率特征编号: {}", unknown.join("、")),
            decision,
            &known,
        ));
    }
    if !known.is_empty() {
        let codes = known.join("、");
        let detail = if decision.reason.trim().is_empty() {
            format!("AI 命中败率特征拒: {codes}")
        } else {
            format!("AI 命中败率特征拒: {codes}；{}", decision.reason)
        };
        return Ok(reject_with(detail, decision, &known));
    }
    let action_side = match decision.action.as_str() {
        "open_long" => Some("long"),
        "open_short" => Some("short"),
        _ => None,
    };
    let Some(side) = action_side else {
        let reason = if decision.reason.trim().is_empty() {
            format!(
                "AI 未批准开仓（{}），按 fail-closed 不开仓",
                decision.action
            )
        } else {
            format!(
                "AI 未批准开仓（{}），按 fail-closed 不开仓：{}",
                decision.action, decision.reason
            )
        };
        return Ok(reject_with(reason, decision, &[]));
    };
    if side != proposal.side {
        return Ok(reject_with(
            format!(
                "AI 方向 {side} 与量化提案方向 {} 不一致，拒绝开仓",
                proposal.side
            ),
            decision,
            &[],
        ));
    }
    let (invalidation_text, risk_text) = text_fields(decision);
    Ok(ReviewDecision {
        action: ReviewAction::Agree,
        side: Some(side.to_string()),
        reason: if decision.reason.is_empty() {
            "AI 同意".to_string()
        } else {
            decision.reason.clone()
        },
        invalidation_price: decision.invalidation_price,
        valid_bars: decision.valid_bars,
        data_quality: decision.data_quality,
        rr_target: decision.rr_target,
        entry_price: decision.entry_price,
        invalidation_text,
        risk_text,
        scale: None,
        gate_hits: Vec::new(),
        stop_price: None,
        take_profit: None,
        leverage: None,
        latency: AiLatency::default(),
        prompt_profile: None,
        provider: None,
        model: None,
    })
}

#[cfg(test)]
mod tests {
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
                ("expected_edge_bps".to_string(), 20.0),
                ("chase_distance_pct".to_string(), 0.2),
                ("trend_consistency".to_string(), 0.2),
                ("spread_bps".to_string(), 10.0),
                ("volume_impact".to_string(), 0.5),
                ("vol_ratio".to_string(), 0.9),
            ]),
            strategy_type: "nq_qxqy".to_string(),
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
            _interval: &'a str,
        ) -> crate::ai_client::BoxFuture<'a, Result<crate::providers::TradingSnapshot, String>>
        {
            let candles: Vec<crate::providers::CandleSnapshot> = (0..120)
                .map(|index| crate::providers::CandleSnapshot {
                    close_time: 1_700_000_000 + index as i64 * 60,
                    open: 100.0 + index as f64 * 0.1,
                    high: 101.0 + index as f64 * 0.1,
                    low: 99.0 + index as f64 * 0.1,
                    close: 100.0 + index as f64 * 0.1,
                    volume: 10.0 + index as f64,
                })
                .collect();
            let snapshot = crate::providers::TradingSnapshot {
                markets: vec![crate::providers::MarketSnapshot {
                    symbol: symbol.to_uppercase(),
                    mark_price: candles.last().unwrap().close,
                    timestamp: 1_700_000_000,
                    quote_volume: 5_000_000.0,
                    funding_rate: 0.0001,
                    open_interest: 1000.0,
                    open_interest_change_pct: 1.5,
                    open_interest_change_4h_pct: None,
                    top_position_ratio: None,
                    top_position_ratio_pct: None,
                    bid: 100.0,
                    ask: 100.01,
                    spread_bps: 1.0,
                    candles,
                }],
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
