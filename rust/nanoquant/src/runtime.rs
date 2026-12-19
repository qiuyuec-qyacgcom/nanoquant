use crate::db::Db;
use crate::providers::SnapshotProvider;
use futures_util::FutureExt;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{watch, Notify};
use tokio::time::{sleep, Duration};

const MIN_INTERVAL_SEC: i64 = 15;
const MAX_INTERVAL_SEC: i64 = 3600;

/// LIMIT 开仓挂单的最短超时。周期更长时按 `cycle_interval_sec * 2` 放宽。
const LIMIT_ORDER_TIMEOUT_SEC: i64 = 120;

/// AI 建议入场价与现价的最大偏离。数值与 `ai_client::EP_TOLERANCE` 保持一致（当前各自维护）：
/// 解析层先按该容差剔除一次，执行层再用同一口径复核，避免跨层漂移。
const PREFERRED_ENTRY_TOLERANCE: f64 = 0.005;

/// 引擎判活阈值（秒）。
///
/// 必须跟着扫描周期走：周期 10 分钟时，两轮之间天然有近 10 分钟没有新的扫描心跳，
/// 阈值写死 180 秒的话，面板每 10 分钟有 7 分钟在喊「引擎未运行」——那是假的。
/// 取两倍周期再加一分钟余量：慢一轮不算死，连续两轮没有心跳才算。
pub(crate) fn liveness_threshold_sec(interval_sec: u64) -> i64 {
    const MIN_THRESHOLD_SEC: i64 = 180;
    (interval_sec as i64 * 2 + 60).max(MIN_THRESHOLD_SEC)
}

/// AI 复核是否必须通过：只有 gate 模式才把复核结论作为开仓前置条件。
/// shadow 模式照常调用并记录，但结论不执行；off 模式完全不调用。
fn ai_review_required(cfg: &crate::ai_client::AiConfig) -> bool {
    cfg.enabled && cfg.review_mode == "gate"
}

/// Instant 到现在的毫秒数（f64，用于七段延迟样本）。
fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// 反向开仓的止盈止损镜像：以标记价为轴翻转价格，
/// 保证反向后止损仍在亏损侧、止盈仍在盈利侧。
fn reverse_entry_terms(
    side: &str,
    mark: f64,
    stop_price: f64,
    take_profit: f64,
) -> (String, f64, f64) {
    let reverse = match side {
        "long" => "short",
        "short" => "long",
        _ => return (side.to_string(), stop_price, take_profit),
    };
    let mirror = |price: f64| {
        if price.is_finite() && price > 0.0 && mark.is_finite() && mark > 0.0 {
            (2.0 * mark - price).max(0.0)
        } else {
            0.0
        }
    };
    (reverse.to_string(), mirror(stop_price), mirror(take_profit))
}

fn reverse_entry_enabled(tx: &rusqlite::Transaction<'_>) -> Result<bool, String> {
    let value: Option<String> = tx
        .query_row(
            "SELECT value FROM engine_state WHERE key='reverse_entry'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(value.as_deref() == Some("true"))
}

/// 当前扫描周期（秒）。读不到配置就用最小值。
pub(crate) fn cycle_interval_sec(conn: &rusqlite::Connection) -> u64 {
    conn.query_row(
        "SELECT value FROM app_settings WHERE key='engine'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .and_then(|value| value.get("cycle_interval_sec").and_then(Value::as_i64))
    .unwrap_or(MIN_INTERVAL_SEC)
    .clamp(MIN_INTERVAL_SEC, MAX_INTERVAL_SEC) as u64
}

/// LIMIT 开仓挂单的超时秒数。
/// 最短 120 秒；周期拉长到 1 分钟以上时按两轮周期放宽，避免刚挂上就被撤掉。
fn limit_order_timeout_sec(conn: &rusqlite::Connection) -> i64 {
    LIMIT_ORDER_TIMEOUT_SEC.max(cycle_interval_sec(conn) as i64 * 2)
}

/// panic 载荷里能取到字符串就取，取不到给个兜底文案。
fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "未知 panic".to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RuntimeConfig {
    pub(crate) enabled: bool,
    pub(crate) interval_sec: u64,
}

/// 实盘开仓的下单方式。平仓与保护单始终是市价，避免挂不出去。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveOrderType {
    Market,
    LimitPostOnly,
}

impl LiveOrderType {
    fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("limit_post_only") => Self::LimitPostOnly,
            _ => Self::Market,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Market => "MARKET",
            Self::LimitPostOnly => "LIMIT",
        }
    }

    fn is_post_only(self) -> bool {
        self == Self::LimitPostOnly
    }
}

/// 实盘准备发送的一笔管仓单。网络请求必须在数据库事务之外发。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LivePlan {
    pub(crate) symbol: String,
    pub(crate) position_side: String,
    /// 交易所方向：平多 SELL，平空 BUY。
    pub(crate) side: String,
    pub(crate) qty: f64,
    pub(crate) purpose: String,
    pub(crate) mark_price: f64,
    /// 开仓下单方式；平仓计划固定为市价。
    pub(crate) order_type: LiveOrderType,
    /// 限价开仓的委托价（未按 tick 格式化，发单前统一格式化）。
    pub(crate) price: Option<f64>,
    entry: Option<EntryTerms>,
    /// 开仓决策时的注入 ID，随成交回执写入持仓 features。
    features: Option<String>,
    /// 决策 ID：同一次开仓信号在订单、持仓、成交三张表里共用同一个值。
    /// 平仓/保护单没有自己的决策，保持 None。
    decision_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct EntryTerms {
    leverage: f64,
    stop: f64,
    take_profit: f64,
    score: f64,
    /// AI 给出的失效价（ip）；落库后供持仓失效平仓使用。
    /// 旧版 entry_terms 快照不含该键，反序列化时缺省为 None，避免升级后 pending 结算报错。
    #[serde(default)]
    invalidation_price: Option<f64>,
}

struct OpenLegRow {
    id: i64,
    symbol: String,
    side: String,
    qty: f64,
    entry: f64,
    sl: f64,
    tp: f64,
    leverage: f64,
    features: String,
}

fn open_leg_rows(
    tx: &rusqlite::Transaction<'_>,
    mode: &str,
) -> Result<Vec<OpenLegRow>, String> {
    let mut stmt = tx
        .prepare(
            "SELECT id,symbol,side,COALESCE(qty,0),COALESCE(entry_price,0),\
             COALESCE(sl_price,0),COALESCE(tp_price,0),COALESCE(leverage,1),\
             COALESCE(features,'') \
             FROM positions WHERE mode=?1 AND status='open' AND qty>0 \
             ORDER BY opened_at,id",
        )
        .map_err(|error| error.to_string())?;
    let mapped = stmt
        .query_map([mode], |row| {
            Ok(OpenLegRow {
                id: row.get(0)?,
                symbol: row.get(1)?,
                side: row.get(2)?,
                qty: row.get(3)?,
                entry: row.get(4)?,
                sl: row.get(5)?,
                tp: row.get(6)?,
                leverage: row.get(7)?,
                features: row.get(8)?,
            })
        })
        .map_err(|error| error.to_string())?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// 快照里某个 symbol 的标记价；缺失或非法返回 None。
fn mark_price_of(snapshot: &crate::providers::TradingSnapshot, symbol: &str) -> Option<f64> {
    let market = snapshot.markets.iter().find(|market| market.symbol == symbol)?;
    let mark = market.mark_price;
    (mark.is_finite() && mark > 0.0).then_some(mark)
}

/// 当前权益与权益峰值；快照缺失时按 0 处理。
fn equity_and_peak(conn: &rusqlite::Connection, mode: &str) -> (f64, f64) {
    let equity: f64 = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [format!("snapshot.{mode}")],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value["account"]["equity"].as_f64())
        .unwrap_or(0.0);
    let peak: f64 = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key='equity_peak'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(0.0);
    (equity, peak)
}

/// 主仓是否仍然持有；用于识别需要平掉的孤儿对冲腿。
fn parent_open(tx: &rusqlite::Transaction<'_>, parent_id: i64) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM positions WHERE id=?1 AND status='open')",
        [parent_id],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// 对冲腿的实盘下单计划：数量先按交易所规则取整，再带上子腿自身的 TP/SL。
fn hedge_live_plan(
    row: &OpenLegRow,
    hedge: &crate::rescue::HedgeProposal,
    purpose: &str,
    mark: f64,
    filter: &crate::live::SymbolFilter,
) -> Option<LivePlan> {
    let qty = crate::live::admit_qty(hedge.qty, mark, filter, 1.05).ok()?;
    Some(LivePlan {
        symbol: row.symbol.clone(),
        position_side: hedge.side.to_string(),
        side: if hedge.side == "long" {
            "BUY".to_string()
        } else {
            "SELL".to_string()
        },
        qty,
        purpose: purpose.to_string(),
        mark_price: mark,
        order_type: LiveOrderType::Market,
        price: None,
        entry: Some(EntryTerms {
            leverage: row.leverage.max(1.0),
            stop: hedge.sl,
            take_profit: hedge.tp,
            score: 0.0,
            invalidation_price: None,
        }),
        features: Some(crate::rescue::leg_features("hedge", row.id)),
        decision_id: None,
    })
}

fn load_hedge_counts(
    tx: &rusqlite::Transaction<'_>,
    mode: &str,
) -> Result<std::collections::HashMap<i64, usize>, String> {
    let mut counts = std::collections::HashMap::new();
    let mut stmt = tx
        .prepare("SELECT COALESCE(features,'') FROM positions WHERE mode=?1")
        .map_err(|error| error.to_string())?;
    let mapped = stmt
        .query_map([mode], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    for features in mapped {
        let features = features.map_err(|error| error.to_string())?;
        if crate::rescue::leg_type(&features) == "hedge" {
            if let Some(parent) = crate::rescue::parent_id(&features) {
                *counts.entry(parent).or_default() += 1;
            }
        }
    }
    Ok(counts)
}

const MODEL_NAME: &str = "nq-qxqy";

/// 本轮模型输出快照：写入 engine_state 供同一轮同步的 collect_entries 读取。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ModelSignalState {
    as_of: i64,
    model_version: String,
    available: bool,
    reason: String,
    signals: Vec<nanoquant_model_sdk::Signal>,
}

fn model_unavailable(reason: impl Into<String>) -> ModelSignalState {
    ModelSignalState {
        as_of: crate::now_millis(),
        model_version: String::new(),
        available: false,
        reason: reason.into(),
        signals: Vec::new(),
    }
}

/// 模型轨迹的数值映射（`factor_scores`）。
fn model_score_map(signal: &nanoquant_model_sdk::Signal) -> std::collections::BTreeMap<String, f64> {
    signal
        .factor_scores
        .iter()
        .map(|(name, value)| (name.clone(), *value))
        .collect()
}

/// 把模型轨迹展平成数值特征键：供败率特征库按 `feature_key` 取值。
///
/// 这些值都在入场时可得且已归一化（`[-1,1]`）。只取思考层、序列概率与注意力最高的
/// 5 条证据，避免候选特征维度爆炸。
fn model_feature_keys(signal: &nanoquant_model_sdk::Signal) -> Vec<(String, f64)> {
    let map = model_score_map(signal);
    let mut out: Vec<(String, f64)> = Vec::new();
    for (name, value) in &map {
        if name.starts_with("think.") || name.starts_with("seq.") {
            out.push((format!("model_{}", name.replace('.', "_")), *value));
        }
    }
    let mut evidence: Vec<(String, f64, f64)> = map
        .iter()
        .filter(|(name, _)| name.starts_with("ev."))
        .map(|(name, score)| {
            let key = name.trim_start_matches("ev.").to_string();
            let attention = map.get(&format!("att.{key}")).copied().unwrap_or(0.0);
            (key, *score, attention)
        })
        .collect();
    evidence.sort_by(|left, right| right.2.total_cmp(&left.2));
    for (key, score, attention) in evidence.into_iter().take(5) {
        let safe = key.replace(['.', '-'], "_");
        out.push((format!("model_ev_{safe}"), score));
        out.push((format!("model_att_{safe}"), attention));
    }
    out
}

/// 注入 AI 复核的模型信号摘要：只读参考，AI 不得据此修改方向与交易参数。
///
/// 数值一律用扁平稳定键（`model_*`），与 `build_facts` 的可引用键名逐字一致，
/// AI 引用这些数字时才能通过事实校验。
fn model_signal_summary(signal: &nanoquant_model_sdk::Signal) -> Value {
    let map = model_score_map(signal);
    let number = |key: &str| map.get(key).copied();
    let mut evidence: Vec<Value> = map
        .iter()
        .filter(|(name, _)| name.starts_with("ev."))
        .map(|(name, score)| {
            let key = name.trim_start_matches("ev.");
            json!({
                "name": key,
                "score": score,
                "attention": map.get(&format!("att.{key}")).copied().unwrap_or(0.0),
            })
        })
        .collect();
    evidence.sort_by(|left, right| {
        right["attention"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&left["attention"].as_f64().unwrap_or(0.0))
    });
    evidence.truncate(5);
    let mut out = serde_json::Map::new();
    out.insert("model_action".into(), json!(signal.action.as_str()));
    out.insert("model_score".into(), json!(signal.score));
    out.insert("model_direction_strength".into(), json!(signal.direction_strength));
    out.insert(
        "model_expected_edge_bps".into(),
        json!(signal.expected_edge_bps),
    );
    out.insert("model_horizon_bars".into(), json!(signal.horizon_bars));
    for (key, fact) in [
        ("seq.p_up", "model_p_up"),
        ("seq.p_down", "model_p_down"),
        ("seq.p_flat", "model_p_flat"),
        ("seq.p_dir", "model_p_dir"),
        ("think.consensus", "model_think_consensus"),
        ("think.dispersion", "model_think_dispersion"),
        ("think.mass", "model_think_mass"),
        ("think.timing", "model_think_timing"),
        ("think.reward_risk_norm", "model_think_reward_risk_norm"),
    ] {
        if let Some(value) = number(key) {
            out.insert(fact.into(), json!(value));
        }
    }
    if let Some(plan) = signal.plan_band {
        // 计划只有区间：距离以 ATR 倍数表达，时间以 bar 区间表达，不含任何具体价格。
        out.insert("model_plan_target_atr_low".into(), json!(plan.target_atr_band[0]));
        out.insert("model_plan_target_atr_high".into(), json!(plan.target_atr_band[1]));
        out.insert(
            "model_plan_entry_offset_atr_low".into(),
            json!(plan.entry_offset_atr_band[0]),
        );
        out.insert(
            "model_plan_entry_offset_atr_high".into(),
            json!(plan.entry_offset_atr_band[1]),
        );
        out.insert("model_plan_stop_atr_low".into(), json!(plan.stop_atr_band[0]));
        out.insert("model_plan_stop_atr_high".into(), json!(plan.stop_atr_band[1]));
        out.insert(
            "model_plan_hold_bars_low".into(),
            json!(plan.expected_hold_bars_band[0]),
        );
        out.insert(
            "model_plan_hold_bars_high".into(),
            json!(plan.expected_hold_bars_band[1]),
        );
        out.insert(
            "model_plan_reward_risk_low".into(),
            json!(plan.reward_risk_band[0]),
        );
        out.insert(
            "model_plan_reward_risk_high".into(),
            json!(plan.reward_risk_band[1]),
        );
        out.insert("model_plan_timing_score".into(), json!(plan.timing_score));
    }
    out.insert("evidence_top".into(), Value::Array(evidence));
    out.insert(
        "note".into(),
        json!("模型输出仅作参考且为区间估计：距离以 ATR 倍数、时间以 bar 区间表达；方向、杠杆、止损止盈与保证金由量化与风控决定，AI 不得修改"),
    );
    Value::Object(out)
}

/// 主周期 K 线对齐：模型帧与主进程快照取「最后一根收盘更晚」的一份，避免同一轮两套 K 线。
///
/// 只在快照不短于已拉取序列时才替换，避免把模型的序列窗口截短。
fn prefer_freshest_candles(
    fetched: std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>>,
    markets: &[crate::providers::MarketSnapshot],
) -> std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>> {
    let mut out = fetched;
    for market in markets {
        let Some(snapshot_last) = market.candles.last().map(|candle| candle.close_time) else {
            continue;
        };
        let fetched_len = out.get(&market.symbol).map(|bars| bars.len()).unwrap_or(0);
        let fetched_last = out
            .get(&market.symbol)
            .and_then(|bars| bars.last())
            .map(|candle| candle.close_time)
            .unwrap_or(0);
        if snapshot_last > fetched_last && market.candles.len() >= fetched_len {
            out.insert(market.symbol.clone(), market.candles.clone());
        }
    }
    out
}

fn verify_model_weights(path: &std::path::Path, expected: &str) -> Result<(), String> {
    use sha2::Digest;
    let bytes =
        std::fs::read(path).map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    let actual = hex::encode(sha2::Sha256::digest(&bytes));
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!("SHA256 不匹配：期望 {expected}，实际 {actual}"))
    }
}

struct EntryDraft {
    symbol: String,
    side: String,
    quant_side: Option<String>,
    quant_score: Option<f64>,
    preview_side: Option<String>,
    preview_score: Option<f64>,
    quant_passed: bool,
    /// 本地规则按 ATR 与评分算出的杠杆，仍受全局上下限约束。
    leverage: f64,
    /// 量化保证金比例中枢。
    margin_pct: f64,
    stop_price: f64,
    take_profit: f64,
    /// 区间质量与策略类型：随 signal/position/trade 一起落库。
    regime: String,
    sub_regime: String,
    strategy_type: String,
    regime_metrics: Value,
    score: f64,
    mark_price: f64,
    filter: crate::live::SymbolFilter,
    features_text: String,

    client_id: String,
    /// 确定性决策 ID：mode + symbol + 信号 bar 的 close_time + 方向，
    /// 同一根 K 线重复扫描不会生成第二个 ID。
    decision_id: String,
    /// 败率共同点硬门禁的命中记录。
    gate_hits: Value,
    /// AI 给出的最终方向；审计行自动带上。
    ai_side: String,
    /// 本轮主进程 K 线的收盘时间；AI 复核据此校验自己的行情快照没有落后。
    close_time: i64,
    /// 模型信号摘要（方向、评分、轨迹、计划）：注入 AI 复核上下文，只读参考。
    model_signal: Option<Value>,
}

impl EntryDraft {
    fn signal_side(&self) -> Option<&str> {
        self.quant_side.as_deref().or(self.preview_side.as_deref())
    }

    fn signal_score(&self) -> f64 {
        self.quant_score
            .or(self.preview_score)
            .unwrap_or(self.score)
    }

    /// 候选的全部数值特征：库条目按 feature_key 自行取值，代码不预设判据字段。
    /// 与归因/回测同口径展开 journal_snapshot（模型分等字段在内层）。
    fn loss_values(&self) -> std::collections::BTreeMap<String, f64> {
        serde_json::from_str::<Value>(&self.features_text)
            .map(|value| crate::loss_signature::parse_entry_features(&value))
            .unwrap_or_default()
    }

    fn proposal(&self) -> crate::review::EntryProposal {
        crate::review::EntryProposal {
            symbol: self.symbol.clone(),
            side: self.side.clone(),
            quant_side: self.quant_side.clone(),
            quant_score: self.quant_score,
            leverage: self.leverage,
            margin_pct: self.margin_pct,
            stop_price: self.stop_price,
            take_profit: self.take_profit,
            mark_price: self.mark_price,
            loss_values: self.loss_values(),
            strategy_type: self.strategy_type.clone(),
            regime: self.regime.clone(),
            sub_regime: self.sub_regime.clone(),
            range_low: self.regime_metrics["range_low"]
                .as_f64()
                .or_else(|| self.regime_metrics["range_low_24h"].as_f64())
                .unwrap_or(0.0),
            range_high: self.regime_metrics["range_high"]
                .as_f64()
                .or_else(|| self.regime_metrics["range_high_24h"].as_f64())
                .unwrap_or(0.0),
            range_pos: self.regime_metrics["range_pos_24h"].as_f64().unwrap_or(0.5),
            breakout_risk: self.regime_metrics["breakout_risk"]
                .as_bool()
                .unwrap_or(false),
            lower_distance: self.regime_metrics["lower_distance"]
                .as_f64()
                .unwrap_or(0.0),
            upper_distance: self.regime_metrics["upper_distance"]
                .as_f64()
                .unwrap_or(0.0),
            close_time: self.close_time,
            model_signal: self.model_signal.clone(),
        }
    }

    /// 拼一条信号审计记录。评分、方向、特征、AI 结论、拒绝原因一次带齐，
    /// 前端的「信号审计」页直接读这张表回答「为什么没开仓」。
    /// `ai_meta` 为复核成功的结果，携带 AI 自评字段；初筛或复核失败传 `None`。
    fn audit_row(
        &self,
        decision: &str,
        direction: &str,
        reject_reason: &str,
        ai_action: &str,

        ai_reason: &str,
        ai_meta: Option<&crate::review::AiMeta>,
    ) -> crate::signal_audit::AuditSignal {
        let mut features: Value =
            serde_json::from_str(&self.features_text).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(object) = features.as_object_mut() {
            object.insert(
                "quant_side".to_string(),
                self.quant_side
                    .clone()
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
            object.insert(
                "quant_score".to_string(),
                self.quant_score.map(Value::from).unwrap_or(Value::Null),
            );
            object.insert("mark_price".to_string(), json!(self.mark_price));
        }
        let mut row = crate::signal_audit::AuditSignal::new(&self.symbol)
            .with_direction(direction)
            .with_score(self.signal_score())
            .with_features(features)
            .with_ai(ai_action, ai_reason)
            .with_decision(decision)
            .with_reject_reason(reject_reason);
        row.regime = self.regime.clone();
        row.sub_regime = self.sub_regime.clone();
        row.strategy_type = self.strategy_type.clone();
        row.regime_metrics = self.regime_metrics.clone();
        row.gate_hits = self.gate_hits.clone();
        row.ai_side = self.ai_side.clone();
        // 复核成功时把 AI 扩展字段一并落库；初筛或复核失败时保持为空。
        if let Some(meta) = ai_meta {
            row.data_quality = meta.data_quality;
            row.rr_target = meta.rr_target;
            row.valid_bars = meta.valid_bars;
            row.invalidation_price = meta.invalidation_price;
            row.entry_price = meta.entry_price;
            row.invalidation_text = meta.invalidation_text.clone();
            row.risk_text = meta.risk_text.clone();
            row.scale = meta.scale;
            row.provider_ms = meta.latency.provider_ms;
            row.queue_ms = meta.latency.queue_ms();
            row.wall_ms = meta.latency.wall_ms;
            row.prompt_profile = meta.prompt_profile.clone();
            row.provider = meta.provider.clone();
            row.model = meta.model.clone();
        }
        if !self.quant_passed
            && self.preview_side.as_deref() == Some(direction)
            && decision == "rejected"
        {
            row.with_stage("evaluate")
        } else {
            row
        }
    }
}

struct ReviewedDraft {
    draft: EntryDraft,
    result: Result<crate::review::ReviewedEntry, crate::review::ReviewError>,
}

/// 计算败率共同点所需的 K 线特征：近 12 根同向占比、量能冲击、追价距离。
fn loss_signature_candle_metrics(
    candles: &[crate::providers::CandleSnapshot],
    side: &str,
    price: f64,
) -> (f64, f64, f64) {
    let trend_consistency = if candles.len() >= 13 && matches!(side, "long" | "short") {
        let start = candles.len() - 13;
        let mut same = 0usize;
        let mut total = 0usize;
        for pair in candles[start..].windows(2) {
            let up = pair[1].close >= pair[0].close;
            if up == (side == "long") {
                same += 1;
            }
            total += 1;
        }
        if total == 0 {
            0.0
        } else {
            same as f64 / total as f64
        }
    } else {
        0.0
    };
    let volume_impact = if candles.len() >= 21 {
        let last = candles.last().map(|candle| candle.volume).unwrap_or(0.0);
        let mut volumes: Vec<f64> = candles[candles.len() - 21..candles.len() - 1]
            .iter()
            .map(|candle| candle.volume)
            .filter(|volume| volume.is_finite() && *volume > 0.0)
            .collect();
        volumes.sort_by(|left, right| left.total_cmp(right));
        let median = match volumes.len() {
            0 => 0.0,
            len if len % 2 == 1 => volumes[len / 2],
            len => (volumes[len / 2 - 1] + volumes[len / 2]) / 2.0,
        };
        if median > 0.0 && last.is_finite() {
            (last / median).max(0.0)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let chase_distance_pct = if price > 0.0 && candles.len() >= 2 {
        let raw_bar_ms = (candles.last().map(|candle| candle.close_time).unwrap_or(0)
            - candles.first().map(|candle| candle.close_time).unwrap_or(0))
            / (candles.len() as i64 - 1);
        // 兼容秒/毫秒两种 close_time 精度。
        let bar_ms = if raw_bar_ms > 0 && raw_bar_ms < 100_000 {
            raw_bar_ms * 1000
        } else {
            raw_bar_ms
        };
        let lookback = if bar_ms > 0 {
            ((24 * 3600 * 1000) / bar_ms).clamp(1, candles.len() as i64) as usize
        } else {
            candles.len().min(1)
        };
        let recent = &candles[candles.len() - lookback..];
        let high = recent
            .iter()
            .map(|candle| candle.high)
            .filter(|value| value.is_finite())
            .fold(f64::MIN, f64::max);
        let low = recent
            .iter()
            .map(|candle| candle.low)
            .filter(|value| value.is_finite())
            .fold(f64::MAX, f64::min);
        // 与取证口径一致：离 24h 不利端的距离。越接近不利端，追价风险越高。
        let distance = match side {
            "long" if high > 0.0 => (high - price) / high * 100.0,
            "short" if low > 0.0 => (price - low) / low * 100.0,
            _ => 0.0,
        };
        if distance.is_finite() {
            distance.clamp(0.0, 100.0)
        } else {
            0.0
        }
    } else {
        0.0
    };
    (trend_consistency, volume_impact, chase_distance_pct)
}

/// 中间区复核结果的跨轮缓存项：结论与写入时刻。
pub(crate) struct ReviewCache {
    decision: crate::review::ReviewDecision,
    ts: i64,
}

pub(crate) type ReviewCacheMap =
    Arc<std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>>;

/// 手动平仓后清掉该标的的复核缓存，避免旧结论被下一轮复用。
fn clear_review_cache_symbol(cache: &ReviewCacheMap, symbol: &str) {
    if let Ok(mut map) = cache.lock() {
        let target = symbol.to_ascii_uppercase();
        map.retain(|key, _| {
            key.split(':')
                .nth(1)
                .map(|value| value.to_ascii_uppercase())
                .as_deref()
                != Some(target.as_str())
        });
    }
}

/// 中间区复核的缓存代理：TTL 内复用同一 symbol/方向/评分桶的 AI 结论，
/// 未命中时才调用真实复核器，且只缓存成功结论（失败按 fail-closed 拒绝）。
struct CachedReviewer<'a> {
    inner: &'a dyn crate::review::AiReviewer,
    cache: &'a std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>,
    key: String,
    ttl_sec: i64,
    now: i64,
}

impl CachedReviewer<'_> {
    /// TTL 内命中的结论；并发调度用它把命中项留在主线程，不占用工作线程。
    fn cached_decision(&self) -> Option<crate::review::ReviewDecision> {
        if self.ttl_sec <= 0 {
            return None;
        }
        let mut cache = self.cache.lock().ok()?;
        match cache.get(&self.key) {
            Some(hit) if self.now - hit.ts <= self.ttl_sec => Some(hit.decision.clone()),
            Some(_) => {
                cache.remove(&self.key);
                None
            }
            None => None,
        }
    }
}

impl crate::review::AiReviewer for CachedReviewer<'_> {
    fn review(
        &self,
        proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        if let Some(decision) = self.cached_decision() {
            return Ok(decision);
        }
        let decision = self.inner.review(proposal)?;
        if self.ttl_sec > 0 {
            if let Ok(mut cache) = self.cache.lock() {
                cache.retain(|_, item| self.now - item.ts <= self.ttl_sec);
                cache.insert(
                    self.key.clone(),
                    ReviewCache {
                        decision: decision.clone(),
                        ts: self.now,
                    },
                );
            }
        }
        Ok(decision)
    }
}

/// 把已命中的缓存结论包成复核器，交给 `apply_review` 走统一语义。
struct CachedAnswerReviewer<'a>(&'a crate::review::ReviewDecision);

impl crate::review::AiReviewer for CachedAnswerReviewer<'_> {
    fn review(
        &self,
        _proposal: &crate::review::EntryProposal,
    ) -> Result<crate::review::ReviewDecision, String> {
        Ok(self.0.clone())
    }
}

/// 交易所 IP/权重级限流不是引擎逻辑故障，事件降为 warn，避免实时事件持续报「引擎循环异常」。
fn is_exchange_rate_limit(error: &str) -> bool {
    error.contains("HTTP 418")
        || error.contains("I'm a teapot")
        || error.contains("HTTP 429")
        || error.contains("Too Many Requests")
        || error.contains("IP 被限流")
        || error.contains("请求频率/权重超限")
        || error.contains("限流冷却中")
}

/// 缓存键：mode + symbol + 方向 + 0.05 粒度评分桶 + 价格/止损/止盈 + 信号 K 线收盘时间。
/// 价格、保护价或 K 线变化后必须重新复核，避免旧结论套到新提案。
fn review_cache_key(
    mode: &str,
    symbol: &str,
    side: &str,
    score: f64,
    mark_price: f64,
    stop_price: f64,
    take_profit: f64,
    close_time: i64,
) -> String {
    let bucket = (score * 20.0).round() as i64;
    format!(
        "{mode}:{symbol}:{side}:{bucket}:{mark_price:.4}:{stop_price:.4}:{take_profit:.4}:{close_time}"
    )
}

#[derive(Clone)]
pub(crate) struct LiveCreds {
    base: String,
    api_key: String,
    secret: String,
    recv_window_ms: i64,
}

impl RuntimeConfig {
    pub(crate) fn from_db(db: &Db) -> Self {
        let value = db.setting("engine").ok().flatten().unwrap_or(Value::Null);
        let interval = value["cycle_interval_sec"]
            .as_i64()
            .unwrap_or(MIN_INTERVAL_SEC)
            .clamp(MIN_INTERVAL_SEC, MAX_INTERVAL_SEC) as u64;
        let enabled = value["enabled"].as_bool().unwrap_or(false);
        Self {
            enabled,
            interval_sec: interval,
        }
    }
}

pub(crate) struct EngineRuntime {
    db: Db,
    _lock: File,
    master_key: Vec<u8>,
    /// 事件总线：账户、持仓、订单的变化从这里推给前端。
    events: crate::events::EventBus,
    cycle_signal: Option<Arc<Notify>>,
    cycle_busy: Arc<AtomicBool>,
    runtime_active: Arc<AtomicBool>,
    /// 复核器；生产由主流程注入默认复核器，测试可替换。
    reviewer: Option<Arc<dyn crate::review::AiReviewer>>,

    /// 平仓后自进化复盘用；与 HTTP 层共用同一套供应商选择逻辑。
    ai: Option<crate::ai_providers::AiState>,
    /// 同一笔成交的复盘可能被平仓与补扫同时命中，进程内去重。
    reviewing: Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
    /// 中间区 AI 复核结果缓存：跨轮复用相同 symbol/方向/评分桶的结论。
    review_cache: Arc<std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>>,
    /// 已确认逐仓的标的 → 缓存过期时间；避免每笔开仓都重发 marginType。
    isolated_until: Arc<std::sync::Mutex<std::collections::HashMap<String, i64>>>,
    /// 已设置的杠杆 → (leverage, 过期时间)；同一标的同一杠杆不重复签名请求。
    leverage_until: Arc<std::sync::Mutex<std::collections::HashMap<String, (i64, i64)>>>,
    /// 本轮周期各阶段耗时（毫秒），周期结束时落 engine_state 环形样本。
    cycle_phases: Arc<std::sync::Mutex<Vec<(&'static str, f64)>>>,
    /// 本轮周期实际使用的交易环境，用于给样本分 key。
    cycle_mode: Arc<std::sync::Mutex<String>>,
    /// 跨策略分数校准状态；随运行时复用，重启后重新热身。
    score_calibrator: Arc<Mutex<crate::score_calibration::ScoreCalibrator>>,
    /// 七段延迟样本的异步上报通道；None = 执行内核未连接。
    exec_client: Option<Arc<crate::exec_client::ExecClient>>,
    /// NQ-QXQY 模型子进程；active 版本变化时重启。
    model_client: tokio::sync::Mutex<Option<crate::signal_model::client::ModelClient>>,
    /// 模型连续请求失败计数；达到 3 次触发自动回滚。
    model_failures: AtomicU32,
    /// 资金费历史分位缓存：symbol → (缓存时间, 分位)；REST 兜底结果复用 30 分钟。
    funding_percentile_cache: std::sync::Mutex<std::collections::HashMap<String, (i64, f64)>>,
    /// 资金费时段槽画像缓存：symbol → (缓存时间, UTC 24 小时均值)；与分位共用 30 分钟 TTL。
    funding_slot_profile_cache:
        std::sync::Mutex<std::collections::HashMap<String, (i64, crate::funding::FundingSlotProfile)>>,
    /// 4h K 线缓存：每轮独立刷新并整体覆盖，拉取失败即清空，绝不沿用上一轮旧数据。
    candles_4h_cache:
        std::sync::Mutex<std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>>>,
}

#[derive(Clone)]
pub(crate) struct EngineControl {
    db: Db,
    master_key: Vec<u8>,
    cycle_signal: Option<Arc<Notify>>,
    cycle_busy: Arc<AtomicBool>,
    runtime_active: Arc<AtomicBool>,
    gateway: Arc<dyn crate::live::Gateway>,
    review_cache: Option<ReviewCacheMap>,
}

#[derive(Debug)]
pub(crate) enum TradeModeError {
    Credentials(String),
    Positions(Vec<String>),
    Exchange(String),
}

#[derive(Debug)]
pub(crate) enum ProtectError {
    NotFound,
    Credentials(String),
    Exchange(String),
    Failed(Value),
}

#[derive(Debug)]
pub(crate) enum CloseError {
    NotFound,
    Credentials(String),
    Exchange(String),
    Rejected(String),
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProtectionResult {
    pub status: u16,
    pub body: String,
    pub degraded: bool,
}

fn credentials_for(
    db: &Db,
    master_key: &[u8],
    mode: &str,
) -> Result<(String, String), String> {
    let data = db
        .setting("data")
        .map_err(|error| error.to_string())?
        .unwrap_or(Value::Null);
    let key = std::str::from_utf8(master_key).map_err(|_| "主密钥格式无效".to_string())?;
    let decrypt = |name: &str| {
        let field = format!("{mode}_api_{name}_enc");
        let legacy = format!("api_{name}_enc");
        let encrypted = data.get(&field).or_else(|| {
            if mode == "live" {
                data.get(&legacy)
            } else {
                None
            }
        });
        crate::secret::decrypt_secret(key, encrypted.and_then(Value::as_str).unwrap_or(""))
    };
    let credentials =
        crate::sign::require_credentials(mode, &decrypt("key")?, &decrypt("secret")?)?;
    Ok((credentials.api_key, credentials.secret))
}

fn load_ban_gate(db: &Db) -> crate::submit::BanGate {
    let until = db
        .conn
        .lock()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='execution_ban_until'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(0);
    crate::submit::BanGate::with_until(until)
}

fn store_ban_gate(db: &Db, gate: &crate::submit::BanGate) {
    if let Ok(conn) = db.conn.lock() {
        let _ = upsert_state(&conn, "execution_ban_until", &gate.until_ms().to_string());
    }
}

impl EngineControl {
    pub(crate) fn new(db: Db, master_key: Vec<u8>) -> Self {
        Self::with_cycle(
            db,
            master_key,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(crate) fn with_cycle(
        db: Db,
        master_key: Vec<u8>,
        cycle_signal: Option<Arc<Notify>>,
        cycle_busy: Arc<AtomicBool>,
        runtime_active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            db,
            master_key,
            cycle_signal,
            cycle_busy,
            runtime_active,
            gateway: Arc::new(crate::live::HttpGateway::new()),
            review_cache: None,
        }
    }

    /// 与运行中的 EngineRuntime 共用同一份 AI 复核缓存，手动平仓后可立即清掉该标的旧结论。
    pub(crate) fn with_review_cache(mut self, cache: ReviewCacheMap) -> Self {
        self.review_cache = Some(cache);
        self
    }

    fn clear_review_cache_symbol(&self, symbol: &str) {
        if let Some(cache) = &self.review_cache {
            clear_review_cache_symbol(cache, symbol);
        }
    }

    /// 注入自定义网关。只在测试里用假网关，生产路径固定用内置 HTTP 网关。
    #[cfg(test)]
    pub(crate) fn with_gateway(mut self, gateway: Arc<dyn crate::live::Gateway>) -> Self {
        self.gateway = gateway;
        self
    }

    pub(crate) fn is_running(&self) -> bool {
        self.runtime_active.load(Ordering::SeqCst)
    }

    pub(crate) fn trigger_cycle(&self) -> Result<i64, String> {
        if !self.runtime_active.load(Ordering::SeqCst) {
            return Err("引擎未运行".to_string());
        }
        if self.cycle_busy.load(Ordering::SeqCst) {
            return Err("周期正在进行".to_string());
        }
        let Some(signal) = &self.cycle_signal else {
            return Err("引擎未运行".to_string());
        };
        if self.mode() == "live" {
            self.live_credentials()
                .map_err(|error| format!("凭证不可用: {error}"))?;
        }
        signal.notify_one();
        Ok(crate::now())
    }

    async fn exchange_request(
        &self,
        creds: &LiveCreds,
        method: &str,
        path: &str,
        params: &[(String, String)],
    ) -> Result<(u16, String), String> {
        let gate = self.ban_gate();
        let now = crate::now_millis();
        let timestamp = crate::exchange_time::signed_timestamp(&creds.base).await;
        let request = crate::submit::prepare(
            &gate,
            now,
            method,
            &creds.base,
            path,
            params,
            &creds.api_key,
            &creds.secret,
            timestamp,
            creds.recv_window_ms,
        )?;
        let reply = self.gateway.send(&request).await;
        if reply.transport_failed {
            return Err("交易所连接失败".to_string());
        }
        crate::exchange_time::note_response(&creds.base, reply.status, &reply.body).await;
        Ok((reply.status, reply.body))
    }

    pub(crate) async fn trade_mode_status(&self) -> Result<Value, TradeModeError> {
        let creds = self
            .live_credentials()
            .map_err(TradeModeError::Credentials)?;
        let (status, body) = self
            .exchange_request(&creds, "GET", "/fapi/v1/positionSide/dual", &[])
            .await
            .map_err(TradeModeError::Exchange)?;
        if !(200..300).contains(&status) {
            return Err(TradeModeError::Exchange(format!(
                "交易所返回 HTTP {status}: {}",
                truncate_body(&body)
            )));
        }
        let dual = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value["dualSidePosition"].as_bool())
            .ok_or_else(|| {
                TradeModeError::Exchange("交易所持仓模式响应缺少 dualSidePosition".to_string())
            })?;
        let (status, body) = self
            .exchange_request(&creds, "GET", "/fapi/v3/positionRisk", &[])
            .await
            .map_err(TradeModeError::Exchange)?;
        if !(200..300).contains(&status) {
            return Err(TradeModeError::Exchange(format!(
                "交易所持仓查询失败 HTTP {status}: {}",
                truncate_body(&body)
            )));
        }
        let rows = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let mut margin: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut with_positions = Vec::new();
        for row in rows {
            let Some(symbol) = row["symbol"].as_str() else {
                continue;
            };
            margin.insert(
                symbol.to_string(),
                row["marginType"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase(),
            );
            let amount = row["positionAmt"]
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .or_else(|| row["positionAmt"].as_f64())
                .unwrap_or(0.0);
            if amount.abs() > 1e-12 {
                with_positions.push(symbol.to_string());
            }
        }
        with_positions.sort();
        with_positions.dedup();
        let pool = self.pool_symbols();
        let pool = if pool.is_empty() {
            with_positions.clone()
        } else {
            pool
        };
        let need_isolated: Vec<String> = pool
            .iter()
            .filter(|symbol| {
                margin
                    .get(*symbol)
                    .map(|kind| kind == "cross")
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        let margin_known = pool
            .iter()
            .filter(|symbol| {
                matches!(
                    margin.get(*symbol).map(String::as_str),
                    Some("cross") | Some("isolated")
                )
            })
            .count();
        let can_switch = with_positions.is_empty();
        let hint = if dual && need_isolated.is_empty() {
            "已是双向逐仓".to_string()
        } else if !dual {
            "账户为单向持仓：请先开启双向持仓（需无持仓、无挂单）".to_string()
        } else if margin_known == 0 {
            "无持仓；开仓时会自动把该标的切为逐仓".to_string()
        } else {
            format!("{} 个标的仍是全仓，建议切为逐仓", need_isolated.len())
        };
        let margin_json: serde_json::Map<String, Value> = pool
            .iter()
            .map(|symbol| {
                (
                    symbol.clone(),
                    json!(margin
                        .get(symbol)
                        .cloned()
                        .unwrap_or_else(|| "unknown".to_string())),
                )
            })
            .collect();
        Ok(json!({
            "hedge_mode": dual,
            "need_hedge": !dual,
            "need_isolated": need_isolated,
            "margin_known": margin_known,
            "with_positions": with_positions,
            "can_switch": can_switch,
            "margin": margin_json,
            "hint": hint,
        }))
    }

    pub(crate) async fn switch_trade_mode(
        &self,
        hedge: bool,
        isolated: bool,
    ) -> Result<Value, TradeModeError> {
        let open = self.open_position_symbols();
        if !open.is_empty() {
            return Err(TradeModeError::Positions(open));
        }
        let status = self.trade_mode_status().await?;
        if let Some(positions) = status["with_positions"].as_array() {
            if !positions.is_empty() {
                let symbols = positions
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect();
                return Err(TradeModeError::Positions(symbols));
            }
        }
        let dual = status["hedge_mode"].as_bool().unwrap_or(false);
        let creds = self
            .live_credentials()
            .map_err(TradeModeError::Credentials)?;
        let mut results = Vec::new();
        let mut ok = true;
        if hedge {
            if dual {
                results.push(json!({"target": "hedge", "ok": true, "detail": "已是双向持仓"}));
            } else {
                let params = vec![("dualSidePosition".to_string(), "true".to_string())];
                match self
                    .exchange_request(&creds, "POST", "/fapi/v1/positionSide/dual", &params)
                    .await
                {
                    Ok((status, _)) if (200..300).contains(&status) => {
                        results.push(
                            json!({"target": "hedge", "ok": true, "detail": "已切换为双向持仓"}),
                        );
                    }
                    Ok((status, body)) => {
                        ok = false;
                        results.push(json!({"target": "hedge", "ok": false, "detail": format!("切换失败 HTTP {status}: {}", truncate_body(&body))}));
                    }
                    Err(error) => {
                        ok = false;
                        results.push(json!({"target": "hedge", "ok": false, "detail": error}));
                    }
                }
            }
        }
        if isolated {
            if hedge && !ok {
                results.push(json!({"target": "isolated", "ok": false, "detail": "上一步连接币安失败，已跳过逐仓切换以避免重复超时；稍后重试", "failed": []}));
            } else {
                let symbols = self.pool_symbols();
                let mut failed = Vec::new();
                for symbol in &symbols {
                    let params = vec![
                        ("symbol".to_string(), symbol.clone()),
                        ("marginType".to_string(), "ISOLATED".to_string()),
                    ];
                    match self
                        .exchange_request(&creds, "POST", "/fapi/v1/marginType", &params)
                        .await
                    {
                        Ok((status, _)) if (200..300).contains(&status) => {}
                        Ok((_, body)) if body.contains("-4046") => {}
                        Ok((status, body)) => {
                            failed.push(json!({"symbol": symbol, "detail": format!("HTTP {status}: {}", truncate_body(&body))}));
                        }
                        Err(error) => {
                            failed.push(json!({"symbol": symbol, "detail": error}));
                        }
                    }
                }
                if !failed.is_empty() {
                    ok = false;
                }
                results.push(json!({
                    "target": "isolated",
                    "ok": failed.is_empty(),
                    "detail": if failed.is_empty() { format!("{} 个标的已切/已是逐仓", symbols.len()) } else { format!("{} 个标的逐仓切换失败", failed.len()) },
                    "failed": failed,
                }));
            }
        }

        Ok(json!({"ok": ok, "results": results}))
    }

    pub(crate) async fn close_position(
        &self,
        position_id: i64,
        reason: &str,
    ) -> Result<Value, CloseError> {
        let position: Option<(String, String, String, f64, f64)> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| CloseError::Exchange("数据库锁不可用".to_string()))?;
            conn.query_row(
                "SELECT mode, symbol, side, qty, mark_price FROM positions WHERE id=?1 AND status='open'",
                [position_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| CloseError::Exchange(format!("读取仓位失败: {error}")))?
        };
        let Some((mode, symbol, side, qty, mark_price)) = position else {
            return Err(CloseError::NotFound);
        };
        let creds = self
            .credentials_for_mode(&mode)
            .map_err(CloseError::Credentials)?;
        let (cancelled, cancel_failures) = self
            .cancel_all_orders(&mode, &symbol)
            .await
            .map_err(CloseError::Exchange)?;
        if mode == "demo" {
            crate::execution::close_position(&self.db, position_id, mark_price, reason, false)
                .map_err(CloseError::Exchange)?;
            self.clear_review_cache_symbol(&symbol);
            return Ok(json!({
                "ok": true,
                "id": position_id,
                "symbol": symbol,
                "mode": mode,
                "cancelled": cancelled,
                "cancel_failures": cancel_failures,
            }));
        }
        let dual = self
            .query_dual_side(&creds)
            .await
            .map_err(CloseError::Exchange)?;
        let filter = self.symbol_filter(&symbol);
        let close_side = if side == "long" { "SELL" } else { "BUY" };
        let mut params = vec![
            ("symbol".to_string(), symbol.clone()),
            ("side".to_string(), close_side.to_string()),
            ("type".to_string(), "MARKET".to_string()),
            ("quantity".to_string(), filter.format_qty(qty)),
            (
                "newClientOrderId".to_string(),
                crate::live::client_order_id("nx", "close", position_id as usize),
            ),
        ];
        if dual {
            // 双向持仓模式只认 positionSide；同时带 reduceOnly 会被交易所拒绝。
            params.push((
                "positionSide".to_string(),
                if side == "long" { "LONG" } else { "SHORT" }.to_string(),
            ));
        } else {
            params.push(("reduceOnly".to_string(), "true".to_string()));
        }
        params.push(("recvWindow".to_string(), creds.recv_window_ms.to_string()));
        let (status, body) = self
            .exchange_request(&creds, "POST", crate::live::ORDER_PATH, &params)
            .await
            .map_err(CloseError::Exchange)?;
        if !(200..300).contains(&status) {
            if (400..500).contains(&status) {
                return Err(CloseError::Rejected(format!(
                    "平仓拒单 HTTP {status}: {}",
                    truncate_body(&body)
                )));
            }
            return Err(CloseError::Unknown(format!(
                "平仓结果未知 HTTP {status}: {}",
                truncate_body(&body)
            )));
        }
        let avg = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value["avgPrice"]
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .or_else(|| value["avgPrice"].as_f64())
            })
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(mark_price);
        crate::execution::close_position(&self.db, position_id, avg, reason, true)
            .map_err(CloseError::Exchange)?;
        self.clear_review_cache_symbol(&symbol);
        Ok(json!({
            "ok": true,
            "id": position_id,
            "symbol": symbol,
            "mode": mode,
            "exit_price": avg,
            "cancelled": cancelled,
            "cancel_failures": cancel_failures,
        }))
    }

    pub(crate) async fn reduce_position(
        &self,
        position_id: i64,
        qty: f64,
        reason: &str,
    ) -> Result<Value, CloseError> {
        if !qty.is_finite() || qty <= 0.0 {
            return Err(CloseError::Rejected("减仓数量无效".into()));
        }
        let position: Option<(String, String, String, f64, f64)> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| CloseError::Exchange("数据库锁不可用".to_string()))?;
            conn.query_row(
                "SELECT mode, symbol, side, qty, mark_price FROM positions WHERE id=?1 AND status='open'",
                [position_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| CloseError::Exchange(format!("读取仓位失败: {error}")))?
        };
        let Some((mode, symbol, side, qty_total, mark_price)) = position else {
            return Err(CloseError::NotFound);
        };
        if !qty_total.is_finite() || qty_total <= 0.0 {
            return Err(CloseError::Rejected("仓位数量无效".into()));
        }
        let qty_closed = qty.min(qty_total);
        if mode == "demo" {
            crate::execution::reduce_position(&self.db, position_id, qty_closed, mark_price, reason, false)
                .map_err(CloseError::Exchange)?;
            self.clear_review_cache_symbol(&symbol);
            return Ok(json!({
                "ok": true,
                "id": position_id,
                "symbol": symbol,
                "mode": mode,
                "qty": qty_closed,
                "reduce": true,
            }));
        }
        let creds = self
            .credentials_for_mode(&mode)
            .map_err(CloseError::Credentials)?;
        let dual = self
            .query_dual_side(&creds)
            .await
            .map_err(CloseError::Exchange)?;
        let filter = self.symbol_filter(&symbol);
        let close_side = if side == "long" { "SELL" } else { "BUY" };
        let mut params = vec![
            ("symbol".to_string(), symbol.clone()),
            ("side".to_string(), close_side.to_string()),
            ("type".to_string(), "MARKET".to_string()),
            ("quantity".to_string(), filter.format_qty(qty_closed)),
            (
                "newClientOrderId".to_string(),
                crate::live::client_order_id("nx", "reduce", position_id as usize),
            ),
        ];
        if dual {
            params.push((
                "positionSide".to_string(),
                if side == "long" { "LONG" } else { "SHORT" }.to_string(),
            ));
        } else {
            params.push(("reduceOnly".to_string(), "true".to_string()));
        }
        params.push(("recvWindow".to_string(), creds.recv_window_ms.to_string()));
        let (status, body) = self
            .exchange_request(&creds, "POST", crate::live::ORDER_PATH, &params)
            .await
            .map_err(CloseError::Exchange)?;
        if !(200..300).contains(&status) {
            if (400..500).contains(&status) {
                return Err(CloseError::Rejected(format!(
                    "减仓拒单 HTTP {status}: {}",
                    truncate_body(&body)
                )));
            }
            return Err(CloseError::Unknown(format!(
                "减仓结果未知 HTTP {status}: {}",
                truncate_body(&body)
            )));
        }
        let avg = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value["avgPrice"]
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .or_else(|| value["avgPrice"].as_f64())
            })
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(mark_price);
        crate::execution::reduce_position(&self.db, position_id, qty_closed, avg, reason, true)
            .map_err(CloseError::Exchange)?;
        self.clear_review_cache_symbol(&symbol);
        Ok(json!({
            "ok": true,
            "id": position_id,
            "symbol": symbol,
            "mode": mode,
            "qty": qty_closed,
            "exit_price": avg,
            "reduce": true,
        }))
    }

    pub(crate) async fn flatten(&self, stop_engine: bool) -> Result<Value, String> {
        let mode = self.mode();
        let rows: Vec<(i64, String, f64)> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let mut stmt = conn
                .prepare("SELECT id, symbol, mark_price FROM positions WHERE status='open' AND mode=?1 ORDER BY id")
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([&mode], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        if stop_engine {
            if let Ok(conn) = self.db.conn.lock() {
                let _ = conn.execute(
                    "INSERT INTO engine_state(key,value,updated_at) VALUES('enabled','false',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                    [crate::now()],
                );
            }
        }
        let mut closed = Vec::new();
        let mut failures = Vec::new();
        for (id, symbol, _mark_price) in rows {
            match self.close_position(id, "flatten").await {
                Ok(value) => closed.push(value),
                Err(error) => failures.push(json!({
                    "id": id,
                    "symbol": symbol,
                    "error": format!("{error:?}"),
                })),
            }
        }
        Ok(json!({
            "ok": failures.is_empty(),
            "mode": mode,
            "engine_stopped": stop_engine,
            "closed": closed,
            "failures": failures,
        }))
    }

    async fn query_dual_side(&self, creds: &LiveCreds) -> Result<bool, String> {
        let (status, body) = self
            .exchange_request(creds, "GET", "/fapi/v1/positionSide/dual", &[])
            .await?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "无法读取交易所持仓模式 HTTP {status}: {}",
                truncate_body(&body)
            ));
        }
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value["dualSidePosition"].as_bool())
            .ok_or_else(|| "交易所持仓模式响应缺少 dualSidePosition".to_string())
    }

    fn symbol_filter(&self, symbol: &str) -> crate::live::SymbolFilter {
        self.db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                let symbols = vec![symbol.to_string()];
                crate::live::load_filters(&conn, &symbols)
                    .get(symbol)
                    .copied()
            })
            .unwrap_or_default()
    }

    pub(crate) async fn cancel_all_orders(
        &self,
        mode: &str,
        symbol: &str,
    ) -> Result<(usize, Vec<String>), String> {
        let creds = self.credentials_for_mode(mode)?;
        let mut cancelled = 0usize;
        let mut failures = Vec::new();
        let params = vec![("symbol".to_string(), symbol.to_string())];
        match self
            .exchange_request(&creds, "GET", "/fapi/v1/openOrders", &params)
            .await
        {
            Ok((status, body)) if (200..300).contains(&status) => {
                let rows = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default();
                for row in rows {
                    let Some(order_id) = row["orderId"]
                        .as_i64()
                        .map(|value| value.to_string())
                        .or_else(|| row["orderId"].as_str().map(str::to_string))
                    else {
                        continue;
                    };
                    let params = vec![
                        ("symbol".to_string(), symbol.to_string()),
                        ("orderId".to_string(), order_id.clone()),
                    ];
                    match self
                        .exchange_request(&creds, "DELETE", "/fapi/v1/order", &params)
                        .await
                    {
                        Ok((status, _)) if (200..300).contains(&status) => cancelled += 1,
                        Ok((status, body)) => failures.push(format!(
                            "撤单 {order_id} 失败 HTTP {status}: {}",
                            truncate_body(&body)
                        )),
                        Err(error) => failures.push(format!("撤单 {order_id} 失败: {error}")),
                    }
                }
            }
            Ok((status, body)) => failures.push(format!(
                "读取普通挂单失败 HTTP {status}: {}",
                truncate_body(&body)
            )),
            Err(error) => failures.push(format!("读取普通挂单失败: {error}")),
        }
        match self
            .exchange_request(&creds, "GET", "/fapi/v1/openAlgoOrders", &params)
            .await
        {
            Ok((status, body)) if (200..300).contains(&status) => {
                let rows = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|value| {
                        value
                            .as_array()
                            .cloned()
                            .or_else(|| value["orders"].as_array().cloned())
                            .or_else(|| value["data"].as_array().cloned())
                    })
                    .unwrap_or_default();
                for row in rows {
                    let Some(algo_id) = row["algoId"]
                        .as_i64()
                        .map(|value| value.to_string())
                        .or_else(|| row["algoId"].as_str().map(str::to_string))
                    else {
                        continue;
                    };
                    let params = vec![("algoId".to_string(), algo_id.clone())];
                    match self
                        .exchange_request(&creds, "DELETE", "/fapi/v1/algoOrder", &params)
                        .await
                    {
                        Ok((status, _)) if (200..300).contains(&status) => cancelled += 1,
                        Ok((status, body)) => failures.push(format!(
                            "撤保护单 {algo_id} 失败 HTTP {status}: {}",
                            truncate_body(&body)
                        )),
                        Err(error) => failures.push(format!("撤保护单 {algo_id} 失败: {error}")),
                    }
                }
            }
            Ok((status, body)) => failures.push(format!(
                "读取保护单失败 HTTP {status}: {}",
                truncate_body(&body)
            )),
            Err(error) => failures.push(format!("读取保护单失败: {error}")),
        }
        Ok((cancelled, failures))
    }

    pub(crate) async fn protect_position(&self, position_id: i64) -> Result<Value, ProtectError> {
        let position: Option<(String, String, String, f64, f64)> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| ProtectError::Exchange("数据库锁不可用".to_string()))?;
            conn.query_row(
                "SELECT symbol, side, mode, sl_price, tp_price FROM positions WHERE id=?1 AND status='open'",
                [position_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| ProtectError::Exchange(format!("读取仓位失败: {error}")))?
        };
        let Some((symbol, side, mode, sl_price, tp_price)) = position else {
            return Err(ProtectError::NotFound);
        };
        let exit_cfg = self
            .db
            .conn
            .lock()
            .ok()
            .map(|conn| crate::exit_model::ExitModelConfig::load(&conn))
            .unwrap_or_default();
        if exit_cfg.is_model() {
            return Err(ProtectError::Failed(json!({
                "ok": false,
                "reason": "exit_model.mode=model 下禁止交易所保护单，出场由模型接管",
            })));
        }
        let creds = self
            .credentials_for_mode(&mode)
            .map_err(ProtectError::Credentials)?;
        let (status, body) = self
            .exchange_request(&creds, "GET", "/fapi/v1/positionSide/dual", &[])
            .await
            .map_err(ProtectError::Exchange)?;
        if !(200..300).contains(&status) {
            return Err(ProtectError::Exchange(format!(
                "无法读取交易所持仓模式 HTTP {status}: {}",
                truncate_body(&body)
            )));
        }
        let dual = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value["dualSidePosition"].as_bool())
            .ok_or_else(|| {
                ProtectError::Exchange("交易所持仓模式响应缺少 dualSidePosition".to_string())
            })?;
        let filter = self
            .db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                crate::live::load_filters(&conn, std::slice::from_ref(&symbol))
                    .get(&symbol)
                    .copied()
            })
            .unwrap_or_default();
        let legs = crate::live::protection_legs_mode(
            &symbol,
            &side,
            sl_price,
            tp_price,
            &filter,
            creds.recv_window_ms,
            position_id as usize,
            dual,
        );
        if legs.is_empty() {
            return Err(ProtectError::Failed(
                json!({"ok": false, "reason": "仓位缺少有效止损/止盈价"}),
            ));
        }
        let mut results = Vec::new();
        let mut all_ok = true;
        for leg in legs {
            let mut gate = self.ban_gate();
            let outcome = crate::live::place_protection_leg(
                &mut gate,
                self.gateway.as_ref(),
                &creds.base,
                &creds.api_key,
                &creds.secret,
                &leg,
            )
            .await;
            let ok = outcome.failure.is_none();
            if !ok {
                all_ok = false;
            }
            results.push(json!({
                "kind": leg.kind,
                "ok": ok,
                "unknown": outcome.unknown,
                "detail": outcome.failure,
            }));
        }
        if !all_ok {
            let reason = results
                .iter()
                .find_map(|item| item["detail"].as_str())
                .unwrap_or("补挂失败")
                .to_string();
            return Err(ProtectError::Failed(json!({
                "ok": false,
                "position_id": position_id,
                "symbol": symbol,
                "reason": reason,
                "results": results,
            })));
        }
        Ok(json!({
            "ok": true,
            "position_id": position_id,
            "symbol": symbol,
            "dual_side": dual,
            "results": results,
        }))
    }

    fn pool_symbols(&self) -> Vec<String> {
        self.db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                let mut stmt = conn
                    .prepare("SELECT symbol FROM trading_symbols WHERE enabled=1 ORDER BY sort_order ASC, symbol ASC")
                    .ok()?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
                Some(rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    }

    fn open_position_symbols(&self) -> Vec<String> {
        self.db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT symbol FROM positions WHERE status='open' ORDER BY symbol",
                    )
                    .ok()?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
                Some(rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    }

    fn live_credentials(&self) -> Result<LiveCreds, String> {
        self.credentials_for_mode(&self.mode())
    }

    fn credentials_for_mode(&self, mode: &str) -> Result<LiveCreds, String> {
        let (api_key, secret) = self.exchange_credentials(mode)?;
        let engine = self
            .db
            .setting("engine")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        Ok(LiveCreds {
            base: match mode {
                "demo" => "https://testnet.binancefuture.com".to_string(),
                _ => "https://fapi.binance.com".to_string(),
            },
            api_key,
            secret,
            recv_window_ms: engine["recv_window_ms"]
                .as_i64()
                .unwrap_or(5_000)
                .clamp(1_000, 60_000),
        })
    }

    /// 账户面板专用：只拉钱包/可用/权益，不走完整行情快照。
    pub(crate) async fn account_snapshot(
        &self,
        mode: &str,
    ) -> Result<crate::providers::AccountSnapshot, String> {
        let creds = self.credentials_for_mode(mode)?;
        let data = self
            .db
            .setting("data")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        let provider =
            crate::providers::BinanceProvider::for_account(creds.base, creds.api_key, creds.secret)
                .map_err(|error| format!("{error:?}"))?
                .with_backups(crate::providers::configured_backup_urls(&data, mode));
        provider
            .account_snapshot()
            .await
            .map_err(|error| format!("{error:?}"))
    }

    /// 同步刷新账户实时快照（钱包/可用/权益），供账户面板与平仓后立即更新。
    pub(crate) async fn refresh_account_live(&self) -> Result<(), String> {
        if self.mode() != "live" {
            return Ok(());
        }
        let account = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.account_snapshot("live"),
        )
        .await
        .map_err(|_| "账户快照超时（15 秒）".to_string())
        .and_then(|result| result);
        let account = match account {
            Ok(account) => account,
            Err(error) => {
                self.record_account_refresh_error(&error);
                return Err(error);
            }
        };
        crate::user_stream::store_account(&account);
        let payload = serde_json::json!({
            "ts": crate::now(),
            "equity": account.equity,
            "wallet": account.wallet,
            "available": account.available_balance,
            "unrealized": account.equity - account.wallet,
        });
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES('account.live',?1,?2)",
            rusqlite::params![payload.to_string(), crate::now()],
        )
        .map_err(|error| error.to_string())?;
        let _ = conn.execute(
            "DELETE FROM engine_state WHERE key='account.live.error'",
            [],
        );
        Ok(())
    }

    /// 写入最近一次账户刷新失败，status 会把它展示出来，避免只看到笼统的“不可用”。
    fn record_account_refresh_error(&self, error: &str) {
        let Ok(conn) = self.db.conn.lock() else {
            return;
        };
        let payload = serde_json::json!({"ts": crate::now(), "error": error});
        let _ = conn.execute(
            "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES('account.live.error',?1,?2)",
            rusqlite::params![payload.to_string(), crate::now()],
        );
    }

    fn mode(&self) -> String {
        self.db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT value FROM engine_state WHERE key='mode'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
            .or_else(|| {
                self.db.setting("engine").ok().flatten().and_then(|engine| {
                    engine
                        .get("mode")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
            })
            .unwrap_or_else(|| "demo".to_string())
    }

    fn exchange_credentials(&self, mode: &str) -> Result<(String, String), String> {
        credentials_for(&self.db, &self.master_key, mode)
    }

    fn ban_gate(&self) -> crate::submit::BanGate {
        load_ban_gate(&self.db)
    }

    fn save_ban_gate(&self, gate: &crate::submit::BanGate) {
        store_ban_gate(&self.db, gate);
    }

    pub(crate) async fn protection_request(
        &self,
        method: &str,
        path: &str,
        params: &[(String, String)],
    ) -> Result<ProtectionResult, String> {
        let mut gate = self.ban_gate();
        let credentials = self.live_credentials()?;
        let now = crate::now_millis();
        let timestamp = crate::exchange_time::signed_timestamp(&credentials.base).await;
        let request = crate::submit::prepare(
            &gate,
            now,
            method,
            &credentials.base,
            path,
            params,
            &credentials.api_key,
            &credentials.secret,
            timestamp,
            credentials.recv_window_ms,
        )?;
        let reply = self.gateway.send(&request).await;
        if reply.transport_failed {
            return Err("交易所请求传输失败".to_string());
        }
        let (status, body) = (reply.status, reply.body);
        crate::exchange_time::note_response(&credentials.base, status, &body).await;
        let before = gate.until_ms();
        gate.observe(&body, crate::now_millis());
        if (200..300).contains(&status) {
            gate.observe_success();
        }
        if gate.until_ms() != before {
            self.save_ban_gate(&gate);
        }
        let degraded = status == 429 || body.contains("\"code\":-1003");
        Ok(ProtectionResult {
            status,
            body,
            degraded,
        })
    }
}

/// 当前生效的 regime：优先用状态机确认后的 `regime.current`，
/// 首轮尚未推进时回退到本轮投票写入的 `market_regime`。
fn current_regime(tx: &rusqlite::Transaction<'_>, mode: &str) -> Result<Option<String>, String> {
    for key in [
        format!("regime.current.{mode}"),
        format!("market_regime.{mode}"),
    ] {
        let value: Option<String> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// 配置缺失时的兜底默认值；真实生效值还要受「最新已收盘 K 线」硬校验约束。
const DATA_STALE_MULT: f64 = 1.0;
const MAX_DATA_GAPS: usize = 1;

/// 逐仓/杠杆确认结果缓存时长：交易所侧这些状态很少变化，10 分钟内不重复确认。
const VENUE_SETUP_CACHE_SEC: i64 = 600;

/// 未知单重查退避（毫秒）：交易所落账通常在数百毫秒内完成，
/// 短退避能把 `wait` 段最坏等待从 3.6 秒压到约 1 秒。
const RESOLVE_BACKOFF_MS: [u64; 3] = [150, 300, 600];

/// 复核结束到发单前的实时价格最大偏离；超过则放弃本轮开仓。
const ENTRY_REALTIME_MAX_DRIFT_PCT: f64 = 0.5;
/// 手动平仓后的最短再入场抑制（秒）；同时要求等待新的主周期 K 线收盘。
const MANUAL_EXIT_MIN_BLOCK_SEC: i64 = 60;

/// 趋势杠杆上限覆盖范围：趋势/突破/综合族，以及 trend 状态下的 regime_switch。
/// regime_switch 在 family 里归入均值回归用于同族竞争，但在 trend 状态实际做趋势突破，
/// 不能绕过 trend_max_leverage。
fn trend_leverage_cap_applies(
    strategy: crate::entry_strategies::StrategyKind,
    features: &Value,
) -> bool {
    matches!(
        strategy.family(),
        crate::entry_strategies::StrategyFamily::Momentum
            | crate::entry_strategies::StrategyFamily::Breakout
            | crate::entry_strategies::StrategyFamily::Combined
    ) || (strategy == crate::entry_strategies::StrategyKind::RegimeSwitch
        && features.get("regime").and_then(Value::as_str) == Some("trend"))
}

/// 超买追多 / 超卖追空：当前价已越过布林带外轨，且处于 24h 区间边缘、RSI 极端。
fn overbought_chase_reason(
    side: &str,
    price: f64,
    range_pos_24h: f64,
    chase_range_pos: f64,
    bands: Option<(f64, f64)>,
    rsi: Option<f64>,
) -> Option<String> {
    let (mean, stddev) = bands?;
    let rsi = rsi?;
    if !(price.is_finite()
        && price > 0.0
        && range_pos_24h.is_finite()
        && chase_range_pos.is_finite())
    {
        return None;
    }
    let upper = mean + stddev;
    let lower = mean - stddev;
    if side == "long" && price > upper && range_pos_24h >= chase_range_pos && rsi >= 70.0 {
        return Some(format!(
            "超买追多：价格 {:.6} 高于布林上轨 {:.6}，24h 区间位置 {:.2} ≥ {:.2}，RSI {:.1} ≥ 70",
            price, upper, range_pos_24h, chase_range_pos, rsi
        ));
    }
    if side == "short"
        && price < lower
        && range_pos_24h <= 1.0 - chase_range_pos
        && rsi <= 30.0
    {
        return Some(format!(
            "超卖追空：价格 {:.6} 低于布林下轨 {:.6}，24h 区间位置 {:.2} ≤ {:.2}，RSI {:.1} ≤ 30",
            price,
            lower,
            range_pos_24h,
            1.0 - chase_range_pos,
            rsi
        ));
    }
    None
}

/// 复核后实时价格再校验：偏离信号价超过阈值就放弃，避免用旧快照追单。
fn realtime_price_guard_reason(
    symbol: &str,
    signal_price: f64,
    fresh_price: f64,
) -> Option<String> {
    if !(signal_price.is_finite()
        && signal_price > 0.0
        && fresh_price.is_finite()
        && fresh_price > 0.0)
    {
        return None;
    }
    let drift_pct = (fresh_price - signal_price).abs() / signal_price * 100.0;
    if drift_pct > ENTRY_REALTIME_MAX_DRIFT_PCT {
        return Some(format!(
            "{symbol} 复核后实时价格偏离 {:.2}% > {:.2}%（信号价 {:.6} → 现价 {:.6}），跳过开仓",
            drift_pct, ENTRY_REALTIME_MAX_DRIFT_PCT, signal_price, fresh_price
        ));
    }
    None
}

/// 手动平仓后：同一根已收盘 K 线的旧信号不得重新入场，且至少抑制一个短冷却窗口。
fn manual_exit_block_reason(
    conn: &rusqlite::Connection,
    mode: &str,
    symbol: &str,
    close_time_ms: i64,
    now_ms: i64,
) -> Result<Option<String>, String> {
    let key = format!("manual_exit_ts.{mode}.{symbol}");
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let manual_ts = raw.and_then(|text| text.parse::<i64>().ok()).unwrap_or(0);
    if manual_ts <= 0 {
        return Ok(None);
    }
    let same_bar = close_time_ms > 0 && close_time_ms <= manual_ts;
    let too_soon = now_ms < manual_ts.saturating_add(MANUAL_EXIT_MIN_BLOCK_SEC * 1000);
    if same_bar || too_soon {
        return Ok(Some("手动平仓后等待新 K 线收盘确认".to_string()));
    }
    Ok(None)
}

/// X2：按结算槽历史画像把持仓跨槽资金费成本写入信号审计快照（ROI 预估）。
/// 只补审计字段，不改评分、杠杆、门禁与下单。
fn apply_funding_roi_estimate(
    signal: &mut crate::quant::EntrySignal,
    market: &crate::providers::MarketSnapshot,
    profile: &crate::funding::FundingSlotProfile,
    timeframe_ms: i64,
    now_ms: i64,
) {
    let horizon_ms = crate::funding::signal_horizon_ms(
        signal.journal_snapshot["max_hold_minutes"]
            .as_i64()
            .unwrap_or(0),
        signal.journal_snapshot["horizon_bars"].as_i64().unwrap_or(0),
        timeframe_ms,
    );
    let funding_interval_ms = if market.funding_interval_ms > 0 {
        market.funding_interval_ms
    } else {
        crate::funding::EIGHT_HOUR_MS
    };
    let fallback_slot_rate = if market.funding_rate.is_finite() {
        market.funding_rate * funding_interval_ms as f64 / crate::funding::EIGHT_HOUR_MS as f64
    } else {
        0.0
    };
    let side_sign = if signal.side == "short" { -1.0 } else { 1.0 };
    let holding_cost = crate::funding::estimate_future_holding_cost(
        profile,
        market.next_funding_time_ms,
        funding_interval_ms,
        now_ms,
        horizon_ms,
        side_sign,
        fallback_slot_rate,
    );
    let expected_edge_bps = signal.journal_snapshot["expected_edge_bps"]
        .as_f64()
        .unwrap_or(0.0);
    if let Some(object) = signal.journal_snapshot.as_object_mut() {
        object.insert(
            "holding_horizon_minutes".to_string(),
            json!(horizon_ms as f64 / 60_000.0),
        );
        object.insert(
            "estimated_funding_slots".to_string(),
            json!(holding_cost.slots),
        );
        object.insert(
            "estimated_funding_cost_bps".to_string(),
            json!(holding_cost.funding_cost_bps),
        );
        object.insert(
            "estimated_net_edge_bps".to_string(),
            json!(expected_edge_bps - holding_cost.funding_cost_bps),
        );
    }
}

/// 把内部策略信号转成统一的模型入场信号，复用同一套杠杆/止损/止盈/仓位计算。
fn synthesize_strategy_entry(
    symbol: &str,
    winner: &crate::entry_strategies::StrategySignal,
    price: f64,
    atr_pct: f64,
    risk: &Value,
    strategy: &Value,
    exchange_max: Option<i64>,
) -> crate::quant::EntrySignal {
    let action = if winner.side == "long" {
        nanoquant_model_sdk::Action::Long
    } else {
        nanoquant_model_sdk::Action::Short
    };
    let signal = nanoquant_model_sdk::Signal {
        symbol: symbol.to_string(),
        action,
        score: winner.score.clamp(0.0, 1.0),
        expected_edge_bps: (winner.score * atr_pct * 60.0).max(1.0),
        horizon_bars: 4,
        max_hold_minutes: 240,
        direction_probs: [0.0; 3],
        direction_strength: 0,
        stop_atr_band: [2.0, 2.0],
        factor_scores: vec![(winner.strategy.name().to_string(), winner.score)],
        plan_band: None,
    };
    let input = crate::quant::ModelEntryInput {
        signal: &signal,
        mark_price: price,
        atr_pct,
        risk,
        strategy,
        exchange_max_leverage: exchange_max,
        model_version: winner.strategy.name(),
    };
    crate::quant::evaluate_model_entry(&input)
}

/// X4 ADL 防护：`manage` 已判定需要减仓的动作，这里负责每仓位冷却与风险告警。
/// 冷却期内将 AdlReduce 压回 Hold，避免浮盈分持续高位时每轮重复减仓。
#[allow(clippy::too_many_arguments)]
fn enforce_adl_guard(
    tx: &rusqlite::Transaction<'_>,
    mode: &str,
    symbols: &[String],
    positions: &[crate::manage::ManagedPosition],
    position_ids: &[i64],
    actions: &mut [crate::manage::ManageAction],
    cooldown_minutes: f64,
    threshold_pct: f64,
    ratio: f64,
    now: i64,
) -> Result<(), String> {
    let cooldown_sec = if cooldown_minutes.is_finite() {
        (cooldown_minutes.max(0.0) * 60.0) as i64
    } else {
        3_600
    };
    for (index, action) in actions.iter_mut().enumerate() {
        let crate::manage::ManageAction::AdlReduce { qty } = *action else {
            continue;
        };
        let (Some(position), Some(symbol), Some(position_id)) = (
            positions.get(index),
            symbols.get(index),
            position_ids.get(index),
        ) else {
            continue;
        };
        let key = format!("adl_reduce_at.{mode}.{position_id}");
        let last_reduce: i64 = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if cooldown_sec > 0 && last_reduce > 0 && now.saturating_sub(last_reduce) < cooldown_sec {
            *action = crate::manage::ManageAction::Hold;
            continue;
        }
        if cooldown_sec > 0 {
            upsert_state(tx, &key, &now.to_string())?;
        }
        let score = crate::manage::adl_priority_score_pct(position);
        let message = format!(
            "{} ADL 风险减仓 {:.4}：浮盈比例×杠杆 {:.1}% ≥ {:.1}%，减仓比例 {:.0}%",
            symbol,
            qty,
            score,
            threshold_pct,
            ratio * 100.0
        );
        let payload = serde_json::json!({
            "mode": mode,
            "symbol": symbol,
            "side": position.side,
            "position_id": position_id,
            "adl_score_pct": score,
            "threshold_pct": threshold_pct,
            "reduce_qty": qty,
            "reduce_ratio": ratio,
            "qty": position.qty,
            "mark_price": position.mark_price,
            "entry_price": position.entry_price,
            "leverage": position.leverage,
        })
        .to_string();
        if let Err(error) = tx.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) \
             VALUES(?1,'warn','risk',?2,?3)",
            (now, message, payload),
        ) {
            tracing::warn!(%error, "ADL 告警写入失败，不影响本轮减仓");
        }
    }
    Ok(())
}

/// S5：清算级联风控开关——实时优先读强平流，未连接时退回 OI+价格代理。
fn runtime_cascade_trigger(
    market: &crate::providers::MarketSnapshot,
    now_ms: i64,
    cfg: &crate::liquidation_risk::LiquidationRiskCfg,
) -> Option<crate::liquidation_risk::CascadeTrigger> {
    let price_change = crate::liquidation_risk::two_bar_change_pct(&market.candles);
    let oi_change = market
        .open_interest_change_4h_pct
        .or(Some(market.open_interest_change_pct));
    crate::liquidation_risk::live_cascade(
        &market.symbol,
        now_ms,
        market.quote_volume,
        oi_change,
        price_change,
        crate::market_context::liquidation_ready(),
        cfg,
    )
}

/// S5：级联期间主动降仓——只减与级联同向的持仓，冷却期内不重复减；
/// 降仓单沿用既有仓位管理执行路径，退出原因 `liquidation_reduce`。
#[allow(clippy::too_many_arguments)]
fn enforce_liquidation_cascade(
    tx: &rusqlite::Transaction<'_>,
    mode: &str,
    snapshot: &crate::providers::TradingSnapshot,
    symbols: &[String],
    positions: &[crate::manage::ManagedPosition],
    position_ids: &[i64],
    actions: &mut [crate::manage::ManageAction],
    cfg: &crate::liquidation_risk::LiquidationRiskCfg,
    filters: &std::collections::BTreeMap<String, crate::live::SymbolFilter>,
    now: i64,
    now_ms: i64,
) -> Result<usize, String> {
    if !cfg.enabled || cfg.reduce_ratio <= 0.0 {
        return Ok(0);
    }
    let cooldown_sec = (cfg.cooldown_minutes.max(0.0) * 60.0) as i64;
    let mut reduced = 0usize;
    for (index, action) in actions.iter_mut().enumerate() {
        if !matches!(*action, crate::manage::ManageAction::Hold) {
            continue;
        }
        let (Some(symbol), Some(position), Some(position_id)) = (
            symbols.get(index),
            positions.get(index),
            position_ids.get(index),
        ) else {
            continue;
        };
        let Some(market) = snapshot.markets.iter().find(|m| m.symbol == *symbol) else {
            continue;
        };
        let Some(trigger) = runtime_cascade_trigger(market, now_ms, cfg) else {
            continue;
        };
        if trigger.side != position.side {
            continue;
        }
        let (qty_step, min_qty) = filters
            .get(symbol)
            .map(|filter| (filter.qty_step, filter.min_qty))
            .unwrap_or((0.0, 0.0));
        let qty = crate::manage::partial_close_qty(position.qty, cfg.reduce_ratio, qty_step, min_qty);
        if qty <= 0.0 {
            continue;
        }
        let key = format!("liquidation_reduce_at.{mode}.{position_id}");
        let last_reduce: i64 = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if cooldown_sec > 0 && last_reduce > 0 && now.saturating_sub(last_reduce) < cooldown_sec {
            continue;
        }
        if cooldown_sec > 0 {
            upsert_state(tx, &key, &now.to_string())?;
        }
        *action = crate::manage::ManageAction::LiquidationReduce { qty };
        reduced += 1;
        let message = format!(
            "{} 清算级联（{} 强平 ${:.0} / 阈值 ${:.0}，{}）主动减仓 {:.4}，滑点×{:.1}",
            symbol, trigger.side, trigger.liquidated_usd, trigger.threshold_usd, trigger.source, qty, cfg.slippage_mult
        );
        let payload = serde_json::json!({
            "symbol": symbol,
            "side": position.side,
            "position_id": position_id,
            "cascade_side": trigger.side,
            "liquidated_usd": trigger.liquidated_usd,
            "threshold_usd": trigger.threshold_usd,
            "source": trigger.source,
            "reduce_qty": qty,
            "reduce_ratio": cfg.reduce_ratio,
            "slippage_mult": cfg.slippage_mult,
            "mark_price": position.mark_price,
            "entry_price": position.entry_price,
            "qty": position.qty,
        })
        .to_string();
        if let Err(error) = tx.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) \
             VALUES(?1,'warn','risk',?2,?3)",
            (now, message, payload),
        ) {
            tracing::warn!(%error, "清算级联告警写入失败，不影响本轮减仓");
        }
    }
    Ok(reduced)
}

/// 实盘开仓频率按引擎时区（`engine.timezone_offset`）的自然日聚合。
/// 返回该自然日对应的 UTC 秒区间 `[start, end)`，与日内亏损锚点同一把日切尺。
fn local_day_bounds(now: i64, timezone_offset: i64) -> (i64, i64) {
    let offset = timezone_offset.clamp(-12, 14);
    let shifted = now.saturating_add(offset * 3_600);
    let start = shifted.div_euclid(86_400) * 86_400 - offset * 3_600;
    (start, start + 86_400)
}

impl EngineRuntime {
    pub(crate) fn manage_config(strategy: &Value, risk: &Value) -> crate::manage::ManageConfig {
        // 部分止盈、保本、时间止损共用同一个“首个目标 R”，避免三个阈值互相抢触发。
        // 策略组已合并默认值；缺失键按“关闭/永不触发”处理，不在代码里写死业务默认。
        let first_target_r = strategy["partial_tp_at_r"].as_f64().unwrap_or(0.0);
        crate::manage::ManageConfig {
            partial_tp_at_r: first_target_r,
            partial_tp_ratio: strategy["partial_tp_ratio"].as_f64().unwrap_or(0.0),
            trailing_pct: strategy["trailing_pct"].as_f64().unwrap_or(0.0),
            trailing_arm_r: strategy["trailing_arm_r"].as_f64().unwrap_or(0.0),
            exit_threshold: strategy["exit_threshold"].as_f64().unwrap_or(f64::INFINITY),
            breakeven_at_r: first_target_r,
            stale_exit_hours: strategy["stale_exit_hours"].as_f64().unwrap_or(0.0),
            stale_min_r: first_target_r,
            max_hold_hours: strategy["max_hold_hours"].as_f64().unwrap_or(0.0),
            roi_min_r: strategy["roi_min_r"].as_f64().unwrap_or(0.0),
            roi_table: roi_table(&strategy["roi_table"]),
            adl_reduce_score_pct: risk["adl_reduce_score_pct"]
                .as_f64()
                .unwrap_or(0.0)
                .max(0.0),
            adl_reduce_ratio: risk["adl_reduce_ratio"]
                .as_f64()
                .unwrap_or(0.25)
                .clamp(0.0, 1.0),
            qty_step: strategy["qty_step"].as_f64().unwrap_or(0.001),
            min_qty: strategy["min_qty"].as_f64().unwrap_or(0.001),
        }
    }

    fn engine_enabled(tx: &rusqlite::Transaction<'_>, config: &Value) -> Result<bool, String> {
        let configured = config.get("enabled").and_then(Value::as_bool);
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key='enabled'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(configured.unwrap_or(false) || raw.as_deref() == Some("true"))
    }

    fn engine_config(tx: &rusqlite::Transaction<'_>) -> Result<Value, String> {
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key='engine'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        raw.map(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
            .transpose()
            .map(|value| value.unwrap_or(Value::Null))
    }

    pub(crate) fn new(
        db: Db,
        lock: File,
        master_key: Vec<u8>,
        events: crate::events::EventBus,
    ) -> Self {
        let ai = Some(
            crate::ai_providers::AiState::new(db.clone(), master_key.clone()).with_market(
                Arc::new(crate::ai_market::BinanceMarketSource::new(db.clone())),
            ),
        );
        Self {
            db,
            _lock: lock,
            master_key,
            events,
            cycle_signal: None,
            cycle_busy: Arc::new(AtomicBool::new(false)),
            runtime_active: Arc::new(AtomicBool::new(false)),
            reviewer: None,
            ai,
            reviewing: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            review_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            isolated_until: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            leverage_until: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            cycle_phases: Arc::new(std::sync::Mutex::new(Vec::new())),
            cycle_mode: Arc::new(std::sync::Mutex::new("demo".to_string())),
            score_calibrator: Arc::new(Mutex::new(
                crate::score_calibration::ScoreCalibrator::default(),
            )),
            exec_client: None,
            model_client: tokio::sync::Mutex::new(None),
            model_failures: AtomicU32::new(0),
            funding_percentile_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            funding_slot_profile_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            candles_4h_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 平仓事务提交后再触发复盘：失败只告警，不能把整轮周期带崩。
    fn spawn_reviews(&self, trade_ids: &[i64]) {
        let Some(ai) = self.ai.clone() else {
            return;
        };
        for trade_id in trade_ids {
            let ai = ai.clone();
            let reviewing = self.reviewing.clone();
            let id = *trade_id;
            tokio::spawn(async move {
                crate::evolution_review::review_trade_and_record(ai, reviewing, id).await;
            });
        }
    }

    pub(crate) fn with_reviewer(mut self, reviewer: Arc<dyn crate::review::AiReviewer>) -> Self {
        self.reviewer = Some(reviewer);
        self
    }

    /// 与 HTTP 层 EngineControl 共用同一份 AI 复核缓存，手动平仓时能清掉旧结论。
    pub(crate) fn with_review_cache(mut self, cache: ReviewCacheMap) -> Self {
        self.review_cache = cache;
        self
    }

    pub(crate) fn with_cycle(
        mut self,
        cycle_signal: Arc<Notify>,
        cycle_busy: Arc<AtomicBool>,
        runtime_active: Arc<AtomicBool>,
    ) -> Self {
        self.cycle_signal = Some(cycle_signal);
        self.cycle_busy = cycle_busy;
        self.runtime_active = runtime_active;
        self
    }

    pub(crate) fn with_exec_client(mut self, client: Arc<crate::exec_client::ExecClient>) -> Self {
        self.exec_client = Some(client);
        self
    }

    /// 把一段下单延迟样本投进有界上报队列；队列满由客户端计数丢弃，绝不阻塞下单。
    fn report_segments(&self, samples: &[(&'static str, f64)]) {
        if let Some(client) = &self.exec_client {
            for (segment, ms) in samples {
                client.record(segment, *ms);
            }
        }
    }

    fn record_equity_point(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<(), String> {
        let now = crate::now();
        let point_key = format!("equity_point_ts.{mode}");
        let last: Option<i64> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&point_key],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|value| value.parse().ok());
        if last.is_some_and(|ts| now - ts < 60) {
            return Ok(());
        }
        if !snapshot.account.equity.is_finite() || snapshot.account.equity <= 0.0 {
            return Ok(());
        }
        let margin_used: f64 = tx
            .query_row(
                "SELECT COALESCE(SUM(margin),0) FROM positions WHERE mode=?1 AND status='open'",
                [mode],
                |row| row.get(0),
            )
            .unwrap_or(0.0);
        // 持仓数按主仓统计：救援/对冲腿不占用 max_positions 名额。
        let open_positions: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM positions WHERE mode=?1 AND status='open' \
                 AND CASE WHEN json_valid(features) \
                   THEN COALESCE(json_extract(features,'$.leg_type'),'main') ELSE 'main' END='main'",
                [mode],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let wallet = snapshot.account.wallet;
        // 权益曲线写交易所侧浮亏：按持仓 venue_unrealized 汇总，而不是 0。
        let unrealized: f64 = tx
            .query_row(
                "SELECT COALESCE(SUM(venue_unrealized),0) FROM positions WHERE mode=?1 AND status='open'",
                [mode],
                |row| row.get(0),
            )
            .unwrap_or(0.0);
        tx.execute(
            "INSERT INTO equity_points(ts,mode,wallet,available,unrealized,margin_used,positions) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            (now, mode, wallet, snapshot.account.available_balance, unrealized, margin_used, open_positions),
        )
        .map_err(|error| error.to_string())?;
        upsert_state(tx, &point_key, &now.to_string())
    }

    fn persist_snapshot(
        &self,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<Vec<LivePlan>, String> {
        let strategy_raw = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            crate::settings_api::group_value_public(&conn, "strategy")
        };
        // 行情留存用的周期与策略取数口径一致；缺失时按 15m 兜底。
        let interval = strategy_raw
            .get("timeframe")
            .and_then(Value::as_str)
            .unwrap_or("15m");
        Self::validate_snapshot(mode, snapshot, interval)?;
        let payload = serde_json::to_string(snapshot).map_err(|error| error.to_string())?;
        let atr_period = crate::param_registry::strategy_int(&strategy_raw, "atr_period")
            .unwrap_or(crate::ai_analysis::ATR_PERIOD);
        let metrics: std::collections::BTreeMap<_, _> = snapshot
            .markets
            .iter()
            .map(|market| {
                let metric = crate::providers::candle_metrics(&market.candles, atr_period)
                    .ok_or_else(|| format!("{} K 线不足或无法计算 ATR/量比", market.symbol))?;
                Ok::<_, String>((market.symbol.as_str(), metric))
            })
            .collect::<Result<_, _>>()?;
        let mut conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        // 入场/管仓读合并后的策略组：新增默认键对存量库立即可见。
        let strategy = crate::settings_api::group_value_public(&conn, "strategy");
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        upsert_state(&tx, &format!("snapshot.{mode}"), &payload)?;
        upsert_state(
            &tx,
            &format!("candle_metrics.{mode}"),
            &serde_json::to_string(&metrics).map_err(|error| error.to_string())?,
        )?;
        record_regimes(&tx, mode, &snapshot.markets, &metrics)?;
        upsert_state(
            &tx,
            &format!("snapshot_ts.{mode}"),
            &crate::now().to_string(),
        )?;
        if let Err(error) = Self::record_equity_point(&tx, mode, snapshot) {
            tracing::warn!(%error, "权益采样写入失败，不影响本轮周期");
        }
        // 本轮已经拉到手的收盘 K 线顺手落库，供离线回放与复盘回看。
        crate::market_store::upsert_candles(&tx, interval, &snapshot.markets)?;
        // 资金费/OI/盘口快照只做留存；写失败只告警，不能阻断交易周期。
        if let Err(error) =
            crate::market_store::upsert_metrics(&tx, &snapshot.markets, crate::now_millis())
        {
            tracing::warn!(%error, "资金费/OI/盘口快照写入失败，不影响本轮周期");
        }
        upsert_state(
            &tx,
            &format!("open_orders.{mode}"),
            &serde_json::to_string(&snapshot.open_orders).map_err(|error| error.to_string())?,
        )?;
        Self::record_position_differences(&tx, mode, snapshot)?;
        // 交易所侧的止损/止盈被触发后，本地不能继续把这笔仓当成还在。
        let venue_closed = Self::close_missing_positions(&tx, mode, snapshot)?;
        let config = Self::engine_config(&tx)?;
        let engine_is_enabled = Self::engine_enabled(&tx, &config)?;
        let entry_cfg = Self::risk_settings(&tx)?;
        let _ = tx.execute("DELETE FROM cooldowns WHERE until_ts<=?1", [crate::now()]);
        let (mut preview_value, report, symbols, positions, position_ids, rejected_rows, risk_halt) =
            Self::run_cycle_state(&tx, mode, &strategy, snapshot, &metrics, engine_is_enabled)?;
        // 行情闸门就把标的挡掉的，本轮已经有结论了，先落审计：
        // 「为什么没开仓」最常见的一种答案就是它。
        if !rejected_rows.is_empty() {
            if let Err(error) = crate::signal_audit::record(&tx, mode, crate::now(), &rejected_rows)
            {
                tracing::warn!(%error, "信号审计写入失败，不影响本轮周期");
            }
        }
        let mut executed = Self::execute_demo_cycle(
            &tx,
            mode,
            &symbols,
            &positions,
            &position_ids,
            &report,
            snapshot,
            engine_is_enabled,
        )?;
        // 模拟盘分腿：主仓接近止损时开同向救援腿，接近止盈时开反向对冲腿；
        // 实盘走 `live_leg_plans` 的聚合仓路径。
        let mut legs = Self::maybe_open_demo_legs(
            &tx,
            mode,
            &strategy,
            snapshot,
            engine_is_enabled && !risk_halt,
        )?;
        executed.append(&mut legs);
        // 主仓已离场时，反向对冲腿不应继续裸奔。
        let mut orphans = Self::close_orphan_demo_hedges(&tx, mode, snapshot)?;
        executed.append(&mut orphans);
        // 风控熔断且开了 close_on_halt：本轮只平一次，熔断解除前不重复全平。
        // 手动熔断与普通 skipped 不在此列（risk_halt 只由风控闸门置位）。
        let halt_key = format!("close_on_halt.{mode}");
        let halt_seen: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_state WHERE key=?1)",
                [&halt_key],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let close_on_halt = config["close_on_halt"].as_bool().unwrap_or(false);
        let halt_flatten = risk_halt && close_on_halt && !halt_seen;
        if halt_flatten {
            upsert_state(&tx, &halt_key, &crate::now().to_string())?;
            if mode == "demo" {
                let fee_rate = entry_cfg["fee_rate_taker"].as_f64().unwrap_or(0.0005);
                Self::flatten_demo_positions(&tx, mode, snapshot, fee_rate, &mut executed)?;
            } else {
                // 实盘平仓要撤单 + 发单，不能在事务里做；tick 提交后按这个标记执行。
                upsert_state(&tx, &format!("close_on_halt.pending.{mode}"), "1")?;
            }
        } else if !risk_halt && halt_seen {
            tx.execute("DELETE FROM engine_state WHERE key=?1", [&halt_key])
                .map_err(|error| error.to_string())?;
        }
        let closed_symbols: Vec<(i64, String, f64, i64)> = {
            let mut stmt = tx.prepare("SELECT id,symbol,realized_pnl,trade_id FROM positions WHERE mode=?1 AND closed_at>=?2 AND status='closed'").map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map((mode, crate::now() - 2), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        // 平仓事务提交后再触发复盘；这里只收集本轮的成交 id。
        let review_ids: Vec<i64> = closed_symbols
            .iter()
            .filter_map(|(_, _, _, trade_id)| (*trade_id > 0).then_some(*trade_id))
            .collect();
        // 连亏计数与全局冷却在平仓落账（execution::write_close）时更新：
        // 交易所保护单触发、手动平仓都不经过本事务，不能在这里回扫。
        let ai_cfg = crate::ai_client::read_ai_config_conn(&tx);
        let (review_cache_ttl_sec, review_concurrency) = Self::review_config(&tx);
        let strategy_symbols: Vec<String> = snapshot
            .markets
            .iter()
            .map(|market| market.symbol.clone())
            .collect();
        let candles_4h = self
            .candles_4h_cache
            .lock()
            .map(|cache| cache.clone())
            .unwrap_or_default();
        let funding_percentiles: std::collections::HashMap<String, f64> = self
            .funding_percentile_cache
            .lock()
            .map(|cache| {
                cache
                    .iter()
                    .map(|(symbol, (_, percentile))| (symbol.clone(), *percentile))
                    .collect()
            })
            .unwrap_or_default();
        let funding_slot_profiles: std::collections::HashMap<
            String,
            crate::funding::FundingSlotProfile,
        > = self
            .funding_slot_profile_cache
            .lock()
            .map(|cache| {
                cache
                    .iter()
                    .map(|(symbol, (_, profile))| (symbol.clone(), *profile))
                    .collect()
            })
            .unwrap_or_default();
        // 因子先算一次，同时供实际交易的综合因子候选与逐轮诊断使用。
        let timeframe = strategy["timeframe"].as_str().unwrap_or("15m");
        let factor_signals = match crate::strategy_eval::compute_factor_scores(
            &tx,
            snapshot,
            timeframe,
            &candles_4h,
            &funding_percentiles,
        ) {
            Ok(signals) => signals,
            Err(error) => {
                tracing::warn!(%error, "因子计算失败，本轮不生成综合因子候选");
                std::collections::HashMap::new()
            }
        };
        // 策略与因子逐轮诊断：只记录展示数据，不改变真实开仓路径。
        if let Err(error) = crate::strategy_eval::record_round(
            &tx,
            mode,
            snapshot,
            &metrics,
            &candles_4h,
            &funding_percentiles,
            &factor_signals,
            &strategy,
        ) {
            tracing::warn!(%error, "策略与因子评估记录失败，不影响本轮周期");
        }
        let drafts = if engine_is_enabled && !strategy_symbols.is_empty() {
            self.collect_entries(
                &tx,
                mode,
                &config,
                snapshot,
                &metrics,
                &strategy_symbols,
                &candles_4h,
                &funding_percentiles,
                &funding_slot_profiles,
                &factor_signals,
            )?
        } else {
            Vec::new()
        };

        // 败率共同点硬门禁先于 AI 复核：命中即拒，不消耗 AI 调用。
        let drafts = Self::loss_signature_gate(&tx, mode, drafts)?;
        // 1ms.news 负面事件在 AI 复核前否决同向候选。
        let drafts = Self::filter_news_vetoes(&tx, mode, drafts)?;
        // 震荡市过滤：只在区间边缘开仓，禁止突破策略与覆盖不了成本的窄区间。
        let drafts = Self::range_entry_filter(&tx, mode, drafts)?;
        // 实盘订单要离线发送：这里只给出计划，网络请求留给调用方在事务外做。
        let mut plans = if mode == "live" && engine_is_enabled {
            // 上一轮没拿到结论的平仓单还挂着：再发一张就是重复平仓。
            let inflight: std::collections::BTreeSet<String> = {
                let mut stmt = tx
                    .prepare(
                        // 只拦市价/限价管仓单：条件单是保护腿，不该阻止平仓。
                        "SELECT DISTINCT symbol FROM orders WHERE mode='live' \
                         AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED') \
                         AND order_type IN ('MARKET','LIMIT')",
                    )
                    .map_err(|error| error.to_string())?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|error| error.to_string())?;
                rows.collect::<Result<_, _>>()
                    .map_err(|error| error.to_string())?
            };
            Self::live_plans(&symbols, &positions, &report, &inflight)
        } else {
            Vec::new()
        };
        // 实盘救援/对冲腿与普通开仓一起离线发送；成交后再落本地腿账。
        if mode == "live" && engine_is_enabled && !risk_halt {
            plans.extend(Self::live_leg_plans(&tx, &strategy, snapshot)?);
        }
        // 主仓已离场的反向对冲腿：生成减仓计划，避免留下裸反向仓。
        if mode == "live" && engine_is_enabled {
            plans.extend(Self::live_orphan_hedge_plans(&tx, snapshot)?);
        }
        tx.commit().map_err(|error| error.to_string())?;
        drop(conn);
        // AI 总开关开启且复核模式为 gate 时，复核结论生效；关闭或 off 模式时量化信号独立开仓。
        let ai_required = ai_review_required(&ai_cfg);
        let reviewer = if ai_cfg.review_mode == "off" {
            None
        } else {
            self.reviewer.as_deref()
        };
        // 边界：止损、保护单与熔断平仓都已在复核之前完成，
        // AI 只能影响「本轮新开仓」，新发起的复核还受 review_budget_sec 约束。
        let t_review = Instant::now();
        let mut reviewed = run_blocking_review(|| {
            Self::review_drafts(
                reviewer,
                drafts,
                mode,
                ai_required,
                std::time::Duration::from_secs(ai_cfg.review_budget_sec.max(1) as u64),
                Some(self.review_cache.as_ref()),
                review_cache_ttl_sec,
                review_concurrency,
                crate::now(),
            )
        });
        if ai_cfg.review_mode == "shadow" {
            // 影子模式：AI 结论只进审计，不改变方向、仓位、止损止盈与失效价。
            reviewed = Self::shadow_reviews(reviewed);
        }
        self.record_phase("review", elapsed_ms(t_review));

        let t_apply = Instant::now();
        let mut conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        plans.extend(Self::apply_entries(
            &tx,
            mode,
            &config,
            snapshot,
            reviewed,
            &mut executed,
        )?);
        // 实盘成交后把 pending 审计行补成 opened；否则总览「开 0」和 AI 否决率口径会失真。
        if let Err(error) = crate::schema::backfill_opened_signals(&tx) {
            tracing::warn!(%error, "回填已开仓信号失败，不影响交易");
        }
        preview_value["engine_enabled"] = serde_json::json!(engine_is_enabled);
        preview_value["executed"] = serde_json::json!(executed);
        preview_value["venue_closed"] = serde_json::json!(venue_closed);
        preview_value["halt_flatten"] = serde_json::json!(halt_flatten);
        // 周期尾推进 regime 状态机并切换AI 调参；失败只告警，不阻断本轮。
        if let Err(error) = apply_regime_transition(&tx, mode) {
            tracing::warn!(%error, %mode, "regime 切换处理失败，不影响本轮周期");
        }

        upsert_state(
            &tx,
            &format!("cycle_preview.{mode}"),
            &serde_json::to_string(&preview_value).map_err(|e| e.to_string())?,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        drop(conn);
        if let Err(error) = crate::shadow_backtest::maybe_run_daily(&self.db) {
            tracing::debug!(%error, "影子回测每日任务失败");
        }
        self.record_phase("apply", elapsed_ms(t_apply));
        self.publish_cycle_events(mode, snapshot, &executed);
        if halt_flatten {
            self.events.record(
                "warn",
                "risk",
                if mode == "demo" {
                    "风控熔断，已按 close_on_halt 平掉全部仓位"
                } else {
                    "风控熔断，已按 close_on_halt 请求平掉全部仓位"
                },
                json!({"mode": mode, "reason": preview_value["skipped"].clone()}),
            );
        }
        self.spawn_reviews(&review_ids);
        Ok(plans)
    }

    /// 把本轮的账户、持仓、订单变化推给前端。
    fn publish_cycle_events(
        &self,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
        executed: &[Value],
    ) {
        for item in executed {
            let symbol = item.get("symbol").and_then(Value::as_str).unwrap_or("");
            if symbol.is_empty() {
                continue;
            }
            let side = item.get("side").and_then(Value::as_str).unwrap_or("");
            let reason = item.get("reason").and_then(Value::as_str).unwrap_or("fill");
            self.events.record(
                "info",
                "trade",
                &format!("{symbol} {reason} {side}"),
                serde_json::json!({"mode": mode, "symbol": symbol, "side": side, "detail": item}),
            );
        }
        self.events.publish(
            "account",
            serde_json::json!({
                "mode": mode,
                "equity": snapshot.account.equity,
                "available_balance": snapshot.account.available_balance,
                "positions": snapshot.positions.len(),
                "open_orders": snapshot.open_orders.len(),
                "ts": crate::now(),
            }),
        );
        self.events.publish(
            "positions",
            serde_json::json!({"mode": mode, "positions": snapshot.positions}),
        );
        self.events.publish(
            "orders",
            serde_json::json!({"mode": mode, "orders": snapshot.open_orders}),
        );
    }

    /// 有界并发映射，结果顺序与输入严格一致。
    ///
    /// 只用本地线程池：扫描阶段已经拿到快照，指标计算是纯 CPU，
    /// 不能在这里额外打交易所接口。并发度上限 20，避免池子被扫描线程占满。
    fn map_bounded<T, R, F>(items: &[T], concurrency: usize, map: F) -> Vec<R>
    where
        T: Sync,
        R: Send,
        F: Fn(&T) -> R + Sync,
    {
        let workers = concurrency.clamp(1, 20).min(items.len());
        if workers <= 1 {
            return items.iter().map(&map).collect();
        }
        let chunk = items.len().div_ceil(workers);
        let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
        std::thread::scope(|scope| {
            for (chunk_items, chunk_slots) in items.chunks(chunk).zip(slots.chunks_mut(chunk)) {
                let map = &map;
                scope.spawn(move || {
                    for (item, slot) in chunk_items.iter().zip(chunk_slots.iter_mut()) {
                        *slot = Some(map(item));
                    }
                });
            }
        });
        slots.into_iter().flatten().collect()
    }

    /// 限价开仓优先挂对手盘最优价：买单挂买一，卖单挂卖一。
    /// 没有可信盘口（<=0 或非有限）时退回标记价，宁可挂不上也不追价。
    fn limit_entry_price(side: &str, bid: f64, ask: f64, mark: f64) -> f64 {
        let book = if side == "BUY" { bid } else { ask };
        if book.is_finite() && book > 0.0 {
            book
        } else {
            mark
        }
    }

    /// AI 建议限价只在「方向正确且贴近现价」时采用，否则回退宿主挂单价。
    /// 先按交易所 tick 归整：买单向下、卖单向上，归整后再复核一次，
    /// 避免归整把价格推出容差或推成反向。tick 不可信（<=0/非有限）时保留原值，
    /// 依赖下游 `SymbolFilter::format_price` 按小数位归整（后续项：归整下沉到下单出口）。
    fn preferred_limit_price(side: &str, mark: f64, ai_entry_price: f64, tick: f64) -> Option<f64> {
        Self::limit_price_with_tolerance(
            side,
            mark,
            ai_entry_price,
            tick,
            PREFERRED_ENTRY_TOLERANCE,
        )
    }

    fn limit_price_with_tolerance(
        side: &str,
        mark: f64,
        candidate: f64,
        tick: f64,
        tolerance: f64,
    ) -> Option<f64> {
        if !mark.is_finite() || mark <= 0.0 {
            return None;
        }
        if !candidate.is_finite() || candidate <= 0.0 {
            return None;
        }
        if side != "BUY" && side != "SELL" {
            return None;
        }
        if (candidate - mark).abs() / mark > tolerance {
            return None;
        }
        if (side == "BUY" && candidate > mark) || (side == "SELL" && candidate < mark) {
            return None;
        }
        let price = if tick.is_finite() && tick > 0.0 {
            if side == "BUY" {
                crate::live::floor_to_step(candidate, tick)
            } else {
                crate::live::ceil_to_step(candidate, tick)
            }
        } else {
            candidate
        };
        if !price.is_finite() || price <= 0.0 {
            return None;
        }
        if (price - mark).abs() / mark > tolerance {
            return None;
        }
        if (side == "BUY" && price > mark) || (side == "SELL" && price < mark) {
            return None;
        }
        Some(price)
    }

    /// 开仓成交费率：只做 Maker 的限价开仓用 maker 费率，其余（市价开仓、
    /// 平仓、保护单）一律 taker，保证 positions/trades 的手续费口径一致。
    fn plan_fee_rate(plan: &LivePlan, taker_rate: f64, maker_rate: f64) -> f64 {
        if matches!(plan.purpose.as_str(), "entry") && plan.order_type.is_post_only() {
            maker_rate
        } else {
            taker_rate
        }
    }

    /// 实盘开仓单是否还挂着。未成交的限价单不会写 positions，
    /// 只看仓位会重复挂单，所以必须回查订单表。
    fn live_entry_inflight(tx: &rusqlite::Transaction<'_>, symbol: &str) -> Result<bool, String> {
        tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orders WHERE mode='live' AND purpose='entry' AND symbol=?1 \
         AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED'))",
        [symbol],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
    }

    /// 实盘救援/对冲腿的开仓计划。
    ///
    /// 同向救援腿在交易所会合并进主仓，成交后由 `settle_live` 并入主仓数量；
    /// 反向对冲腿在双向模式下是独立仓位，单向模式下由 `run_live_with` 退化为减仓。
    fn live_leg_plans(
        tx: &rusqlite::Transaction<'_>,
        strategy: &Value,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<Vec<LivePlan>, String> {
        let cfg = crate::rescue::LegConfig::from_strategy(strategy);
        if !cfg.any_enabled() {
            return Ok(Vec::new());
        }

        let rows = open_leg_rows(tx, "live")?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let symbols: Vec<String> = rows.iter().map(|row| row.symbol.clone()).collect();
        let filters = crate::live::load_filters(tx, &symbols);

        // 挂单中的腿不重复发：市价单通常立即成交，但未成交时不能每轮再补一张。
        let mut pending: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT DISTINCT symbol,purpose FROM orders WHERE mode='live' \
                     AND purpose IN ('profit_hedge','loss_hedge') \
                     AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED','ACCEPTED')",
                )
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| error.to_string())?;
            for item in mapped {
                pending.insert(item.map_err(|error| error.to_string())?);
            }
        }
        // 已存在的反向对冲腿数量（含已平仓，保证每个主仓只对冲一次）。
        let hedge_count = load_hedge_counts(tx, "live")?;

        let mut plans = Vec::new();
        for row in &rows {
            let kind = crate::rescue::leg_type(&row.features);
            if !kind.is_empty() && kind != "main" {
                continue;
            }
            let Some(mark) = mark_price_of(snapshot, &row.symbol) else {
                continue;
            };
            let filter = filters.get(&row.symbol).copied().unwrap_or_default();
            let hedge_count = hedge_count.get(&row.id).copied().unwrap_or(0);

            if hedge_count == 0 && !pending.contains(&(row.symbol.clone(), "loss_hedge".to_string()))
            {
                if let Some(hedge) = crate::rescue::loss_hedge_proposal(
                    &row.side,
                    row.qty,
                    row.entry,
                    row.sl,
                    mark,
                    &cfg,
                    filter.qty_step,
                    filter.min_qty,
                ) {
                    if let Some(plan) = hedge_live_plan(row, &hedge, "loss_hedge", mark, &filter) {
                        plans.push(plan);
                    }
                }
            }

            if hedge_count == 0
                && !pending.contains(&(row.symbol.clone(), "profit_hedge".to_string()))
            {
                if let Some(hedge) = crate::rescue::profit_hedge_proposal(
                    &row.side,
                    row.qty,
                    row.entry,
                    row.sl,
                    row.tp,
                    mark,
                    &cfg,
                    filter.qty_step,
                    filter.min_qty,
                ) {
                    if let Some(plan) = hedge_live_plan(row, &hedge, "profit_hedge", mark, &filter) {
                        plans.push(plan);
                    }
                }
            }
        }
        Ok(plans)
    }

    /// 主仓已平掉的反向对冲腿：生成 reduce-only 平仓计划。
    fn live_orphan_hedge_plans(
        tx: &rusqlite::Transaction<'_>,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<Vec<LivePlan>, String> {
        let rows: Vec<(String, String, f64, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT p.symbol,p.side,COALESCE(p.qty,0),\
                     COALESCE(CASE WHEN json_valid(p.features) \
                       THEN json_extract(p.features,'$.parent_position_id') END,0) \
                     FROM positions p WHERE p.mode='live' AND p.status='open' AND p.qty>0 \
                     AND CASE WHEN json_valid(p.features) \
                       THEN json_extract(p.features,'$.leg_type') END='hedge'",
                )
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let mut plans = Vec::new();
        for (symbol, side, qty, parent_id) in rows {
            if parent_open(tx, parent_id)? {
                continue;
            }
            let pending: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orders WHERE mode='live' AND symbol=?1 \
                     AND purpose='hedge_parent_closed' \
                     AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED'))",
                    [symbol.as_str()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if pending {
                continue;
            }
            let Some(market) = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == symbol)
            else {
                continue;
            };
            plans.push(LivePlan {
                symbol,
                position_side: side.clone(),
                side: if side == "long" {
                    "SELL".to_string()
                } else {
                    "BUY".to_string()
                },
                qty,
                purpose: crate::exit_reason::ExitReason::HedgeParentClosed
                    .as_str()
                    .to_string(),
                mark_price: market.mark_price,
                order_type: LiveOrderType::Market,
                price: None,
                entry: None,
                features: None,
                decision_id: None,
            });
        }
        Ok(plans)
    }

    /// 实盘要发的订单：只把管仓动作翻译成反向 reduce-only 市价单。
    fn live_plans(
        symbols: &[String],
        positions: &[crate::manage::ManagedPosition],
        report: &crate::cycle::CycleReport,
        inflight: &std::collections::BTreeSet<String>,
    ) -> Vec<LivePlan> {
        symbols
            .iter()
            .zip(positions.iter())
            .zip(report.manage.iter())
            .filter(|((symbol, _), _)| !inflight.contains(*symbol))
            .filter_map(|((symbol, position), action)| {
                let (qty, purpose) = match action {
                    crate::manage::ManageAction::Close { reason } => (position.qty, reason.clone()),
                    crate::manage::ManageAction::ModelReduce { qty } => (
                        *qty,
                        crate::exit_reason::ExitReason::ModelReduce
                            .as_str()
                            .to_string(),
                    ),
                    crate::manage::ManageAction::PartialTakeProfit { qty } => (
                        *qty,
                        crate::exit_reason::ExitReason::PartialTakeProfit
                            .as_str()
                            .to_string(),
                    ),
                    crate::manage::ManageAction::AdlReduce { qty } => (
                        *qty,
                        crate::exit_reason::ExitReason::AdlReduce.as_str().to_string(),
                    ),
                    crate::manage::ManageAction::LiquidationReduce { qty } => (
                        *qty,
                        crate::exit_reason::ExitReason::LiquidationReduce
                            .as_str()
                            .to_string(),
                    ),
                    crate::manage::ManageAction::Hold
                    | crate::manage::ManageAction::MoveToBreakeven { .. } => return None,
                };
                if !position.qty.is_finite() || position.qty <= 0.0 {
                    return None;
                }
                Some(LivePlan {
                    symbol: symbol.clone(),
                    position_side: position.side.clone(),
                    side: if position.side == "long" {
                        "SELL".to_string()
                    } else {
                        "BUY".to_string()
                    },
                    qty,
                    purpose,
                    mark_price: position.mark_price,
                    order_type: LiveOrderType::Market,
                    price: None,
                    entry: None,
                    features: None,
                    decision_id: None,
                })
            })
            .collect()
    }

    /// 扫描并发度：界面配置 1..20，0 或非法值回退 1。
    /// 并发只作用于本地指标/候选计算，不放大交易所请求。
    fn scan_concurrency_of(engine: &Value) -> usize {
        let parsed = engine
            .get("scan_concurrency")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 1.0)
            .map(|value| value.floor() as usize);
        parsed.unwrap_or(1).clamp(1, 20)
    }

    /// 扫描闸门配置；参数缺失时使用内部默认值。
    fn scan_gates_of(strategy: &Value) -> crate::scan::ScanGates {
        crate::scan::ScanGates {
            atr_pct_min: strategy["atr_pct_min"]
                .as_f64()
                .unwrap_or(crate::scan::ATR_PCT_MIN),
            atr_pct_max: strategy["atr_pct_max"]
                .as_f64()
                .unwrap_or(crate::scan::ATR_PCT_MAX),
            volume_ratio_min: strategy["volume_ratio_min"]
                .as_f64()
                .unwrap_or(crate::scan::VOLUME_RATIO_MIN),
            min_24h_quote_volume: strategy["min_24h_quote_volume"]
                .as_f64()
                .unwrap_or(crate::scan::MIN_24H_QUOTE_VOLUME),
            spread_bps_max: strategy["max_spread_bps"]
                .as_f64()
                .unwrap_or(crate::scan::SPREAD_BPS_MAX),
            funding_veto_bps: strategy["funding_veto_bps"]
                .as_f64()
                .unwrap_or(crate::scan::FUNDING_VETO_BPS),
        }
    }

    fn timeframe_ms(strategy: &Value) -> Result<i64, String> {
        let minutes: i64 = match strategy["timeframe"].as_str().unwrap_or("4h") {
            "1m" => 1,
            "3m" => 3,
            "5m" => 5,
            "15m" => 15,
            "30m" => 30,
            "1h" => 60,
            "2h" => 120,
            "4h" => 240,
            "6h" => 360,
            "8h" => 480,
            "12h" => 720,
            "1d" => 1_440,
            "3d" => 4_320,
            "1w" => 10_080,
            _ => return Err("策略 K 线周期无效".into()),
        };
        Ok(minutes * 60_000)
    }

    fn risk_settings(tx: &rusqlite::Transaction<'_>) -> Result<Value, String> {
        // 合并默认组：新增的配置键（如 min_reward_risk_ratio / range_entry_edge）
        // 对存量库立即可见，不需要把阈值或名单写死在代码里。
        Ok(crate::settings_api::group_value_public(tx, "risk"))
    }

    /// 装载可撮合的持仓。
    ///
    /// 三类别跳过：订单状态对不上的标的、没有行情快照的标的、K 线停更的标的。
    /// 停更行情上的标记价不是当前价，拿它触发止损等于赌运气。
    /// 顺带把本轮的标记价和最有利价格写回库，移动止损才有峰值可用。
    fn managed_positions(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,

        now_ms: i64,
        interval_ms: i64,
        max_age_ms: f64,
    ) -> Result<(Vec<String>, Vec<crate::manage::ManagedPosition>, Vec<i64>), String> {
        let model_state = load_model_signal_state(tx, mode)?;
        let rows = {
            let mut stmt = tx
                .prepare(
"SELECT id,symbol,side,qty,entry_price,sl_price,tp_price,peak_price,COALESCE(trough_price,0),\
                     initial_sl_price,signal_score,partial_taken_at,opened_at,COALESCE(leverage,1),\
                     COALESCE(features,'') \
                     FROM positions \
                     WHERE mode=?1 AND status='open' ORDER BY opened_at,id",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([mode], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(9)?.unwrap_or(0.0),
                        row.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
                        row.get::<_, Option<i64>>(11)?,
                        row.get::<_, Option<i64>>(12)?.unwrap_or(0),
                        row.get::<_, Option<f64>>(13)?.unwrap_or(1.0),
                        row.get::<_, Option<String>>(14)?.unwrap_or_default(),
                    ))
                })
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let mut symbols = Vec::new();
        let mut positions = Vec::new();
        let mut position_ids = Vec::new();
        for (
            id,
            symbol,
            side,
            qty,
            entry,
            sl,
            tp,
            peak,
            trough,
            initial_sl,
            signal_score,
            partial,
            opened_at,
            leverage,
            features,
        ) in rows
        {
            // 交易所已无该仓位、正在等归因窗口：不要按本地行情再生成管仓单，
            // 否则会对一个不存在的仓位反复发平仓请求。
            if mode == "live" {
                let marker = format!("venue_missing.live.{symbol}.{side}");
                let pending = tx
                    .query_row("SELECT 1 FROM engine_state WHERE key=?1", [&marker], |_| {
                        Ok(())
                    })
                    .optional()
                    .map_err(|error| error.to_string())?
                    .is_some();
                if pending {
                    continue;
                }
            }
            let Some(market) = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == symbol)
            else {
                continue;
            };
            let Some(last) = market.candles.last() else {
                continue;
            };
            if !crate::providers::candles_are_fresh(&market.candles, interval_ms, now_ms) {
                continue;
            }
            let age_ms = now_ms.saturating_sub(last.close_time);
            if age_ms < 0 || age_ms as f64 > max_age_ms {
                continue;
            }
            let mark = market.mark_price;
            if !mark.is_finite() || mark <= 0.0 {
                continue;
            }
            let peak = if peak > 0.0 {
                if side == "long" {
                    peak.max(mark)
                } else {
                    peak.min(mark)
                }
            } else if side == "long" {
                entry.max(mark)
            } else {
                entry.min(mark)
            };
            let trough = if trough > 0.0 {
                if side == "long" {
                    trough.min(mark)
                } else {
                    trough.max(mark)
                }
            } else {
                entry
            };
            tx.execute(
                "UPDATE positions SET mark_price=?1, peak_price=?2, trough_price=?3 WHERE id=?4",
                (mark, peak, trough, id),
            )
            .map_err(|error| error.to_string())?;
            // 信号反转要看当轮方向分：优先用本轮模型信号，模型无该标的时沿用开仓分数。
            let score = model_state
                .as_ref()
                .filter(|state| state.available)
                .and_then(|state| state.signals.iter().find(|signal| signal.symbol == symbol))
                .map(|signal| match signal.action {
                    nanoquant_model_sdk::Action::Long => signal.score,
                    nanoquant_model_sdk::Action::Short => -signal.score,
                    nanoquant_model_sdk::Action::Flat => 0.0,
                })
                .unwrap_or(signal_score);
            // 对冲腿不跟随主仓模型方向：否则模型仍看多时空腿会被“信号反转”立刻平掉。
            let score = if crate::rescue::leg_type(&features) == "hedge" {
                0.0
            } else {
                score
            };

            symbols.push(symbol);
            position_ids.push(id);
            // opened_at=1 等历史脏数据按“未知开仓时间”处理；
            // 否则最长持仓规则会把时间戳异常的老仓位当成超时仓强平。
            const MIN_SANE_OPEN_TS: i64 = 1_577_836_800; // 2020-01-01 UTC
            let opened_at = if opened_at >= MIN_SANE_OPEN_TS {
                opened_at
            } else {
                0
            };
            let age_sec = if opened_at > 0 {
                crate::now().saturating_sub(opened_at)
            } else {
                0
            };
            positions.push(crate::manage::ManagedPosition {
                side,
                entry_price: entry,
                mark_price: mark,
                peak_price: peak,
                sl_price: sl,
                initial_sl: if initial_sl > 0.0 { initial_sl } else { sl },
                tp_price: tp,
                qty,
                partial_taken: partial.is_some(),
                score,
                age_sec,
                leverage,
                held_minutes: age_sec as f64 / 60.0,
            });
        }
        Ok((symbols, positions, position_ids))
    }

    /// 交易所已经不在的仓位：按标记价补记平仓。
    ///
    /// 保护单在交易所被触发时，引擎没走平仓流程；只把本地状态改成 closed
    /// 会让成交表和复盘漏掉这笔，所以走同一条结算路径补记。
    fn close_missing_positions(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<Vec<Value>, String> {
        if mode != "live" {
            return Ok(Vec::new());
        }
        let venue: std::collections::BTreeSet<(&str, &str)> = snapshot
            .positions
            .iter()
            .filter(|position| position.qty > 0.0)
            .map(|position| (position.symbol.as_str(), position.side.as_str()))
            .collect();
        let locals: Vec<(String, String, f64, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT symbol,side,COALESCE(mark_price,0),opened_at FROM positions \
                     WHERE mode='live' AND status='open'",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        if locals.is_empty() {
            return Ok(Vec::new());
        }
        let now = crate::now();
        let fee_rate = Self::risk_settings(tx)?["fee_rate_taker"]
            .as_f64()
            .unwrap_or(0.0005);
        let mut closed = Vec::new();
        for (symbol, side, stored_mark, opened_at) in locals {
            if opened_at > 0 && now.saturating_sub(opened_at) < 180 {
                continue;
            }
            let marker = format!("venue_missing.live.{symbol}.{side}");
            if venue.contains(&(symbol.as_str(), side.as_str())) {
                // 仓位仍在交易所：清掉缺失标记，避免影响下一次开仓。
                let _ = tx.execute("DELETE FROM engine_state WHERE key=?1", [&marker]);
                continue;
            }
            // 先给 15s 归因任务留出窗口，让它按交易所真实成交价平仓；
            // 只有连续 60s 都没能归因时，才退回标记价补记。
            let missing_since = tx
                .query_row(
                    "SELECT value FROM engine_state WHERE key=?1",
                    [&marker],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                .and_then(|value| value.parse::<i64>().ok());
            match missing_since {
                None => {
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO engine_state(key,value,updated_at) VALUES(?1,?2,?3)",
                        rusqlite::params![marker, now.to_string(), now],
                    );
                    continue;
                }
                Some(since) if now.saturating_sub(since) < 60 => continue,
                Some(_) => {}
            }

            let mark = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == symbol)
                .map(|market| market.mark_price)
                .filter(|price| price.is_finite() && *price > 0.0)
                .unwrap_or(stored_mark);
            // 没有可信价格就不动账本：宁可下一轮再对，也不能写一个假出场价。
            if !(mark.is_finite() && mark > 0.0) {
                continue;
            }
            if crate::execution::close_venue_position_tx(
                tx,
                "live",
                crate::now(),
                fee_rate,
                &symbol,
                &side,
                mark,
                "venue_sync",
            )? {
                let _ = tx.execute("DELETE FROM engine_state WHERE key=?1", [&marker]);
                closed.push(serde_json::json!({
                    "symbol": symbol,
                    "side": side,
                    "exit_price": mark,
                    "reason": "venue_sync",
                }));
            }
        }
        Ok(closed)
    }

    /// 交易所已不在的仓位：按真实成交归因。
    ///
    /// 本地自己的订单 purpose 最可信（止损/止盈/部分止盈都是引擎发的）；
    /// 认不出时由 `exit_attribution` 看交易所订单类型。
    fn local_exit_purposes(&self, symbol: &str) -> std::collections::BTreeMap<String, String> {
        let Ok(conn) = self.db.conn.lock() else {
            return Default::default();
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT exchange_order_id, purpose FROM orders \
             WHERE mode='live' AND symbol=?1 AND exchange_order_id != '' \
             ORDER BY ts DESC LIMIT 50",
        ) else {
            return Default::default();
        };
        let Ok(rows) = stmt.query_map([symbol], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            return Default::default();
        };
        rows.flatten().collect()
    }

    /// 快速对账：只拉交易所持仓，关闭本地已不存在的实盘仓位。
    ///
    /// 用户可能在币安 App 手动平仓，不经过引擎；主周期默认 600 秒，
    /// 这里每 15 秒对一次，避免总览长时间显示幽灵仓位。
    async fn sync_venue_positions(&self) -> Result<Vec<Value>, String> {
        let mode = self
            .db
            .conn
            .lock()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT value FROM engine_state WHERE key='mode'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                .filter(|mode| !mode.is_empty())
            })
            .or_else(|| {
                self.db
                    .setting("engine")
                    .ok()
                    .flatten()
                    .and_then(|engine| engine["mode"].as_str().map(str::to_string))
            })
            .unwrap_or_else(|| "demo".to_string());
        if mode != "live" {
            return Ok(Vec::new());
        }
        let creds = self.live_credentials()?;
        let data = self
            .db
            .setting("data")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        let locals: Vec<(String, String, f64, i64)> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT symbol, side, COALESCE(mark_price,0), opened_at FROM positions \
                     WHERE mode='live' AND status='open'",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let symbols: Vec<String> = if locals.is_empty() {
            // 本地账本为空时仍必须去交易所取仓，否则永远无法接管已有持仓；
            // provider 构造需要一个标的列表，这里用当前标的池兜底。
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let mut stmt = conn
                .prepare("SELECT symbol FROM trading_symbols WHERE enabled!=0 ORDER BY symbol")
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        } else {
            locals
                .iter()
                .map(|(symbol, _, _, _)| symbol.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let provider = crate::providers::BinanceProvider::with_symbols(
            &creds.base,
            symbols,
            creds.api_key.clone(),
            creds.secret.clone(),
        )
        .map_err(|error| match error {
            crate::providers::ProviderError::Timeout => "交易所持仓快照超时".to_string(),
            crate::providers::ProviderError::Unavailable(message)
            | crate::providers::ProviderError::InvalidData(message) => message,
        })?
        .with_backups(crate::providers::configured_backup_urls(&data, "live"));
        // 用户数据流持仓缓存新鲜时不再 REST 拉 positionRisk；过期或环境不匹配才回退。
        let cached_positions = if crate::user_stream::env_matches(true) {
            crate::user_stream::positions(crate::now_millis())
        } else {
            None
        };
        let venue = match cached_positions {
            Some(cached) if !cached.is_empty() || locals.is_empty() => cached,
            _ => provider
                .positions_only()
                .await
                .map_err(|error| match error {
                    crate::providers::ProviderError::Timeout => "交易所持仓快照超时".to_string(),
                    crate::providers::ProviderError::Unavailable(message)
                    | crate::providers::ProviderError::InvalidData(message) => message,
                })?,
        };
        let now = crate::now();
        // 交易所存在、本地缺失：接管成正式仓位，否则总览会完全看不到这笔风险。
        let local_keys: std::collections::BTreeSet<(String, String)> = locals
            .iter()
            .map(|(symbol, side, _, _)| (symbol.clone(), side.clone()))
            .collect();
        let adoptable: Vec<_> = venue
            .iter()
            .filter(|position| {
                position.qty > 0.0
                    && !local_keys.contains(&(position.symbol.clone(), position.side.clone()))
            })
            .collect();
        if !adoptable.is_empty() {
            let fallback_leverage = self
                .db
                .setting("risk")
                .ok()
                .flatten()
                .and_then(|risk| risk["local_leverage_base"].as_f64())
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(8.0);
            // 先把标记价取好，避免持有数据库锁时做网络请求。
            let mut marks = Vec::with_capacity(adoptable.len());
            for position in &adoptable {
                let mark = provider
                    .mark_price(&position.symbol)
                    .await
                    .ok()
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(position.entry_price);
                marks.push(mark);
            }
            let mut conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let tx = conn.transaction().map_err(|error| error.to_string())?;
            let mut adopted = Vec::new();
            for (index, position) in adoptable.iter().enumerate() {
                // 刚由信号翻转/止盈止损平掉的仓位，交易所回报可能还会短暂显示；
                // 这种情况下再次接管会生成第二笔 venue_sync 平仓，必须跳过。
                let recently_closed: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM trades WHERE mode='live' AND symbol=?1 \
                         AND side=?2 AND closed_at>=?3)",
                        rusqlite::params![position.symbol, position.side, now.saturating_sub(600)],
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                if recently_closed {
                    continue;
                }
                // 对冲腿买单还在途：等 reconcile_pending 按腿账结算，
                // 否则这里先接管、那边再插一条，会凭空多出一条反向仓。
                let pending_hedge: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM orders WHERE mode='live' AND symbol=?1 \
                         AND purpose='profit_hedge' \
                         AND side=CASE ?2 WHEN 'long' THEN 'SELL' ELSE 'BUY' END \
                         AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED'))",
                        (position.symbol.as_str(), position.side.as_str()),
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                if pending_hedge {
                    continue;
                }
                let leverage = tx
                    .query_row(
                        "SELECT leverage FROM positions WHERE mode='live' AND symbol=?1 \
                         ORDER BY id DESC LIMIT 1",
                        [position.symbol.as_str()],
                        |row| row.get::<_, Option<f64>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .flatten()
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(fallback_leverage);
                // 部分成交先被持仓同步接管时，开仓单仍是 PARTIALLY_FILLED/NEW，
                // 从 entry_terms 取回原始止损/止盈，避免仓位裸奔到下一主周期。
                let entry_terms: Option<EntryTerms> = {
                    let client_order_id: Option<String> = tx
                        .query_row(
                            "SELECT client_order_id FROM orders WHERE mode='live' AND symbol=?1 \
                             AND purpose='entry' \
                             AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED') \
                             ORDER BY id DESC LIMIT 1",
                            [position.symbol.as_str()],
                            |row| row.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    client_order_id.and_then(|client_order_id| {
                        tx.query_row(
                            "SELECT value FROM engine_state WHERE key=?1",
                            [format!("entry_terms.{client_order_id}")],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .and_then(|raw| serde_json::from_str::<EntryTerms>(&raw).ok())
                    })
                };
                let stop = entry_terms.as_ref().map_or(0.0, |terms| terms.stop);
                let take_profit = entry_terms.as_ref().map_or(0.0, |terms| terms.take_profit);
                let score = entry_terms.as_ref().map_or(0.0, |terms| terms.score);
                let leverage = entry_terms
                    .as_ref()
                    .map(|terms| terms.leverage)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(leverage);
                let margin = position.qty * position.entry_price / leverage;
                let mark = marks[index];
                let features = serde_json::json!({
                    "adopted_venue": true,
                    "symbol": position.symbol,
                    "side": position.side,
                    "qty": position.qty,
                    "entry_price": position.entry_price,
                    "mark_price": mark,
                    "adopted_at": now,
                })
                .to_string();
                tx.execute(
                    "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,margin,\
                     sl_price,tp_price,peak_price,trough_price,initial_sl_price,signal_score,\
                     opened_at,closed_at,exit_price,exit_reason,realized_pnl,fees,status,mode,\
                     venue_unrealized,venue_ts,partial_taken_at,ai_reason,entry_slippage_bps,\
                     trade_id,invalidation_price,features) \
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?4,?4,?8,?10,?11,0,0,'',0,0,'open','live',\
                     0,0,0,'',0,0,NULL,?12)",
                    rusqlite::params![
                        position.symbol,
                        position.side,
                        position.qty,
                        position.entry_price,
                        mark,
                        leverage,
                        margin,
                        stop,
                        take_profit,
                        score,
                        now,
                        features,
                    ],
                )
                .map_err(|error| format!("接管交易所持仓失败: {error}"))?;
                // 交易所仍有仓，说明之前的本地“已平仓”是快照竞态；
                // 连带清掉这笔误平仓写入的标的冷却，避免接管后仍被冷却挡住。
                let _ = tx.execute(
                    "DELETE FROM cooldowns WHERE symbol=?1 AND kind='symbol'",
                    [position.symbol.as_str()],
                );
                adopted.push(serde_json::json!({
                    "symbol": position.symbol,
                    "side": position.side,
                    "qty": position.qty,
                    "entry_price": position.entry_price,
                }));
            }
            tx.commit().map_err(|error| error.to_string())?;
            // EventBus::record 会再次获取主连接锁；必须先释放 conn，
            // 否则同一线程重复加锁会把整个进程锁死（交易所持仓接管触发过）。
            drop(conn);
            self.events.record(
                "warn",
                "reconcile",
                "交易所存在本地未记录持仓，已接管",
                serde_json::json!({ "adopted": adopted }),
            );
        }
        let venue_keys: std::collections::BTreeSet<(&str, &str)> = venue
            .iter()
            .filter(|position| position.qty > 0.0)
            .map(|position| (position.symbol.as_str(), position.side.as_str()))
            .collect();
        let fee_rate = self
            .db
            .setting("risk")
            .ok()
            .flatten()
            .and_then(|risk| risk["fee_rate_taker"].as_f64())
            .unwrap_or(0.0005);
        let mut closed = Vec::new();
        let mut review_ids = Vec::new();
        let gateway = crate::live::HttpGateway::new();
        let mut gate = crate::submit::BanGate::with_until(0);
        for (symbol, side, stored_mark, opened_at) in locals {
            // 刚开仓的 180 秒内，交易所快照/用户流可能还没反映新仓位；
            // 此时不能把本地仓位当“交易所已平仓”处理，否则会立即写假成交并进冷却。
            if opened_at > 0 && now.saturating_sub(opened_at) < 180 {
                continue;
            }
            if venue_keys.contains(&(symbol.as_str(), side.as_str())) {
                continue;
            }
            let mark = provider
                .mark_price(&symbol)
                .await
                .ok()
                .filter(|price| price.is_finite() && *price > 0.0)
                .unwrap_or(stored_mark);
            if !(mark.is_finite() && mark > 0.0) {
                continue;
            }
            // 交易所侧已无仓位：先匹配成交/条件单，再决定真实退出原因。
            // 成交查询失败只影响归因：已成交的交易所保护单仍能给出真实原因与成交价，
            // 只有连保护单都拿不到时才按标记价回退（并在证据里标记价格来源）。
            let start_ms = opened_at.saturating_mul(1000).saturating_sub(60_000);
            let mut attributed = None;
            // 保护单走 Algo 接口，触发后的成交单 orderId 与 algoId 不同，
            // 必须补查历史 Algo 单才能认出 stop_loss / take_profit。
            let algo_orders = crate::live::query_all_algo_orders(
                &mut gate,
                &gateway,
                &creds.base,
                &creds.api_key,
                &creds.secret,
                &symbol,
                start_ms,
                creds.recv_window_ms,
            )
            .await
            .unwrap_or_default();
            let local_purposes = self.local_exit_purposes(&symbol);
            match crate::live::query_user_trades(
                &mut gate,
                &gateway,
                &creds.base,
                &creds.api_key,
                &creds.secret,
                &symbol,
                start_ms,
                creds.recv_window_ms,
            )
            .await
            {
                Ok(trades) => {
                    let orders = crate::live::query_all_orders(
                        &mut gate,
                        &gateway,
                        &creds.base,
                        &creds.api_key,
                        &creds.secret,
                        &symbol,
                        start_ms,
                        creds.recv_window_ms,
                    )
                    .await
                    .unwrap_or_default();
                    attributed = crate::exit_attribution::attribute_exit(
                        &side,
                        opened_at,
                        &trades,
                        &orders,
                        &algo_orders,
                        &local_purposes,
                    );
                }
                Err(error) => {
                    tracing::warn!(%symbol, %error, "交易所成交查询失败，改用历史保护单归因");
                }
            }
            // 成交认不出来时，用已成交的历史保护单兜底：止损/止盈触发仍有真实原因与价格。
            if attributed.is_none() {
                attributed = crate::exit_attribution::attribute_exit_from_algo_orders(
                    &side,
                    opened_at,
                    &algo_orders,
                    &local_purposes,
                );
            }
            let (reason, exit_price, evidence) = match attributed {
                Some(exit) => (exit.reason, exit.exit_price, Some(exit.evidence)),
                None => (
                    "venue_sync".to_string(),
                    mark,
                    Some(serde_json::json!({
                        "price_source": "mark_fallback",
                        "detail": "交易所成交与保护单都拿不到，按标记价补记",
                    })),
                ),
            };
            let mut conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let tx = conn.transaction().map_err(|error| error.to_string())?;
            if crate::execution::close_venue_position_tx(
                &tx,
                "live",
                crate::now(),
                fee_rate,
                &symbol,
                &side,
                exit_price,
                &reason,
            )? {
                // 触发腿已经成交：把本地保护单推进到 FILLED，避免面板一直显示 ACCEPTED。
                if let Some(algo_id) = evidence
                    .as_ref()
                    .and_then(|value| value["algo_order"]["algoId"].as_str())
                    .filter(|id| !id.is_empty())
                {
                    let _ = tx.execute(
                        "UPDATE orders SET status='FILLED', price=?1 \
                         WHERE mode='live' AND symbol=?2 AND exchange_order_id=?3",
                        (exit_price, &symbol, algo_id),
                    );
                }
                tx.commit().map_err(|error| error.to_string())?;
                // 交易所止损/手动平仓也必须进入复盘与败率归因，
                // 否则快速对账路径会漏掉 observe_loss。
                if let Ok(Some(trade_id)) = conn
                    .query_row(
                        "SELECT id FROM trades WHERE mode='live' AND symbol=?1 AND side=?2 \
                         ORDER BY id DESC LIMIT 1",
                        (&symbol, &side),
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()
                {
                    review_ids.push(trade_id);
                }
                closed.push(serde_json::json!({
                    "symbol": symbol,
                    "side": side,
                    "exit_price": exit_price,
                    "reason": reason,
                    "evidence": evidence,
                }));
            }
        }
        if !review_ids.is_empty() {
            self.spawn_reviews(&review_ids);
        }
        if !closed.is_empty() {
            self.events.record(
                "warn",
                "engine",
                "交易所已平仓，已同步关闭本地仓位",
                serde_json::json!({ "closed": closed }),
            );
        }
        Ok(closed)
    }

    /// 一轮调度：对账、管仓、时段与扫描全部走 `cycle::run_cycle`。
    ///
    /// 这里只产出审计结果，不落订单。返回的预览已经是可直接序列化的 JSON，
    /// 避免调用方再解析一次字符串。
    fn run_cycle_state(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        strategy: &Value,
        snapshot: &crate::providers::TradingSnapshot,
        metrics: &std::collections::BTreeMap<&str, crate::providers::CandleMetrics>,
        engine_enabled: bool,
    ) -> Result<
        (
            Value,
            crate::cycle::CycleReport,
            Vec<String>,
            Vec<crate::manage::ManagedPosition>,
            Vec<i64>,
            Vec<crate::signal_audit::AuditSignal>,
            bool,
        ),
        String,
    > {
        let read = |sql: &str, key: &str| -> Result<Option<String>, String> {
            tx.query_row(sql, [key], |row| row.get(0))
                .optional()
                .map_err(|error| error.to_string())
        };
        let setting = |key| -> Result<Value, String> {
            read("SELECT value FROM app_settings WHERE key=?1", key)?
                .map(|raw| serde_json::from_str(&raw).map_err(|error| error.to_string()))
                .transpose()
                .map(|value| value.unwrap_or(Value::Null))
        };
        let state = |key| read("SELECT value FROM engine_state WHERE key=?1", key);
        let engine = setting("engine")?;
        let risk_cfg = Self::risk_settings(tx)?;
        let now_ms = crate::now_millis();
        let now = now_ms / 1_000;
        let local_now = now
            + engine["timezone_offset"]
                .as_i64()
                .unwrap_or(8)
                .clamp(-12, 14)
                * 3_600;
        let today: String = tx
            .query_row("SELECT date(?1, 'unixepoch')", [local_now], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        let equity_state = |key| -> Result<f64, String> {
            Ok(state(key)?
                .and_then(|raw| raw.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0))
        };
        let int_state = |key| -> Result<i64, String> {
            Ok(state(key)?
                .and_then(|raw| raw.parse::<i64>().ok())
                .unwrap_or(0))
        };
        // 日切锚点与权益峰值必须在这里维护。历史实现只读不写：`day_anchor` 从未落库，
        // `day_start_equity` 恒为 0，日内亏损闸门因此从未触发；`equity_peak` 只在手动重置时更新，
        // 最大回撤闸门用的是陈旧峰值（没点过重置就是 0，闸门整条跳过）。
        let equity = snapshot.account.equity;
        let day_start_equity = if state("day_anchor")?.as_deref() == Some(today.as_str()) {
            equity_state("day_start_equity")?
        } else {
            let anchor = if equity.is_finite() && equity > 0.0 {
                equity
            } else {
                0.0
            };
            upsert_state(tx, "day_anchor", &today)?;
            upsert_state(tx, "day_start_equity", &anchor.to_string())?;
            anchor
        };
        let peak_equity = {
            let stored = equity_state("equity_peak")?;
            if equity.is_finite() && equity > stored {
                upsert_state(tx, "equity_peak", &equity.to_string())?;
                equity
            } else {
                stored
            }
        };
        let risk = crate::risk::RiskInput {
            equity,
            day_start_equity,
            peak_equity,
            min_equity: risk_cfg["min_equity_usdt"].as_f64().unwrap_or(0.5),
            daily_loss_limit_pct: risk_cfg["daily_loss_limit_pct"].as_f64().unwrap_or(25.0),
            max_drawdown_pct: risk_cfg["max_drawdown_pct"].as_f64().unwrap_or(50.0),
            consecutive_losses: int_state("consecutive_losses")?,
            consecutive_loss_limit: risk_cfg["consecutive_loss_limit"]
                .as_i64()
                .unwrap_or(i64::MAX),
            cooldown_until: int_state("loss_halt_until")?,
            now,
            halted: state("halted")?.unwrap_or_default(),
        };
        let gates = Self::scan_gates_of(strategy);
        let interval_ms = Self::timeframe_ms(strategy)?;
        // data_stale_mult 只能收紧，不能放宽到允许缺最新一根收盘 K 线。
        let slack_ms = crate::providers::freshness_slack_ms(interval_ms);
        let max_age_ms = (interval_ms as f64
            * strategy["data_stale_mult"]
                .as_f64()
                .unwrap_or(DATA_STALE_MULT)
                .clamp(1.0, 20.0))
        .min((interval_ms + slack_ms) as f64);
        let max_gaps = strategy["max_data_gaps"]
            .as_u64()
            .unwrap_or(MAX_DATA_GAPS as u64)
            .min(20) as usize;

        let concurrency = Self::scan_concurrency_of(&engine);
        // 扫描排序直接使用本轮 NQ-QXQY 模型输出；模型不可用时 strength=0。
        let model_state = load_model_signal_state(tx, mode)?;
        let model_signals = model_state.as_ref().filter(|state| state.available);
        let candidates: Vec<_> = Self::map_bounded(&snapshot.markets, concurrency, |market| {
            let metric = &metrics[market.symbol.as_str()];
            let recent = &market.candles[market.candles.len() - 20..];
            let fresh = crate::providers::candles_are_fresh(&market.candles, interval_ms, now_ms)
                && recent.last().is_some_and(|candle| {
                    let age = now_ms.saturating_sub(candle.close_time);
                    age > 0 && age as f64 <= max_age_ms
                });
            let gaps = recent
                .windows(2)
                .filter(|pair| pair[1].close_time.saturating_sub(pair[0].close_time) != interval_ms)
                .count();
            let (strength, preview_side) = model_signals
                .and_then(|state| {
                    state.signals.iter().find(|signal| {
                        signal.symbol == market.symbol && signal.action.is_directional()
                    })
                })
                .map(|signal| (signal.score, Some(signal.action.as_str())))
                .unwrap_or((0.0, None));
            crate::scan::Candidate {
                symbol: market.symbol.clone(),
                data_ok: fresh && gaps <= max_gaps,
                atr_pct: metric.atr_pct,
                vol_ratio: metric.vol_ratio,
                quote_volume: market.quote_volume,
                spread_bps: market.spread_bps,
                funding_rate: market.funding_rate,
                strength,
                preview_side,
            }
        });
        let windows: Vec<String> = match engine.get("trading_windows") {
            None => vec!["00:00-24:00".into()],
            Some(value) => {
                serde_json::from_value(value.clone()).map_err(|_| "交易时段配置无效".to_string())?
            }
        };
        let (symbols, positions, position_ids) =
            Self::managed_positions(tx, mode, snapshot, now_ms, interval_ms, max_age_ms)?;
        let local: Vec<crate::reconcile::LocalPosition> = {
            let mut stmt = tx
                .prepare("SELECT symbol,mode,side,qty,entry_price FROM positions WHERE mode=?1 AND status='open'")
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([mode], |row| {
                    Ok(crate::reconcile::LocalPosition {
                        symbol: row.get(0)?,
                        mode: row.get(1)?,
                        side: row.get(2)?,
                        qty: row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                        entry_price: row.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                    })
                })
                .map_err(|error| error.to_string())?;
            // 缺开仓价就算不出盈亏，硬凑一个 0 会在对账里造出假数字。
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
                .into_iter()
                .filter(|position| position.qty > 0.0 && position.entry_price > 0.0)
                .collect()
        };
        let venue: Vec<_> = snapshot
            .positions
            .iter()
            .filter(|position| position.qty > 0.0)
            .map(|position| {
                // 从未结订单里找该标的的保护腿：STOP 记止损，TAKE_PROFIT 记止盈。
                // 都没找到说明交易所没返回保护信息，此时不能判裸仓。
                let stop = snapshot.open_orders.iter().find(|order| {
                    order.symbol == position.symbol
                        && order.client_order_id.starts_with("np")
                        && order.order_type.contains("STOP")
                });
                let take_profit = snapshot.open_orders.iter().find(|order| {
                    order.symbol == position.symbol
                        && order.client_order_id.starts_with("np")
                        && order.order_type.contains("TAKE_PROFIT")
                });
                let protection_known = stop.is_some() || take_profit.is_some();
                crate::reconcile::VenuePosition {
                    symbol: position.symbol.clone(),
                    side: position.side.clone(),
                    qty: position.qty,
                    mark_price: snapshot
                        .markets
                        .iter()
                        .find(|market| market.symbol == position.symbol)
                        .map_or(position.entry_price, |market| market.mark_price),
                    sl_price: stop.map_or(0.0, |order| order.stop_price),
                    tp_price: take_profit.map_or(0.0, |order| order.stop_price),
                    protection_known,
                }
            })
            .collect();
        let exit_prices: Vec<(String, f64)> = snapshot
            .markets
            .iter()
            .map(|market| (market.symbol.clone(), market.mark_price))
            .collect();
        let mut report = crate::cycle::run_cycle(&crate::cycle::CycleInput {
            enabled: engine_enabled,
            mode,
            now_minute: local_now.rem_euclid(86_400) / 60,
            windows: &windows,
            risk: &risk,
            venue: &venue,
            local: &local,
            fee_rate: risk_cfg["fee_rate_taker"].as_f64().unwrap_or(0.0005),
            exit_prices: &exit_prices,
            closing: &[],
            positions: &positions,
            manage_cfg: &Self::manage_config(strategy, &risk_cfg),
            candidates: &candidates,
            scan_gates: &gates,
            budget: engine["max_symbols_per_cycle"].as_u64().unwrap_or(12) as usize,
        });
        // S5：清算级联风控开关——级联期间暂停该标的新开仓（apply_entries 检查），
        // 并对级联同向持仓主动降仓；与 X4 ADL 防护按不同风险来源各自生效。
        let exit_cfg = crate::exit_model::ExitModelConfig::load(tx);
        if exit_cfg.is_model() {
            for action in report.manage.iter_mut() {
                *action = crate::manage::ManageAction::Hold;
            }
        }
        if !exit_cfg.is_model() {
            let liquidation_cfg = crate::liquidation_risk::LiquidationRiskCfg::from_risk(&risk_cfg);
            if liquidation_cfg.enabled && liquidation_cfg.reduce_ratio > 0.0 {
                let filters = crate::live::load_filters(tx, &symbols);
                enforce_liquidation_cascade(
                    tx,
                    mode,
                    snapshot,
                    &symbols,
                    &positions,
                    &position_ids,
                    &mut report.manage,
                    &liquidation_cfg,
                    &filters,
                    now,
                    now_ms,
                )?;
            }
            // X4：ADL 防护的每仓位冷却与实盘告警；命中后仍保留减仓动作。
            let adl_threshold = risk_cfg["adl_reduce_score_pct"]
                .as_f64()
                .unwrap_or(0.0)
                .max(0.0);
            if adl_threshold > 0.0 {
                let cooldown_minutes = risk_cfg["adl_reduce_cooldown_minutes"]
                    .as_f64()
                    .unwrap_or(60.0);
                let reduce_ratio = risk_cfg["adl_reduce_ratio"]
                    .as_f64()
                    .unwrap_or(0.25)
                    .clamp(0.0, 1.0);
                enforce_adl_guard(
                    tx,
                    mode,
                    &symbols,
                    &positions,
                    &position_ids,
                    &mut report.manage,
                    cooldown_minutes,
                    adl_threshold,
                    reduce_ratio,
                    now,
                )?;
            }
        }
        let model_unavailable_block = if exit_cfg.mode != crate::exit_model::ExitMode::Rules
            && exit_cfg.block_new_entries_on_unavailable
        {
            let root = crate::exit_model::runner::default_model_root();
            crate::exit_model::ExitRegistry::new(root)
                .verify(&exit_cfg.version)
                .is_err()
        } else {
            false
        };
        // 对账报告事件化：只记数量对不上或有裸仓的，避免每轮刷屏。
        for status in crate::reconcile::position_status_reports(&venue, &local) {
            if status.reconciled && !status.naked {
                continue;
            }
            let message = format!(
                "{} {} 本地 {:.8} / 交易所 {:.8}",
                status.symbol, status.side, status.local_qty, status.venue_qty
            );
            let payload = serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string());
            if let Err(error) = tx.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'warn','reconcile',?2,?3)",
                (crate::now(), message, payload),
            ) {
                tracing::warn!(%error, "对账事件写入失败，不影响本轮周期");
            }
        }
        // 止损保护是独立状态，不属于 risk 输入；熔断期间的亏损仓位仍要管，
        // 所以只拦扫描，不拦管仓。
        let risk_gate = crate::risk::global_gates(&risk);
        let sl_guard_active = int_state("sl_guard_until")? > now;
        if report.skipped.is_empty() && sl_guard_active {
            report.skipped = "止损熔断中".into();
            report.scanned.clear();
            report.ai_symbols.clear();
        }
        // close_on_halt 只认风控熔断（日亏/回撤/连亏/止损），手动熔断与普通 skipped 不算。
        let risk_halt = engine_enabled
            && (sl_guard_active || (risk_gate.risk_halt && !risk_gate.ok) || model_unavailable_block);
        let rejected: std::collections::BTreeMap<_, _> = candidates
            .iter()
            .filter_map(|candidate| {
                let reason = crate::scan::risk_gate(candidate, &gates);
                (!reason.is_empty()).then_some((&candidate.symbol, reason))
            })
            .collect();
        // 没过行情闸门的标的也要进审计：这是「为什么没开仓」最常见的一种答案。
        let rejected_rows: Vec<crate::signal_audit::AuditSignal> = candidates
            .iter()
            .filter_map(|candidate| {
                let reason = crate::scan::risk_gate(candidate, &gates);
                if reason.is_empty() {
                    return None;
                }
                Some(
                    crate::signal_audit::AuditSignal::new(&candidate.symbol)
                        .with_direction(candidate.preview_side.unwrap_or("flat"))
                        .with_score(candidate.strength)
                        .with_stage("gate")
                        .with_features(serde_json::json!({
                            "atr_pct": candidate.atr_pct,
                            "vol_ratio": candidate.vol_ratio,
                            "quote_volume": candidate.quote_volume,
                            "spread_bps": candidate.spread_bps,
                        }))
                        .with_decision("rejected")
                        .with_reject_reason(&reason),
                )
            })
            .collect();
        let preview = serde_json::json!({
            "skipped": &report.skipped,
            "scan_candidates": &report.scanned,
            "ai_symbols": &report.ai_symbols,
            "rejected": rejected,
            "reconcile": &report.reconcile,
        });
        Ok((
            preview,
            report,
            symbols,
            positions,
            position_ids,
            rejected_rows,
            risk_halt,
        ))
    }

    fn collect_entries(
        &self,
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        _engine: &Value,

        snapshot: &crate::providers::TradingSnapshot,
        metrics: &std::collections::BTreeMap<&str, crate::providers::CandleMetrics>,
        scanned: &[String],
        candles_4h: &std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>>,
        funding_percentiles: &std::collections::HashMap<String, f64>,
        funding_slot_profiles: &std::collections::HashMap<
            String,
            crate::funding::FundingSlotProfile,
        >,
        factor_signals: &std::collections::HashMap<
            String,
            Vec<crate::entry_strategies::FactorSignal>,
        >,
    ) -> Result<Vec<EntryDraft>, String> {
        if mode == "live" {
            let pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orders WHERE mode='live' AND purpose='entry' AND status NOT IN ('FILLED','REJECTED','CANCELED','EXPIRED'))",
                [], |row| row.get(0),
            ).map_err(|e| e.to_string())?;
            if pending {
                return Ok(Vec::new());
            }
            for position in &snapshot.positions {
                let matched: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM positions WHERE mode='live' AND status='open' AND symbol=?1 AND side=?2 AND abs(qty-?3)<1e-9)",
                    (&position.symbol, &position.side, position.qty), |row| row.get(0),
                ).map_err(|e| e.to_string())?;
                if !matched {
                    return Ok(Vec::new());
                }
            }
        }
        let cfg = Self::risk_settings(tx)?;
        // 入场读合并后的策略组：新默认键（如 ensemble）对存量库立即可见。
        let strategy = crate::settings_api::group_value_public(tx, "strategy");
        let ensemble = crate::entry_strategies::EnsembleConfig::from_strategy(&strategy);
        // 策略级奖罚：冷却中的策略不进入竞争；表现权重只调整竞争排序，
        // 胜出后仍会还原原始分，仓位、AI 复核与审计口径不变。
        let strategy_cooldowns = crate::strategy_scoreboard::active_cooldowns(tx, crate::now())
            .map(|map| {
                map.into_keys()
                    .collect::<std::collections::HashSet<String>>()
            })
            .unwrap_or_default();
        let performance_cfg = crate::strategy_scoreboard::PerformanceCfg::from_strategy(&strategy);
        let performance_weights = if performance_cfg.enabled {
            crate::strategy_scoreboard::load_stats(tx, mode, crate::now(), &performance_cfg)
                .map(|stats| crate::strategy_scoreboard::weights(&stats, &performance_cfg))
                .unwrap_or_default()
        } else {
            std::collections::HashMap::new()
        };
        let gates = Self::scan_gates_of(&strategy);
        let model_state = load_model_signal_state(tx, mode)?;
        // 开仓语境门禁依赖交易池备注识别 TradFi；备注由换池扫描定期回填。
        // 老库/精简测试库可能没有 trading_symbols，此时按“无 TradFi 标记”放行。
        let tradfi_notes = Self::load_tradfi_notes(tx).unwrap_or_default();
        let regime = current_regime(tx, mode)?;
        let filters = crate::live::load_filters(tx, scanned);
        // 结算窗口回避：结算前后盘口顶部深度收缩，市价单滑点从 1–2bp 扩大到 6–8bp，
        // 结算后深度才回流 → 窗口内不开新仓，等下一轮再评估。
        let settlement_avoid_minutes = crate::settings_api::group_value_public(tx, "risk")
            ["settlement_avoid_minutes"]
            .as_f64()
            .unwrap_or(0.0)
            .max(0.0);
        let now_ms = crate::now_millis();
        let settlement_window_ms = (settlement_avoid_minutes * 60_000.0) as i64;
        let skip_settlement: std::collections::BTreeSet<String> = if settlement_window_ms > 0 {
            snapshot
                .markets
                .iter()
                .filter(|market| {
                    market.next_funding_time_ms > 0
                        && market.next_funding_time_ms > now_ms
                        && market.next_funding_time_ms - now_ms <= settlement_window_ms
                })
                .map(|market| market.symbol.clone())
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
        // 截面/趋势因子需要的全池上下文：24h 收益、排名、ATR 排名与 BTC 同期收益。
        let context_interval_ms = Self::timeframe_ms(&strategy).unwrap_or(3_600_000).max(1);
        let context_lookback = ((24 * 3600 * 1000) / context_interval_ms).max(2) as usize;
        let crate::market_context::CrossSectionContext {
            returns_24h,
            cross_ranks,
            cross_zscores,
            btc_return_24h,
            breadth_pct,
            market_regime,
        } = crate::market_context::snapshot_cross_section(snapshot, context_lookback);
        // CrossSection 新实现：短回看反转 + 慢速动量，两手都在全池截面上做 zscore（等波动尺度）。
        let cs_cfg = ensemble.cfg(crate::entry_strategies::StrategyKind::CrossSection);
        let reversal_bars = cs_cfg.i64_of("reversal_bars", 3).clamp(1, 12) as usize;
        let momentum_hours = cs_cfg.f64_of("momentum_hours", 336.0).clamp(24.0, 1000.0);
        let mut reversal_raw = std::collections::BTreeMap::new();
        let mut momentum_raw = std::collections::BTreeMap::new();
        for market in &snapshot.markets {
            let closes = crate::entry_strategies::closes(&market.candles);
            if let Some(value) =
                crate::entry_strategies::short_reversal_return_pct(&closes, reversal_bars)
            {
                reversal_raw.insert(market.symbol.clone(), value);
            }
            let bars_4h = candles_4h
                .get(&market.symbol)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some(value) =
                crate::entry_strategies::slow_momentum_return_pct(bars_4h, momentum_hours)
            {
                momentum_raw.insert(market.symbol.clone(), value);
            }
        }
        let reversal_zscores =
            crate::signal_model::features::cross_section_zscore(&reversal_raw);
        let momentum_zscores =
            crate::signal_model::features::cross_section_zscore(&momentum_raw);
        // S3：全池 8h 归一资金费率截面排名（低费率做多 / 高费率做空）。
        let mut funding_rate_raw = std::collections::BTreeMap::new();
        for market in &snapshot.markets {
            if market.funding_rate.is_finite() {
                funding_rate_raw.insert(market.symbol.clone(), market.funding_rate);
            }
        }
        let funding_cross_ranks =
            crate::signal_model::features::cross_section_rank(&funding_rate_raw);
        // 动态相关性：用池内最近 48 根收益估计平均两两相关与对 BTC 的相关性。
        let return_series: std::collections::HashMap<String, Vec<f64>> = snapshot
            .markets
            .iter()
            .map(|market| {
                (
                    market.symbol.clone(),
                    crate::market_context::log_returns(&market.candles, 48),
                )
            })
            .filter(|(_, series)| series.len() >= 12)
            .collect();
        let correlation_series: Vec<Vec<f64>> = return_series.values().cloned().collect();
        let average_correlation =
            crate::market_context::average_pairwise_correlation(&correlation_series);
        let now_ms = crate::now_millis();
        let fear_greed = crate::market_context::fear_greed(now_ms).map(|value| value.value);
        let liquidation_ready = crate::market_context::liquidation_ready();
        // N4：四源拥挤度合成所需的横截面分位（OI、散户多空比、清算量；资金费用已有分位）。
        let mut crowding_oi_raw = std::collections::BTreeMap::new();
        let mut crowding_long_short_raw = std::collections::BTreeMap::new();
        let mut crowding_liquidation_raw = std::collections::BTreeMap::new();
        for market in &snapshot.markets {
            let oi = market
                .open_interest_change_4h_pct
                .unwrap_or(market.open_interest_change_pct);
            if oi.is_finite() {
                crowding_oi_raw.insert(market.symbol.clone(), oi);
            }
            if let Some(ratio) = crate::market_context::symbol_snapshot(&market.symbol, now_ms)
                .global_long_short_ratio
                .filter(|value| value.is_finite())
            {
                crowding_long_short_raw.insert(market.symbol.clone(), ratio);
            }
            if liquidation_ready {
                let stats = crate::market_context::liquidation_stats(&market.symbol, now_ms);
                let total = stats.long_usd_5m + stats.short_usd_5m;
                if total > 0.0 {
                    crowding_liquidation_raw.insert(market.symbol.clone(), total);
                }
            }
        }
        let crowding_oi_ranks =
            crate::signal_model::features::cross_section_rank(&crowding_oi_raw);
        let crowding_long_short_ranks =
            crate::signal_model::features::cross_section_rank(&crowding_long_short_raw);
        let crowding_liquidation_ranks =
            crate::signal_model::features::cross_section_rank(&crowding_liquidation_raw);
        let macro_context = crate::market_context::macro_snapshot(now_ms).unwrap_or_default();
        let atr_24h_scale = 24.0 * 3_600_000.0 / context_interval_ms as f64;
        let mut atr_sorted: Vec<(&str, f64)> = metrics
            .iter()
            .map(|(symbol, metric)| (*symbol, metric.atr_pct))
            .collect();
        atr_sorted.sort_by(|left, right| left.1.total_cmp(&right.1));
        let atr_ranks: std::collections::HashMap<&str, f64> = atr_sorted
            .iter()
            .enumerate()
            .map(|(index, (symbol, _))| {
                (
                    *symbol,
                    if atr_sorted.len() <= 1 {
                        0.5
                    } else {
                        index as f64 / (atr_sorted.len() - 1) as f64
                    },
                )
            })
            .collect();
        // 已有持仓用于相关性集中度检查：同向高相关标的只降权，不硬拒。
        let open_positions: Vec<(String, String)> = snapshot
            .positions
            .iter()
            .map(|position| (position.symbol.clone(), position.side.clone()))
            .collect();
        let mut drafts = Vec::new();
        for symbol in scanned {
            // 结算窗口内不开新仓：下一轮扫描会重新评估这个标的。
            if skip_settlement.contains(symbol) {
                continue;
            }
            let Some(filter) = filters.get(symbol) else {
                continue;
            };
            let Some(market) = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == *symbol)
            else {
                continue;
            };
            let Some(metric) = metrics.get(symbol.as_str()) else {
                continue;
            };
            let price = market.mark_price;

            // 量化内核只接收已加载好的行情与参数，输出候选信号；
            // 取数（配置/交易所上限/注入 ID）与落库仍留在 runtime。
            let Some(exchange_max): Option<Option<i64>> = tx
                .query_row(
                    "SELECT max_leverage FROM trading_symbols WHERE symbol=?1 AND enabled!=0",
                    [symbol],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let model_signal = model_state
                .as_ref()
                .filter(|state| state.available)
                .and_then(|state| state.signals.iter().find(|signal| signal.symbol == *symbol));
            // 入场语境：前 24h 区间位置与趋势，用于高位追多保护和审计追溯。
            let interval_ms = Self::timeframe_ms(&strategy).unwrap_or(3_600_000).max(1);
            let lookback = ((24 * 3600 * 1000) / interval_ms).max(2) as usize;
            let (range_low, range_high, range_pos, prior_trend_pct) =
                crate::market_context::range_and_trend(&market.candles, lookback, price);
            // 基础行情闸门：新策略也必须在量能/波动/点差达标时才能开仓。
            let preview_side = model_signal.map(|signal| signal.action.as_str());
            let candidate = crate::scan::Candidate {
                symbol: symbol.clone(),
                data_ok: !market.candles.is_empty(),
                atr_pct: metric.atr_pct,
                vol_ratio: metric.vol_ratio,
                quote_volume: market.quote_volume,
                spread_bps: market.spread_bps,
                funding_rate: market.funding_rate,
                strength: 0.0,
                preview_side,
            };
            let gate_reason = crate::scan::risk_gate(&candidate, &gates);
            if !gate_reason.is_empty() {
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction(preview_side.unwrap_or("flat"))
                    .with_score(model_signal.map(|signal| signal.score).unwrap_or(0.0))
                    .with_stage("gate")
                    .with_strategy_type("ensemble")
                    .with_features(serde_json::json!({
                        "atr_pct": metric.atr_pct,
                        "vol_ratio": metric.vol_ratio,
                        "quote_volume": market.quote_volume,
                        "spread_bps": market.spread_bps,
                    }))
                    .with_decision("rejected")
                    .with_reject_reason(&gate_reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "基础闸门审计写入失败，不影响本轮周期");
                }
                continue;
            }
            // 多策略独立评估：每条策略只看自己的规则，任一通过即可进入后续风控。
            let news_cfg = ensemble.cfg(crate::entry_strategies::StrategyKind::NewsEvent);
            let (flow, news, context) = crate::market_context::strategy_market_inputs(
                tx,
                symbol,
                now_ms,
                price,
                news_cfg,
                fear_greed,
                liquidation_ready,
                &macro_context,
                average_correlation,
                &return_series,
            );
            let model_view = model_signal
                .filter(|signal| signal.action.is_directional())
                .map(|signal| crate::entry_strategies::ModelSignalInput {
                    side: signal.action.as_str(),
                    score: signal.score,
                });
            let strategy_input = crate::entry_strategies::StrategyInput {
                candles: &market.candles,
                candles_4h: candles_4h.get(symbol).map(Vec::as_slice).unwrap_or(&[]),
                atr_pct: metric.atr_pct,
                vol_ratio: metric.vol_ratio,
                spread_bps: market.spread_bps,
                quote_volume: market.quote_volume,
                oi_change_pct: market.open_interest_change_pct,
                oi_change_4h_pct: market.open_interest_change_4h_pct,
                range_pos_24h: range_pos,
                prior_24h_trend_pct: prior_trend_pct,
                return_24h_pct: returns_24h.get(symbol).copied(),
                atr_pct_24h: Some(metric.atr_pct * atr_24h_scale),
                btc_return_24h,
                cross_section_rank: cross_ranks.get(symbol).copied(),
                cross_section_zscore: cross_zscores.get(symbol).copied(),
                reversal_zscore: reversal_zscores.get(symbol).copied(),
                slow_momentum_zscore: momentum_zscores.get(symbol).copied(),
                universe_size: snapshot.markets.len(),
                vol_rank: atr_ranks.get(symbol.as_str()).copied(),
                funding_rate: Some(market.funding_rate),
                funding_percentile: funding_percentiles.get(symbol).copied(),
                funding_cross_rank: funding_cross_ranks.get(symbol).copied(),
                interval_hours: context_interval_ms as f64 / 3_600_000.0,
                now_sec: crate::now(),
                atr_percentile: crate::entry_strategies::atr_percentile(&market.candles, 14, 100),
                bb_width_percentile: crate::entry_strategies::bb_width_percentile(
                    &market.candles,
                    20,
                    100,
                ),
                breadth_pct,
                market_regime,
                flow,
                news,
                model_signal: model_view,
                context,
                factor_signals: factor_signals.get(symbol).map(Vec::as_slice).unwrap_or(&[]),
                closing: crate::entry_strategies::closes(&market.candles),
                emit_market_context: true,
            };
            let mut signals = crate::entry_strategies::evaluate(&strategy_input, &ensemble);
            // 策略级冷却：只剔除被惩罚的策略候选，其他策略照常竞争。
            if !strategy_cooldowns.is_empty() {
                signals.retain(|signal| !strategy_cooldowns.contains(signal.strategy.name()));
            }
            // 跨策略分数校准：只影响“同标的多策略竞争”的排序，胜出后还原原始分，
            // 下游仓位、AI 复核与审计仍使用策略原始评分。
            let calibration_cfg =
                crate::score_calibration::CalibrationCfg::from_strategy(&strategy);
            if let Ok(mut calibrator) = self.score_calibrator.lock() {
                calibrator.calibrate(&mut signals, &calibration_cfg);
            } else {
                tracing::warn!("分数校准状态锁失败，本轮使用原始分数");
            }
            // 策略表现权重：样本达标的策略按滚动 ROI 加权/降权，同样只作用于竞争排序。
            if !performance_weights.is_empty() {
                for signal in &mut signals {
                    let Some(weight) = performance_weights.get(signal.strategy.name()).copied()
                    else {
                        continue;
                    };
                    let raw = signal.score;
                    signal.score = (signal.score * weight).clamp(0.0, 1.0);
                    if let Some(features) = signal.features.as_object_mut() {
                        features.insert(
                            "performance_weighting".into(),
                            json!({
                                "strategy": signal.strategy.name(),
                                "weight": weight,
                                "raw": raw,
                                "adjusted": signal.score,
                            }),
                        );
                    }
                }
            }
            let candidates = crate::entry_strategies::dedup_by_family(&signals);
            let Some(mut winner) = crate::entry_strategies::best(&candidates).cloned() else {
                // 所有标的都已进入模型与多策略评估；没有候选时只记录「无入场信号」。
                let (reason, available) = match model_state.as_ref() {
                    Some(state) if state.available => {
                        ("多策略无入场信号，按 fail-closed 不开仓".to_string(), true)
                    }
                    Some(state) => {
                        let reason = state.reason.trim();
                        (
                            if reason.is_empty() {
                                "模型不可用，fail-closed 不开仓".to_string()
                            } else {
                                reason.to_string()
                            },
                            false,
                        )
                    }
                    None => ("模型不可用，fail-closed 不开仓".to_string(), false),
                };
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction("flat")
                    .with_score(0.0)
                    .with_stage("model")
                    .with_features(serde_json::json!({
                        "model_available": available,
                        "model_signal": false,
                        "model_reason": reason,
                        "ensemble_evaluated": true,
                        "ensemble_signals": signals.len(),
                    }))
                    .with_decision("flat")
                    .with_reject_reason(&reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "多策略 flat 审计写入失败，不影响本轮周期");
                }
                continue;
            };
            // 校准分只用于竞争排序；胜出后还原原始分，保持仓位/AI/审计口径不变。
            if let Some(raw) = winner
                .features
                .pointer("/score_calibration/raw")
                .and_then(Value::as_f64)
            {
                winner.score = raw;
            }
            // 动态相关性集中度：与已有同向持仓高度相关时把评分打折，降低仓位而不是拒绝开仓。
            if let Some(own_series) = return_series.get(symbol) {
                let mut strongest: Option<(String, f64)> = None;
                for (position_symbol, position_side) in &open_positions {
                    if position_symbol == symbol || position_side != winner.side {
                        continue;
                    }
                    let Some(other_series) = return_series.get(position_symbol) else {
                        continue;
                    };
                    let Some(correlation) =
                        crate::market_context::pearson(own_series, other_series)
                    else {
                        continue;
                    };
                    if correlation >= 0.90
                        && strongest
                            .as_ref()
                            .is_none_or(|(_, current)| correlation > *current)
                    {
                        strongest = Some((position_symbol.clone(), correlation));
                    }
                }
                if let Some((position_symbol, correlation)) = strongest {
                    winner.score = (winner.score * 0.85).clamp(0.0, 1.0);
                    if let Some(features) = winner.features.as_object_mut() {
                        features.insert(
                            "correlation_penalty".into(),
                            serde_json::json!({
                                "position": position_symbol,
                                "correlation": correlation,
                                "factor": 0.85,
                            }),
                        );
                    }
                }
            }
            // 方向集中度：已有同向持仓时，新的同向候选降分，降低同涨同跌暴露；
            // 反向候选不受影响，避免两仓同向把账户压在一个方向上。
            let same_side_penalty = strategy["same_side_score_penalty"]
                .as_f64()
                .unwrap_or(0.85)
                .clamp(0.5, 1.0);
            if same_side_penalty < 1.0 {
                let same_side = open_positions
                    .iter()
                    .filter(|(_, position_side)| *position_side == winner.side)
                    .count();
                if same_side > 0 {
                    winner.score = (winner.score * same_side_penalty).clamp(0.0, 1.0);
                    if let Some(features) = winner.features.as_object_mut() {
                        features.insert(
                            "same_side_penalty".into(),
                            serde_json::json!({
                                "positions": same_side,
                                "factor": same_side_penalty,
                            }),
                        );
                    }
                }
            }
            // 未入选策略也写审计，方便后续按 strategy_type 统计各自命中率。
            let mut competition_rows = Vec::new();
            for signal in &signals {
                if signal.strategy == winner.strategy {
                    continue;
                }
                let reason = if signal.strategy.family() == winner.strategy.family() {
                    format!(
                        "同族去重：{} 胜出（{:.2}）",
                        winner.strategy.name(),
                        winner.score
                    )
                } else {
                    format!(
                        "多策略竞争未入选：{} 胜出（{:.2}）",
                        winner.strategy.name(),
                        winner.score
                    )
                };
                competition_rows.push(
                    crate::signal_audit::AuditSignal::new(symbol)
                        .with_direction(signal.side)
                        .with_score(signal.score)
                        .with_stage("ensemble")
                        .with_strategy_type(signal.strategy.name())
                        .with_features(signal.features.clone())
                        .with_decision("rejected")
                        .with_reject_reason(&reason),
                );
            }
            if !competition_rows.is_empty() {
                if let Err(error) =
                    crate::signal_audit::record(tx, mode, crate::now(), &competition_rows)
                {
                    tracing::warn!(%error, "多策略竞争审计写入失败，不影响本轮周期");
                }
            }
            let strategy_type = winner.strategy.name();
            let mut signal = if winner.strategy == crate::entry_strategies::StrategyKind::NqQxqy {
                if let Some(model_signal) = model_signal {
                    let input = crate::quant::ModelEntryInput {
                        signal: model_signal,
                        mark_price: price,
                        atr_pct: metric.atr_pct,
                        risk: &cfg,
                        strategy: &strategy,
                        exchange_max_leverage: exchange_max,
                        model_version: model_state
                            .as_ref()
                            .map(|state| state.model_version.as_str())
                            .unwrap_or(""),
                    };
                    crate::quant::evaluate_model_entry(&input)
                } else {
                    synthesize_strategy_entry(
                        symbol,
                        &winner,
                        price,
                        metric.atr_pct,
                        &cfg,
                        &strategy,
                        exchange_max,
                    )
                }
            } else {
                synthesize_strategy_entry(
                    symbol,
                    &winner,
                    price,
                    metric.atr_pct,
                    &cfg,
                    &strategy,
                    exchange_max,
                )
            };
            // X2：按结算槽（UTC 小时画像）把持仓跨槽资金费成本纳入 ROI 预估；
            // 只写入信号审计快照，不参与门禁/排序，保持策略行为不变。
            let profile = funding_slot_profiles
                .get(symbol)
                .copied()
                .unwrap_or_default();
            apply_funding_roi_estimate(&mut signal, market, &profile, interval_ms, now_ms);
            // 净边际门槛：预期方向边际扣除往返手续费/滑点/点差与跨槽资金费；
            // 0 = 关闭。开启后低于门槛的候选写入审计并跳过，不改已有默认行为。
            let fee_bps = cfg["fee_rate_taker"]
                .as_f64()
                .filter(|value| value.is_finite())
                .unwrap_or(0.0005)
                .max(0.0)
                * 10_000.0;
            let slippage_bps = cfg["estimated_slippage_bps"]
                .as_f64()
                .filter(|value| value.is_finite())
                .unwrap_or(1.0)
                .max(0.0);
            let expected_edge_bps = signal.journal_snapshot["expected_edge_bps"]
                .as_f64()
                .unwrap_or(0.0);
            let funding_cost_bps = signal.journal_snapshot["estimated_funding_cost_bps"]
                .as_f64()
                .unwrap_or(0.0);
            let net_edge = crate::net_edge::estimate(
                expected_edge_bps,
                funding_cost_bps,
                fee_bps,
                slippage_bps,
                market.spread_bps,
            );
            if let Some(object) = signal.journal_snapshot.as_object_mut() {
                object.insert(
                    "estimated_round_trip_cost_bps".to_string(),
                    json!(net_edge.round_trip_cost_bps),
                );
                object.insert(
                    "estimated_net_edge_after_cost_bps".to_string(),
                    json!(net_edge.net_edge_bps),
                );
            }
            let min_net_edge = cfg["min_expected_net_edge_bps"]
                .as_f64()
                .filter(|value| value.is_finite())
                .unwrap_or(0.0)
                .max(0.0);
            if !crate::net_edge::passes(min_net_edge, net_edge.net_edge_bps) {
                let reason = format!(
                    "净边际不足：{:.2}bps < 门槛 {:.2}bps（预期 {:.2} − funding {:.2} − 成本 {:.2}）",
                    net_edge.net_edge_bps,
                    min_net_edge,
                    expected_edge_bps,
                    funding_cost_bps,
                    net_edge.round_trip_cost_bps
                );
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction(&signal.side)
                    .with_score(signal.preview_score.unwrap_or(0.0))
                    .with_stage("evaluate")
                    .with_strategy_type(strategy_type)
                    .with_features(json!({
                        "expected_edge_bps": expected_edge_bps,
                        "estimated_funding_cost_bps": funding_cost_bps,
                        "estimated_round_trip_cost_bps": net_edge.round_trip_cost_bps,
                        "estimated_net_edge_after_cost_bps": net_edge.net_edge_bps,
                        "min_expected_net_edge_bps": min_net_edge,
                        "spread_bps": market.spread_bps,
                    }))
                    .with_decision("rejected")
                    .with_reject_reason(&reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "净边际门槛审计写入失败，不影响本轮周期");
                }
                continue;
            }
            // N4：四源拥挤度分位合成仪表（只写审计快照，不参与开仓信号/排序）。
            if let Some(crowding) = crate::crowding::composite_crowding_percentile([
                funding_percentiles.get(symbol).copied(),
                crowding_oi_ranks.get(symbol).copied(),
                crowding_long_short_ranks.get(symbol).copied(),
                crowding_liquidation_ranks.get(symbol).copied(),
            ]) {
                if let Some(object) = signal.journal_snapshot.as_object_mut() {
                    object.insert("crowding_percentile".into(), json!(crowding));
                    object.insert(
                        "crowding_level".into(),
                        json!(crate::crowding::crowding_level(crowding)),
                    );
                }
            }
            // 趋势/突破族：限制杠杆，让 ATR 止损先于 15% 资金止损生效。
            // trend 状态下的 regime_switch 实际也是趋势突破，同样受该上限约束。
            if trend_leverage_cap_applies(winner.strategy, &winner.features) {
                let cap = cfg["trend_max_leverage"]
                    .as_f64()
                    .unwrap_or(5.0)
                    .clamp(1.0, 20.0);
                if signal.leverage > cap {
                    signal.leverage = cap;
                    if let Some(object) = signal.journal_snapshot.as_object_mut() {
                        object.insert("trend_leverage_cap".to_string(), json!(cap));
                    }
                }
            }
            // 不再使用 24h 涨跌或 regime 做方向门禁：方向由策略与模型自行判断。
            // 开仓语境门禁：TradFi 暂停、极端涨跌、高位追多。
            // 这些语境在最近实盘里贡献了主要亏损，先于 AI 复核直接拒绝。
            let guard_cfg = crate::scan::EntryGuardCfg {
                tradfi_entry_enabled: cfg["tradfi_entry_enabled"].as_bool().unwrap_or(false),
                extreme_move_pct: strategy["entry_extreme_move_pct"]
                    .as_f64()
                    .unwrap_or(15.0)
                    .max(0.0),
                chase_guard_enabled: strategy["entry_chase_guard_enabled"]
                    .as_bool()
                    .unwrap_or(true),
                chase_range_pos: strategy["entry_chase_range_pos"]
                    .as_f64()
                    .unwrap_or(0.75)
                    .clamp(0.5, 1.0),
                chase_trend_pct: strategy["entry_chase_trend_pct"]
                    .as_f64()
                    .unwrap_or(5.0)
                    .max(0.0),
                oi_surge_guard_enabled: strategy["oi_surge_guard_enabled"]
                    .as_bool()
                    .unwrap_or(true),
                oi_surge_4h_pct: strategy["oi_surge_4h_pct"]
                    .as_f64()
                    .unwrap_or(20.0)
                    .max(0.0),
                top_ratio_guard_enabled: strategy["top_ratio_guard_enabled"]
                    .as_bool()
                    .unwrap_or(true),
                top_ratio_short_low_pct: strategy["top_ratio_short_low_pct"]
                    .as_f64()
                    .unwrap_or(0.10)
                    .clamp(0.0, 1.0),
                top_ratio_short_high_pct: strategy["top_ratio_short_high_pct"]
                    .as_f64()
                    .unwrap_or(0.85)
                    .clamp(0.0, 1.0),
                top_ratio_long_high_pct: strategy["top_ratio_long_high_pct"]
                    .as_f64()
                    .unwrap_or(0.90)
                    .clamp(0.0, 1.0),
            };
            let is_tradfi = tradfi_notes.get(symbol).copied().unwrap_or(false);
            if let Some(reason) = crate::scan::entry_context_veto(
                &crate::scan::EntryContext {
                    side: &signal.side,
                    prior_24h_trend_pct: prior_trend_pct,
                    range_pos_24h: range_pos,
                    is_tradfi,
                    oi_change_4h_pct: market.open_interest_change_4h_pct,
                    top_position_ratio_pct: market.top_position_ratio_pct,
                },
                &guard_cfg,
            ) {
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction(&signal.side)
                    .with_score(signal.preview_score.unwrap_or(0.0))
                    .with_stage("evaluate")
                    .with_features(serde_json::json!({
                        "mark_price": price,
                        "atr_pct": metric.atr_pct,
                        "vol_ratio": metric.vol_ratio,
                        "range_pos_24h": range_pos,
                        "prior_24h_trend_pct": prior_trend_pct,
                        "tradfi": is_tradfi,
                        "oi_change_4h_pct": market.open_interest_change_4h_pct,
                        "top_position_ratio": market.top_position_ratio,
                        "top_position_ratio_pct": market.top_position_ratio_pct,
                    }))
                    .with_decision("rejected")
                    .with_reject_reason(&reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "开仓语境门禁审计写入失败，不影响本轮周期");
                }
                continue;
            }
            // 超买/超卖追单硬门禁：价格越过布林带外轨且处于 24h 区间边缘、RSI 极端时拒绝。
            // 原「高位追多」要求 24h 涨幅同时达标，PONSUSDT 案例中涨幅 4.87% 略低于 5.0% 就漏过了。
            let overbought_reason = if guard_cfg.chase_guard_enabled
                && strategy_type == "regime_switch"
            {
                let period = strategy
                    .pointer("/ensemble/regime_switch/bollinger_period")
                    .and_then(Value::as_i64)
                    .unwrap_or(20)
                    .clamp(5, 100) as usize;
                let closes = crate::entry_strategies::closes(&market.candles);
                let bands = crate::entry_strategies::bollinger_bands(&closes, period);
                let rsi_period = strategy["rsi_period"]
                    .as_i64()
                    .unwrap_or(14)
                    .clamp(2, 50) as usize;
                let rsi = crate::entry_strategies::rsi(&closes, rsi_period);
                overbought_chase_reason(
                    &signal.side,
                    price,
                    range_pos,
                    guard_cfg.chase_range_pos,
                    bands,
                    rsi,
                )
            } else {
                None
            };
            if let Some(reason) = overbought_reason {
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction(&signal.side)
                    .with_score(signal.preview_score.unwrap_or(0.0))
                    .with_stage("evaluate")
                    .with_strategy_type(strategy_type)
                    .with_features(serde_json::json!({
                        "mark_price": price,
                        "atr_pct": metric.atr_pct,
                        "vol_ratio": metric.vol_ratio,
                        "range_pos_24h": range_pos,
                        "prior_24h_trend_pct": prior_trend_pct,
                        "reason_key": reason,
                    }))
                    .with_decision("rejected")
                    .with_reject_reason(&reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "超买超卖门禁审计写入失败，不影响本轮周期");
                }
                continue;
            }
            // 高位阈值复用 entry_position_guard_pct：反手与降杠杆共用同一条线。
            let guard_enabled = strategy["entry_position_guard_enabled"]
                .as_bool()
                .unwrap_or(true);
            let guard_pct = strategy["entry_position_guard_pct"]
                .as_f64()
                .unwrap_or(0.75)
                .clamp(0.5, 1.0);
            let guard_max_leverage = strategy["entry_position_guard_max_leverage"]
                .as_f64()
                .unwrap_or(10.0)
                .clamp(1.0, 100.0);
            let guard_capped = guard_enabled && signal.side == "long" && range_pos >= guard_pct;
            if guard_capped {
                signal.leverage = signal.leverage.min(guard_max_leverage);
            }
            // 严格执行：量化没有方向就不开仓，也不再交给 AI 补方向。
            // 仍写一条 flat 审计，保留预览方向/评分，便于解释“扫描过但没开仓”。
            if signal.quant_side.is_none() {
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction("flat")
                    .with_score(signal.preview_score.unwrap_or(0.0))
                    .with_stage("evaluate")
                    .with_features(serde_json::json!({
                        "atr_pct": metric.atr_pct,
                        "vol_ratio": metric.vol_ratio,
                        "quote_volume": market.quote_volume,
                        "spread_bps": market.spread_bps,
                        "preview_side": signal.preview_side,
                        "preview_score": signal.preview_score,
                        "quant_passed": signal.quant_passed,
                        "model_available": true,
                        "model_signal": false,
                    }))
                    .with_decision("flat")
                    .with_reject_reason(
                        signal
                            .reason
                            .as_deref()
                            .filter(|reason| !reason.trim().is_empty())
                            .unwrap_or("量化无方向，不开仓"),
                    );
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "无方向信号审计写入失败，不影响本轮周期");
                }
                continue;
            }
            let close_time = market.candles.last().map_or(0, |c| c.close_time);
            let (trend_consistency, volume_impact, chase_distance_pct) =
                loss_signature_candle_metrics(&market.candles, &signal.side, price);
            let entry = crate::quant::entry_features(crate::quant::EntryFeatureInput {
                mode,
                symbol,
                close_time,
                atr_pct: metric.atr_pct,
                vol_ratio: metric.vol_ratio,
                quote_volume: market.quote_volume,
                spread_bps: market.spread_bps,
                trend_consistency,
                volume_impact,
                chase_distance_pct,
                signal: &signal,
            });
            let mut features_text = entry.features_text;
            if let Some(state) = model_state.as_ref().filter(|state| state.available) {
                if let Some(model_signal) = model_signal {
                    if let Ok(mut value) = serde_json::from_str::<Value>(&features_text) {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("model_available".into(), json!(true));
                            object.insert("model_signal".into(), json!(true));
                            object.insert("model_version".into(), json!(state.model_version));
                            object.insert("model_score".into(), json!(model_signal.score));
                            object
                                .insert("factor_scores".into(), json!(model_signal.factor_scores));
                            object.insert(
                                "expected_edge_bps".into(),
                                json!(model_signal.expected_edge_bps),
                            );
                            // 模糊计划只落审计：区间估计不参与下单。
                            object.insert("model_plan_band".into(), json!(model_signal.plan_band));
                            // 模型方向：与最终开仓方向可能不同（多策略竞争），用于归因。
                            object.insert("model_action".into(), json!(model_signal.action.as_str()));
                            // 轨迹展平成数值键：思考层、序列概率与注意力最高的证据。
                            for (key, value) in model_feature_keys(model_signal) {
                                object.insert(key, json!(value));
                            }
                        }
                        features_text = value.to_string();
                    }
                }
            }
            if let Ok(mut value) = serde_json::from_str::<Value>(&features_text) {
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "ensemble".into(),
                        serde_json::json!({
                            "strategy": strategy_type,
                            "score": winner.score,
                            "reason": winner.reason,
                            "evidence": winner.features,
                            "competitors": signals
                                .iter()
                                .map(|item| serde_json::json!({
                                    "strategy": item.strategy.name(),
                                    "side": item.side,
                                    "score": item.score,
                                }))
                                .collect::<Vec<_>>(),
                        }),
                    );
                }
                features_text = value.to_string();
            }
            drafts.push(EntryDraft {
                symbol: symbol.clone(),
                side: signal.side,
                quant_side: signal.quant_side,
                quant_score: signal.quant_score,
                preview_side: signal.preview_side,
                preview_score: signal.preview_score,
                quant_passed: signal.quant_passed,
                leverage: signal.leverage,
                margin_pct: signal.margin_pct,
                stop_price: signal.stop_price,
                take_profit: signal.take_profit,
                regime: regime.clone().unwrap_or_else(|| "unknown".to_string()),
                sub_regime: "unknown".to_string(),
                strategy_type: strategy_type.to_string(),
                regime_metrics: serde_json::json!({
                    "range_low_24h": range_low,
                    "range_high_24h": range_high,
                    "range_pos_24h": range_pos,
                    "prior_24h_trend_pct": prior_trend_pct,
                    "entry_guard": {
                        "enabled": guard_enabled,
                        "capped": guard_capped,
                        "max_leverage": guard_max_leverage,
                    },
                }),
                score: signal.score,
                mark_price: price,
                filter: *filter,
                features_text,

                client_id: entry.client_id,
                decision_id: entry.decision_id,

                gate_hits: Value::Null,
                ai_side: String::new(),
                close_time,
                model_signal: model_state
                    .as_ref()
                    .filter(|state| state.available)
                    .and_then(|state| state.signals.iter().find(|signal| signal.symbol == *symbol))
                    .map(model_signal_summary),
            });
        }
        Ok(drafts)
    }

    /// 读取交易池的 TradFi 标记；表缺失时返回错误，由调用方按空表处理。
    fn load_tradfi_notes(
        tx: &rusqlite::Transaction<'_>,
    ) -> rusqlite::Result<std::collections::HashMap<String, bool>> {
        let mut stmt = tx.prepare("SELECT symbol, COALESCE(note, '') FROM trading_symbols")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                crate::symbols::is_tradfi_note(&row.get::<_, String>(1)?),
            ))
        })?;
        rows.collect()
    }

    /// 败率特征库硬门禁：从库读取 active+enabled 条目，命中任一即拒绝。
    /// 配置组只作为本地覆盖层（放宽/停用），库读取失败按 fail-closed 处理。
    fn loss_signature_gate(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        drafts: Vec<EntryDraft>,
    ) -> Result<Vec<EntryDraft>, String> {
        if drafts.is_empty() {
            return Ok(drafts);
        }
        let strategy = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or_else(|| crate::settings_api::defaults_of("strategy"));
        let overrides = crate::loss_signature::LossSignatureOverride::from_strategy(&strategy);
        if !overrides.enabled {
            return Ok(drafts);
        }
        let signatures = crate::loss_signature::load_active(tx).map_err(|error| {
            let _ = tx.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'error','risk','败率特征库读取失败，本轮 fail-closed',?2)",
                rusqlite::params![
                    crate::now(),
                    serde_json::json!({"error": error}).to_string()
                ],
            );
            format!("败率特征库读取失败，本轮 fail-closed: {error}")
        })?;
        if signatures.is_empty() {
            let _ = tx.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'info','risk','败率特征库无 active 条目，门禁短路放行',?2)",
                rusqlite::params![
                    crate::now(),
                    serde_json::json!({"candidates": drafts.len()}).to_string()
                ],
            );
            return Ok(drafts);
        }
        let mut kept = Vec::with_capacity(drafts.len());
        let mut rejected = Vec::new();
        let timeframe = strategy["timeframe"].as_str().unwrap_or("").to_string();
        for mut draft in drafts {
            let side = draft.signal_side().unwrap_or("flat").to_string();
            let hits = crate::loss_signature::evaluate_library_values_scoped(
                &signatures,
                &overrides,
                &draft.loss_values(),
                &side,
                &draft.regime,
                &draft.symbol,
                &timeframe,
            );
            if hits.is_empty() {
                kept.push(draft);
                continue;
            }
            if let Err(error) = crate::loss_signature::record_hits(
                tx,
                None,
                &draft.symbol,
                &side,
                "gate",
                &draft.decision_id,
                &hits,
            ) {
                tracing::warn!(%error, %side, symbol = %draft.symbol, "败率命中流水写入失败");
            }
            draft.gate_hits = Value::Array(hits.iter().map(|hit| hit.to_json()).collect());
            let detail = hits
                .iter()
                .map(|hit| hit.describe())
                .collect::<Vec<_>>()
                .join("；");
            let reason = format!("败率特征门禁拒: {detail}");
            rejected.push(
                draft
                    .audit_row("rejected", &side, &reason, "reject", &reason, None)
                    .with_stage("gate"),
            );
        }
        if !rejected.is_empty() {
            crate::signal_audit::record(tx, mode, crate::now(), &rejected)?;
        }
        Ok(kept)
    }

    /// 震荡市开仓过滤：区间中部不开、突破策略不开、区间宽度覆盖不了成本不开。
    /// 被拒的候选写入信号审计，解释「为什么这一轮没开」。
    fn range_entry_filter(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        drafts: Vec<EntryDraft>,
    ) -> Result<Vec<EntryDraft>, String> {
        if drafts.is_empty() {
            return Ok(drafts);
        }
        let risk = Self::risk_settings(tx)?;
        let strategy = crate::settings_api::group_value_public(tx, "strategy");
        let edge = strategy["range_entry_edge"]
            .as_f64()
            .unwrap_or(0.30)
            .clamp(0.05, 0.5);
        let fee_pct = risk["fee_rate_taker"].as_f64().unwrap_or(0.0005) * 100.0;
        let mut kept = Vec::new();
        let mut rejected = Vec::new();
        for draft in drafts {
            if !draft.regime.eq_ignore_ascii_case("range") {
                kept.push(draft);
                continue;
            }
            let range_pos = draft.regime_metrics["range_pos_24h"]
                .as_f64()
                .unwrap_or(0.5);
            let range_low = draft.regime_metrics["range_low_24h"]
                .as_f64()
                .or_else(|| draft.regime_metrics["range_low"].as_f64())
                .unwrap_or(0.0);
            let range_high = draft.regime_metrics["range_high_24h"]
                .as_f64()
                .or_else(|| draft.regime_metrics["range_high"].as_f64())
                .unwrap_or(0.0);
            let spread_bps = serde_json::from_str::<Value>(&draft.features_text)
                .ok()
                .and_then(|value| value["spread_bps"].as_f64())
                .unwrap_or(0.0);
            let mut reason = None;
            if matches!(
                draft.strategy_type.as_str(),
                "breakout" | "volatility_breakout"
            ) {
                reason = Some(format!("震荡市禁止 {} 突破开仓", draft.strategy_type));
            } else if (draft.side == "long" && range_pos > edge)
                || (draft.side == "short" && range_pos < 1.0 - edge)
            {
                reason = Some(format!(
                    "震荡市只在区间边缘开仓：range_pos {range_pos:.2}，{}要求 {}",
                    if draft.side == "long" {
                        "多单"
                    } else {
                        "空单"
                    },
                    if draft.side == "long" {
                        format!("≤ {edge:.2}")
                    } else {
                        format!("≥ {:.2}", 1.0 - edge)
                    }
                ));
            } else if range_high > range_low && draft.mark_price > 0.0 {
                let width_pct = (range_high - range_low) / draft.mark_price * 100.0;
                let cost_pct = spread_bps / 100.0 + 2.0 * fee_pct;
                if width_pct < cost_pct * 3.0 {
                    reason = Some(format!(
                        "区间宽度 {width_pct:.3}% 不足 3 倍交易成本 {:.3}%",
                        cost_pct * 3.0
                    ));
                }
            }
            if let Some(reason) = reason {
                let side = draft.side.clone();
                rejected.push(draft.audit_row("rejected", &side, &reason, "none", "", None));
            } else {
                kept.push(draft);
            }
        }
        if !rejected.is_empty() {
            if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &rejected) {
                tracing::warn!(%error, "震荡市过滤审计写入失败，不影响本轮周期");
            }
        }
        Ok(kept)
    }

    /// 按 1ms.news 负面事件否决同向（做多）候选，并写入信号审计。
    fn filter_news_vetoes(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        drafts: Vec<EntryDraft>,
    ) -> Result<Vec<EntryDraft>, String> {
        if drafts.is_empty() {
            return Ok(drafts);
        }
        let news_cfg = crate::news::read_cfg_tx(tx);
        let mut kept = Vec::with_capacity(drafts.len());
        let mut vetoed = Vec::new();
        for draft in drafts {
            let reason = draft
                .signal_side()
                .and_then(|side| crate::news::veto_reason(tx, &news_cfg, &draft.symbol, side));
            let Some(reason) = reason else {
                kept.push(draft);
                continue;
            };
            vetoed.push(
                draft
                    .audit_row(
                        "rejected",
                        draft.signal_side().unwrap_or("flat"),
                        &reason,
                        "reject",
                        &reason,
                        None,
                    )
                    .with_stage("gate"),
            );
        }
        if !vetoed.is_empty() {
            if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &vetoed) {
                tracing::warn!(%error, "负面资讯否决审计写入失败，不影响本轮下单");
            }
        }
        Ok(kept)
    }

    /// 读复核缓存与并发参数。评分分流已取消，AI 是唯一复核入口。
    fn review_config(tx: &rusqlite::Transaction<'_>) -> (i64, usize) {
        let value = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key = 'ai'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        let ttl = value
            .get("review_cache_ttl_sec")
            .and_then(Value::as_i64)
            .unwrap_or(60)
            .clamp(0, 600);
        let concurrency = value
            .get("review_concurrency")
            .and_then(Value::as_i64)
            .unwrap_or(8)
            .clamp(1, 16) as usize;
        (ttl, concurrency)
    }

    /// 影子模式：保留 AI 审计，但执行参数全部回到量化提案。
    fn shadow_reviews(reviewed: Vec<ReviewedDraft>) -> Vec<ReviewedDraft> {
        reviewed
            .into_iter()
            .map(|ReviewedDraft { draft, result }| {
                let proposal = draft.proposal();
                let Ok(mut entry) = crate::review::apply_review(&proposal, None, false) else {
                    return ReviewedDraft { draft, result };
                };
                // AI 的失效价会提前平仓，影子模式同样不能继承。
                entry.action = match result {
                    Ok(ai) => {
                        entry.reason = format!("影子模式未执行：AI {}；{}", ai.action, ai.reason);
                        entry.data_quality = ai.data_quality;
                        entry.rr_target = ai.rr_target;
                        entry.valid_bars = ai.valid_bars.or(entry.valid_bars);
                        entry.invalidation_text = ai.invalidation_text;
                        entry.risk_text = ai.risk_text;
                        entry.provider = ai.provider;
                        entry.model = ai.model;
                        entry.prompt_profile = ai.prompt_profile;
                        entry.latency = ai.latency;
                        ai.action
                    }
                    Err(error) => {
                        entry.reason =
                            format!("影子模式未执行：AI {}；{}", error.action, error.reason);
                        entry.data_quality = error.data_quality;
                        entry.rr_target = error.rr_target;
                        entry.valid_bars = error.valid_bars.or(entry.valid_bars);
                        entry.invalidation_text = error.invalidation_text;
                        entry.risk_text = error.risk_text;
                        entry.provider = error.provider;
                        entry.model = error.model;
                        entry.prompt_profile = error.prompt_profile;
                        entry.latency = error.latency;
                        error.action
                    }
                };
                entry.reviewed = true;
                entry.scale = None;
                ReviewedDraft {
                    draft,
                    result: Ok(entry),
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    fn review_drafts(
        reviewer: Option<&dyn crate::review::AiReviewer>,
        drafts: Vec<EntryDraft>,
        mode: &str,
        required: bool,
        budget: std::time::Duration,
        cache: Option<&std::sync::Mutex<std::collections::HashMap<String, ReviewCache>>>,
        cache_ttl_sec: i64,
        review_concurrency: usize,
        now: i64,
    ) -> Vec<ReviewedDraft> {
        // AI 边界：复核只能占用周期的一段预算。预算耗尽后剩余候选直接拒绝，
        // 不再排队等供应商，避免一个慢模型把整轮交易拖住。
        let deadline = std::time::Instant::now() + budget;
        let budget_expired = || required && std::time::Instant::now() >= deadline;
        let fail_closed = |_draft: &EntryDraft| {
            Err(crate::review::ReviewError {
                reason: "AI 不可用：复核预算已用完，按 fail-closed 不开仓".to_string(),
                action: "error".to_string(),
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
                prompt_profile: None,
                provider: None,
                model: None,
            })
        };
        let resolve = |draft: &EntryDraft, active: Option<&dyn crate::review::AiReviewer>| {
            let proposal = draft.proposal();
            let started = std::time::Instant::now();
            let mut result = crate::review::apply_review(&proposal, active, required);
            // 总耗时覆盖排队、供应商调用与解析；provider/parse 由复核层带出。
            let wall_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
            match &mut result {
                Ok(entry) => entry.latency.wall_ms = Some(wall_ms),
                Err(error) => error.latency.wall_ms = Some(wall_ms),
            }
            result
        };

        let mut results: Vec<Option<ReviewedDraft>> = drafts.iter().map(|_| None).collect();
        let mut pending: Vec<(usize, EntryDraft, Option<CachedReviewer<'_>>)> = Vec::new();
        for (idx, draft) in drafts.into_iter().enumerate() {
            let score = draft.signal_score();
            let cached = match (required, cache, reviewer) {
                (true, Some(cache), Some(inner)) => Some(CachedReviewer {
                    inner,
                    cache,
                    key: review_cache_key(
                        mode,
                        &draft.symbol,
                        draft.signal_side().unwrap_or("flat"),
                        score,
                        draft.mark_price,
                        draft.stop_price,
                        draft.take_profit,
                        draft.close_time,
                    ),
                    ttl_sec: cache_ttl_sec,
                    now,
                }),
                _ => None,
            };
            // 缓存命中留在主线程，不占用并发工作线程。
            if let Some(decision) = cached.as_ref().and_then(CachedReviewer::cached_decision) {
                let result = resolve(&draft, Some(&CachedAnswerReviewer(&decision)));
                results[idx] = Some(ReviewedDraft { draft, result });
            } else if budget_expired() {
                let result = fail_closed(&draft);
                results[idx] = Some(ReviewedDraft { draft, result });
            } else {
                pending.push((idx, draft, cached));
            }
        }

        let workers = review_concurrency.clamp(1, 16).min(pending.len());
        if reviewer.is_none() || workers <= 1 {
            for (idx, draft, cached) in pending {
                let result = if budget_expired() {
                    fail_closed(&draft)
                } else {
                    let active = cached
                        .as_ref()
                        .map(|inner| inner as &dyn crate::review::AiReviewer);
                    resolve(&draft, active.or(reviewer))
                };
                results[idx] = Some(ReviewedDraft { draft, result });
            }
        } else {
            // 共享工作队列：谁先完成谁取下一单，避免静态分桶里「一慢拖两单」。
            let pending = std::sync::Mutex::new(std::collections::VecDeque::from(pending));
            let collected = std::sync::Mutex::new(Vec::with_capacity(workers * 2));
            let resolve = &resolve;
            let budget_expired = &budget_expired;
            let fail_closed = &fail_closed;
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    let pending = &pending;
                    let collected = &collected;
                    scope.spawn(move || loop {
                        let item = pending.lock().ok().and_then(|mut queue| queue.pop_front());
                        let Some((idx, draft, cached)) = item else {
                            break;
                        };
                        // 每个工作线程在取单前重新核对预算：慢调用结束后
                        // 队列里剩下的候选不再发起新的 AI 请求。
                        let result = if budget_expired() {
                            fail_closed(&draft)
                        } else {
                            let active = cached
                                .as_ref()
                                .map(|inner| inner as &dyn crate::review::AiReviewer);
                            resolve(&draft, active.or(reviewer))
                        };
                        if let Ok(mut items) = collected.lock() {
                            items.push((idx, ReviewedDraft { draft, result }));
                        }
                    });
                }
            });
            let collected = collected.into_inner().unwrap_or_default();
            for (idx, reviewed) in collected {
                results[idx] = Some(reviewed);
            }
        }

        results
            .into_iter()
            .map(|item| item.expect("每个候选都必须有复核结果"))
            .collect()
    }

    /// 复核失败的引擎事件文案：按门禁拒 / AI 命中败率特征拒 / AI 不可用三类区分。
    fn review_event_message(reason: &str) -> String {
        if reason.starts_with("败率特征门禁拒") {
            "败率特征门禁拒".to_string()
        } else if reason.starts_with("AI 命中败率特征拒") {
            "AI 命中败率特征拒".to_string()
        } else if reason.contains("fail-closed") || reason.starts_with("AI 不可用") {
            "AI 不可用，按 fail-closed 跳过开仓".to_string()
        } else {
            "AI 复核否决开仓".to_string()
        }
    }

    fn apply_entries(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        engine: &Value,
        snapshot: &crate::providers::TradingSnapshot,
        reviewed: Vec<ReviewedDraft>,
        executed: &mut Vec<Value>,
    ) -> Result<Vec<LivePlan>, String> {
        let cfg = Self::risk_settings(tx)?;
        let ai_cfg = crate::ai_client::read_ai_config_conn(tx);
        let entry_order_type = LiveOrderType::from_setting(engine["order_type"].as_str());
        let mut strategy_cfg = crate::settings_api::defaults_of("strategy");
        if let Some(stored) = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key='strategy'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            if let (Some(base), Some(overrides)) =
                (strategy_cfg.as_object_mut(), stored.as_object())
            {
                for (key, value) in overrides {
                    base.insert(key.clone(), value.clone());
                }
            }
        }
        // RL 只决定怎么下单；关闭时不读 Q 表，完全走原逻辑。
        let rl_cfg = crate::rl_exec::config_from_conn(tx);
        let rl_table = if rl_cfg.enabled {
            crate::rl_exec::load_q_table(tx)
        } else {
            crate::rl_exec::QTable::new()
        };
        let mut plans = Vec::new();
        let mut available = snapshot.account.available_balance;
        let now = crate::now();
        let mut audit: Vec<crate::signal_audit::AuditSignal> = Vec::new();
        let mut reported_ai = std::collections::HashSet::new();
        let reverse_entry = reverse_entry_enabled(tx)?;
        let flow_cfg = crate::entry_strategies::FlowGuardCfg::from_strategy(&strategy_cfg);
        let liquidation_cfg = crate::liquidation_risk::LiquidationRiskCfg::from_risk(&cfg);
        for ReviewedDraft { mut draft, result } in reviewed {
            let reviewed = match result {
                Ok(reviewed) => reviewed,
                Err(error) => {
                    let message = Self::review_event_message(&error.reason);
                    if reported_ai.insert(message.clone()) {
                        let _ = tx.execute(
                            "INSERT INTO engine_events(ts,level,category,message,payload) VALUES(?1,'warn','ai',?2,?3)",
                            (
                                now,
                                message,
                                serde_json::json!({"symbol": draft.symbol, "reason": error.reason}).to_string(),
                            ),
                        );
                    }
                    if !error.gate_hits.is_empty() {
                        draft.gate_hits = Value::Array(
                            error
                                .gate_hits
                                .iter()
                                .map(|code| serde_json::json!({"code": code}))
                                .collect(),
                        );
                    }
                    audit.push(draft.audit_row(
                        "rejected",
                        draft.signal_side().unwrap_or("flat"),
                        &error.reason,
                        &error.action,
                        &error.reason,
                        Some(&crate::review::AiMeta::from(&error)),
                    ));
                    continue;
                }
            };
            // 复核期间可能已过去数十秒：发单前再用实时标记价校验一次，价格偏离过大直接放弃。
            if let Some(fresh) = crate::market_stream::fresh_mark(
                &draft.symbol,
                crate::market_stream::MARKET_STALE_MS,
                crate::now_millis(),
            )
            .map(|state| state.mark_price)
            {
                if let Some(reason) =
                    realtime_price_guard_reason(&draft.symbol, draft.mark_price, fresh)
                {
                    let row = draft
                        .audit_row(
                            "rejected",
                            draft.signal_side().unwrap_or("flat"),
                            &reason,
                            &reviewed.action,
                            &reviewed.reason,
                            Some(&crate::review::AiMeta::from(&reviewed)),
                        )
                        .with_feature(
                            "realtime_price",
                            serde_json::json!({
                                "signal_price": draft.mark_price,
                                "fresh_price": fresh,
                            }),
                        );
                    audit.push(row);
                    continue;
                }
            }
            let mut final_side = if reviewed.side.is_empty() {
                draft.side.clone()
            } else {
                reviewed.side.clone()
            };
            draft.ai_side = reviewed.side.clone();
            let mut take_profit = if reviewed.take_profit > 0.0 {
                reviewed.take_profit
            } else {
                draft.take_profit
            };
            let leverage = reviewed.leverage;
            let mut stop_price = reviewed.stop_price;
            let original_side = final_side.clone();
            let original_stop_price = stop_price;
            let original_take_profit = take_profit;
            let mut invalidation_price = reviewed.invalidation_price;
            if reverse_entry {
                let (reverse_side, reverse_stop, reverse_take_profit) =
                    reverse_entry_terms(&final_side, draft.mark_price, stop_price, take_profit);
                final_side = reverse_side;
                stop_price = reverse_stop;
                take_profit = reverse_take_profit;
                invalidation_price = reviewed.invalidation_price.map(|price| {
                    if price.is_finite() && price > 0.0 {
                        (2.0 * draft.mark_price - price).max(0.0)
                    } else {
                        0.0
                    }
                });
            }
            // 单仓保证金比例来自 risk.margin_pct（量化信号随提案带入）。
            let raw_margin_pct = draft.margin_pct.clamp(0.0, 100.0);
            let margin_pct = raw_margin_pct;
            let mut features_value: Value = serde_json::from_str(&draft.features_text)
                .unwrap_or_else(|_| serde_json::json!({}));
            let ai_reason = reviewed.reason.clone();
            if let Some(object) = features_value.as_object_mut() {
                object.insert(
                    "ai_review".to_string(),
                    serde_json::json!({
                        "reason": ai_reason,
                        "reviewed": reviewed.reviewed,
                        "action": reviewed.action,

                        "leverage": reviewed.leverage,
                        "margin_pct": margin_pct,
                        "stop_price": stop_price,
                        "take_profit": take_profit,
                        "reverse_entry": reverse_entry,
                        "original_side": if reverse_entry { Some(original_side) } else { None },
                        "original_stop_price": if reverse_entry { Some(original_stop_price) } else { None },
                        "original_take_profit": if reverse_entry { Some(original_take_profit) } else { None },
                        "scale": reviewed.scale,
                        "provider": reviewed.provider,
                        "model": reviewed.model,
                        "prompt_profile": reviewed.prompt_profile,
                        "latency_ms": reviewed
                            .latency
                            .wall_ms
                            .or(reviewed.latency.provider_ms)
                            .unwrap_or(0),
                    }),
                );
                object.insert(
                    "ai_gate".to_string(),
                    serde_json::json!({
                        "loss_signature": if draft.gate_hits.is_null() { "passed" } else { "blocked" },
                        "gate_hits": draft.gate_hits,
                    }),
                );
                object.insert("regime".to_string(), serde_json::json!(draft.regime));
                object.insert(
                    "sub_regime".to_string(),
                    serde_json::json!(draft.sub_regime),
                );
                object.insert(
                    "strategy_type".to_string(),
                    serde_json::json!(draft.strategy_type),
                );
                object.insert("regime_metrics".to_string(), draft.regime_metrics.clone());
            }
            let features_text = serde_json::to_string(&features_value)
                .unwrap_or_else(|_| draft.features_text.clone());
            draft.features_text = features_text.clone();
            // 风险预算（默认 0 关闭）：用实盘止损距离口径，与回测 engine 同公式。
            // 组合预算按现有持仓名义额 × 本次止损距离估算已占用风险
            // （PositionSnapshot 不带逐仓止损价，只能同口径近似）。
            let stop_pct = if draft.mark_price > 0.0 && stop_price > 0.0 {
                ((draft.mark_price - stop_price).abs() / draft.mark_price * 100.0).clamp(0.05, 50.0)
            } else {
                0.0
            };
            let existing_risk: f64 = snapshot
                .positions
                .iter()
                .filter(|position| position.symbol != draft.symbol)
                .map(|position| position.qty.abs() * position.entry_price * stop_pct / 100.0)
                .sum();
            let max_trade_risk_pct = cfg["max_trade_risk_pct"]
                .as_f64()
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let max_portfolio_risk_pct = cfg["max_portfolio_risk_pct"]
                .as_f64()
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let (base_qty, _) = crate::risk::estimate_qty(
                snapshot.account.equity,
                draft.mark_price,
                leverage,
                &crate::risk::SizeParams {
                    margin_pct,
                    min_notional_buffer: cfg["min_notional_buffer"].as_f64().unwrap_or(1.05),
                    max_trade_risk_pct,
                    max_portfolio_risk_pct,
                    stop_pct,
                    existing_risk,
                },
                &draft.filter,
                Some(available),
            );
            // scale 只缩放下单数量，不改变保证金比例；缩到最小名义额以下时按交易所下限抬回。
            let scale = reviewed.scale.unwrap_or(1.0).clamp(0.0, 1.0);
            let mut qty = draft.filter.floor_qty(base_qty * scale);
            if base_qty > 0.0 {
                let buffer = cfg["min_notional_buffer"]
                    .as_f64()
                    .unwrap_or(1.05)
                    .clamp(1.0, 3.0);
                let need = draft.filter.effective_min_notional(draft.mark_price) * buffer;
                let min_qty = draft
                    .filter
                    .effective_min_qty(draft.mark_price)
                    .max(draft.filter.ceil_qty(need / draft.mark_price));
                if qty < min_qty {
                    qty = min_qty;
                }
            }
            let target_margin = snapshot.account.equity * margin_pct / 100.0;
            // Flow 族降级为执行/风控输入：按盘口失衡、主动差、CVD、footprint 判断逆向选择；
            // 逆向流超阈值时不追单（等待下一轮扫描），缺失流数据不阻断。
            let flow_input = crate::entry_strategies::FlowInput {
                imbalance: crate::book_stream::imbalance(&draft.symbol),
                taker_delta: crate::book_stream::taker_delta(&draft.symbol),
                cvd_usd: crate::book_stream::cvd_usd(&draft.symbol),
                vpin: crate::book_stream::vpin(&draft.symbol),
                footprint: crate::book_stream::footprint(&draft.symbol, 5),
            };
            let quote_volume = features_value
                .get("quote_volume")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let flow_block_reason = crate::entry_strategies::flow_entry_guard_reason(
                &final_side,
                &flow_input,
                quote_volume,
                &flow_cfg,
            );
            let cascade_block_reason = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == draft.symbol)
                .and_then(|market| {
                    runtime_cascade_trigger(market, crate::now_millis(), &liquidation_cfg)
                })
                .map(|trigger| {
                    format!(
                        "清算级联（{} 强平 ${:.0} ≥ ${:.0}，{}），暂停开仓",
                        trigger.side, trigger.liquidated_usd, trigger.threshold_usd, trigger.source
                    )
                });
            // 先走持仓数量/同标的/冷却门禁：同标的已有仓位时，直接给出「已有持仓」，
            // 不能被后面的「仓位过小」抢先，导致审计原因看起来像仓位计算错误。
            let blocked = if qty <= 0.0 {
                Some("可用余额或风险预算不足，下单量为 0".to_string())
            } else if let Some(reason) = manual_exit_block_reason(
                tx,
                mode,
                &draft.symbol,
                draft.close_time,
                crate::now_millis(),
            )? {
                Some(reason)
            } else if let Some(reason) =
                Self::entry_allowed(tx, mode, snapshot, &draft.symbol, &final_side, now)?
            {
                Some(reason)
            } else if let Some(reason) = cascade_block_reason.clone() {
                Some(reason)
            } else if let Some(reason) = flow_block_reason.clone() {
                Some(reason)
            } else if position_margin_too_small(
                qty,
                draft.mark_price,
                leverage,
                snapshot.account.equity,
                margin_pct,
            ) {
                Some(format!(
                    "仓位过小：保证金 {:.2} USDT 低于目标 {:.2} USDT 的 40%，跳过开仓",
                    qty * draft.mark_price / leverage,
                    target_margin
                ))
            } else {
                None
            };
            if let Some(reason) = blocked {
                let mut row = draft
                    .audit_row(
                        "rejected",
                        draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                        &reason,
                        &reviewed.action,
                        &reviewed.reason,
                        Some(&crate::review::AiMeta::from(&reviewed)),
                    )
                    .with_feature(
                        "sizing",
                        serde_json::json!({
                            "available": available,
                            "base_qty": base_qty,
                            "qty": qty,
                            "scale": scale,
                            "margin_pct": margin_pct,
                            "leverage": leverage,
                            "target_margin": target_margin,
                        }),
                    );
                if flow_block_reason.is_some() {
                    row = row.with_feature(
                        "flow_guard",
                        serde_json::json!({
                            "adverse_score": crate::entry_strategies::flow_adverse_score(
                                &final_side,
                                &flow_input,
                                quote_volume
                            ),
                            "threshold": flow_cfg.adverse_block,
                            "enabled": flow_cfg.enabled,
                            "vpin": flow_input.vpin,
                            "taker_delta": flow_input.taker_delta,
                            "imbalance": flow_input.imbalance,
                        }),
                    );
                }
                audit.push(row);
                continue;
            }
            let side = if final_side == "long" { "BUY" } else { "SELL" };
            let entry = EntryTerms {
                leverage,
                stop: stop_price,
                take_profit,
                score: draft.score,
                invalidation_price,
            };
            if mode == "live" {
                // 上一轮挂出去的开仓单还没结论时，绝不能再发第二张；
                // 本地没有持仓不代表交易所没有挂单。
                if Self::live_entry_inflight(tx, &draft.symbol)? {
                    audit.push(draft.audit_row(
                        "rejected",
                        draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                        "已有未完成的实盘开仓挂单，等待成交或对账",
                        &reviewed.action,
                        &reviewed.reason,
                        Some(&crate::review::AiMeta::from(&reviewed)),
                    ));
                    break;
                }
                let book = snapshot
                    .markets
                    .iter()
                    .find(|market| market.symbol == draft.symbol);
                let (bid, ask) = book
                    .map(|market| (market.bid, market.ask))
                    .unwrap_or((draft.mark_price, draft.mark_price));
                let fallback = Self::limit_entry_price(side, bid, ask, draft.mark_price);
                // AI 建议价按 tick 归整后仍满足方向与 0.5% 容差才采用，否则回退买一/卖一。
                let configured_limit =
                    crate::fast_risk::gate_ai_value(reviewed.entry_price, ai_cfg.use_entry_price)
                        .and_then(|ai_entry_price| {
                            Self::preferred_limit_price(
                                side,
                                draft.mark_price,
                                ai_entry_price,
                                draft.filter.price_tick,
                            )
                        })
                        .unwrap_or(fallback);
                // RL 只用盘口不平衡、价差、波动率与订单大小选执行动作。
                let action = if rl_cfg.enabled {
                    let (bid_qty, ask_qty) = crate::book_stream::quote(&draft.symbol)
                        .map(|book| (book.bid_qty, book.ask_qty))
                        .unwrap_or((0.0, 0.0));
                    let spread_bps = book.map(|market| market.spread_bps).unwrap_or(0.0);
                    let atr_pct = features_value
                        .get("atr_pct")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let state = crate::rl_exec::state_from_market(
                        bid_qty,
                        ask_qty,
                        spread_bps,
                        atr_pct,
                        qty * draft.mark_price,
                        snapshot.account.equity,
                    );
                    rl_table.decide(&state, rl_cfg.epsilon)
                } else {
                    crate::rl_exec::RlAction::Market
                };
                let default_kind = match entry_order_type {
                    LiveOrderType::Market => crate::rl_exec::OrderKind::Market,
                    LiveOrderType::LimitPostOnly => crate::rl_exec::OrderKind::Limit,
                };
                let resolved = crate::rl_exec::resolve_execution(
                    rl_cfg.enabled,
                    default_kind,
                    Some(configured_limit),
                    action,
                    side,
                    rl_cfg.max_wait_ms,
                );
                // Wait：上限内本轮不生成订单，候选留待下一轮重新评估。
                if matches!(resolved.kind, crate::rl_exec::OrderKind::Wait) {
                    let mut row = draft
                        .audit_row(
                            "pending",
                            draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                            "",
                            &reviewed.action,
                            &reviewed.reason,
                            Some(&crate::review::AiMeta::from(&reviewed)),
                        )
                        .with_feature("client_order_id", serde_json::json!(&draft.client_id))
                        .with_feature("rl_action", serde_json::json!("wait"))
                        .with_feature("rl_deferred", serde_json::json!(true));
                    if let Some(note) = &resolved.note {
                        row = row.with_feature("rl_note", serde_json::json!(note));
                    }
                    audit.push(row);
                    break;
                }
                let order_type = match resolved.kind {
                    crate::rl_exec::OrderKind::Market => LiveOrderType::Market,
                    crate::rl_exec::OrderKind::Limit => LiveOrderType::LimitPostOnly,
                    crate::rl_exec::OrderKind::Wait => {
                        unreachable!("Wait 已在上方提前跳过")
                    }
                };
                // RL 偏移价必须按交易所 tick 归整：买单向下、卖单向上，
                // 与 AI 限价走同一条归整路径，避免 -4014 精度拒绝。
                let price = match resolved.kind {
                    crate::rl_exec::OrderKind::Limit => resolved.price.map(|price| {
                        if side == "BUY" {
                            crate::live::floor_to_step(price, draft.filter.price_tick)
                        } else {
                            crate::live::ceil_to_step(price, draft.filter.price_tick)
                        }
                    }),
                    crate::rl_exec::OrderKind::Market => resolved.price,
                    crate::rl_exec::OrderKind::Wait => None,
                };
                let purpose = "entry";
                // Split：每笔真实下单，单笔按 filter.floor_qty 归整，余量并入最后一笔。
                let qtys = if resolved.parts >= 2 {
                    crate::rl_exec::split_qtys(qty, resolved.parts, |value| {
                        draft.filter.floor_qty(value)
                    })
                } else {
                    vec![qty]
                };
                let split_total = qtys.len();
                for (part_index, part_qty) in qtys.iter().copied().enumerate() {
                    let client_id = if split_total > 1 {
                        format!("{}-s{part_index}", draft.client_id)
                    } else {
                        draft.client_id.clone()
                    };
                    plans.push(LivePlan {
                        symbol: draft.symbol.clone(),
                        position_side: final_side.clone(),
                        side: side.into(),
                        qty: part_qty,
                        purpose: purpose.into(),
                        mark_price: draft.mark_price,
                        order_type,
                        price,
                        entry: Some(entry.clone()),
                        features: Some(features_text.clone()),
                        decision_id: Some(draft.decision_id.clone()),
                    });
                    // 实盘单还没发出去，只能记「挂单中」，成交与否由后面的结算补账。
                    let mut row = draft
                        .audit_row(
                            "pending",
                            draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                            "",
                            &reviewed.action,
                            &reviewed.reason,
                            Some(&crate::review::AiMeta::from(&reviewed)),
                        )
                        .with_feature("client_order_id", serde_json::json!(&client_id));
                    if rl_cfg.enabled {
                        row = row
                            .with_feature("rl_action", serde_json::json!(&resolved.action_key))
                            .with_feature("rl_degraded", serde_json::json!(resolved.degraded));
                        if let Some(note) = &resolved.note {
                            row = row.with_feature("rl_note", serde_json::json!(note));
                        }
                        if split_total > 1 {
                            row = row
                                .with_feature("rl_split", serde_json::json!(split_total))
                                .with_feature("rl_part", serde_json::json!(part_index));
                        }
                    }
                    audit.push(row);
                }
                break;
            }
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orders WHERE mode='demo' AND client_order_id=?1)",
                    [&draft.client_id],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if exists {
                audit.push(draft.audit_row(
                    "rejected",
                    draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                    "同一根 K 线已开过单，忽略重复开仓",
                    &reviewed.action,
                    &reviewed.reason,
                    Some(&crate::review::AiMeta::from(&reviewed)),
                ));
                continue;
            }
            let margin = draft.mark_price * qty / leverage;
            let fee_rate = cfg["fee_rate_taker"].as_f64().unwrap_or(0.0005);
            tx.execute("INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,client_order_id,exchange_order_id,reduce_only,mode,latency_ms) VALUES(?1,?2,?3,'MARKET',?4,?5,'FILLED','entry',?6,'',0,'demo',0)", (now, &draft.symbol, side, qty, draft.mark_price, &draft.client_id)).map_err(|e| e.to_string())?;
            // 决策溯源：订单行已落库，这里只补写 decision_id；旧库缺列时跳过。
            let _ = tx.execute(
                "UPDATE orders SET decision_id=?1 WHERE client_order_id=?2 AND mode=?3",
                (&draft.decision_id, &draft.client_id, mode),
            );
            Self::insert_entry_position(
                tx,
                mode,
                &draft.symbol,
                &final_side,
                qty,
                draft.mark_price,
                &entry,
                fee_rate,
                now,
                Some(&features_text),
                Some(&draft.decision_id),
                Some(&crate::review::AiEntryMeta::from_reviewed(&reviewed)),
            )?;

            available -= margin + draft.mark_price * qty * fee_rate;
            executed.push(serde_json::json!({"symbol": draft.symbol, "side": side, "qty": qty, "price": draft.mark_price, "reason": "entry", "client_order_id": draft.client_id}));
            audit.push(draft.audit_row(
                "opened",
                final_side.as_str(),
                "",
                &reviewed.action,
                &reviewed.reason,
                Some(&crate::review::AiMeta::from(&reviewed)),
            ));
        }
        // 审计写入失败不能拖垮下单：日志里留痕，下一轮继续。
        if !audit.is_empty() {
            if let Err(error) = crate::signal_audit::record(tx, mode, now, &audit) {
                tracing::warn!(%error, "信号审计写入失败，不影响本轮下单");
            }
        }
        Ok(plans)
    }

    fn insert_entry_position(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        symbol: &str,
        side: &str,
        qty: f64,
        price: f64,
        entry: &EntryTerms,
        fee_rate: f64,
        now: i64,
        features: Option<&str>,
        decision_id: Option<&str>,
        ai_meta: Option<&crate::review::AiEntryMeta>,
    ) -> Result<(), String> {
        // 部分成交可能先被持仓同步接管（sl/tp 已从 entry_terms 补齐）；
        // 订单终态结算时必须合并到同一行，否则会生成第二笔重复仓位。
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM positions WHERE mode=?1 AND symbol=?2 AND side=?3 \
                 AND status='open' ORDER BY id DESC LIMIT 1",
                (mode, symbol, side),
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let position_id = if let Some(id) = existing {
            tx.execute(
                "UPDATE positions SET qty=?1, entry_price=?2, mark_price=?2, peak_price=?2, \
                 trough_price=?2, leverage=?3, margin=?4, sl_price=?5, tp_price=?6, \
                 initial_sl_price=?5, signal_score=?7, invalidation_price=?8 WHERE id=?9",
                (
                    qty,
                    price,
                    entry.leverage.max(1.0),
                    qty * price / entry.leverage.max(1.0),
                    entry.stop,
                    entry.take_profit,
                    entry.score,
                    entry.invalidation_price,
                    id,
                ),
            )
            .map_err(|error| error.to_string())?;
            id
        } else {
            tx.execute("INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,margin,sl_price,tp_price,peak_price,trough_price,initial_sl_price,signal_score,opened_at,closed_at,exit_price,exit_reason,realized_pnl,fees,status,mode,venue_unrealized,venue_ts,partial_taken_at,ai_reason,entry_slippage_bps,trade_id,invalidation_price) VALUES(?1,?2,?3,?4,?4,?5,?6,?7,?8,?4,?4,?7,?9,?10,0,0,'',0,?11,'open',?12,0,0,0,'',0,0,?13)", (symbol, side, qty, price, entry.leverage, qty * price / entry.leverage, entry.stop, entry.take_profit, entry.score, now, qty * price * fee_rate, mode, entry.invalidation_price)).map_err(|e| e.to_string())?;
            tx.last_insert_rowid()
        };
        // 开仓费单独存一列：部分平仓要按比例分摊，不能从累计 fees 反推。
        // 旧库/测试夹具缺列时忽略，平仓侧会按 0 回退。
        let _ = tx.execute(
            "UPDATE positions SET entry_fee=?1 WHERE id=?2",
            (qty * price * fee_rate, position_id),
        );
        if let Some(ai) = ai_meta {
            // 旧库/测试夹具可能没有这些列：忽略即可，不能因为审计字段缺列拖垮开仓。
            let scale = ai.scale.unwrap_or(if ai.reviewed { 1.0 } else { 0.0 });
            let _ = tx.execute(
                "UPDATE positions SET ai_reason=?1, ai_action=?2, ai_scale=?3, \
                 ai_reviewed=?4, ai_provider=?5, ai_model=?6, ai_prompt_profile=?7, ai_latency_ms=?8 \
                 WHERE id=?9",
                (
                    &ai.reason,
                    &ai.action,
                    scale,
                    i64::from(ai.reviewed),
                    ai.provider.as_deref().unwrap_or(""),
                    ai.model.as_deref().unwrap_or(""),
                    ai.prompt_profile.as_deref().unwrap_or(""),
                    ai.latency_ms,
                    position_id,
                ),
            );
        }
        if let Some(features) = features {
            tx.execute(
                "UPDATE positions SET features=?1 WHERE id=?2",
                (features, position_id),
            )
            .map_err(|e| e.to_string())?;
            // 区间上下文从同一份 features 解析，避免开仓路径各自拼一份。
            if let Ok(value) = serde_json::from_str::<Value>(features) {
                let regime = value["regime"].as_str().unwrap_or("unknown");
                let sub_regime = value["sub_regime"].as_str().unwrap_or("unknown");
                let strategy_type = value["strategy_type"]
                    .as_str()
                    .unwrap_or("trend")
                    .to_string();
                let metrics = value.get("regime_metrics").cloned().unwrap_or(Value::Null);
                let metrics_text = if metrics.is_null() {
                    None
                } else {
                    serde_json::to_string(&metrics).ok()
                };
                let _ = tx.execute(
                    "UPDATE positions SET regime=?1, sub_regime=?2, strategy_type=?3, \
                     regime_metrics=?4 WHERE id=?5",
                    (regime, sub_regime, strategy_type, metrics_text, position_id),
                );
            }
        }
        if let Some(decision_id) = decision_id {
            // 决策溯源列在新库里一定存在；旧库/最小测试夹具缺列时忽略即可。
            let _ = tx.execute(
                "UPDATE positions SET decision_id=?1 WHERE id=?2",
                (decision_id, position_id),
            );
        }
        Ok(())
    }

    /// 开仓前的最后一道闸门。返回 Ok(None) 表示放行，
    /// Ok(Some(原因)) 表示被挡下——原因要写进信号审计，
    /// 「为什么没开仓」不能只说「不允许」。
    fn entry_allowed(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
        symbol: &str,
        side: &str,
        now: i64,
    ) -> Result<Option<String>, String> {
        let global_cooldown: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM cooldowns WHERE kind='global' AND until_ts>?1)",
                [now],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if global_cooldown {
            return Ok(Some("全局冷却中，本轮不新开仓".to_string()));
        }
        let cooldown: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM cooldowns WHERE symbol=?1 AND until_ts>?2)",
                (symbol, now),
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if cooldown {
            return Ok(Some(format!("{symbol} 处于冷却期")));
        }
        // 同标的同方向连续失败记忆：该组合在 24 小时内最近两笔均亏损 → 冷却。
        let side_cooldown: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM cooldowns WHERE symbol=?1 AND kind='symbol_side' AND until_ts>?2)",
                (format!("{symbol}:{side}"), now),
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if side_cooldown {
            return Ok(Some(format!("{symbol} {side} 同向连续失败冷却中")));
        }
        let equity = snapshot.account.equity;
        if !equity.is_finite() || equity <= 0.0 {
            return Ok(Some("账户权益为 0，无法开仓".to_string()));
        }
        // 最大持仓数来自 engine.max_positions；1 = 单仓模式。
        let engine_settings: Value = tx
            .query_row(
                "SELECT value FROM app_settings WHERE key='engine'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        let max_positions = engine_settings["max_positions"]
            .as_i64()
            .unwrap_or(2)
            .clamp(1, 10);
        let open_symbols: Vec<String> = {
            // 救援/对冲腿不占用主仓名额，也不阻止同标的主仓判定。
            let mut stmt = tx
                .prepare(
                    "SELECT symbol FROM positions WHERE mode=?1 AND status='open' AND qty>0 \
                     AND CASE WHEN json_valid(features) \
                       THEN COALESCE(json_extract(features,'$.leg_type'),'main') ELSE 'main' END='main'",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([mode], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        if open_symbols.iter().any(|held| held == symbol) {
            return Ok(Some(format!("已有持仓：{symbol}")));
        }
        let count = open_symbols.len() as i64;
        if count >= max_positions {
            return Ok(Some(format!("持仓数 {count} 已达上限 {max_positions}")));
        }
        // 显式每日开仓上限：独立于 max_positions 的持仓槽位，按自然日统计已接受的开仓单。
        // 失败/撤销的订单不占额度；上一日订单不跨日累计。
        let risk = Self::risk_settings(tx)?;
        let max_daily_entries = risk["max_daily_entries"].as_i64().unwrap_or(0).max(0);
        if max_daily_entries > 0 {
            let timezone_offset = engine_settings["timezone_offset"].as_i64().unwrap_or(8);
            let (day_start, day_end) = local_day_bounds(now, timezone_offset);
            let entries_today: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM orders WHERE mode=?1 AND purpose='entry' \
                     AND reduce_only=0 AND ts>=?2 AND ts<?3 \
                     AND status NOT IN ('REJECTED','CANCELED','EXPIRED')",
                    (mode, day_start, day_end),
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if entries_today >= max_daily_entries {
                return Ok(Some(format!(
                    "今日开仓 {entries_today} 笔已达每日上限 {max_daily_entries}"
                )));
            }
        }
        Ok(None)
    }

    /// close_on_halt 触发的 demo 全平：复用管仓平仓的成交结算路径，
    /// 只处理本地账本，不发网络请求。标记价缺失时用当前行情快照兜底。
    fn flatten_demo_positions(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
        fee_rate: f64,
        executed: &mut Vec<Value>,
    ) -> Result<(), String> {
        if mode != "demo" {
            return Ok(());
        }
        let cycle_id = format!("halt-{}", crate::now());
        let rows: Vec<(i64, String, String, f64, f64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id,symbol,side,qty,mark_price FROM positions \
                     WHERE mode=?1 AND status='open' AND qty>0 ORDER BY id",
                )
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([mode], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        for (id, symbol, side, qty, mark_price) in rows {
            let mark = if mark_price.is_finite() && mark_price > 0.0 {
                mark_price
            } else {
                snapshot
                    .markets
                    .iter()
                    .find(|market| market.symbol == symbol)
                    .map(|market| market.mark_price)
                    .unwrap_or(0.0)
            };
            let action = crate::manage::ManageAction::Close {
                reason: crate::exit_reason::ExitReason::RiskHalt
                    .as_str()
                    .to_string(),
            };
            let Some(fill) = crate::execution::demo_fill_for_manage(
                &cycle_id,
                &symbol,
                &side,
                qty,
                mark,
                Some(id),
                &action,
            ) else {
                continue;
            };
            let (applied, trade_id) =
                crate::execution::apply_demo_fill_tx(tx, mode, crate::now(), fee_rate, &fill)?;
            if applied {
                executed.push(json!({
                    "symbol": fill.symbol,
                    "side": fill.side,
                    "qty": fill.qty,
                    "price": fill.price,
                    "reason": fill.reason,
                    "client_order_id": fill.client_order_id,
                    "trade_id": trade_id,
                }));
            }
        }
        Ok(())
    }

    fn execute_demo_cycle(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        symbols: &[String],
        positions: &[crate::manage::ManagedPosition],
        position_ids: &[i64],
        report: &crate::cycle::CycleReport,
        snapshot: &crate::providers::TradingSnapshot,
        enabled: bool,
    ) -> Result<Vec<Value>, String> {
        if !enabled || mode != "demo" {
            return Ok(Vec::new());
        }
        let fee_rate = Self::risk_settings(tx)?["fee_rate_taker"]
            .as_f64()
            .unwrap_or(0.0005);
        let cycle_id = format!(
            "{}-{}",
            crate::now(),
            snapshot
                .markets
                .iter()
                .filter_map(|market| market.candles.last().map(|candle| candle.close_time))
                .max()
                .unwrap_or(0)
        );
        let mut executed = Vec::new();
        for (((symbol, position), id), action) in symbols
            .iter()
            .zip(positions.iter())
            .zip(position_ids.iter())
            .zip(report.manage.iter())
        {
            match action {
                crate::manage::ManageAction::Hold => {}
                crate::manage::ManageAction::MoveToBreakeven { new_sl } => {
                    tx.execute("UPDATE positions SET sl_price=?1 WHERE id=?2", (new_sl, id))
                        .map_err(|error| error.to_string())?;
                    executed.push(serde_json::json!({
                        "symbol": symbol,
                        "action": "move_to_breakeven",
                        "sl_price": new_sl,
                    }));
                }
                action => {
                    let Some(fill) = crate::execution::demo_fill_for_manage(
                        &cycle_id,
                        symbol,
                        &position.side,
                        position.qty,
                        position.mark_price,
                        Some(*id),
                        action,
                    ) else {
                        continue;
                    };
                    let (applied, trade_id) = crate::execution::apply_demo_fill_tx(
                        tx,
                        mode,
                        crate::now(),
                        fee_rate,
                        &fill,
                    )?;
                    if applied {
                        executed.push(serde_json::json!({
                            "symbol": fill.symbol,
                            "side": fill.side,
                            "qty": fill.qty,
                            "price": fill.price,
                            "reason": fill.reason,
                            "client_order_id": fill.client_order_id,
                            "trade_id": trade_id,
                        }));
                    }
                }
            }
        }
        Ok(executed)
    }

    /// 模拟盘分腿执行：独立仓位、独立止损止盈。
    /// 实盘反向对冲腿走 `live_leg_plans` + `settle_live` 的独立仓位路径。
    fn maybe_open_demo_legs(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        strategy: &Value,
        snapshot: &crate::providers::TradingSnapshot,
        engine_enabled: bool,
    ) -> Result<Vec<Value>, String> {
        if mode != "demo" || !engine_enabled {
            return Ok(Vec::new());
        }
        let cfg = crate::rescue::LegConfig::from_strategy(strategy);
        if !cfg.any_enabled() {
            return Ok(Vec::new());
        }

        let rows = open_leg_rows(tx, mode)?;

        // 每个父仓累计开过的对冲腿数量（含已平仓）：盈利/亏损对冲共用，
        // 保证一个主仓最多一条反向腿。
        let mut hedge_counts = load_hedge_counts(tx, mode)?;

        let mut opened = Vec::new();
        for row in &rows {
            let kind = crate::rescue::leg_type(&row.features);
            if !kind.is_empty() && kind != "main" {
                continue;
            }
            let Some(mark) = mark_price_of(snapshot, &row.symbol) else {
                continue;
            };

            let hedge_count = hedge_counts.get(&row.id).copied().unwrap_or(0);
            if hedge_count == 0 {
                if let Some(hedge) = crate::rescue::loss_hedge_proposal(
                    &row.side,
                    row.qty,
                    row.entry,
                    row.sl,
                    mark,
                    &cfg,
                    cfg.qty_step,
                    cfg.min_qty,
                ) {
                    if hedge.qty > 0.0 {
                        *hedge_counts.entry(row.id).or_default() += 1;
                        opened.push(Self::open_demo_hedge(
                            tx,
                            mode,
                            row,
                            &hedge,
                            "loss_hedge",
                            mark,
                        )?);
                        continue;
                    }
                }
                if let Some(hedge) = crate::rescue::profit_hedge_proposal(
                    &row.side,
                    row.qty,
                    row.entry,
                    row.sl,
                    row.tp,
                    mark,
                    &cfg,
                    cfg.qty_step,
                    cfg.min_qty,
                ) {
                    if hedge.qty > 0.0 {
                        *hedge_counts.entry(row.id).or_default() += 1;
                        opened.push(Self::open_demo_hedge(
                            tx,
                            mode,
                            row,
                            &hedge,
                            "profit_hedge",
                            mark,
                        )?);
                    }
                }
            }
        }
        Ok(opened)
    }

    /// 主仓已平掉的反向对冲腿：按标记价补一笔模拟平仓，避免留下裸空/裸多。
    fn close_orphan_demo_hedges(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<Vec<Value>, String> {
        if mode != "demo" {
            return Ok(Vec::new());
        }
        let rows: Vec<(i64, String, String, f64, f64, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT p.id,p.symbol,p.side,p.qty,COALESCE(p.mark_price,0),\
                     COALESCE(CASE WHEN json_valid(p.features) \
                       THEN json_extract(p.features,'$.parent_position_id') END,0) \
                     FROM positions p WHERE p.mode=?1 AND p.status='open' AND p.qty>0 \
                     AND CASE WHEN json_valid(p.features) \
                       THEN json_extract(p.features,'$.leg_type') END='hedge'",
                )
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([mode], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let fee_rate = Self::risk_settings(tx)?["fee_rate_taker"]
            .as_f64()
            .unwrap_or(0.0005);
        let cycle_id = format!("orphan-{}", crate::now());
        let mut closed = Vec::new();
        for (id, symbol, side, qty, stored_mark, parent_id) in rows {
            if parent_open(tx, parent_id)? {
                continue;
            }
            let mark = snapshot
                .markets
                .iter()
                .find(|market| market.symbol == symbol)
                .map(|market| market.mark_price)
                .filter(|price| price.is_finite() && *price > 0.0)
                .unwrap_or(stored_mark);
            let action = crate::manage::ManageAction::Close {
                reason: crate::exit_reason::ExitReason::HedgeParentClosed
                    .as_str()
                    .to_string(),
            };
            let Some(fill) = crate::execution::demo_fill_for_manage(
                &cycle_id,
                &symbol,
                &side,
                qty,
                mark,
                Some(id),
                &action,
            ) else {
                continue;
            };
            let (applied, trade_id) =
                crate::execution::apply_demo_fill_tx(tx, mode, crate::now(), fee_rate, &fill)?;
            if applied {
                closed.push(json!({
                    "symbol": symbol,
                    "side": side,
                    "qty": qty,
                    "price": mark,
                    "reason": "hedge_parent_closed",
                    "trade_id": trade_id,
                }));
            }
        }
        Ok(closed)
    }

    /// 落一条模拟对冲腿，并返回对应的审计条目。
    fn open_demo_hedge(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        row: &OpenLegRow,
        hedge: &crate::rescue::HedgeProposal,
        purpose: &str,
        mark: f64,
    ) -> Result<Value, String> {
        let id = Self::insert_demo_leg(
            tx,
            mode,
            row.id,
            &row.symbol,
            hedge.side,
            hedge.qty,
            mark,
            hedge.sl,
            hedge.tp,
            0.0,
            row.leverage,
            "hedge",
            purpose,
        )?;
        Ok(json!({
            "symbol": &row.symbol,
            "side": hedge.side,
            "action": purpose,
            "position_id": id,
            "qty": hedge.qty,
            "price": mark,
            "parent_id": row.id,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_demo_leg(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        parent_id: i64,
        symbol: &str,
        side: &str,
        qty: f64,
        price: f64,
        sl: f64,
        tp: f64,
        score: f64,
        leverage: f64,
        kind: &str,
        purpose: &str,
    ) -> Result<i64, String> {
        let leverage = leverage.max(1.0);
        let margin = qty * price / leverage;
        let features = crate::rescue::leg_features(kind, parent_id);
        let now = crate::now();
        let fee_rate = 0.0005;
        tx.execute(
            "INSERT INTO positions(symbol,side,qty,entry_price,mark_price,leverage,margin,\
             sl_price,tp_price,peak_price,trough_price,initial_sl_price,signal_score,\
             opened_at,closed_at,exit_price,exit_reason,realized_pnl,fees,status,mode,\
             venue_unrealized,venue_ts,partial_taken_at,ai_reason,entry_slippage_bps,\
             trade_id,invalidation_price,features) \
             VALUES(?1,?2,?3,?4,?4,?5,?6,?7,?8,?4,?4,?7,?9,?10,0,0,'',0,?11,'open',?12,\
             0,0,0,'',0,0,0,?13)",
            (
                symbol,
                side,
                qty,
                price,
                leverage,
                margin,
                sl,
                tp,
                score,
                now,
                qty * price * fee_rate,
                mode,
                &features,
            ),
        )
        .map_err(|error| format!("写入{kind}腿失败: {error}"))?;
        let id = tx.last_insert_rowid();
        let _ = tx.execute(
            "UPDATE positions SET entry_fee=?1 WHERE id=?2",
            (qty * price * fee_rate, id),
        );
        let client_order_id = format!("demo-leg-{kind}-{parent_id}-{now}");
        tx.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
             client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(?1,?2,?3,'MARKET',?4,?5,'FILLED',?6,?7,'',0,?8,0)",
            (
                now,
                symbol,
                if side == "long" { "BUY" } else { "SELL" },
                qty,
                price,
                purpose,
                &client_order_id,
                mode,
            ),
        )
        .map_err(|error| format!("写入{kind}腿订单失败: {error}"))?;
        let _ = tx.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) \
             VALUES(?1,'info','legs',?2,?3)",
            (
                now,
                format!("模拟盘开{kind}腿 {symbol}"),
                json!({
                    "kind": kind,
                    "parent_id": parent_id,
                    "symbol": symbol,
                    "side": side,
                    "qty": qty,
                    "price": price,
                })
                .to_string(),
            ),
        );
        Ok(id)
    }

    pub(crate) fn exchange_credentials(&self, mode: &str) -> Result<(String, String), String> {
        credentials_for(&self.db, &self.master_key, mode)
    }

    pub(crate) fn live_credentials(&self) -> Result<LiveCreds, String> {
        let (api_key, secret) = self.exchange_credentials("live")?;
        let engine = self
            .db
            .setting("engine")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        Ok(LiveCreds {
            base: "https://fapi.binance.com".to_string(),
            api_key,
            secret,
            recv_window_ms: engine["recv_window_ms"]
                .as_i64()
                .unwrap_or(5_000)
                .clamp(1_000, 60_000),
        })
    }

    pub(crate) fn ban_gate(&self) -> crate::submit::BanGate {
        load_ban_gate(&self.db)
    }

    pub(crate) fn save_ban_gate(&self, gate: &crate::submit::BanGate) {
        store_ban_gate(&self.db, gate);
    }

    pub(crate) async fn build_live(
        &self,
        gate: &mut crate::submit::BanGate,
        creds: &LiveCreds,
        method: &str,
        path: &str,
        params: &[(String, String)],
    ) -> Result<crate::submit::PreparedRequest, String> {
        let now = crate::now_millis();
        let timestamp = crate::exchange_time::signed_timestamp(&creds.base).await;
        crate::submit::prepare(
            gate,
            now,
            method,
            &creds.base,
            path,
            params,
            &creds.api_key,
            &creds.secret,
            timestamp,
            creds.recv_window_ms,
        )
    }

    /// 发单前先落一条 `SUBMITTING`：进程崩在请求中途，也能在对账里看到这笔悬案。
    fn reserve_order(
        &self,
        plan: &LivePlan,
        client_order_id: &str,
        qty: f64,
    ) -> Result<(), String> {
        let mut conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        if let Some(entry) = &plan.entry {
            upsert_state(
                &tx,
                &format!("entry_terms.{client_order_id}"),
                &serde_json::to_string(entry).map_err(|e| e.to_string())?,
            )?;
        }
        if let Some(features) = &plan.features {
            upsert_state(&tx, &format!("entry_features.{client_order_id}"), features)?;
        }
        tx.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
             client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(?1,?2,?3,?4,?5,?6,'SUBMITTING',?7,?8,'',?9,'live',0)",
            (
                crate::now(),
                &plan.symbol,
                &plan.side,
                plan.order_type.as_str(),
                qty,
                plan.price.unwrap_or(0.0),
                &plan.purpose,
                client_order_id,
                plan.entry.is_none(),
            ),
        )
        .map_err(|error| error.to_string())?;
        if let Some(decision_id) = plan.decision_id.as_deref() {
            // 决策溯源：订单行已落库，补写 decision_id；旧库缺列时忽略。
            let _ = tx.execute(
                "UPDATE orders SET decision_id=?1 WHERE client_order_id=?2 AND mode='live'",
                (decision_id, client_order_id),
            );
        }
        tx.commit().map_err(|e| e.to_string())
    }

    fn update_order_status(
        &self,
        client_order_id: &str,
        status: &str,
        exchange_order_id: &str,
    ) -> Result<(), String> {
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        conn.execute(
            "UPDATE orders SET status=?1, exchange_order_id=CASE WHEN ?2='' THEN exchange_order_id ELSE ?2 END \
             WHERE client_order_id=?3 AND mode='live'",
            (status, exchange_order_id, client_order_id),
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn settle_live(
        &self,
        plan: &LivePlan,
        client_order_id: &str,
        qty: f64,
        fee_rate: f64,
        reply: &crate::live::Reply,
        latency_ms: i64,
    ) -> Result<Option<String>, String> {
        use crate::live::Reply;
        let mut conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let mut review_ids: Vec<i64> = Vec::new();
        if plan.entry.is_some()
            && matches!(
                plan.purpose.as_str(),
                "entry" | "profit_hedge" | "loss_hedge"
            )
        {
            if let Reply::Filled {
                order_id,
                executed_qty,
                avg_price,
            } = reply
            {
                let key = format!("entry_terms.{client_order_id}");
                let raw: Option<String> = tx
                    .query_row(
                        "SELECT value FROM engine_state WHERE key=?1",
                        [&key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                let Some(raw) = raw else { return Ok(None) };
                let mut entry: EntryTerms =
                    serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                let features_key = format!("entry_features.{client_order_id}");
                let features: Option<String> = tx
                    .query_row(
                        "SELECT value FROM engine_state WHERE key=?1",
                        [&features_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                // 对冲腿计划价只是按标记价估算，成交后必须按真实均价和主仓
                // 当前百分比重新计算子腿 TP/SL，避免滑点导致止损止盈偏移。
                if matches!(plan.purpose.as_str(), "profit_hedge" | "loss_hedge") {
                    if let Some(parent_id) = features.as_deref().and_then(crate::rescue::parent_id)
                    {
                        let parent: Option<(f64, f64, f64)> = tx
                            .query_row(
                                "SELECT COALESCE(entry_price,0),COALESCE(sl_price,0),\
                                 COALESCE(tp_price,0) FROM positions \
                                 WHERE id=?1 AND mode='live' AND status='open'",
                                [parent_id],
                                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                            )
                            .optional()
                            .map_err(|e| e.to_string())?;
                        if let Some((parent_entry, parent_sl, parent_tp)) = parent {
                            let (tp, sl) = if plan.purpose == "loss_hedge" {
                                let parent_risk = (parent_entry - parent_sl).abs();
                                // 计划止损到触发价的距离等于 stop_r × 主仓 R；
                                // 成交后按真实均价重放同一比例。
                                let stop_r = if parent_risk > 0.0 {
                                    (entry.stop - plan.mark_price).abs() / parent_risk
                                } else {
                                    0.0
                                };
                                crate::rescue::loss_hedge_levels(
                                    &plan.position_side,
                                    *avg_price,
                                    parent_sl,
                                    parent_risk,
                                    stop_r,
                                )
                            } else {
                                let (stop_pct, tp_pct) = crate::rescue::risk_percentages(
                                    parent_entry,
                                    parent_sl,
                                    parent_tp,
                                );
                                crate::rescue::hedge_levels(
                                    &plan.position_side,
                                    *avg_price,
                                    stop_pct,
                                    tp_pct,
                                )
                            };
                            if sl > 0.0 {
                                entry.stop = sl;
                                entry.take_profit = tp;
                            }
                        }
                    }
                }
                if !avg_price.is_finite()
                    || *avg_price <= 0.0
                    || !executed_qty.is_finite()
                    || *executed_qty <= 0.0
                {
                    return Ok(Some(format!(
                        "{} 开仓回执缺成交价或数量，等待对账",
                        plan.symbol
                    )));
                }
                Self::insert_entry_position(
                    &tx,
                    "live",
                    &plan.symbol,
                    &plan.position_side,
                    *executed_qty,
                    *avg_price,
                    &entry,
                    fee_rate,
                    crate::now(),
                    features.as_deref(),
                    plan.decision_id.as_deref(),
                    Some(&crate::review::AiEntryMeta::from_features(
                        features.as_deref(),
                    )),
                )?;

                tx.execute("UPDATE orders SET status='FILLED',price=?1,qty=?2,exchange_order_id=?3,latency_ms=?4 WHERE client_order_id=?5 AND mode='live'", (avg_price, executed_qty, order_id, latency_ms, client_order_id)).map_err(|e| e.to_string())?;
                // 成交后把当时记的「挂单中」审计行改成「已开仓」，否则信号审计的已开仓统计一直是 0。
                tx.execute(
                    "UPDATE signals SET decision='opened' \
                     WHERE mode='live' AND decision='pending' AND symbol=?1 \
                       AND json_extract(CASE WHEN json_valid(features) THEN features ELSE '{}' END, '$.client_order_id')=?2",
                    (&plan.symbol, client_order_id),
                )
                .map_err(|error| error.to_string())?;
                tx.execute("DELETE FROM engine_state WHERE key=?1", [&key])
                    .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
                return Ok(None);
            }
        }
        let failure = match reply {
            Reply::Filled {
                order_id,
                executed_qty,
                avg_price,
            } => {
                let price = if avg_price.is_finite() && *avg_price > 0.0 {
                    *avg_price
                } else {
                    plan.mark_price
                };
                let filled = if executed_qty.is_finite() && *executed_qty > 0.0 {
                    *executed_qty
                } else {
                    qty
                };
                let position_side = if plan.side == "SELL" { "long" } else { "short" };
                let open: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM positions WHERE symbol=?1 AND side=?2 \
                         AND mode='live' AND status='open')",
                        (&plan.symbol, position_side),
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if open {
                    let fill = crate::execution::DemoFill {
                        client_order_id: client_order_id.to_string(),
                        exchange_order_id: order_id.clone(),
                        symbol: plan.symbol.clone(),
                        side: plan.side.clone(),
                        qty: filled,
                        price,
                        reduce_only: true,
                        reason: plan.purpose.clone(),
                        position_id: None,
                    };
                    let (applied, trade_id) = crate::execution::apply_live_fill_tx(
                        &tx,
                        "live",
                        crate::now(),
                        fee_rate,
                        &fill,
                    )?;
                    if applied {
                        if let Some(trade_id) = trade_id {
                            review_ids.push(trade_id);
                        }
                    }
                } else {
                    // 仓位已被 venue_sync 关掉：只补订单状态，不能再减一次。
                    tx.execute(
                        "UPDATE orders SET status='FILLED', price=?1, qty=?2, exchange_order_id=?3, latency_ms=?4 \
                         WHERE client_order_id=?5 AND mode='live'",
                        (price, filled, order_id, latency_ms, client_order_id),
                    )
                    .map_err(|error| error.to_string())?;
                }
                None
            }
            Reply::Accepted { order_id, status } => {
                tx.execute(
                    "UPDATE orders SET status=?1, exchange_order_id=?2, latency_ms=?3 WHERE client_order_id=?4 AND mode='live'",
                    (if status.is_empty() { "NEW" } else { status.as_str() }, order_id, latency_ms, client_order_id),
                )
                .map_err(|error| error.to_string())?;
                // 交易所受理（NEW/PARTIALLY_FILLED）不是失败：开仓和平仓都等待下一轮对账，
                // 只有明确拒绝或结果未知才上报，避免把正常回执写成错误事件。
                tracing::debug!(
                    symbol = %plan.symbol,
                    status = %reply.status_text(),
                    "订单已受理，等待对账"
                );
                None
            }
            Reply::Rejected { code, message } => {
                tx.execute(
                    "UPDATE orders SET status='REJECTED', latency_ms=?1 WHERE client_order_id=?2 AND mode='live'",
                    (latency_ms, client_order_id),
                )
                .map_err(|error| error.to_string())?;
                Some(format!("{} 下单被拒 {code} {message}", plan.symbol))
            }
            Reply::NotFound | Reply::Unknown => {
                tx.execute(
                    "UPDATE orders SET status='UNKNOWN', latency_ms=?1 WHERE client_order_id=?2 AND mode='live'",
                    (latency_ms, client_order_id),
                )
                .map_err(|error| error.to_string())?;
                Some(format!(
                    "{} 下单结果未知，已阻止重发，交由对账确认",
                    plan.symbol
                ))
            }
        };
        tx.commit().map_err(|error| error.to_string())?;
        self.spawn_reviews(&review_ids);
        Ok(failure)
    }

    /// 未知结果只查不发。返回查询到的结论，查不到就保持未知。
    async fn query_dual_side(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
    ) -> Result<bool, String> {
        let mut gate = self.ban_gate();
        let request = self
            .build_live(&mut gate, creds, "GET", "/fapi/v1/positionSide/dual", &[])
            .await?;
        let response = gateway.send(&request).await;
        if response.transport_failed || !(200..300).contains(&response.status) {
            return Err(format!(
                "无法读取交易所持仓模式 (HTTP {})，已停止实盘订单",
                response.status
            ));
        }
        let body: Value = serde_json::from_str(&response.body)
            .map_err(|_| "交易所持仓模式响应不是有效 JSON，已停止实盘订单".to_string())?;
        body["dualSidePosition"]
            .as_bool()
            .ok_or_else(|| "交易所持仓模式缺少 dualSidePosition，已停止实盘订单".to_string())
    }

    async fn resolve_live(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        symbol: &str,
        client_order_id: &str,
    ) -> crate::live::Reply {
        let mut gate = self.ban_gate();
        for attempt in 0..4 {
            let params = crate::live::query_params(symbol, client_order_id, creds.recv_window_ms);
            let request = match self
                .build_live(&mut gate, creds, "GET", crate::live::ORDER_PATH, &params)
                .await
            {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(%error, %symbol, "实盘未知结果查询无法签名");
                    return crate::live::Reply::Unknown;
                }
            };
            let reply = crate::live::submit(gateway, &request).await;
            match reply {
                crate::live::Reply::NotFound if attempt < 3 => {
                    // 交易所接受后落账有延迟；短退避重查，避免把单笔延迟拖到秒级。
                    sleep(Duration::from_millis(RESOLVE_BACKOFF_MS[attempt as usize])).await;
                }
                other => return other,
            }
        }
        crate::live::Reply::Unknown
    }

    /// 全局逐仓开单开关：只在参数配置显式开启时生效。
    fn isolated_only(&self) -> bool {
        self.db
            .setting("engine")
            .ok()
            .flatten()
            .and_then(|value| value.get("isolated").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    fn begin_cycle_phases(&self) {
        if let Ok(mut phases) = self.cycle_phases.lock() {
            phases.clear();
        }
    }

    fn set_cycle_mode(&self, mode: &str) {
        if let Ok(mut current) = self.cycle_mode.lock() {
            *current = mode.to_string();
        }
    }

    fn record_phase(&self, name: &'static str, ms: f64) {
        if let Ok(mut phases) = self.cycle_phases.lock() {
            if phases.len() < 32 {
                phases.push((name, ms));
            }
        }
    }

    /// 周期结束后把本轮耗时并入 `engine_state.cycle_phases.{mode}` 环形样本。
    fn flush_cycle_phases(&self) {
        let phases: Vec<(&'static str, f64)> = {
            let Ok(mut current) = self.cycle_phases.lock() else {
                return;
            };
            std::mem::take(&mut *current)
        };
        if phases.is_empty() {
            return;
        }
        let mode = self
            .cycle_mode
            .lock()
            .map(|mode| mode.clone())
            .unwrap_or_else(|_| "demo".to_string());
        let key = format!("cycle_phases.{mode}");
        let Ok(conn) = self.db.conn.lock() else {
            return;
        };
        let mut samples: Vec<Value> = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let ring =
            crate::cycle_timing::append(&mut samples, &phases, crate::cycle_timing::SAMPLE_CAP);
        if let Err(error) = upsert_state(&conn, &key, &ring.to_string()) {
            tracing::warn!(%error, "周期阶段耗时写入失败");
        }
    }

    fn isolated_cached(&self, symbol: &str) -> bool {
        self.isolated_until
            .lock()
            .ok()
            .and_then(|cache| cache.get(symbol).copied())
            .is_some_and(|until| crate::now() < until)
    }

    fn mark_isolated(&self, symbol: &str) {
        if let Ok(mut cache) = self.isolated_until.lock() {
            cache.insert(symbol.to_string(), crate::now() + VENUE_SETUP_CACHE_SEC);
        }
    }

    fn leverage_cached(&self, symbol: &str, leverage: i64) -> bool {
        self.leverage_until
            .lock()
            .ok()
            .and_then(|cache| cache.get(symbol).copied())
            .is_some_and(|(cached, until)| cached == leverage && crate::now() < until)
    }

    fn mark_leverage(&self, symbol: &str, leverage: i64) {
        if let Ok(mut cache) = self.leverage_until.lock() {
            cache.insert(
                symbol.to_string(),
                (leverage, crate::now() + VENUE_SETUP_CACHE_SEC),
            );
        }
    }

    fn forget_leverage(&self, symbol: &str) {
        if let Ok(mut cache) = self.leverage_until.lock() {
            cache.remove(symbol);
        }
    }

    /// 开仓前按标的确保逐仓；已有全仓仓位时交易所会拒绝，直接跳过这笔新开仓。
    async fn ensure_isolated(
        &self,
        gate: &mut crate::submit::BanGate,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        symbol: &str,
    ) -> Result<(), String> {
        if self.isolated_cached(symbol) {
            return Ok(());
        }
        let params = [
            ("symbol".to_string(), symbol.to_string()),
            ("marginType".to_string(), "ISOLATED".to_string()),
        ];
        let request = self
            .build_live(gate, creds, "POST", "/fapi/v1/marginType", &params)
            .await?;
        let reply = gateway.send(&request).await;
        if reply.transport_failed {
            return Err("结果未知，已阻止本次开仓".to_string());
        }
        if (200..300).contains(&reply.status) || reply.body.contains("-4046") {
            self.mark_isolated(symbol);
            return Ok(());
        }
        Err(format!(
            "HTTP {}: {}",
            reply.status,
            truncate_body(&reply.body)
        ))
    }

    /// 设置杠杆并校验交易所回执；目标超出该标的上限时返回可降档错误。
    async fn try_set_leverage(
        &self,
        gate: &mut crate::submit::BanGate,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        symbol: &str,
        leverage: i64,
    ) -> Result<(), LeverageError> {
        let params = [
            ("symbol".to_string(), symbol.to_string()),
            ("leverage".to_string(), leverage.to_string()),
        ];
        let request = self
            .build_live(gate, creds, "POST", "/fapi/v1/leverage", &params)
            .await
            .map_err(|error| LeverageError::other(format!("杠杆设置被拦截：{error}")))?;
        let response = gateway.send(&request).await;
        if response.transport_failed {
            return Err(LeverageError::other("杠杆设置传输失败".to_string()));
        }
        let body: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
        if body["code"].as_i64() == Some(-1003) {
            gate.observe(body["msg"].as_str().unwrap_or(""), crate::now_millis());
        }
        if !(200..300).contains(&response.status)
            || body["symbol"].as_str() != Some(symbol)
            || body["leverage"].as_i64() != Some(leverage)
        {
            if let Some(detail) = leverage_limit_rejection(&body) {
                return Err(LeverageError::limit(detail));
            }
            return Err(LeverageError::other(format!(
                "HTTP {}: {}",
                response.status,
                truncate_body(&response.body)
            )));
        }
        Ok(())
    }

    /// 查询该标的交易所杠杆档位第一档上限；查询失败返回 None。
    async fn leverage_cap(
        &self,
        gate: &mut crate::submit::BanGate,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        symbol: &str,
    ) -> Option<i64> {
        let params = [("symbol".to_string(), symbol.to_string())];
        let request = self
            .build_live(gate, creds, "GET", "/fapi/v1/leverageBracket", &params)
            .await
            .ok()?;
        let response = gateway.send(&request).await;
        if response.transport_failed || !(200..300).contains(&response.status) {
            return None;
        }
        let body: Value = serde_json::from_str(&response.body).ok()?;
        body.as_array()?
            .iter()
            .find(|row| row["symbol"].as_str() == Some(symbol))?
            .get("brackets")?
            .as_array()?
            .iter()
            .find(|row| row["bracket"].as_i64() == Some(1))?
            .get("initialLeverage")?
            .as_i64()
            .filter(|value| *value > 0)
    }

    /// 设置杠杆；超限时查询交易所上限并逐档下调，返回实际生效杠杆。
    async fn ensure_leverage(
        &self,
        gate: &mut crate::submit::BanGate,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        symbol: &str,
        target: i64,
    ) -> Result<i64, String> {
        match self
            .try_set_leverage(gate, creds, gateway, symbol, target)
            .await
        {
            Ok(()) => Ok(target),
            Err(error) if error.limit => {
                let cap = self.leverage_cap(gate, creds, gateway, symbol).await;
                let candidates = leverage_fallback_candidates(target, cap);
                let mut last = error.detail;
                for candidate in candidates {
                    match self
                        .try_set_leverage(gate, creds, gateway, symbol, candidate)
                        .await
                    {
                        Ok(()) => return Ok(candidate),
                        Err(error) => last = error.detail,
                    }
                }
                Err(format!("目标 {target}x 超出交易所上限，降档均失败：{last}"))
            }
            Err(error) => Err(error.detail),
        }
    }

    /// 限频/RTT 超阈值时只暂停新开仓，不阻塞平仓。
    fn entry_pause_active(&self) -> bool {
        let Ok(conn) = self.db.conn.lock() else {
            return false;
        };
        conn.query_row(
            "SELECT value FROM engine_state WHERE key='entry_pause_until'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .map(|until| crate::now() < until)
        .unwrap_or(false)
    }

    fn pause_entries(&self, reason: &str, seconds: i64) {
        let until = crate::now() + seconds.max(1);
        if let Ok(conn) = self.db.conn.lock() {
            let _ = upsert_state(&conn, "entry_pause_until", &until.to_string());
            let _ = upsert_state(&conn, "entry_pause_reason", reason);
        }
        self.events.record(
            "warn",
            "execution",
            &format!("开仓已暂停: {reason}"),
            serde_json::json!({"until": until, "seconds": seconds}),
        );
    }

    async fn run_live_with(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        plans: Vec<LivePlan>,
    ) -> Result<Vec<String>, String> {
        let dual_side = self.query_dual_side(creds, gateway).await?;
        let risk = self
            .db
            .setting("risk")
            .map_err(|error| error.to_string())?
            .unwrap_or_else(|| crate::settings_api::defaults_of("risk"));
        let taker_rate = risk["fee_rate_taker"].as_f64().unwrap_or(0.0005);
        let maker_rate = risk["fee_rate_maker"].as_f64().unwrap_or(0.0002);
        let max_order_rtt = risk["max_order_rtt_ms"].as_i64().unwrap_or(5000);
        let buffer = risk["min_notional_buffer"].as_f64().unwrap_or(1.05);
        let symbols: Vec<String> = plans.iter().map(|plan| plan.symbol.clone()).collect();
        let filters = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            crate::live::load_filters(&conn, &symbols)
        };
        let mut gate = self.ban_gate();
        let mut failures = Vec::new();
        for (index, mut plan) in plans.into_iter().enumerate() {
            // 单向模式无法持有反向仓：盈利/亏损对冲都退化为对主仓的减仓。
            if matches!(plan.purpose.as_str(), "profit_hedge" | "loss_hedge") && !dual_side {
                // 单向模式退化为减仓，不再需要腿账特征。
                plan.entry = None;
                plan.features = None;
            }
            let t_total = Instant::now();
            let t_plan = Instant::now();
            // 限频或 RTT 超阈值只暂停开仓，平仓照常走完。
            if plan.entry.is_some() && self.entry_pause_active() {
                failures.push(format!("{} 开仓暂停中（限频或 RTT 超阈值）", plan.symbol));
                continue;
            }
            let filter = filters.get(&plan.symbol).copied().unwrap_or_default();
            let mut qty = match crate::live::admit_qty(plan.qty, plan.mark_price, &filter, buffer) {
                Ok(qty) => qty,
                Err(error) => {
                    failures.push(format!("{} {error}", plan.symbol));
                    self.report_segments(&[("total", elapsed_ms(t_total))]);
                    continue;
                }
            };
            if plan.entry.is_some() && self.isolated_only() {
                if let Err(error) = self
                    .ensure_isolated(&mut gate, creds, gateway, &plan.symbol)
                    .await
                {
                    failures.push(format!("{} 逐仓切换失败：{error}", plan.symbol));
                    self.report_segments(&[("total", elapsed_ms(t_total))]);
                    continue;
                }
            }
            if let Some(target) = plan.entry.as_ref().map(|entry| entry.leverage as i64) {
                if !self.leverage_cached(&plan.symbol, target) {
                    match self
                        .ensure_leverage(&mut gate, creds, gateway, &plan.symbol, target)
                        .await
                    {
                        Ok(actual) => {
                            if actual != target {
                                let scaled = scale_qty_for_leverage(qty, target, actual);
                                match crate::live::admit_qty(
                                    scaled,
                                    plan.mark_price,
                                    &filter,
                                    buffer,
                                ) {
                                    Ok(scaled) => {
                                        qty = scaled;
                                        plan.qty = scaled;
                                        if let Some(entry) = plan.entry.as_mut() {
                                            entry.leverage = actual as f64;
                                        }
                                        self.events.record(
                                            "warn",
                                            "execution",
                                            &format!(
                                                "{} 杠杆 {target}x 超出交易所上限，已降至 {actual}x 并缩量 {:.0}%",
                                                plan.symbol,
                                                (1.0 - actual as f64 / target as f64) * 100.0
                                            ),
                                            serde_json::json!({
                                                "symbol": plan.symbol.clone(),
                                                "target": target,
                                                "actual": actual,
                                                "qty": qty,
                                            }),
                                        );
                                    }
                                    Err(error) => {
                                        failures.push(format!(
                                            "{} 降档后数量不足：{error}",
                                            plan.symbol
                                        ));
                                        self.report_segments(&[
                                            ("total", elapsed_ms(t_total)),
                                            ("plan", elapsed_ms(t_plan)),
                                        ]);
                                        continue;
                                    }
                                }
                            }
                            self.mark_leverage(&plan.symbol, actual);
                        }
                        Err(error) => {
                            self.forget_leverage(&plan.symbol);
                            failures.push(format!(
                                "{} 无法确认交易所杠杆，跳过开仓：{error}",
                                plan.symbol
                            ));
                            self.report_segments(&[
                                ("total", elapsed_ms(t_total)),
                                ("plan", elapsed_ms(t_plan)),
                            ]);
                            continue;
                        }
                    }
                }
            }
            let client_order_id = crate::live::client_order_id("nq", &plan.purpose, index);
            let t_persist = Instant::now();
            if let Err(error) = self.reserve_order(&plan, &client_order_id, qty) {
                self.report_segments(&[
                    ("total", elapsed_ms(t_total)),
                    ("plan", elapsed_ms(t_plan)),
                    ("persist", elapsed_ms(t_persist)),
                ]);
                return Err(error);
            }
            let reserve_ms = elapsed_ms(t_persist);
            let spec = crate::live::OrderSpec {
                symbol: plan.symbol.clone(),
                side: plan.side.clone(),
                qty,
                reduce_only: plan.entry.is_none(),
                position_side: plan.position_side.clone(),
                dual_side,
                purpose: plan.purpose.clone(),
                client_order_id: client_order_id.clone(),
                order_type: plan.order_type.as_str().to_string(),
                price: plan.price,
                post_only: plan.order_type.is_post_only(),
            };
            let request = match self
                .build_live(
                    &mut gate,
                    creds,
                    "POST",
                    crate::live::ORDER_PATH,
                    &spec.params(&filter, creds.recv_window_ms),
                )
                .await
            {
                Ok(request) => request,
                Err(error) => {
                    let update = self.update_order_status(&client_order_id, "REJECTED", "");
                    failures.push(format!("{} 发单前被拦截：{error}", plan.symbol));
                    self.report_segments(&[
                        ("total", elapsed_ms(t_total)),
                        ("plan", elapsed_ms(t_plan)),
                        ("persist", reserve_ms),
                    ]);
                    update?;
                    continue;
                }
            };
            let plan_at_build = elapsed_ms(t_plan);
            let sign_ms = request.sign_ms;
            let plan_ms = (plan_at_build - reserve_ms - sign_ms).max(0.0);
            let t_http = Instant::now();
            let mut reply = crate::live::submit(gateway, &request).await;
            let http_ms = elapsed_ms(t_http);
            if let crate::live::Reply::Rejected {
                code: -1003,
                message,
            } = &reply
            {
                // 限频封禁：记进熔断，后面的请求在本地就拦下，避免续期。
                gate.observe(message, crate::now_millis());
            }
            let t_wait = Instant::now();
            if reply == crate::live::Reply::Unknown {
                reply = self
                    .resolve_live(creds, gateway, &plan.symbol, &client_order_id)
                    .await;
            }
            let wait_ms = elapsed_ms(t_wait);
            if let crate::live::Reply::Rejected { code, .. } = &reply {
                // 429/418 是限频/IP 封禁：暂停新开仓，避免重试续期。
                if matches!(*code, 429 | 418) {
                    self.pause_entries("交易所限频 429/418", 60);
                }
            }
            let t_settle = Instant::now();
            let fee_rate = Self::plan_fee_rate(&plan, taker_rate, maker_rate);
            let latency_ms = (http_ms + wait_ms).round().max(0.0) as i64;
            if plan.entry.is_some() && max_order_rtt > 0 && latency_ms > max_order_rtt {
                self.pause_entries("下单 RTT 超阈值", 60);
            }
            match self.settle_live(&plan, &client_order_id, qty, fee_rate, &reply, latency_ms) {
                Ok(Some(failure)) => failures.push(failure),
                Ok(None) => {}
                Err(error) => {
                    self.report_segments(&[
                        ("total", elapsed_ms(t_total)),
                        ("plan", plan_ms),
                        ("sign", sign_ms),
                        ("http", http_ms),
                        ("wait", wait_ms),
                        ("persist", reserve_ms + elapsed_ms(t_settle)),
                    ]);
                    return Err(error);
                }
            }
            let persist_ms = reserve_ms + elapsed_ms(t_settle);
            self.report_segments(&[
                ("total", elapsed_ms(t_total)),
                ("plan", plan_ms),
                ("sign", sign_ms),
                ("http", http_ms),
                ("wait", wait_ms),
                ("persist", persist_ms),
            ]);
        }
        failures.extend(
            self.reconcile_pending(creds, gateway, &mut gate, taker_rate, maker_rate)
                .await?
                .into_iter()
                .map(|failure| format!("对账: {failure}")),
        );
        let t_protect = Instant::now();
        let protect_failures = self.ensure_protection(creds, gateway, dual_side).await?;
        self.report_segments(&[("protect", elapsed_ms(t_protect))]);
        failures.extend(protect_failures);
        self.save_ban_gate(&gate);
        Ok(failures)
    }

    async fn run_live(&self, plans: Vec<LivePlan>) -> Result<Vec<String>, String> {
        let creds = self.live_credentials()?;
        let gateway = crate::live::HttpGateway::new();
        self.run_live_with(&creds, &gateway, plans).await
    }

    /// 上一轮没拿到明确结论的订单：按 clientOrderId 查，确认后再结算。
    /// LIMIT 开仓单长时间未成交会一直占用标的，超过超时后主动撤单；
    /// 撤单失败/未知时不重发，保持 UNKNOWN 并告警。
    async fn reconcile_pending(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        gate: &mut crate::submit::BanGate,
        taker_rate: f64,
        maker_rate: f64,
    ) -> Result<Vec<String>, String> {
        let (pending, timeout_sec) = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let timeout_sec = limit_order_timeout_sec(&conn);
            let mut stmt = conn
                .prepare(
                    // 市价/限价管仓单都要补查；保护腿走 Algo 接口，不在此列。
                    "SELECT client_order_id,symbol,side,purpose,order_type,ts FROM orders \
                     WHERE mode='live' AND status IN ('SUBMITTING','UNKNOWN','NEW','PARTIALLY_FILLED') \
                     AND order_type IN ('MARKET','LIMIT') ORDER BY id LIMIT 20",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            let rows = rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            (rows, timeout_sec)
        };
        let now = crate::now();
        let mut failures = Vec::new();
        for (client_order_id, symbol, side, purpose, order_type, ts) in pending {
            let reply = self
                .resolve_live(creds, gateway, &symbol, &client_order_id)
                .await;
            let limit_entry = order_type == "LIMIT" && purpose == "entry";
            let timed_out = limit_entry && now.saturating_sub(ts) >= timeout_sec;
            // 待结算的开仓/对冲单必须把 entry_terms 找回来：
            // settle_live 用 entry 是否存在区分“开仓”与“减仓”。
            let entry_terms: Option<EntryTerms> = {
                let key = format!("entry_terms.{client_order_id}");
                self.db
                    .conn
                    .lock()
                    .ok()
                    .and_then(|conn| {
                        conn.query_row(
                            "SELECT value FROM engine_state WHERE key=?1",
                            [&key],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                    })
                    .and_then(|raw| serde_json::from_str::<EntryTerms>(&raw).ok())
            };
            let entry_like = purpose == "entry"
                || (matches!(purpose.as_str(), "profit_hedge" | "loss_hedge")
                    && entry_terms.is_some());
            let position_side = if entry_like {
                if side == "BUY" {
                    "long"
                } else {
                    "short"
                }
            } else if side == "SELL" {
                "long"
            } else {
                "short"
            };
            let plan = LivePlan {
                symbol: symbol.clone(),
                position_side: position_side.to_string(),
                side,
                qty: 0.0,
                purpose,
                mark_price: 0.0,
                order_type: LiveOrderType::from_setting(Some(&order_type)),
                price: None,
                entry: entry_terms,
                features: None,
                decision_id: None,
            };
            let fee_rate = Self::plan_fee_rate(&plan, taker_rate, maker_rate);
            match &reply {
                crate::live::Reply::Filled {
                    avg_price,
                    executed_qty,
                    ..
                } => {
                    if !(avg_price.is_finite()
                        && *avg_price > 0.0
                        && executed_qty.is_finite()
                        && *executed_qty > 0.0)
                    {
                        // 没有成交价就算不出盈亏，保持未知，等下一轮再查。
                        failures.push(format!("{symbol} 已成交但缺成交价，暂不结算"));
                        continue;
                    }
                    let filled = *executed_qty;
                    if let Some(failure) =
                        self.settle_live(&plan, &client_order_id, filled, fee_rate, &reply, 0)?
                    {
                        failures.push(failure);
                    }
                }
                crate::live::Reply::Rejected { code, message } => {
                    self.update_order_status(&client_order_id, "REJECTED", "")?;
                    failures.push(format!("{symbol} 补查为拒单 {code} {message}"));
                }
                crate::live::Reply::NotFound | crate::live::Reply::Unknown => {
                    if timed_out {
                        if matches!(&reply, crate::live::Reply::NotFound) {
                            // 交易所查不到这笔挂单：没有可撤的单，直接标记取消，解除 inflight。
                            self.update_order_status(&client_order_id, "CANCELED", "")?;
                            self.events.record(
                                "warn",
                                "trade",
                                &format!("{symbol} 限价开仓超时且交易所无此单，已标记取消"),
                                json!({"symbol": symbol, "client_order_id": client_order_id}),
                            );
                        } else {
                            // 结果未知时不能撤单也不能重发：保持 UNKNOWN，人工确认前不放开。
                            self.update_order_status(&client_order_id, "UNKNOWN", "")?;
                            failures.push(format!("{symbol} 限价开仓超时但结果未知，未撤单未重发"));
                            self.events.record(
                                "warn",
                                "trade",
                                &format!("{symbol} 限价开仓超时但结果未知，保持 UNKNOWN 不重发"),
                                json!({"symbol": symbol, "client_order_id": client_order_id}),
                            );
                        }
                    }
                }
                crate::live::Reply::Accepted { status, .. } => {
                    let partial = status.eq_ignore_ascii_case("PARTIALLY_FILLED");
                    let terminal = matches!(
                        status.to_ascii_uppercase().as_str(),
                        "CANCELED" | "EXPIRED" | "REJECTED"
                    );
                    if timed_out && !partial && !terminal {
                        match self
                            .cancel_limit_order(creds, gateway, gate, &symbol, &client_order_id)
                            .await
                        {
                            Ok(()) => {
                                self.update_order_status(&client_order_id, "CANCELED", "")?;
                                self.events.record(
                                    "warn",
                                    "trade",
                                    &format!("{symbol} 限价开仓超时，已撤单"),
                                    json!({"symbol": symbol, "client_order_id": client_order_id}),
                                );
                            }
                            Err(error) => {
                                self.update_order_status(&client_order_id, "UNKNOWN", "")?;
                                failures.push(format!("{symbol} 限价开仓撤单失败: {error}"));
                                self.events.record(
                                    "warn",
                                    "trade",
                                    &format!("{symbol} 限价开仓撤单失败，保持 UNKNOWN 不重发"),
                                    json!({
                                        "symbol": symbol,
                                        "client_order_id": client_order_id,
                                        "error": error,
                                    }),
                                );
                            }
                        }
                        continue;
                    }
                    self.update_order_status(
                        &client_order_id,
                        if status.is_empty() { "NEW" } else { status },
                        "",
                    )?;
                }
            }
        }
        Ok(failures)
    }

    /// 撤掉未成交的 LIMIT 开仓单。任何超时/网络不确定都返回 Err，调用方保持 UNKNOWN。
    async fn cancel_limit_order(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        gate: &mut crate::submit::BanGate,
        symbol: &str,
        client_order_id: &str,
    ) -> Result<(), String> {
        let params = vec![
            ("symbol".to_string(), symbol.to_string()),
            ("origClientOrderId".to_string(), client_order_id.to_string()),
            ("recvWindow".to_string(), creds.recv_window_ms.to_string()),
        ];
        let request = self
            .build_live(gate, creds, "DELETE", crate::live::ORDER_PATH, &params)
            .await?;
        let reply = gateway.send(&request).await;
        if reply.transport_failed {
            return Err("撤单结果未知: 传输失败".into());
        }
        if !(200..300).contains(&reply.status) {
            return Err(format!(
                "撤单失败 HTTP {}: {}",
                reply.status,
                truncate_body(&reply.body)
            ));
        }
        Ok(())
    }

    /// 需要补挂保护单的仓位。
    ///
    /// 默认只接管引擎自己开过的仓（本地有 `entry` 委托）；手上手动开的仓
    /// 要等 `risk.auto_protect_external` 打开，否则会替别人的仓位擅自挂单。
    fn protection_targets(&self) -> Result<Vec<(String, String, f64, f64, bool, bool)>, String> {
        let risk = self
            .db
            .setting("risk")
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let auto_external = risk["auto_protect_external"].as_bool().unwrap_or(false);

        let ownership = if auto_external {
            ""
        } else {
            "AND EXISTS(SELECT 1 FROM orders e WHERE e.mode=p.mode AND e.symbol=p.symbol AND e.purpose='entry')"
        };
        // 按腿分别判断是否已存在：止损成功、止盈被拒时不能因为“有一条腿”
        // 就跳过整个 symbol，否则止盈腿永远不会补挂。
        let active_leg = |purpose: &str| {
            format!(
                "EXISTS(SELECT 1 FROM orders o WHERE o.mode=p.mode AND o.symbol=p.symbol \
                 AND o.side = CASE p.side WHEN 'long' THEN 'SELL' ELSE 'BUY' END \
                 AND o.purpose='{purpose}' \
                 AND o.status IN ('SUBMITTING','ACCEPTED','NEW','UNKNOWN') \
                 AND o.ts >= p.opened_at \
                 AND (o.status != 'ACCEPTED' OR o.exchange_order_id != ''))"
            )
        };
        let sl_exists = active_leg("stop_loss");
        let tp_exists = active_leg("take_profit");
        let sql = format!(
            "SELECT p.symbol,p.side,p.sl_price,p.tp_price, \
             CASE WHEN p.sl_price > 0 AND NOT {sl_exists} THEN 1 ELSE 0 END, \
             CASE WHEN p.tp_price > 0 AND NOT {tp_exists} THEN 1 ELSE 0 END \
             FROM positions p \
             WHERE p.mode='live' AND p.status='open' AND p.qty > 0 \
             AND (p.sl_price > 0 OR p.tp_price > 0) {ownership} \
             AND ((p.sl_price > 0 AND NOT {sl_exists}) \
               OR (p.tp_price > 0 AND NOT {tp_exists}))"
        );
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;

        let mut stmt = conn.prepare(&sql).map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                    row.get::<_, i64>(4)? != 0,
                    row.get::<_, i64>(5)? != 0,
                ))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }

    async fn cancel_legacy_protection_orders(
        &self,
        creds: &LiveCreds,
    ) -> Result<Vec<String>, String> {
        let symbols: Vec<String> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT symbol FROM positions WHERE mode='live' AND status='open' \
                     AND qty > 0 AND (sl_price > 0 OR tp_price > 0)",
                )
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let mut failures = Vec::new();
        let control = EngineControl::new(self.db.clone(), self.master_key.clone());
        for symbol in symbols {
            let params = vec![("symbol".to_string(), symbol.clone())];
            match control
                .exchange_request(creds, "GET", "/fapi/v1/openAlgoOrders", &params)
                .await
            {
                Ok((status, body)) if (200..300).contains(&status) => {
                    let rows = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|value| {
                            value
                                .as_array()
                                .cloned()
                                .or_else(|| value["orders"].as_array().cloned())
                                .or_else(|| value["data"].as_array().cloned())
                        })
                        .unwrap_or_default();
                    for row in rows {
                        let Some(algo_id) = row["algoId"]
                            .as_i64()
                            .map(|value| value.to_string())
                            .or_else(|| row["algoId"].as_str().map(str::to_string))
                        else {
                            continue;
                        };
                        let params = vec![("algoId".to_string(), algo_id.clone())];
                        match control
                            .exchange_request(creds, "DELETE", "/fapi/v1/algoOrder", &params)
                            .await
                        {
                            Ok((status, _)) if (200..300).contains(&status) => {}
                            Ok((status, body)) => failures.push(format!(
                                "{symbol} 撤遗留保护单 {algo_id} 失败 HTTP {status}: {}",
                                truncate_body(&body)
                            )),
                            Err(error) => failures.push(format!(
                                "{symbol} 撤遗留保护单 {algo_id} 失败: {error}"
                            )),
                        }
                    }
                }
                Ok((status, body)) => failures.push(format!(
                    "{symbol} 读取遗留保护单失败 HTTP {status}: {}",
                    truncate_body(&body)
                )),
                Err(error) => failures.push(format!("{symbol} 读取遗留保护单失败: {error}")),
            }
        }
        Ok(failures)
    }

    async fn ensure_protection(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        dual_side: bool,
    ) -> Result<Vec<String>, String> {
        let exit_cfg = self
            .db
            .conn
            .lock()
            .ok()
            .map(|conn| crate::exit_model::ExitModelConfig::load(&conn))
            .unwrap_or_default();
        if exit_cfg.is_model() {
            return self.cancel_legacy_protection_orders(creds).await;
        }
        let targets = self.protection_targets()?;
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let symbols: Vec<String> = targets.iter().map(|item| item.0.clone()).collect();
        let filters = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            crate::live::load_filters(&conn, &symbols)
        };
        let mut gate = self.ban_gate();
        let mut failures = Vec::new();
        // 先把所有腿的请求准备好（签名是本地工作），再按并发度统一发送。
        let mut pending: Vec<(
            String,
            &'static str,
            crate::live::ProtectionLeg,
            crate::submit::PreparedRequest,
        )> = Vec::new();
        for (index, (symbol, side, sl, tp, missing_sl, missing_tp)) in targets.iter().enumerate() {
            let filter = filters.get(symbol).copied().unwrap_or_default();
            let legs = crate::live::protection_legs_mode(
                symbol,
                side,
                *sl,
                *tp,
                &filter,
                creds.recv_window_ms,
                index * 2,
                dual_side,
            );
            for leg in legs {
                let missing = if leg.kind == "STOP_MARKET" {
                    *missing_sl
                } else {
                    *missing_tp
                };
                if !missing {
                    continue;
                }
                let purpose = if leg.kind == "STOP_MARKET" {
                    crate::exit_reason::ExitReason::StopLoss.as_str()
                } else {
                    crate::exit_reason::ExitReason::TakeProfit.as_str()
                };
                match crate::live::prepare_protection_leg(
                    &mut gate,
                    &creds.base,
                    &creds.api_key,
                    &creds.secret,
                    &leg,
                )
                .await
                {
                    Ok(request) => pending.push((symbol.clone(), purpose, leg, request)),
                    Err(error) => failures.push(format!("{symbol} 保护单 {error}")),
                }
            }
        }
        if !pending.is_empty() {
            // 单仓两腿保持顺序（便于排障）；多仓时分批并发，尾部不再按腿数线性增长。
            let concurrency = if pending.len() <= 2 { 1 } else { 4 };
            let mut sent: Vec<(usize, crate::live::GatewayReply)> =
                Vec::with_capacity(pending.len());
            for chunk in pending.chunks(concurrency) {
                let base = sent.len();
                let mut batch = Vec::with_capacity(chunk.len());
                for (offset, item) in chunk.iter().enumerate() {
                    let idx = base + offset;
                    batch.push(async move { (idx, gateway.send(&item.3).await) });
                }
                sent.extend(futures_util::future::join_all(batch).await);
            }
            for (idx, raw) in sent {
                let (symbol, purpose, leg, _) = &pending[idx];
                let outcome = crate::live::finish_protection_leg(
                    &mut gate,
                    gateway,
                    &creds.base,
                    &creds.api_key,
                    &creds.secret,
                    leg,
                    raw,
                )
                .await;
                self.handle_protection_outcome(symbol, purpose, leg, outcome, &mut failures)?;
            }
        }
        self.save_ban_gate(&gate);
        Ok(failures)
    }

    fn handle_protection_outcome(
        &self,
        symbol: &str,
        purpose: &str,
        leg: &crate::live::ProtectionLeg,
        outcome: crate::live::LegOutcome,
        failures: &mut Vec<String>,
    ) -> Result<(), String> {
        match outcome.failure {
            None => self.record_protection_order(
                symbol,
                purpose,
                leg,
                "ACCEPTED",
                &outcome.exchange_order_id,
            )?,
            Some(failure) => {
                // 明确拒绝也留痕，但不阻塞下一轮重试；结果未知的腿必须阻塞，避免重复挂单。
                let status = if outcome.unknown {
                    "UNKNOWN"
                } else {
                    "REJECTED"
                };
                self.record_protection_order(symbol, purpose, leg, status, "")?;
                failures.push(format!("{symbol} 保护单 {failure}"));
            }
        }
        Ok(())
    }

    fn record_protection_order(
        &self,
        symbol: &str,
        purpose: &str,
        leg: &crate::live::ProtectionLeg,
        status: &str,
        exchange_order_id: &str,
    ) -> Result<(), String> {
        let param = |name: &str| {
            leg.algo_params
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        conn.execute(
            "INSERT INTO orders(ts,symbol,side,order_type,qty,price,status,purpose,\
             client_order_id,exchange_order_id,reduce_only,mode,latency_ms) \
             VALUES(?1,?2,?3,?4,0,0,?5,?6,?7,?8,1,'live',0)",
            (
                crate::now(),
                symbol,
                param("side"),
                leg.kind.clone(),
                status,
                purpose,
                param("clientAlgoId"),
                exchange_order_id,
            ),
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    #[cfg(test)]
    async fn refresh_snapshot(
        &self,
        mode: &str,
        provider: &dyn crate::providers::SnapshotProvider,
    ) -> Result<Vec<LivePlan>, String> {
        use crate::providers::ProviderError;
        let t_snapshot = Instant::now();
        let snapshot = tokio::time::timeout(Duration::from_secs(30), provider.snapshot())
            .await
            .map_err(|_| "交易所快照超时".to_string())?
            .map_err(|error| match error {
                ProviderError::Timeout => "交易所快照超时".into(),
                ProviderError::Unavailable(message) | ProviderError::InvalidData(message) => {
                    message
                }
            })?;
        self.record_phase("snapshot", elapsed_ms(t_snapshot));
        let t_persist = Instant::now();
        let plans = self.persist_snapshot(mode, &snapshot)?;
        self.record_phase("persist", elapsed_ms(t_persist));
        Ok(plans)
    }

    /// 生产路径：拉快照 -> 请求 NQ-QXQY 模型 -> 把结果写入本轮状态 -> 落库。
    /// 模型不可用时写入 available=false，collect_entries 按 fail-closed 不新开仓。
    async fn refresh_snapshot_with_model(
        &self,
        mode: &str,
        provider: &crate::providers::BinanceProvider,
    ) -> Result<Vec<LivePlan>, String> {
        use crate::providers::ProviderError;
        let t_snapshot = Instant::now();
        let snapshot = tokio::time::timeout(Duration::from_secs(30), provider.snapshot())
            .await
            .map_err(|_| "交易所快照超时".to_string())?
            .map_err(|error| match error {
                ProviderError::Timeout => "交易所快照超时".into(),
                ProviderError::Unavailable(message) | ProviderError::InvalidData(message) => {
                    message
                }
            })?;
        self.record_phase("snapshot", elapsed_ms(t_snapshot));
        let strategy_cfg = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            crate::settings_api::group_value_public(&conn, "strategy")
        };
        let timeframe = strategy_cfg["timeframe"]
            .as_str()
            .unwrap_or("15m")
            .to_string();
        Self::validate_snapshot(mode, &snapshot, &timeframe)?;
        // 上下文历史：把本轮用到的内存态上下文落库，供回测帧按 as_of 取回。失败只告警。
        if let Ok(conn) = self.db.conn.lock() {
            if let Err(error) = crate::signal_model::context_history::record_live(
                &conn,
                &snapshot.markets,
                crate::now_millis(),
            ) {
                tracing::warn!(%error, "上下文历史写入失败");
            }
        }
        // 4h K 线每轮独立刷新并覆盖缓存：模型不可用/拉取失败时清空，绝不沿用上一轮旧数据。
        let symbols: Vec<String> = snapshot
            .markets
            .iter()
            .map(|market| market.symbol.clone())
            .collect();
        let candles_4h = Self::fetch_candles(provider, &symbols, "4h", 200).await;
        if let Ok(mut cache) = self.candles_4h_cache.lock() {
            *cache = candles_4h.clone();
        }
        let model_state = self
            .model_signals(mode, &snapshot, provider, &candles_4h)
            .await;
        if let Err(error) = self.store_model_signals(mode, &model_state) {
            tracing::warn!(%error, "模型信号状态写入失败，本轮按模型不可用处理");
        }
        let t_persist = Instant::now();
        let plans = self.persist_snapshot(mode, &snapshot)?;
        self.record_phase("persist", elapsed_ms(t_persist));
        Ok(plans)
    }

    /// 请求模型进程；任何失败都返回 `available=false`，由调用方 fail-closed。
    async fn model_signals(
        &self,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
        provider: &crate::providers::BinanceProvider,
        candles_4h: &std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>>,
    ) -> ModelSignalState {
        let active = {
            let conn = match self.db.conn.lock() {
                Ok(conn) => conn,
                Err(_) => return model_unavailable("数据库锁不可用"),
            };
            match crate::signal_model::registry::active(&conn, MODEL_NAME) {
                Ok(value) => value,
                Err(error) => return model_unavailable(format!("读取 active 模型失败: {error}")),
            }
        };
        let Some((version, _)) = active else {
            return model_unavailable("没有 active 模型版本");
        };
        let full_version = format!("{}-{}", version.model_name, version.version);
        let manifest =
            serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(&version.manifest_json).ok();
        let model_params_json = manifest
            .as_ref()
            .filter(|manifest| !manifest.parameters.is_empty())
            .and_then(|manifest| serde_json::to_string(&manifest.parameters).ok());
        let binary = PathBuf::from(&version.binary_path);
        if !binary.is_file() {
            return model_unavailable(format!("模型二进制不存在: {}", binary.display()));
        }
        // 声明式插件：版本目录内的 plugins.json；没有则只有内置的 8 因子与 10 策略。
        let plugins_path = crate::signal_model::client::plugins_beside(&binary);
        if let Some(path) = &plugins_path {
            tracing::info!(plugins = %path.display(), "模型声明式插件已启用");
        }
        let weights_path = match manifest
            .as_ref()
            .and_then(|manifest| manifest.weights.as_ref())
        {
            Some(reference) => {
                let Some(directory) = binary.parent() else {
                    return model_unavailable("模型路径没有父目录，无法定位权重");
                };
                let path = directory.join(&reference.file);
                if let Err(error) = verify_model_weights(&path, &reference.sha256) {
                    return model_unavailable(format!("模型权重校验失败: {error}"));
                }
                Some(path)
            }
            None => None,
        };
        // 权重文件被进化流程替换后，指纹变化触发重启，让模型进程加载新权重。
        let weights_fingerprint = weights_path
            .as_deref()
            .and_then(crate::signal_model::client::file_fingerprint);
        // 联网：把当前模式的公开行情地址交给模型进程，由它后台刷新标的市场状态。
        let market = self
            .db
            .setting("data")
            .ok()
            .flatten()
            .and_then(|data| crate::signal_model::client::market_endpoints(&data, mode));
        let strategy = {
            let conn = match self.db.conn.lock() {
                Ok(conn) => conn,
                Err(_) => return model_unavailable("数据库锁不可用"),
            };
            crate::settings_api::group_value_public(&conn, "strategy")
        };
        let timeframe = strategy["timeframe"].as_str().unwrap_or("4h").to_string();
        let symbols: Vec<String> = snapshot
            .markets
            .iter()
            .map(|market| market.symbol.clone())
            .collect();
        if symbols.is_empty() {
            return model_unavailable("交易池为空");
        }
        let candles_primary = Self::fetch_candles(provider, &symbols, &timeframe, 200).await;
        // 与主进程快照对齐：同一轮里模型与多策略评估必须看到同一根收盘 K 线。
        let candles_primary = prefer_freshest_candles(candles_primary, &snapshot.markets);
        // 策略周期是唯一主周期；模型只用主周期做指标。
        let candles_1d = std::collections::HashMap::new();
        let extras = self
            .load_universe_extras(mode, provider, &snapshot.markets)
            .await;
        let as_of = crate::now_millis();
        let mut build = match crate::signal_model::adapter::build_frame(
            as_of,
            "live",
            &snapshot.markets,
            &timeframe,
            &candles_primary,
            candles_4h,
            &candles_1d,
            "unknown",
            &extras,
        ) {
            Ok(build) => build,
            Err(error) => return model_unavailable(format!("特征帧构建失败: {error}")),
        };
        // 扩展输入：订单流/新闻/清算/宏观，与多策略评估同源；采集失败不影响主流程。
        if let Ok(conn) = self.db.conn.lock() {
            let stats = crate::signal_model::extras::apply_live_extras(
                &conn,
                mode,
                &strategy,
                &timeframe,
                &snapshot.markets,
                as_of,
                &mut build.frame,
            );
            tracing::debug!(
                market_keys = stats.market_keys,
                symbols = stats.symbols,
                footprint_symbols = stats.footprint_symbols,
                "模型帧扩展输入已写入"
            );
        }
        if build.dropped_future_bars > 0 {
            tracing::warn!(
                dropped = build.dropped_future_bars,
                "模型特征帧丢弃了未来 bar"
            );
        }
        let decision_ms = snapshot
            .markets
            .iter()
            .filter_map(|market| market.candles.last().map(|candle| candle.close_time))
            .max()
            .unwrap_or(0);
        self.persist_feature_frame(mode, &build, decision_ms);
        let mut guard = self.model_client.lock().await;
        let restart = guard.as_ref().is_none_or(|client| {
            client.version() != full_version
                || client.params_json() != model_params_json.as_deref()
                || client.weights_path() != weights_path.as_deref()
                || client.plugins_path() != plugins_path.as_deref()
                || client.market() != market.as_ref()
                || client.weights_fingerprint() != weights_fingerprint.as_deref()
        });
        if restart {
            if let Some(mut old) = guard.take() {
                old.shutdown().await;
            }
            match crate::signal_model::client::ModelClient::spawn(
                binary,
                full_version.clone(),
                crate::signal_model::client::DEFAULT_TIMEOUT,
                model_params_json,
                weights_path.clone(),
                plugins_path.clone(),
                market.clone(),
            ) {
                Ok(client) => *guard = Some(client),
                Err(error) => {
                    let state = model_unavailable(format!("启动模型进程失败: {error}"));
                    drop(guard);
                    self.record_model_metrics(version.id, 0, &state, None);
                    return state;
                }
            }
        }
        let Some(client) = guard.as_mut() else {
            let state = model_unavailable("模型客户端不可用");
            drop(guard);
            self.record_model_metrics(version.id, 0, &state, None);
            return state;
        };
        let started = Instant::now();
        let model_pid = client.pid();
        let mut retried = false;
        let evaluated = loop {
            if !client.is_alive() {
                tracing::warn!(version = %full_version, "模型进程已退出，尝试重启");
                if let Err(error) = client.restart().await {
                    break Err(error);
                }
            }
            match client.evaluate(&build.frame).await {
                Ok(batch) => break Ok(batch),
                Err(error) => {
                    if !retried && !client.is_alive() {
                        retried = true;
                        if let Err(restart_error) = client.restart().await {
                            break Err(restart_error);
                        }
                        continue;
                    }
                    break Err(error);
                }
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        drop(guard);
        let state = match evaluated {
            Ok(batch) => {
                self.model_failures.store(0, Ordering::Relaxed);
                ModelSignalState {
                    as_of: batch.as_of,
                    model_version: full_version,
                    available: true,
                    reason: String::new(),
                    signals: batch.signals,
                }
            }
            Err(error) => {
                let failures = self.model_failures.fetch_add(1, Ordering::Relaxed) + 1;
                self.record_model_failure(mode, failures, &error);
                model_unavailable(format!("模型请求失败: {error}"))
            }
        };
        self.record_model_metrics(version.id, latency_ms, &state, model_pid);
        state
    }

    /// 并发拉取多周期 K 线；单个标的失败只跳过该周期，不拖垮整轮。
    async fn fetch_candles(
        provider: &crate::providers::BinanceProvider,
        symbols: &[String],
        interval: &str,
        limit: usize,
    ) -> std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>> {
        let mut map = std::collections::HashMap::new();
        let mut queue = symbols.iter().cloned();
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            while tasks.len() < 4 {
                let Some(symbol) = queue.next() else { break };
                let provider = provider.clone();
                let interval = interval.to_string();
                tasks.spawn(async move {
                    let result = provider
                        .klines_with_interval(&symbol, &interval, limit)
                        .await;
                    (symbol, result)
                });
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            if let Ok((symbol, Ok(candles))) = joined {
                map.insert(symbol, candles);
            }
        }
        map
    }

    /// 从最近一轮 universe 快照补上市天数与 ±1% 深度，并补齐资金费历史分位。
    async fn load_universe_extras(
        &self,
        mode: &str,
        provider: &crate::providers::BinanceProvider,
        markets: &[crate::providers::MarketSnapshot],
    ) -> crate::signal_model::adapter::SymbolExtras {
        let mut extras = crate::signal_model::adapter::SymbolExtras::default();
        let mut pending = Vec::new();
        {
            let Ok(conn) = self.db.conn.lock() else {
                return extras;
            };
            let as_of: Option<i64> = conn
                .query_row(
                    "SELECT MAX(as_of) FROM universe_snapshots WHERE mode=?1",
                    [mode],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(as_of) = as_of {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT symbol, listing_age_days, depth_usd FROM universe_snapshots \
                     WHERE mode=?1 AND as_of=?2 AND admitted=1",
                ) {
                    if let Ok(rows) = stmt.query_map((mode, as_of), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, Option<f64>>(2)?,
                        ))
                    }) {
                        for (symbol, age, depth) in rows.flatten() {
                            if let Some(age) = age {
                                extras.listing_age_days.insert(symbol.clone(), age);
                            }
                            if let Some(depth) = depth {
                                extras.depth_usd.insert(symbol, depth);
                            }
                        }
                    }
                }
            }
            let now = crate::now();
            let now_ms = crate::now_millis();
            let mut cache = self.funding_percentile_cache.lock().ok();
            let mut profile_cache = self.funding_slot_profile_cache.lock().ok();
            for market in markets {
                // X2：时段槽画像（最近 30 天按 UTC 小时的平均每期费率），只补一次缓存。
                let profile_fresh = profile_cache
                    .as_ref()
                    .and_then(|cache| cache.get(&market.symbol))
                    .is_some_and(|(cached_at, profile)| {
                        now - *cached_at < 1_800 && !profile.is_empty()
                    });
                if !profile_fresh {
                    if let Some(profile) =
                        funding_slot_profile_from_history(&conn, &market.symbol, now_ms)
                    {
                        if !profile.is_empty() {
                            if let Some(cache) = profile_cache.as_mut() {
                                cache.insert(market.symbol.clone(), (now, profile));
                            }
                        }
                    }
                }
                if let Some(cached) = cache
                    .as_ref()
                    .and_then(|cache| cache.get(&market.symbol))
                    .copied()
                {
                    if now - cached.0 < 1_800 {
                        extras
                            .funding_percentile
                            .insert(market.symbol.clone(), cached.1);
                        continue;
                    }
                }
                if let Some(percentile) = funding_percentile_from_history(
                    &conn,
                    &market.symbol,
                    market.funding_rate,
                    now_ms,
                ) {
                    extras
                        .funding_percentile
                        .insert(market.symbol.clone(), percentile);
                    if let Some(cache) = cache.as_mut() {
                        cache.insert(market.symbol.clone(), (now, percentile));
                    }
                } else if market.funding_rate.is_finite() {
                    pending.push(market.symbol.clone());
                }
            }
        }
        // REST 兜底每轮最多补 10 个，失败不阻塞本轮模型评估；1h 合约 30 天最多 720 期，
        // 必须取满 1000 期才能覆盖固定 30 天时间窗与时段槽画像。
        for symbol in pending.into_iter().take(10) {
            match provider.funding_samples(&symbol, 1_000).await {
                Ok(points) => {
                    let as_of =
                        crate::now_millis().max(points.last().map(|point| point.ts).unwrap_or(0));
                    if let Some(percentile) =
                        crate::funding::percentile_30d(&points, as_of, None)
                    {
                        extras.funding_percentile.insert(symbol.clone(), percentile);
                        if let Ok(mut cache) = self.funding_percentile_cache.lock() {
                            cache.insert(symbol.clone(), (crate::now(), percentile));
                        }
                    }
                    let profile = crate::funding::slot_profile(&points, as_of);
                    if !profile.is_empty() {
                        if let Ok(mut cache) = self.funding_slot_profile_cache.lock() {
                            cache.insert(symbol, (crate::now(), profile));
                        }
                    }
                }
                Err(error) => tracing::debug!(%symbol, ?error, "资金费历史 REST 兜底失败"),
            }
        }
        extras
    }

    /// 每根决策 bar 只落一帧特征；失败只告警，不影响模型信号。
    fn persist_feature_frame(
        &self,
        mode: &str,
        build: &crate::signal_model::feature_store::FrameBuild,
        decision_ms: i64,
    ) {
        if decision_ms <= 0 {
            return;
        }
        let Ok(conn) = self.db.conn.lock() else {
            return;
        };
        let now = crate::now();
        let prune_key = "feature_store.prune_day";
        let today = now.div_euclid(86_400);
        let prune_day = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [prune_key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| raw.parse::<i64>().ok());
        if prune_day != Some(today) {
            let before = now - crate::signal_model::feature_store::RETENTION_DAYS * 86_400;
            match crate::signal_model::feature_store::prune(&conn, before) {
                Ok(removed) => {
                    tracing::info!(removed, "清理过期特征帧");
                    let _ = upsert_state(&conn, prune_key, &today.to_string());
                }
                Err(error) => tracing::debug!(%error, "清理过期特征帧失败"),
            }
        }
        let key = format!("feature_store.last_as_of.{mode}");
        let last = conn
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| raw.parse::<i64>().ok());
        if last.unwrap_or(0) >= decision_ms {
            return;
        }
        let mut frame = build.frame.clone();
        frame.as_of = decision_ms;
        match crate::signal_model::feature_store::persist(
            &conn,
            now,
            &frame,
            build.dropped_future_bars,
        ) {
            Ok(hash) => {
                let _ = upsert_state(&conn, &key, &decision_ms.to_string());
                tracing::debug!(%hash, "特征帧落库");
            }
            Err(error) => tracing::warn!(%error, "特征帧落库失败"),
        }
    }

    /// 把本轮模型评估结果写回 active 版本的 metrics_json，供模型页与回放归因。
    fn record_model_metrics(
        &self,
        version_id: i64,
        latency_ms: u64,
        state: &ModelSignalState,
        model_pid: Option<u32>,
    ) {
        let Ok(conn) = self.db.conn.lock() else {
            return;
        };
        let previous: Value = conn
            .query_row(
                "SELECT metrics_json FROM model_versions WHERE id=?1",
                [version_id],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(|| json!({}));
        let metrics = json!({
            "last_evaluate_at": crate::now(),
            "last_latency_ms": latency_ms,
            "last_signal_count": state.signals.len(),
            "last_available": state.available,
            "last_reason": state.reason,
            "model_pid": model_pid,
            "lifetime_evaluations": previous["lifetime_evaluations"].as_u64().unwrap_or(0) + 1,
            "lifetime_failures": previous["lifetime_failures"].as_u64().unwrap_or(0) + u64::from(!state.available),
        });
        if let Err(error) = crate::signal_model::registry::set_metrics(&conn, version_id, &metrics)
        {
            tracing::debug!(%error, "模型指标写入失败");
        }
    }

    fn store_model_signals(&self, mode: &str, state: &ModelSignalState) -> Result<(), String> {
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let payload = serde_json::to_string(state).map_err(|error| error.to_string())?;
        upsert_state(&conn, &format!("model_signals.{mode}"), &payload)?;
        if state.available {
            // 评估成功：连续失败与连续不可用计数清零。
            let _ = upsert_state(&conn, &format!("model_failures.{mode}"), "0");
            let _ = upsert_state(&conn, &format!("model_unavailable_streak.{mode}"), "0");
            return Ok(());
        }
        // 连续不可用：保持 fail-closed 不开新仓，并在第 3 轮与之后每 10 轮升级告警。
        let key = format!("model_unavailable_streak.{mode}");
        let streak: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM engine_state WHERE key=?1",
                [&key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or(0)
            + 1;
        let _ = upsert_state(&conn, &key, &streak.to_string());
        if streak == 3 || (streak > 3 && streak % 10 == 0) {
            let _ = conn.execute(
                "INSERT INTO engine_events(ts, level, category, message, payload) \
                 VALUES(?1, 'error', 'signal_model', ?2, ?3)",
                rusqlite::params![
                    crate::now(),
                    format!("模型连续 {streak} 轮不可用，按 fail-closed 不开新仓"),
                    json!({"mode": mode, "reason": state.reason}).to_string()
                ],
            );
        }
        Ok(())
    }

    /// 连续 3 次失败自动回滚到上一版本；没有上一版本时只记录事件。
    fn record_model_failure(
        &self,
        mode: &str,
        failures: u32,
        error: &nanoquant_model_sdk::ModelError,
    ) {
        tracing::warn!(%error, failures, "模型请求失败");
        // 连续失败次数落库，供面板展示「距离自动回滚还差几次」。
        if let Ok(conn) = self.db.conn.lock() {
            let _ = upsert_state(&conn, &format!("model_failures.{mode}"), &failures.to_string());
        }
        if failures != 3 {
            return;
        }
        let Ok(conn) = self.db.conn.lock() else {
            return;
        };
        let (level, message, payload) = match crate::signal_model::registry::rollback(
            &conn,
            MODEL_NAME,
            &format!("模型连续失败 3 次: {error}"),
            "auto",
        ) {
            Ok(activation) => {
                // 回滚成功后重新计数：换版本后的失败要重新累积到 3 次才会再次回滚。
                let _ = upsert_state(&conn, &format!("model_failures.{mode}"), "0");
                (
                    "error",
                    "模型连续失败已自动回滚",
                    json!({
                        "mode": mode,
                        "from_version_id": activation.retired_version_id,
                        "to_version_id": activation.version_id,
                        "error": error.to_string(),
                    }),
                )
            }
            Err(rollback_error) => (
                "error",
                "模型连续失败但自动回滚失败",
                json!({
                    "mode": mode,
                    "error": error.to_string(),
                    "rollback_error": rollback_error,
                }),
            ),
        };
        let _ = conn.execute(
            "INSERT INTO engine_events(ts,level,category,message,payload) \
             VALUES(?1,?2,'signal_model',?3,?4)",
            rusqlite::params![crate::now(), level, message, payload.to_string()],
        );
    }

    /// 每小时调参入口：先检查总开关、间隔档、熔断暂停，再执行目标驱动的系统参数调参。
    /// 模型职责只有信号生成具备可回放的 alpha 门禁；参数通过快照通道原地更新，
    /// 不重新编译二进制。样本不足/无变化属于正常跳过，不进入熔断计数。
    /// 周期尾检查模型迭代触发条件；同一版本同一触发只生成一次。
    async fn maybe_generate_model(&self, mode: &str) {
        let (input, version_id, version_label) = {
            let Ok(conn) = self.db.conn.lock() else {
                return;
            };
            let Ok(Some((active, _))) = crate::signal_model::registry::active(&conn, MODEL_NAME)
            else {
                return;
            };
            let activated_at = active.activated_at.unwrap_or(active.created_at);
            let trades: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM positions WHERE status='closed' AND closed_at>=?1",
                    [activated_at],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let (equity, peak) = equity_and_peak(&conn, mode);
            let drawdown_pct = if peak > 0.0 && equity > 0.0 {
                ((peak - equity) / peak * 100.0).max(0.0)
            } else {
                0.0
            };
            let version_age_days = crate::now().saturating_sub(activated_at) / 86_400;
            let input = crate::signal_model::policy::TriggerInput {
                trades_since_activation: trades,
                drawdown_pct,
                regime_switched: false,
                rolling_sharpe_7d: None,
                version_age_days,
                manual: false,
            };
            (input, active.id, active.version)
        };
        let Some(trigger) = crate::signal_model::policy::generation_trigger(&input) else {
            return;
        };
        let key = format!("{:?}:{version_id}", trigger);
        {
            let Ok(conn) = self.db.conn.lock() else {
                return;
            };
            let now = crate::now();
            // 同一触发每小时最多尝试一次：门禁/数据不足失败后仍可在冷却后重试。
            let last_attempt: Option<i64> = conn
                .query_row(
                    "SELECT value FROM engine_state WHERE key='model_generate.last_attempt_at'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .and_then(|raw| raw.parse().ok());
            if last_attempt.is_some_and(|ts| now.saturating_sub(ts) < 3_600) {
                return;
            }
            let last: Option<String> = conn
                .query_row(
                    "SELECT value FROM engine_state WHERE key='model_generate.last_key'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if last.as_deref() == Some(key.as_str()) {
                return;
            }
            let _ = upsert_state(&conn, "model_generate.last_attempt_at", &now.to_string());
            let _ = upsert_state(&conn, "model_generate.last_key", &key);
            let _ = conn.execute(
                "INSERT INTO engine_events(ts,level,category,message,payload) \
                 VALUES(?1,'info','signal_model','模型自动生成触发',?2)",
                rusqlite::params![
                    now,
                    json!({
                        "trigger": format!("{:?}", trigger),
                        "version_id": version_id,
                        "version": version_label,
                        "trades_since_activation": input.trades_since_activation,
                        "drawdown_pct": input.drawdown_pct,
                        "version_age_days": input.version_age_days,
                        "mode": mode,
                    })
                    .to_string()
                ],
            );
        }
        let db = self.db.clone();
        let retry_db = self.db.clone();
        let retry_key = key.clone();
        let models_root = Path::new(&self.db.path)
            .parent()
            .map(|parent| parent.join("models"))
            .unwrap_or_else(|| PathBuf::from("models"));
        let mode_owned = mode.to_string();
        tokio::spawn(async move {
            let outcome = crate::signal_model::forge::generate_and_activate(
                db,
                models_root,
                format!("{:?}", trigger),
                mode_owned,
            )
            .await;
            let generated = matches!(&outcome, Ok(outcome) if outcome.success);
            if !generated {
                // 未生成/未通过门禁时释放去重键，冷却后允许重试；成功激活则保留。
                if let Ok(conn) = retry_db.conn.lock() {
                    let current: Option<String> = conn
                        .query_row(
                            "SELECT value FROM engine_state WHERE key='model_generate.last_key'",
                            [],
                            |row| row.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    if current.as_deref() == Some(retry_key.as_str()) {
                        let _ = conn.execute(
                            "DELETE FROM engine_state WHERE key='model_generate.last_key'",
                            [],
                        );
                    }
                }
            }
            match outcome {
                Ok(outcome) if !outcome.success => tracing::warn!(
                    version = %outcome.version,
                    log = %outcome.log,
                    "模型进化未通过，保留原版本"
                ),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "模型自动生成失败"),
            }
        });
    }


    /// 权重进化：每小时评估一次触发条件；触发且没有任务在跑时，后台启动编排脚本
    /// （导出 → 重训 → 门禁 → 通过才换权重）。任务登记与权重替换都由脚本完成。
    fn maybe_evolve_weights(&self, mode: &str) {
        const CHECK_INTERVAL_SEC: i64 = 3_600;
        const LOCK_STALE_SEC: u64 = 6 * 3_600;
        let script = std::env::var("NQ_EVOLVE_SCRIPT")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../nanoquant-training/evolve_weights.py")
            });
        if !script.is_file() {
            return;
        }
        let work = std::env::var("NQ_EVOLVE_WORK_DIR")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                script
                    .parent()
                    .map(|parent| parent.join("evolution"))
                    .unwrap_or_else(|| PathBuf::from("evolution"))
            });
        if lock_is_fresh(&work.join("evolution.lock"), LOCK_STALE_SEC) {
            return;
        }
        let reasons = {
            let Ok(conn) = self.db.conn.lock() else {
                return;
            };
            let now = crate::now();
            let last_check: Option<i64> = conn
                .query_row(
                    "SELECT value FROM engine_state WHERE key='evolution.last_check_at'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .and_then(|raw| raw.parse().ok());
            if last_check.is_some_and(|ts| now.saturating_sub(ts) < CHECK_INTERVAL_SEC) {
                return;
            }
            let _ = upsert_state(&conn, "evolution.last_check_at", &now.to_string());
            if crate::signal_model::evolve::ensure_tables(&conn).is_err() {
                return;
            }
            let Ok(mut state) = crate::signal_model::evolve::load_state(&conn) else {
                return;
            };
            let since_sec = state.last_run_ms.div_euclid(1_000);
            state.closed_trades_since_last = conn
                .query_row(
                    "SELECT COUNT(*) FROM trades WHERE closed_at IS NOT NULL AND closed_at > ?1",
                    rusqlite::params![since_sec],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let (equity, peak) = equity_and_peak(&conn, mode);
            if peak > 0.0 && equity > 0.0 {
                state.last_drawdown_pct = ((peak - equity) / peak * 100.0).max(0.0);
            }
            if let Ok(Some((version, _))) = crate::signal_model::registry::active(&conn, MODEL_NAME) {
                state.active_version = format!("{}-{}", version.model_name, version.version);
            }
            let drift = crate::signal_model::evolve::DriftSnapshot {
                alert: state.last_drift_alert,
                ece: state.last_ece,
            };
            crate::signal_model::evolve::evaluate_triggers(
                &state,
                crate::now_millis(),
                &drift,
                &crate::signal_model::evolve::EvolutionConfig::default(),
            )
        };
        if reasons.is_empty() {
            return;
        }
        let python = std::env::var("NQ_EVOLVE_PYTHON").unwrap_or_else(|_| "python".to_string());
        let mut command = std::process::Command::new(python);
        command
            .arg(&script)
            .env("NQ_BIN", std::env::current_exe().unwrap_or_default())
            .env("NQ_WORK_DIR", &work)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // 独立进程组：训练不随引擎退出而中断。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        match command.spawn() {
            Ok(_) => tracing::info!(?reasons, script = %script.display(), "权重进化已后台启动"),
            Err(error) => tracing::warn!(%error, "权重进化启动失败"),
        }
    }

    async fn sync_exchange(&self) -> Result<(String, Vec<LivePlan>), String> {
        let engine = self
            .db
            .setting("engine")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        // 交易环境以 engine_state.mode 为准：切换开关会同时写状态和配置组，
        // 但只有状态是 `/engine/status` 与其它路由读取的那份。
        let state_mode: Option<String> = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            conn.query_row(
                "SELECT value FROM engine_state WHERE key='mode'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
        };
        let mode_raw = state_mode
            .filter(|mode| !mode.is_empty())
            .or_else(|| engine["mode"].as_str().map(str::to_string))
            .unwrap_or_else(|| "demo".into());
        let (mode, base) = match mode_raw.as_str() {
            "demo" | "paper" => ("demo", "https://testnet.binancefuture.com"),
            "live" => ("live", "https://fapi.binance.com"),
            _ => return Err("交易环境无效".into()),
        };
        self.set_cycle_mode(mode);
        let credentials = match self.exchange_credentials(mode) {
            Ok(credentials) => Some(credentials),
            Err(error) if mode == "demo" => {
                tracing::info!(%error, "demo 未配置凭证，改用公开行情 + 本地账本");
                None
            }
            Err(error) => return Err(error),
        };
        let symbols = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            let mut stmt = conn.prepare("SELECT symbol FROM trading_symbols WHERE enabled != 0 ORDER BY sort_order, symbol")
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<String>, _>>()
                .map_err(|error| error.to_string())?
        };
        let strategy = {
            let conn = self
                .db
                .conn
                .lock()
                .map_err(|_| "数据库锁不可用".to_string())?;
            crate::settings_api::group_value_public(&conn, "strategy")
        };
        let timeframe = strategy["timeframe"].as_str().unwrap_or("4h");
        let data = self
            .db
            .setting("data")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        let book_ws_enabled = data
            .get("book_ws_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let book_stale_ms = data
            .get("book_stale_ms")
            .and_then(Value::as_i64)
            .unwrap_or(3_000);
        let backup_urls = crate::providers::configured_backup_urls(&data, mode);
        let provider = match credentials {
            Some((api_key, secret)) => crate::providers::BinanceProvider::with_symbols(
                base,
                symbols.clone(),
                api_key,
                secret,
            ),
            // demo 没有凭证也必须是真实行情：公开接口 + 本地账本，禁止假行情。
            None => crate::providers::BinanceProvider::with_symbols_public(
                base,
                symbols.clone(),
                self.db.clone(),
            ),
        }
        .and_then(|provider| provider.with_timeframe(timeframe))
        .map(|provider| {
            provider
                .with_book_config(book_ws_enabled, book_stale_ms)
                .with_backups(backup_urls)
        })
        .map_err(|error| format!("无法初始化交易所快照客户端: {error:?}"))?;
        let plans = self.refresh_snapshot_with_model(mode, &provider).await?;
        Ok((mode.to_string(), plans))
    }

    fn validate_snapshot(
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
        timeframe: &str,
    ) -> Result<(), String> {
        use std::collections::BTreeSet;
        let interval_ms = crate::history::interval_ms(timeframe)
            .ok_or_else(|| format!("策略 K 线周期无效: {timeframe}"))?;
        let now_ms = crate::now_millis();
        for market in &snapshot.markets {
            if !crate::providers::candles_are_fresh(&market.candles, interval_ms, now_ms) {
                let last = market
                    .candles
                    .last()
                    .map(|candle| candle.close_time)
                    .unwrap_or(0);
                return Err(format!(
                    "{} K 线过期：最后一根收盘 {last}，期望最新已收盘 {}（周期 {timeframe}）",
                    market.symbol,
                    crate::providers::latest_closed_close_time(now_ms, interval_ms)
                ));
            }
        }
        let enabled_symbols: BTreeSet<&str> = snapshot
            .markets
            .iter()
            .map(|market| market.symbol.as_str())
            .collect();
        if enabled_symbols.is_empty()
            || snapshot.markets.iter().any(|market| {
                market.mark_price <= 0.0
                    || !market.mark_price.is_finite()
                    || !market.quote_volume.is_finite()
                    || market.quote_volume < 0.0
                    || market.candles.len() < 20
                    || market
                        .candles
                        .windows(2)
                        .any(|pair| pair[0].close_time >= pair[1].close_time)
                    || market.candles.iter().any(|candle| {
                        !candle.open.is_finite()
                            || !candle.high.is_finite()
                            || !candle.low.is_finite()
                            || !candle.close.is_finite()
                            || !candle.volume.is_finite()
                            || candle.open <= 0.0
                            || candle.high < candle.low
                            || candle.low <= 0.0
                            || candle.close < candle.low
                            || candle.close > candle.high
                            || candle.volume < 0.0
                    })
            })
        {
            return Err("行情快照缺少有效 K 线或成交额".into());
        }
        if !snapshot.account.equity.is_finite() || !snapshot.account.available_balance.is_finite() {
            return Err("账户快照中的权益或可用余额无效".into());
        }
        if snapshot.positions.iter().any(|position| {
            !position.qty.is_finite()
                || position.qty <= 0.0
                || !position.entry_price.is_finite()
                || position.entry_price <= 0.0
                || !matches!(position.side.as_str(), "long" | "short")
        }) {
            return Err("持仓快照中的方向或价量无效".into());
        }
        if mode.is_empty() {
            return Err("交易环境无效".into());
        }
        Ok(())
    }

    fn record_position_differences(
        conn: &rusqlite::Connection,
        mode: &str,
        snapshot: &crate::providers::TradingSnapshot,
    ) -> Result<(), String> {
        use std::collections::BTreeMap;
        let mut stmt = conn
            .prepare("SELECT symbol, side, qty FROM positions WHERE mode = ?1 AND status = 'open'")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([mode], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut quantities = BTreeMap::<(String, String), (f64, f64)>::new();
        for row in rows {
            let (symbol, side, qty) = row.map_err(|error| error.to_string())?;
            if !qty.is_finite() || qty <= 0.0 || !matches!(side.as_str(), "long" | "short") {
                return Err("本地持仓数量或方向无效".into());
            }
            quantities.entry((symbol, side)).or_default().0 += qty;
        }
        for position in &snapshot.positions {
            quantities
                .entry((position.symbol.clone(), position.side.clone()))
                .or_default()
                .1 += position.qty;
        }
        let mut differences = Vec::new();
        for ((symbol, side), (local, venue)) in quantities {
            if !local.is_finite() || !venue.is_finite() {
                return Err("持仓合计数量无效".into());
            }
            let tolerance = f64::EPSILON * 8.0 * local.max(venue);
            if (local - venue).abs() > tolerance {
                differences.push(serde_json::json!({"symbol": symbol, "side": side, "local_qty": local, "venue_qty": venue}));
            }
        }
        upsert_state(
            &conn,
            &format!("position_differences.{mode}"),
            &serde_json::json!({"differences": differences}).to_string(),
        )
    }

    async fn tick(&self, config: &RuntimeConfig) -> Result<(), String> {
        let started = Instant::now();
        let mut failures: Vec<String> = Vec::new();
        let result = if config.enabled {
            match self.sync_exchange().await {
                Ok((mode, plans)) => {
                    let mut outcome = if mode == "live" {
                        let t_submit = Instant::now();
                        let submitted = match self.run_live(plans).await {
                            Ok(items) => {
                                failures = items;
                                Ok(())
                            }
                            Err(error) => Err(error),
                        };
                        self.record_phase("submit", elapsed_ms(t_submit));
                        submitted
                    } else {
                        Ok(())
                    };
                    // close_on_halt 的实盘平仓在快照事务里只落标记：撤单和发单必须走网络，
                    // 提交后在这里执行一次；标记读取即删除，后续轮次不重复全平。
                    if outcome.is_ok() {
                        match self.take_halt_flatten_pending(&mode) {
                            Ok(true) => {
                                // flatten 属于 EngineControl：复用撤单 + 市价平仓 + 本地结算的现有路径。
                                let control =
                                    EngineControl::new(self.db.clone(), self.master_key.clone());
                                match control.flatten(false).await {
                                    Ok(value) => {
                                        self.events.record(
                                            "warn",
                                            "risk",
                                            "风控熔断平仓完成",
                                            json!({"mode": mode, "result": value}),
                                        );
                                    }
                                    Err(error) => {
                                        failures.push(format!("风控熔断平仓失败: {error}"));
                                        self.events.record(
                                            "error",
                                            "risk",
                                            "风控熔断平仓失败",
                                            json!({"mode": mode, "error": error}),
                                        );
                                        outcome = Err(format!("风控熔断平仓失败: {error}"));
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                failures.push(format!("读取熔断平仓标记失败: {error}"));
                            }
                        }
                    }
                    if outcome.is_ok() {
                        self.maybe_generate_model(&mode).await;
                        self.maybe_evolve_weights(&mode);
                    }
                    outcome
                }
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        for failure in &failures {
            tracing::warn!(%failure, "实盘执行未完成");
            self.events.record(
                "error",
                "trade",
                &format!("实盘执行未完成: {failure}"),
                serde_json::json!({"detail": failure}),
            );
        }
        if let Err(error) = &result {
            let rate_limited = is_exchange_rate_limit(error);
            self.events.record(
                if rate_limited { "warn" } else { "error" },
                "engine",
                &if rate_limited {
                    format!("交易所限流，本轮暂停：{error}")
                } else {
                    format!("引擎循环异常: {error}")
                },
                serde_json::json!({"detail": error}),
            );
        }
        let elapsed = started.elapsed().as_millis() as i64;
        let mut conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        upsert_state(
            &tx,
            "last_error",
            result.as_ref().err().map(String::as_str).unwrap_or(""),
        )?;
        upsert_state(
            &tx,
            "execution.failures",
            &serde_json::to_string(&failures).unwrap_or_else(|_| "[]".to_string()),
        )?;
        if result.is_ok() {
            upsert_state(&tx, "last_cycle_ms", &elapsed.to_string())?;
            upsert_state(&tx, "last_cycle_ts", &crate::now().to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Self::write_heartbeat(&self.db.path);
        result
    }

    /// 心跳文件：守护脚本靠它判断「进程还在、引擎却不动了」。
    /// 引擎停用时后台同样在跑，所以这个文件只表示后台任务活着。
    /// 读取并清掉 close_on_halt 的实盘平仓标记。读取即删除，
    /// 即使平仓失败也不会在后续轮次重复全平（失败只告警，交给人工处理）。
    fn take_halt_flatten_pending(&self, mode: &str) -> Result<bool, String> {
        let key = format!("close_on_halt.pending.{mode}");
        let conn = self
            .db
            .conn
            .lock()
            .map_err(|_| "数据库锁不可用".to_string())?;
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_state WHERE key=?1)",
                [&key],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if present {
            conn.execute("DELETE FROM engine_state WHERE key=?1", [&key])
                .map_err(|error| error.to_string())?;
        }
        Ok(present)
    }

    fn write_heartbeat(db_path: &str) {
        let Some(parent) = std::path::Path::new(db_path).parent() else {
            return;
        };
        let _ = std::fs::write(parent.join("engine.heartbeat"), crate::now().to_string());
    }

    pub(crate) async fn run(self, mut stop: watch::Receiver<bool>) {
        self.runtime_active.store(true, Ordering::SeqCst);
        self.set_runtime_task("alive");
        let mut last_config = RuntimeConfig::from_db(&self.db);
        let mut due = Instant::now();
        let mut last_venue_sync = Instant::now();
        loop {
            if *stop.borrow() {
                break;
            }
            if Instant::now() >= due {
                let config = RuntimeConfig::from_db(&self.db);
                self.cycle_busy.store(true, Ordering::SeqCst);
                self.begin_cycle_phases();
                let t_cycle = Instant::now();
                // 周期里 panic 不能把整个后台任务带走：崩了就记账并停下来。
                // 否则面板只会显示「引擎未运行」，没人知道后台任务已经死了。
                let outcome = std::panic::AssertUnwindSafe(self.tick(&config))
                    .catch_unwind()
                    .await;
                self.record_phase("cycle", elapsed_ms(t_cycle));
                self.flush_cycle_phases();
                self.cycle_busy.store(false, Ordering::SeqCst);
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::error!(%error, "Rust 引擎周期未执行");
                    }
                    Err(payload) => {
                        let detail = panic_detail(payload.as_ref());
                        tracing::error!(%detail, "Rust 引擎周期 panic");
                        self.events.record(
                            "error",
                            "engine",
                            "引擎周期 panic，引擎循环已停止",
                            serde_json::json!({"detail": detail}),
                        );
                        self.set_runtime_task("panic");
                        self.runtime_active.store(false, Ordering::SeqCst);
                        return;
                    }
                }
                due = Instant::now() + Duration::from_secs(config.interval_sec);
                last_config = config;
                continue;
            }
            // 每 2 秒回看一次配置：点「启动引擎」不能等满一个周期才生效。
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break; }
                }
                _ = wait_cycle_signal(&self.cycle_signal) => {
                    due = Instant::now();
                }
                _ = sleep(Duration::from_secs(2)) => {
                    let latest = RuntimeConfig::from_db(&self.db);
                    if latest.enabled != last_config.enabled
                        || latest.interval_sec != last_config.interval_sec
                    {
                        due = Instant::now();
                        last_config = latest;
                    }
                    // 手动平仓不经过引擎，主周期最长 10 分钟；这里 15 秒对一次持仓。
                    if last_venue_sync.elapsed() >= Duration::from_secs(15) {
                        last_venue_sync = Instant::now();
                        if let Err(error) = self.sync_venue_positions().await {
                            tracing::warn!(%error, "持仓快速对账失败");
                        }
                    }
                }
            }
        }
        self.runtime_active.store(false, Ordering::SeqCst);
        self.set_runtime_task("stopped");
        tracing::info!("Rust 引擎后台任务已停止");
    }

    /// 后台任务状态写进 engine_state：面板据此区分「引擎停了」和「任务崩了」。
    fn set_runtime_task(&self, value: &str) {
        if let Ok(conn) = self.db.conn.lock() {
            let _ = upsert_state(&conn, "runtime_task", value);
        }
    }
}

async fn wait_cycle_signal(signal: &Option<Arc<Notify>>) {
    match signal {
        Some(notify) => notify.notified().await,
        None => std::future::pending::<()>().await,
    }
}

/// 同步 AI 复核会阻塞 OS 线程：多线程 runtime 下用 `block_in_place` 让出 worker，
/// 避免复核期间拖住同线程的 HTTP/WS 请求；current_thread（测试）直接执行。
fn run_blocking_review<T>(task: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current()
        .map(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi_thread {
        tokio::task::block_in_place(task)
    } else {
        task()
    }
}

/// 交易所拒绝杠杆设置时，判断是否属于「目标超出该标的允许范围」。
struct LeverageError {
    limit: bool,
    detail: String,
}

impl LeverageError {
    fn limit(detail: String) -> Self {
        Self {
            limit: true,
            detail,
        }
    }

    fn other(detail: String) -> Self {
        Self {
            limit: false,
            detail,
        }
    }
}

/// 只把明确的杠杆/名义价值超限归为可降档错误；限频、鉴权、网络错误不降档。
fn leverage_limit_rejection(body: &Value) -> Option<String> {
    let code = body["code"].as_i64().unwrap_or(0);
    let msg = body["msg"].as_str().unwrap_or("").to_string();
    let lower = msg.to_lowercase();
    let limit = matches!(code, -2027 | -4028)
        || lower.contains("leverage")
        || lower.contains("max open position");
    limit.then(|| {
        if msg.is_empty() {
            format!("code {code}")
        } else {
            format!("code {code}: {msg}")
        }
    })
}

/// 降档顺序：优先交易所返回的真实上限，再按常见档位从高到低。
fn leverage_fallback_candidates(target: i64, cap: Option<i64>) -> Vec<i64> {
    let mut levels = Vec::new();
    if let Some(cap) = cap.filter(|value| *value > 0 && *value < target) {
        levels.push(cap);
    }
    for level in [10, 5, 3, 1] {
        if level < target && !levels.contains(&level) && cap.is_none_or(|value| level <= value) {
            levels.push(level);
        }
    }
    levels
}

/// 降杠杆后保持保证金不变：数量按新/旧杠杆比例缩小。
fn scale_qty_for_leverage(qty: f64, target: i64, actual: i64) -> f64 {
    if target <= 0 || actual <= 0 || actual >= target {
        return qty;
    }
    qty * actual as f64 / target as f64
}

/// 实际保证金低于目标保证金的 40% 时视为无效小仓：
/// 常见于可用余额快照异常或 AI/降档过度缩量，宁可不打也不留 1u 级碎片仓。
fn position_margin_too_small(
    qty: f64,
    price: f64,
    leverage: f64,
    equity: f64,
    margin_pct: f64,
) -> bool {
    if !(qty > 0.0 && price > 0.0 && leverage > 0.0 && equity > 0.0 && margin_pct > 0.0) {
        return false;
    }
    let actual = qty * price / leverage;
    let target = equity * margin_pct / 100.0;
    actual + 1e-9 < target * 0.4
}

fn truncate_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() > 200 {
        format!("{}...", trimmed.chars().take(200).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

/// 从本地 `funding_history` 取最近 30 天（外加 8h 边际用于推断窗口首期结算周期），
/// 统一折算到 8h 后计算当前费率在固定时间窗内的分位；表缺失或不足 30 期返回 None。
/// `current` 由调用方传入；`MarketSnapshot.funding_rate` 已折算到 8h。
fn funding_percentile_from_history(
    conn: &rusqlite::Connection,
    symbol: &str,
    current: f64,
    as_of_ms: i64,
) -> Option<f64> {
    let start_ms = as_of_ms
        .saturating_sub(crate::funding::FUNDING_WINDOW_MS)
        .saturating_sub(crate::funding::EIGHT_HOUR_MS);
    let mut stmt = conn
        .prepare(
            "SELECT ts, rate FROM funding_history \
             WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts ASC",
        )
        .ok()?;
    let points: Vec<crate::funding::FundingPoint> = stmt
        .query_map((symbol, start_ms, as_of_ms), |row| {
            Ok(crate::funding::FundingPoint {
                ts: row.get(0)?,
                rate: row.get(1)?,
            })
        })
        .ok()?
        .filter_map(Result::ok)
        .filter(|point| point.rate.is_finite())
        .collect();
    if points.is_empty() {
        return None;
    }
    let current = if current.is_finite() {
        current
    } else {
        crate::funding::rate_8h_at(&points, points.len() - 1)
    };
    crate::funding::percentile_30d(&points, as_of_ms, Some(current))
}

/// 从本地 `funding_history` 取最近 30 天，按 UTC 小时聚合每期结算费率画像。
/// 表缺失或窗口内无数据时返回 None。
fn funding_slot_profile_from_history(
    conn: &rusqlite::Connection,
    symbol: &str,
    as_of_ms: i64,
) -> Option<crate::funding::FundingSlotProfile> {
    let start_ms = as_of_ms.saturating_sub(crate::funding::FUNDING_WINDOW_MS);
    let mut stmt = conn
        .prepare(
            "SELECT ts, rate FROM funding_history \
             WHERE symbol=?1 AND ts>=?2 AND ts<=?3 ORDER BY ts ASC",
        )
        .ok()?;
    let points: Vec<crate::funding::FundingPoint> = stmt
        .query_map((symbol, start_ms, as_of_ms), |row| {
            Ok(crate::funding::FundingPoint {
                ts: row.get(0)?,
                rate: row.get(1)?,
            })
        })
        .ok()?
        .filter_map(Result::ok)
        .filter(|point| point.rate.is_finite())
        .collect();
    if points.is_empty() {
        return None;
    }
    let profile = crate::funding::slot_profile(&points, as_of_ms);
    (!profile.is_empty()).then_some(profile)
}

/// 只读记录每个标的与整体市场的 regime，键按交易环境隔离（`symbol_regime.{mode}` / `market_regime.{mode}`）。
fn record_regimes(
    conn: &rusqlite::Connection,
    mode: &str,
    markets: &[crate::providers::MarketSnapshot],
    metrics: &std::collections::BTreeMap<&str, crate::providers::CandleMetrics>,
) -> Result<(), String> {
    let mut regimes = Vec::new();
    let mut symbol_regimes = serde_json::Map::new();
    for market in markets {
        if let Some(metric) = metrics.get(market.symbol.as_str()) {
            let closes: Vec<f64> = market.candles.iter().map(|candle| candle.close).collect();
            let adx = crate::indicators::adx(&market.candles, 14).unwrap_or(0.0);
            let fast =
                crate::indicators::ema_series(&closes, 9).and_then(|series| series.last().copied());
            let slow = crate::indicators::ema_series(&closes, 21)
                .and_then(|series| series.last().copied());
            let gap_pct = match (fast, slow) {
                (Some(fast), Some(slow)) if slow > 0.0 => (fast / slow - 1.0) * 100.0,
                _ => 0.0,
            };
            let regime = crate::regime::classify(adx, gap_pct, metric.atr_pct, metric.vol_ratio);
            regimes.push(regime);
            symbol_regimes.insert(market.symbol.clone(), json!(regime.as_str()));
        }
    }
    if !symbol_regimes.is_empty() {
        upsert_state(
            conn,
            &format!("symbol_regime.{mode}"),
            &Value::Object(symbol_regimes).to_string(),
        )?;
    }
    match crate::regime::market_regime(&regimes) {
        Some(regime) => upsert_state(conn, &format!("market_regime.{mode}"), regime.as_str())?,
        None => tracing::warn!(
            valid = regimes.len(),
            "market_regime 有效标的不足 quorum，保留上一值"
        ),
    }
    Ok(())
}

/// 锁文件是否仍在有效期内（存在且未过期）。
fn lock_is_fresh(path: &Path, stale_sec: u64) -> bool {
    path.metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|age| age.as_secs() < stale_sec)
}

/// 读取本轮已写入的 NQ-QXQY 模型信号状态（按模式隔离）。
fn load_model_signal_state(
    tx: &rusqlite::Transaction<'_>,
    mode: &str,
) -> Result<Option<ModelSignalState>, String> {
    tx.query_row(
        "SELECT value FROM engine_state WHERE key=?1",
        rusqlite::params![format!("model_signals.{mode}")],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())
    .map(|raw| raw.and_then(|raw| serde_json::from_str(&raw).ok()))
}

fn upsert_state(conn: &rusqlite::Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO engine_state(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        (key, value, crate::now()),
    ).map(|_| ()).map_err(|e| e.to_string())
}

/// 读取某 mode 的 regime 状态机并推进一轮；切换时按新 regime 激活AI 调参。
///
/// C 期只做 regime 切换触发激活，并推进无候选守卫；候选必须人工启用。
fn apply_regime_transition(conn: &rusqlite::Connection, mode: &str) -> Result<(), String> {
    apply_regime_transition_at(conn, mode, crate::now())
}

fn apply_regime_transition_at(
    conn: &rusqlite::Connection,
    mode: &str,
    now: i64,
) -> Result<(), String> {
    let read_state = |key: String| -> Option<String> {
        conn.query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .ok()
    };
    let Some(next) = read_state(format!("market_regime.{mode}"))
        .and_then(|raw| crate::regime::Regime::from_str(&raw))
    else {
        // 本轮有效标的不足 quorum：保持当前 regime，不重置 pending。
        return Ok(());
    };
    let confirm_sec = 1_800;
    let cooldown_sec = 1_800;
    let current = read_state(format!("regime.current.{mode}"))
        .and_then(|raw| crate::regime::Regime::from_str(&raw));
    let pending = read_state(format!("regime.pending.{mode}"))
        .and_then(|raw| crate::regime::Regime::from_str(&raw));
    let pending_since =
        read_state(format!("regime.pending_since.{mode}")).and_then(|raw| raw.parse::<i64>().ok());
    let changed_at = read_state(format!("regime.changed_at.{mode}"))
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(0);
    let mut tracker = crate::regime::RegimeTracker::restore(
        current,
        pending,
        pending_since,
        changed_at,
        confirm_sec,
        cooldown_sec,
    );
    let _ = tracker.observe(next, now);
    upsert_state(
        conn,
        &format!("regime.current.{mode}"),
        tracker.current().map(|r| r.as_str()).unwrap_or_default(),
    )?;
    upsert_state(
        conn,
        &format!("regime.pending.{mode}"),
        tracker.pending().map(|r| r.as_str()).unwrap_or_default(),
    )?;
    upsert_state(
        conn,
        &format!("regime.pending_since.{mode}"),
        &tracker
            .pending_since()
            .map(|value| value.to_string())
            .unwrap_or_default(),
    )?;
    upsert_state(
        conn,
        &format!("regime.changed_at.{mode}"),
        &tracker.changed_at().to_string(),
    )?;

    Ok(())
}

pub(crate) fn acquire_lock(data_dir: &Path) -> io::Result<File> {
    std::fs::create_dir_all(data_dir)?;
    // 与 legacy 内核（已退役） 共用锁文件。不能截断或删除，否则其他进程可能锁住不同的文件。
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data_dir.join("engine.lock"))?;
    try_lock_exclusive(&file)?;
    Ok(file)
}

/// 引擎互斥锁：flock 非阻塞独占。生产只在 Linux 上跑。
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 非 unix 平台没有 flock：直接报不支持，不提供「看起来锁住了」的假象。
#[cfg(not(unix))]
fn try_lock_exclusive(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "引擎文件锁依赖 flock，仅支持 Linux",
    ))
}

pub(crate) fn stop_channel() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

/// 时间阶梯止盈表：[[分钟, 保证金收益率%]]，按分钟升序。
fn roi_table(value: &Value) -> Vec<(f64, f64)> {
    let mut rows: Vec<(f64, f64)> = value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|row| {
                    let pair = row.as_array()?;
                    if pair.len() < 2 {
                        return None;
                    }
                    let minutes = pair[0].as_f64()?;
                    let pct = pair[1].as_f64()?;
                    (minutes.is_finite() && minutes >= 0.0 && pct.is_finite() && pct >= 0.0)
                        .then_some((minutes, pct))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by(|left, right| left.0.total_cmp(&right.0));
    rows
}

#[cfg(test)]
mod tests;
