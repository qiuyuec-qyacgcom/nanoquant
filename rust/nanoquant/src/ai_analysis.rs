//! AI 单币分析：只读行情 + 预算控制 + fail-closed，绝不在分析路径下单。

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::ai_client::{self, ChatCall, ChatMessage};
use crate::ai_providers::{provider_chain, AiState};
use crate::providers::{candle_metrics, CandleSnapshot, MarketSnapshot};

/// AI 特征快照使用的 EMA 快慢周期。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EmaPeriods {
    pub fast: usize,
    pub slow: usize,
}

/// 以第一根收盘价播种的 EMA；周期非法或数据不足返回 None。
fn ema(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() < period {
        return None;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    Some(values.iter().skip(1).fold(values[0], |current, value| {
        alpha * value + (1.0 - alpha) * current
    }))
}

pub fn routes() -> Router<AiState> {
    Router::new()
        .route("/ai/analyze", post(analyze))
}

#[derive(Deserialize)]
struct AnalyzeIn {
    #[serde(default)]
    symbol: String,
    #[serde(default = "default_interval")]
    interval: String,
    #[serde(default = "default_true")]
    include_news: bool,
}

fn default_interval() -> String {
    "1m".to_string()
}

fn default_true() -> bool {
    true
}


fn bad_request(detail: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        json!({ "detail": detail.into() }).into(),
    )
}

fn unavailable(detail: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "detail": detail.into() }).into(),
    )
}

fn interval_minutes(interval: &str) -> i64 {
    match interval {
        "1m" => 1,
        "3m" => 3,
        "5m" => 5,
        "15m" => 15,
        "30m" => 30,
        "1h" => 60,
        "4h" => 240,
        _ => 15,
    }
}

fn rsi(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() <= period {
        return None;
    }
    let slice = &values[values.len() - period - 1..];
    let mut gains = 0.0;
    let mut losses = 0.0;
    for pair in slice.windows(2) {
        let change = pair[1] - pair[0];
        if change >= 0.0 {
            gains += change;
        } else {
            losses -= change;
        }
    }
    let average_gain = gains / period as f64;
    let average_loss = losses / period as f64;
    if average_loss == 0.0 {
        return Some(100.0);
    }
    let strength = average_gain / average_loss;
    Some(100.0 - 100.0 / (1.0 + strength))
}

fn pct_change(closes: &[f64], bars: usize) -> Option<f64> {
    if bars == 0 || closes.len() <= bars {
        return None;
    }
    let last = *closes.last()?;
    let base = closes[closes.len() - 1 - bars];
    if base == 0.0 {
        return None;
    }
    Some((last - base) / base * 100.0)
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn market_of<'a>(
    snapshot: &'a crate::providers::TradingSnapshot,
    symbol: &str,
) -> Option<&'a MarketSnapshot> {
    snapshot
        .markets
        .iter()
        .find(|market| market.symbol == symbol)
}

fn interval_of(body_interval: &str) -> String {
    if body_interval.trim().is_empty() {
        "1m".to_string()
    } else {
        body_interval.to_string()
    }
}

/// 从 strategy 配置读 EMA 快慢周期。
pub(crate) fn ema_periods_of(strategy: &Value) -> EmaPeriods {
    let (fast, slow) = crate::param_registry::ema_periods(strategy);
    EmaPeriods { fast, slow }
}

/// 从 strategy 配置读 ATR 周期；缺省 14，配置存在但非法时同样回退 14。
///
/// 与实盘扫描、回测共用 `param_registry` 的注册范围，
/// 避免各处各写一份边界导致 ATR 口径分叉。
pub(crate) fn atr_period_of(strategy: &Value) -> usize {
    strategy
        .get("atr_period")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && value.fract() == 0.0)
        .map(|value| value as i64)
        .filter(|period| (2..=100).contains(period))
        .map_or(14, |period| period as usize)
}

/// 从 strategy 配置读 RSI 周期；缺省 14，非整数或越界时同样回退 14。
pub(crate) fn rsi_period_of(strategy: &Value) -> usize {
    strategy
        .get("rsi_period")
        .and_then(Value::as_f64)
        .map(|period| period.round() as i64)
        .filter(|period| (2..=200).contains(period))
        .map_or(14, |period| period as usize)
}

pub(crate) fn feature_snapshot(
    market: &MarketSnapshot,
    interval: &str,
    rsi_period: usize,
    atr_period: usize,
    ema_periods: EmaPeriods,
) -> Value {
    let candles = &market.candles;
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    let metrics = candle_metrics(candles, atr_period);
    let macd = crate::indicators::macd(&closes, 12, 26, 9);
    let bands = crate::indicators::bollinger(&closes, 20, 2.0);
    let vwap_value = crate::indicators::vwap(candles);
    let channel = crate::indicators::atr_channel(candles, atr_period, 2.0);
    let last = closes.last().copied().unwrap_or(0.0);
    let bars_24h = (1440 / interval_minutes(interval)).max(1) as usize;
    let change_24h = if closes.len() > bars_24h {
        let base = closes[closes.len() - 1 - bars_24h];
        if base > 0.0 {
            (last - base) / base * 100.0
        } else {
            0.0
        }
    } else {
        0.0
    };
    let price_change_pct = pct_change(&closes, 1).unwrap_or(0.0);
    let oi_regime = crate::oi_regime::payload(price_change_pct, market.open_interest_change_pct);
    let mut features = json!({
        "bars": candles.len(),
        "close": round4(last),
        "ema_fast": ema(&closes, ema_periods.fast).map(round4),
        "ema_slow": ema(&closes, ema_periods.slow).map(round4),
        "rsi_period": rsi_period,
        "rsi": rsi(&closes, rsi_period).map(round4),
        "atr": metrics.map(|item| round4(item.atr)),
        "atr_pct": metrics.map(|item| item.atr_pct),
        "vol_ratio": metrics.map(|item| item.vol_ratio),
        "macd_dif": macd.as_ref().map(|value| round4(value.dif)),
        "macd_dea": macd.as_ref().map(|value| round4(value.dea)),
        "macd_histogram": macd.as_ref().map(|value| round4(value.histogram)),
        "bollinger_upper": bands.as_ref().map(|value| round4(value.upper)),
        "bollinger_lower": bands.as_ref().map(|value| round4(value.lower)),
        "bollinger_middle": bands.as_ref().map(|value| round4(value.middle)),
        "bollinger_percent_b": bands.as_ref().map(|value| round4(value.percent_b)),
        "vwap": vwap_value.map(round4),
        "atr_channel_upper": channel.as_ref().map(|value| round4(value.upper)),
        "atr_channel_lower": channel.as_ref().map(|value| round4(value.lower)),
        "ret_1": pct_change(&closes, 1).map(round4),
        "ret_5": pct_change(&closes, 5).map(round4),
        "ret_15": pct_change(&closes, 15).map(round4),
        "funding": market.funding_rate,
        "open_interest": market.open_interest,
        "oi_change_pct": market.open_interest_change_pct,
        "price_change_pct": round4(price_change_pct),
        "oi_regime": oi_regime,
        "change_24h": round4(change_24h),
        "quote_volume": market.quote_volume,
        "spread_bps": round4(market.spread_bps),
    });
    if let (Some(fast), Some(slow)) = (
        ema(&closes, ema_periods.fast),
        ema(&closes, ema_periods.slow),
    ) {
        if slow > 0.0 {
            features["ema_gap_pct"] = json!(round4((fast - slow) / slow * 100.0));
        }
    }
    features
}

pub(crate) fn recent_bars(candles: &[CandleSnapshot], limit: usize) -> Vec<Value> {
    candles
        .iter()
        .rev()
        .take(limit)
        .rev()
        .map(|candle| {
            json!({
                "t": candle.close_time,
                "o": candle.open,
                "h": candle.high,
                "l": candle.low,
                "c": candle.close,
                "v": candle.volume,
            })
        })
        .collect()
}



fn strategy_config(state: &AiState) -> Value {
    state
        .db
        .setting("strategy")
        .ok()
        .flatten()
        .unwrap_or(Value::Null)
}

fn analyze_messages(symbol: &str, snapshot: &Value) -> Vec<ChatMessage> {
    vec![
        ChatMessage::new(
            "system",
            "你是加密货币永续合约分析师。只输出一个 JSON 对象，不要 Markdown 或额外散文。\
             字段：trend(up/down/flat)、momentum(strong/weak/flat)、risk(0..1)、\
             key_levels(数组)、invalidation(字符串)、comment(不超过 60 字中文)。",
        ),
        ChatMessage::new(
            "user",
            &format!(
                "标的 {symbol}。行情快照：{}",
                serde_json::to_string(snapshot).unwrap_or_else(|_| "{}".to_string())
            ),
        ),
    ]
}

#[cfg(test)]
pub(crate) fn decision_messages(compact: &Value) -> Vec<ChatMessage> {
    decision_messages_for_mode(compact)
}

/// 复核提示词固定为否决版：只要求同意/否决/降仓与审计字段，不要求方向、杠杆、保证金、止损、止盈。
pub(crate) fn decision_messages_for_mode(compact: &Value) -> Vec<ChatMessage> {
    vec![
        ChatMessage::new("system", &decision_system_prompt()),
        ChatMessage::new(
            "user",
            &serde_json::to_string(compact).unwrap_or_else(|_| "{}".to_string()),
        ),
    ]
}

fn decision_system_prompt() -> String {
    [
        "Decision engine (loss-signature veto only). Output ONLY one JSON object, no prose/markdown/thinking in the answer. \
     {\"a\":\"L|S|H\",\"gh\":[\"<rubric code>\"],\"dq\":0..1,\"rr\":0..10,\"f\":\"中文补充<=200字\",\
     \"why\":\"中文理由<=800字\",\"risk\":\"中文风险<=500字\",\"inv\":\"中文失效条件<=500字\",\"ip\":0,\"vb\":0,\"ep\":0,\
     \"r\":[int],\"k\":[int],\"x\":int,\"n\":{\"rsi\":..}} \
     a: L=long S=short H=hold; gh: codes exactly as listed in loss_signature_rubric.items, empty array when none. \
     You have exactly one veto power: an active loss-signature item in loss_signature_rubric is hit. \
     If no item is hit, you MUST output L or S as the final direction; do not abstain. \
     H or reject always means no entry (fail-closed); only L/S matching proposal.side can open. \
     The library entries, codes and thresholds are defined only by loss_signature_rubric; never invent codes, rules or thresholds. \
     dq: data quality 0..1; rr: expected reward/risk 0..10; both are audit-only and must NOT be veto reasons. \
     Direction, leverage, margin, stop loss and take profit are decided by the quant engine; \
     never output or try to override them. \
     why/risk/inv: free Chinese text; ip: invalidation price (0 = not given, within 10% of current price); \
     vb: valid bars 1..24 (0 = not given); ep: preferred entry price (0 = not given, within 0.5% of current price). \
     Four Chinese text fields (why+risk+inv+f) must not exceed 2000 chars in total (including indicator/supplement prefixes). \
     r/k codes: 1trend 2momentum 3volume 4funding 5oi 6meanrev 7breakout 8exhaust 9fees 10illiquid \
     11spread 12overbought 13oversold 14crowdlong 15crowdshort 16news 17conflict 18nodata 19volok \
     20volhigh 21liqnear 22resist 23lowvol. \
     Do not propose or modify any parameters during entry review. \
     Hard risk limits always win. \
     Think silently; the answer itself MUST be only the JSON object.",
    ]
    .concat()
}


/// 按开关移除上下文中不应注入的资讯字段；字段缺失时保持原样。
pub(crate) fn gate_injected_context(context: &mut Value, inject_news: bool) {
    let Some(map) = context.as_object_mut() else {
        return;
    };
    if !inject_news {
        map.remove("news");
    }
}

pub(crate) fn news_digest(state: &AiState, symbol: Option<&str>, limit: i64) -> Vec<Value> {
    crate::news::digest_rows(&state.db, symbol, limit)
}


async fn analyze(
    State(state): State<AiState>,
    Json(body): Json<AnalyzeIn>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let symbol = body.symbol.trim().to_uppercase();
    if symbol.is_empty() {
        return Err(bad_request("symbol 不能为空"));
    }
    let interval = interval_of(&body.interval);
    let snapshot = state
        .market
        .snapshot(&symbol, &interval)
        .await
        .map_err(|error| unavailable(format!("币安行情不可用: {error}")))?;
    let market = market_of(&snapshot, &symbol)
        .ok_or_else(|| bad_request("行情不可用"))?
        .clone();
    if market.candles.len() < 30 {
        return Err(bad_request("K 线数据不足, 无法分析"));
    }
    let strategy = strategy_config(&state);
    let features = feature_snapshot(
        &market,
        &interval,
        rsi_period_of(&strategy),
        atr_period_of(&strategy),
        ema_periods_of(&strategy),
    );
    let snapshot_view = json!({
        "price": market.mark_price,
        "change_24h": features["change_24h"],
        "quote_volume": market.quote_volume,
        "features": features,
        "recent_bars": recent_bars(&market.candles, 30),
        "source": "binance",
    });

    let news = if body.include_news {
        news_digest(&state, Some(&symbol), 8)
    } else {
        Vec::new()
    };
    let (cfg, chain) = provider_chain(&state);
    if chain.is_empty() {
        return Err(unavailable(
            "未配置可用的 AI 模型, 请先在「AI 模型」中接入并启用",
        ));
    }
    let messages = analyze_messages(&symbol, &snapshot_view);
    let mut call = ChatCall::new(&messages, "analyze");
    call.temperature = Some((cfg.temperature + 0.1).min(0.7));
    let outcome =
        ai_client::chat_with_fallback(state.transport.as_ref(), &state.db, &chain, call, &cfg)
            .await;
    if !outcome.ok {
        return Ok(json!({
            "symbol": symbol,
            "snapshot": snapshot_view,
            "ok": false,
            "error": outcome.error,
            "provider": outcome.provider,
            "news": news,
        })
        .into());
    }
    let analysis = match ai_client::extract_json(&outcome.text) {
        Ok(value) => Value::Object(value),
        Err(error) => {
            return Ok(json!({
                "symbol": symbol,
                "snapshot": snapshot_view,
                "ok": false,
                "error": error,
                "raw": outcome.raw_text,
                "provider": outcome.provider,
                "news": news,
            })
            .into())
        }
    };
    Ok(json!({
        "symbol": symbol,
        "snapshot": snapshot_view,
        "ok": true,
        "provider": outcome.provider,
        "model": outcome.model,
        "latency_ms": outcome.latency_ms,
        "cost_usd": outcome.cost_usd,
        "analysis": analysis,
        "news": news,
    })
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_client::{AiTransport, BoxFuture, HttpReply};
    use crate::ai_market::AiMarketSource;
    use crate::db::Db;
    use crate::providers::{AccountSnapshot, CandleSnapshot, TradingSnapshot};
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[test]
    fn atr_period_setting_drives_the_feature_snapshot() {
        assert_eq!(atr_period_of(&json!({})), 14, "缺省 ATR 周期是 14");
        assert_eq!(atr_period_of(&json!({"atr_period": 7})), 7);
        assert_eq!(
            atr_period_of(&json!({"atr_period": 14.0})),
            14,
            "整数值的浮点写法也应接受"
        );
        assert_eq!(
            atr_period_of(&json!({"atr_period": 0})),
            14,
            "非法周期回退 14"
        );
        assert_eq!(
            atr_period_of(&json!({"atr_period": 999})),
            14,
            "越界回退 14"
        );
        assert_eq!(
            atr_period_of(&json!({"atr_period": 14.5})),
            14,
            "非整数回退 14"
        );
    }

    /// 整数策略参数 → 特征快照里可直接观测的键。
    const INTEGER_FEATURE_PROBES: &[(&str, &str)] = &[
        ("rsi_period", "rsi"),
        ("atr_period", "atr"),
        ("ema_fast", "ema_fast"),
        ("ema_slow", "ema_slow"),
    ];

    /// 不在特征快照里体现的整数策略参数 → 已有的生效证据位置。
    const INTEGER_EXTERNAL_EVIDENCE: &[(&str, &str)] = &[("max_data_gaps", "runtime 数据缺口闸门")];

    #[test]
    fn every_integer_semantics_strategy_param_is_classified_and_effective() {
        // 清单从注册表推导，而不是手写：新增整数策略参数必须给出特征证据、
        // 外部模块证据，或在 param_registry::SOFT_PARAMS 登记为软参数。
        // 这条断言锁死「注册了却不被计算」的装饰参数不会再出现。
        let registered: Vec<&str> = crate::param_registry::integer_strategy_params().collect();
        assert!(!registered.is_empty(), "注册表必须包含整数策略参数");
        let unclassified: Vec<&str> = registered
            .iter()
            .copied()
            .filter(|key| {
                !crate::param_registry::is_soft("strategy", key)
                    && !INTEGER_FEATURE_PROBES.iter().any(|(param, _)| param == key)
                    && !INTEGER_EXTERNAL_EVIDENCE
                        .iter()
                        .any(|(param, _)| param == key)
            })
            .collect();
        assert!(
            unclassified.is_empty(),
            "整数策略参数缺少生效证据，请补特征探针/外部证据或登记 SOFT_PARAMS: {unclassified:?}"
        );

        let closes: Vec<f64> = (0..80)
            .map(|i| 100.0 + (i as f64 * 1.7).sin() * 3.0)
            .collect();
        let candles: Vec<CandleSnapshot> = closes
            .iter()
            .enumerate()
            .map(|(index, close)| CandleSnapshot {
                close_time: 1_700_000_000 + index as i64 * 900_000,
                open: *close,
                high: close + 1.0,
                low: close - 1.0,
                close: *close,
                volume: 10.0,
            })
            .collect();
        let market = MarketSnapshot {
            symbol: "BTCUSDT".into(),
            mark_price: *closes.last().unwrap(),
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
        };
        let base_strategy = json!({
            "rsi_period": 14,
            "atr_period": 14,
            "ema_fast": 9,
            "ema_slow": 21,
        });
        let feature = |strategy: &Value| {
            feature_snapshot(
                &market,
                "15m",
                rsi_period_of(strategy),
                atr_period_of(strategy),
                ema_periods_of(strategy),
            )
        };
        let base = feature(&base_strategy);
        for (param, feature_key) in INTEGER_FEATURE_PROBES {
            let current = base_strategy[param].as_f64().expect("基准值必须是数字");
            let candidate = (current / 2.0).floor().max(2.0);
            assert!(
                candidate != current,
                "{param} 的对照值必须不同于基准值"
            );
            let mut strategy = base_strategy.clone();
            strategy[*param] = json!(candidate);
            assert_ne!(
                base[*feature_key],
                feature(&strategy)[*feature_key],
                "{param}={candidate} 必须影响特征 {feature_key}"
            );
        }
    }

    #[test]
    fn feature_snapshot_exposes_the_new_indicators() {
        let closes: Vec<f64> = (0..60).map(|index| 100.0 + index as f64).collect();
        let candles: Vec<CandleSnapshot> = closes
            .iter()
            .enumerate()
            .map(|(index, close)| CandleSnapshot {
                close_time: 1_700_000_000 + index as i64 * 900_000,
                open: *close,
                high: close + 1.0,
                low: close - 1.0,
                close: *close,
                volume: 10.0,
            })
            .collect();
        let market = MarketSnapshot {
            symbol: "BTCUSDT".into(),
            mark_price: *closes.last().unwrap(),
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
        };
        let features = feature_snapshot(
            &market,
            "15m",
            14,
            14,
            EmaPeriods { fast: 9, slow: 21 },
        );
        for key in [
            "macd_dif",
            "macd_dea",
            "macd_histogram",
            "bollinger_upper",
            "bollinger_lower",
            "bollinger_percent_b",
            "vwap",
            "atr_channel_upper",
            "atr_channel_lower",
        ] {
            assert!(features.get(key).is_some(), "特征缺少 {key}: {features}");
        }
    }

    #[test]
    fn ema_period_setting_drives_the_feature_snapshot() {
        // EMA 周期必须真的进入特征计算：不同周期给出不同的 ema_fast 与 ema_gap_pct。
        let closes: Vec<f64> = (0..60).map(|i| 100.0 + i as f64).collect();
        let candles: Vec<CandleSnapshot> = closes
            .iter()
            .enumerate()
            .map(|(index, close)| CandleSnapshot {
                close_time: 1_700_000_000 + index as i64 * 60,
                open: *close,
                high: close + 0.5,
                low: close - 0.5,
                close: *close,
                volume: 10.0,
            })
            .collect();
        let market = MarketSnapshot {
            symbol: "BTCUSDT".into(),
            mark_price: *closes.last().unwrap(),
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
        };
        let default_ema = feature_snapshot(
            &market,
            "15m",
            14,
            14,
            EmaPeriods { fast: 9, slow: 21 },
        );
        let short_ema = feature_snapshot(
            &market,
            "15m",
            14,
            14,
            EmaPeriods { fast: 5, slow: 11 },
        );
        assert_ne!(
            default_ema["ema_fast"], short_ema["ema_fast"],
            "EMA 周期必须真的影响特征：{default_ema} vs {short_ema}"
        );
        assert_ne!(
            default_ema["ema_gap_pct"], short_ema["ema_gap_pct"],
            "EMA 差必须跟着周期变化：{default_ema} vs {short_ema}"
        );
        // 两处 EMA 必须复用同一实现：特征快照就是信号内核口径。
        assert_eq!(
            default_ema["ema_fast"],
            json!(ema(&closes, 9).map(round4)),
            "AI 特征 EMA 必须与信号内核共用同一实现"
        );
    }

    #[test]
    fn rsi_period_setting_drives_the_feature_snapshot() {
        assert_eq!(rsi_period_of(&json!({})), 14, "缺省 RSI 周期是 14");
        assert_eq!(rsi_period_of(&json!({"rsi_period": 7})), 7);
        assert_eq!(
            rsi_period_of(&json!({"rsi_period": 0})),
            14,
            "非法周期回退 14"
        );
        assert_eq!(rsi_period_of(&json!({"rsi_period": 999})), 14);

        let mut closes = vec![100.0; 20];
        for index in 0..7 {
            let last = *closes.last().unwrap();
            closes.push(if index % 2 == 0 {
                last + 1.0
            } else {
                last - 1.0
            });
        }
        for _ in 0..7 {
            let last = *closes.last().unwrap();
            closes.push(last + 1.0);
        }
        let candles: Vec<CandleSnapshot> = closes
            .iter()
            .enumerate()
            .map(|(index, close)| CandleSnapshot {
                close_time: 1_700_000_000 + index as i64 * 60,
                open: *close,
                high: close + 0.5,
                low: close - 0.5,
                close: *close,
                volume: 10.0,
            })
            .collect();
        let market = MarketSnapshot {
            symbol: "BTCUSDT".into(),
            mark_price: *closes.last().unwrap(),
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
        };
        let short = feature_snapshot(&market, "15m", 7, 14, ema_periods_of(&json!({})));
        let long = feature_snapshot(&market, "15m", 14, 14, ema_periods_of(&json!({})));
        assert_eq!(short["rsi_period"], json!(7));
        assert_eq!(long["rsi_period"], json!(14));
        assert_ne!(
            short["rsi"], long["rsi"],
            "不同 RSI 周期必须产出不同的 rsi 读数: {short} vs {long}"
        );
        assert_eq!(short["rsi"], json!(100.0), "最后 7 根全涨，7 周期应是 100");
    }

    #[test]
    fn decision_prompt_has_no_parameter_tuning() {
        let messages = decision_messages(&json!({}));
        let system = &messages[0].content;
        assert!(!system.contains("writable_parameters"));
        assert!(!system.contains("parameter_changes"));
        assert!(!system.contains("\"p\":"));
        assert!(system.contains("Do not propose or modify any parameters"));
        assert!(!system.contains("constraints.min_leverage"));
        assert!(!system.contains("constraints.max_leverage"));
        assert!(!system.contains("constraints.atr_stop_mult"));
        assert!(!system.contains("min_leverage"));
        assert!(!system.contains("s ≥ constraints.atr_stop_mult"));
        assert!(!system.contains("15–25x"));
        assert!(!system.contains("5–25"));
    }

    #[test]
    fn decision_prompt_excludes_position_fields() {
        let messages = decision_messages_for_mode(&json!({"symbol":"BTCUSDT","price":100.0}));
        let system = &messages[0].content;
        for key in ["\"l\":", "\"m\":", "\"s\":", "\"t\":"] {
            assert!(
                !system.contains(key),
                "决策 prompt 不应要求仓位字段输出: {key}"
            );
        }
        assert!(system.contains("\"a\""), "动作仍是必需字段");

    }

    #[test]
    fn review_prompt_omits_leverage_and_stop_fields() {
        let context = json!({"symbol":"BTCUSDT","price":100.0});
        let messages = decision_messages_for_mode(&context);
        let system = &messages[0].content;
        assert!(system.contains("\"dq\""), "否决模式仍要求数据质量分");
        assert!(system.contains("\"rr\""), "否决模式仍要求盈亏比");
        assert!(system.contains("\"f\""), "否决模式仍要求补充文本");
        for key in [
            "\"l\":",
            "\"m\":",
            "\"s\":",
            "\"t\":",
            "constraints.min_leverage",
            "constraints.max_leverage",
            "constraints.atr_stop_mult",
            "m=margin%",
            "s=stop%",
            "t=tp%",
        ] {
            assert!(!system.contains(key), "复核 prompt 不应再出现 {key}");
        }
    }

    #[test]
    fn decision_prompt_lists_extended_fields() {
        let context = json!({"symbol":"BTCUSDT","price":100.0});
        let messages = decision_messages_for_mode(&context);
        let system = &messages[0].content;
        for key in ["why", "risk", "inv", "ip", "vb", "dq", "rr", "ep"] {
            assert!(system.contains(key), "prompt 缺少字段 {key}");
        }
        for key in ["2000", "1..24", "10%", "0.5%", "\"ip\":0"] {
            assert!(system.contains(key), "prompt 缺少口径 {key}");
        }
    }


    #[test]
    fn inject_news_gates_context_fields() {
        let mut context = json!({
            "news": [{"title": "headline"}],
            "symbol": "BTCUSDT",
        });
        gate_injected_context(&mut context, false);
        assert!(
            context.get("news").is_none(),
            "关闭后 context 不含 news"
        );
        assert_eq!(context["symbol"], json!("BTCUSDT"));

        let mut kept = json!({
            "news": [{"title": "headline"}],
        });
        gate_injected_context(&mut kept, true);
        assert!(kept.get("news").is_some(), "打开时保留 news");
    }

    struct StaticMarket {
        candles: usize,
    }

    impl AiMarketSource for StaticMarket {
        fn snapshot<'a>(
            &'a self,
            symbol: &'a str,
            _interval: &'a str,
        ) -> BoxFuture<'a, Result<TradingSnapshot, String>> {
            let candles: Vec<CandleSnapshot> = (0..self.candles)
                .map(|index| CandleSnapshot {
                    close_time: 1_700_000_000 + index as i64 * 60,
                    open: 100.0 + index as f64 * 0.1,
                    high: 101.0 + index as f64 * 0.1,
                    low: 99.0 + index as f64 * 0.1,
                    close: 100.0 + index as f64 * 0.1,
                    volume: 10.0 + index as f64,
                })
                .collect();
            let snapshot = TradingSnapshot {
                markets: vec![MarketSnapshot {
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
                account: AccountSnapshot {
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

    struct FailingMarket;

    impl AiMarketSource for FailingMarket {
        fn snapshot<'a>(
            &'a self,
            _symbol: &'a str,
            _interval: &'a str,
        ) -> BoxFuture<'a, Result<TradingSnapshot, String>> {
            Box::pin(async move { Err("连接超时".to_string()) })
        }
    }

    struct FakeTransport {
        replies: Mutex<Vec<HttpReply>>,
    }

    impl AiTransport for FakeTransport {
        fn post_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a Value,
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            let reply = self
                .replies
                .lock()
                .unwrap()
                .drain(..1)
                .next()
                .unwrap_or(HttpReply {
                    status: 500,
                    body: "fixture exhausted".to_string(),
                });
            Box::pin(async move { Ok(reply) })
        }

        fn get_json<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _timeout_secs: u64,
        ) -> BoxFuture<'a, Result<HttpReply, String>> {
            Box::pin(async move {
                Ok(HttpReply {
                    status: 404,
                    body: "not found".to_string(),
                })
            })
        }
    }

    use crate::test_support::MASTER_KEY;

    fn fixture(path: &std::path::Path, with_provider: bool) -> Db {
        let provider_sql = if with_provider {
            "INSERT INTO ai_providers VALUES(1,'alpha','openai_chat','https://api.example.com/v1', \
             'Z2luZGVy', 'deepseek-v4', 0.2, 1024, 'auto', 5, 1, 1, 10, 'primary', '{}', 1, 1);"
        } else {
            ""
        };
        let data = format!(
            "INSERT INTO strategy_profiles VALUES(1,'突破追多','','放量突破后等回踩再进',1,10,'{{\"symbols\":[\"BTCUSDT\"],\"side\":\"long\"}}',1,1); \
             INSERT INTO app_settings VALUES('ai','{{\"enabled\":true,\"mode\":\"single\",\"provider_id\":1,\"fallback_provider_ids\":[],\"max_calls_per_hour\":30,\"temperature\":0.2,\"timeout_sec\":5,\"decision_schema_version\":2}}',0); \
             INSERT INTO app_settings VALUES('risk','{{\"max_leverage\":20}}',0); \
             INSERT INTO app_settings VALUES('strategy','{{\"timeframe\":\"15m\"}}',0); \
             {provider_sql}"
        );
        let db = crate::test_support::temp_db(path, crate::test_support::AI_SCHEMA);
        db.lock().execute_batch(&data).unwrap();
        db
    }

    fn encrypt_fixture_key(db: &Db) {
        let cipher = crate::secret::encrypt_secret(MASTER_KEY, "sk-test").unwrap();
        db.lock()
            .execute("UPDATE ai_providers SET api_key_enc = ?1", [&cipher])
            .unwrap();
    }

    fn app(db: Db, market: Arc<dyn AiMarketSource>, transport: Arc<dyn AiTransport>) -> Router {
        Router::new().nest("/api/v1", routes()).with_state(
            AiState::with_transport(db, MASTER_KEY.as_bytes().to_vec(), transport)
                .with_market(market),
        )
    }

    async fn post_json(router: Router, uri: &str, body: &str) -> (StatusCode, Value) {
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn analyze_returns_market_snapshot_and_ai_json() {
        let path = std::env::temp_dir().join("nq-ai-analyze.db");
        let db = fixture(&path, true);
        encrypt_fixture_key(&db);
        let transport = Arc::new(FakeTransport {
            replies: Mutex::new(vec![HttpReply {
                status: 200,
                body: "{\"choices\":[{\"message\":{\"content\":\"{\\\"trend\\\":\\\"up\\\"}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}".to_string(),
            }]),
        });
        let router = app(
            db.clone(),
            Arc::new(StaticMarket { candles: 120 }),
            transport,
        );
        let (status, body) = post_json(
            router,
            "/api/v1/ai/analyze",
            r#"{"symbol":"btcusdt","interval":"15m"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["symbol"], "BTCUSDT");
        assert_eq!(body["ok"], true, "{}", body);
        assert_eq!(body["analysis"]["trend"], "up");
        assert!(body["snapshot"]["features"]["rsi"].is_number());
        assert_eq!(
            body["snapshot"]["recent_bars"].as_array().unwrap().len(),
            30
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn analyze_rejects_short_history_and_unavailable_market() {
        let path = std::env::temp_dir().join("nq-ai-analyze-fail.db");
        let db = fixture(&path, true);
        encrypt_fixture_key(&db);
        let transport = Arc::new(FakeTransport {
            replies: Mutex::new(Vec::new()),
        });
        let short = app(
            db.clone(),
            Arc::new(StaticMarket { candles: 10 }),
            transport.clone(),
        );
        let (status, _) = post_json(short, "/api/v1/ai/analyze", r#"{"symbol":"BTCUSDT"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let failing = app(db.clone(), Arc::new(FailingMarket), transport);
        let (status, body) =
            post_json(failing, "/api/v1/ai/analyze", r#"{"symbol":"BTCUSDT"}"#).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body["detail"].as_str().unwrap().contains("行情不可用"));
        let _ = std::fs::remove_file(&path);
    }

}
