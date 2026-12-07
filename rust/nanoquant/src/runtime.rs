use crate::db::Db;
use crate::providers::SnapshotProvider;
use futures_util::FutureExt;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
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

/// 执行优化模型给出的限价与标记价的最大偏离；超过即视为坏模型输出并回退盘口价。
const MODEL_LIMIT_TOLERANCE: f64 = 0.01;

/// 引擎判活阈值（秒）。
///
/// 必须跟着扫描周期走：周期 10 分钟时，两轮之间天然有近 10 分钟没有新的扫描心跳，
/// 阈值写死 180 秒的话，面板每 10 分钟有 7 分钟在喊「引擎未运行」——那是假的。
/// 取两倍周期再加一分钟余量：慢一轮不算死，连续两轮没有心跳才算。
pub(crate) fn liveness_threshold_sec(interval_sec: u64) -> i64 {
    const MIN_THRESHOLD_SEC: i64 = 180;
    (interval_sec as i64 * 2 + 60).max(MIN_THRESHOLD_SEC)
}

/// AI 复核固定启用：只受 AI 总开关控制，不再有独立的 require_agreement 开关。
fn ai_review_required(cfg: &crate::ai_client::AiConfig) -> bool {
    cfg.enabled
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

/// 位置反转：高位信号按相反方向处理时，把评分符号翻转，保持多头正分、空头负分。
fn reverse_entry_scores(signal: &mut crate::quant::EntrySignal) {
    signal.score = -signal.score;
    if let Some(score) = signal.quant_score.as_mut() {
        *score = -*score;
    }
    if let Some(score) = signal.preview_score.as_mut() {
        *score = -*score;
    }
}

/// 高位 100% 反手：命中阈值时把信号方向反转为相反方向，并镜像止损/止盈。
///
/// 返回 (审计对象, 是否实际反手)。`shadow=true` 时只记录审计，不修改信号；
/// 反手只影响新开仓，不改变杠杆、出场参数与已有持仓。
fn apply_high_position_reverse(
    signal: &mut crate::quant::EntrySignal,
    strategy: &Value,
    range_pos: f64,
    guard_pct: f64,
    price: f64,
) -> (Value, bool) {
    let enabled = strategy["entry_high_reverse_enabled"]
        .as_bool()
        .unwrap_or(false);
    let shadow = strategy["entry_high_reverse_shadow"]
        .as_bool()
        .unwrap_or(true);
    let original_side = signal.side.clone();
    let triggered = enabled && range_pos >= guard_pct && signal.quant_side.is_some();
    let mut reversed = false;
    let mut final_side = original_side.clone();
    if triggered && !shadow {
        let (side, stop, take_profit) =
            reverse_entry_terms(&signal.side, price, signal.stop_price, signal.take_profit);
        signal.side = side;
        signal.stop_price = stop;
        signal.take_profit = take_profit;
        reverse_entry_scores(signal);
        // 反手后 quant/preview 方向也必须指向最终方向，否则新闻否决、败率门禁、
        // 复核缓存与审计行仍会按原方向处理，形成隐性错配。
        signal.quant_side = Some(signal.side.clone());
        signal.preview_side = Some(signal.side.clone());
        reversed = true;
        final_side = signal.side.clone();
    }
    (
        json!({
            "enabled": enabled,
            "triggered": triggered,
            "shadow": shadow,
            "range_pos_24h": range_pos,
            "original_side": original_side,
            "final_side": final_side,
        }),
        reversed,
    )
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
    /// 该草稿来自 range 市的均值回归信号；止损止盈走独立阈值。

    /// 区间质量与策略类型：随 signal/position/trade 一起落库。
    regime: String,
    sub_regime: String,
    strategy_type: String,
    regime_metrics: Value,
    score: f64,
    mark_price: f64,
    filter: crate::live::SymbolFilter,
    scale: f64,
    features_text: String,

    client_id: String,
    /// 确定性决策 ID：mode + symbol + 信号 bar 的 close_time + 方向，
    /// 同一根 K 线重复扫描不会生成第二个 ID。
    decision_id: String,
    /// 败率共同点硬门禁的命中记录。
    gate_hits: Value,
    /// AI 给出的最终方向；审计行自动带上。
    ai_side: String,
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
    fn loss_values(&self) -> std::collections::BTreeMap<String, f64> {
        let mut out = std::collections::BTreeMap::new();
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&self.features_text) {
            for (key, value) in object {
                if let Some(number) = value.as_f64().filter(|number| number.is_finite()) {
                    out.insert(key, number);
                }
            }
        }
        out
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
            range_low: self.regime_metrics["range_low"].as_f64().unwrap_or(0.0),
            range_high: self.regime_metrics["range_high"].as_f64().unwrap_or(0.0),
            breakout_risk: self.regime_metrics["breakout_risk"]
                .as_bool()
                .unwrap_or(false),
            lower_distance: self.regime_metrics["lower_distance"]
                .as_f64()
                .unwrap_or(0.0),
            upper_distance: self.regime_metrics["upper_distance"]
                .as_f64()
                .unwrap_or(0.0),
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
struct ReviewCache {
    decision: crate::review::ReviewDecision,
    ts: i64,
}

/// 中间区复核的缓存代理：TTL 内复用同一 symbol/方向/评分桶的 AI 结论，
/// 未命中时才调用真实复核器，且只缓存成功结论（失败仍走 fail-open）。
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

/// 缓存键：mode + symbol + 方向 + 0.05 粒度评分桶 + 价格/止损/止盈。
/// 价格或保护价变化后必须重新复核，避免旧结论套到新提案。
fn review_cache_key(
    mode: &str,
    symbol: &str,
    side: &str,
    score: f64,
    mark_price: f64,
    stop_price: f64,
    take_profit: f64,
) -> String {
    let bucket = (score * 20.0).round() as i64;
    format!("{mode}:{symbol}:{side}:{bucket}:{mark_price:.4}:{stop_price:.4}:{take_profit:.4}")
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
    /// 测试注入的复核器；生产为空，按 active ai_review 职责模型动态解析。
    reviewer: Option<Arc<dyn crate::review::AiReviewer>>,
    /// AI 复核职责模型缓存：active 版本 key + 长驻客户端；版本或参数变化时重建。
    role_reviewer: std::sync::Mutex<Option<(String, Option<Arc<dyn crate::review::AiReviewer>>)>>,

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
    /// 七段延迟样本的异步上报通道；None = 执行内核未连接。
    exec_client: Option<Arc<crate::exec_client::ExecClient>>,
    /// NQ-QXQY 模型子进程；active 版本变化时重启。
    model_client: tokio::sync::Mutex<Option<crate::signal_model::client::ModelClient>>,
    /// 模型连续请求失败计数；达到 3 次触发自动回滚。
    model_failures: AtomicU32,
    /// 资金费历史分位缓存：symbol → (缓存时间, 分位)；REST 兜底结果复用 30 分钟。
    funding_percentile_cache: std::sync::Mutex<std::collections::HashMap<String, (i64, f64)>>,
    /// 4h K 线缓存：供多策略共享，避免每轮为每个策略重复拉取。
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
        let data = self
            .db
            .setting("data")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        let key =
            std::str::from_utf8(&self.master_key).map_err(|_| "主密钥格式无效".to_string())?;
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

    fn ban_gate(&self) -> crate::submit::BanGate {
        let until = self
            .db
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

    fn save_ban_gate(&self, gate: &crate::submit::BanGate) {
        if let Ok(conn) = self.db.conn.lock() {
            let _ = upsert_state(&conn, "execution_ban_until", &gate.until_ms().to_string());
        }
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

/// 逐仓/杠杆确认结果缓存时长：交易所侧这些状态很少变化，10 分钟内不重复确认。
const VENUE_SETUP_CACHE_SEC: i64 = 600;

/// 未知单重查退避（毫秒）：交易所落账通常在数百毫秒内完成，
/// 短退避能把 `wait` 段最坏等待从 3.6 秒压到约 1 秒。
const RESOLVE_BACKOFF_MS: [u64; 3] = [150, 300, 600];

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
        stop_distance_pct: (2.0 * atr_pct).clamp(0.5, 6.0),
        invalidation_price: 0.0,
        max_hold_minutes: 240,
        factor_scores: vec![(winner.strategy.name().to_string(), winner.score)],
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

impl EngineRuntime {
    pub(crate) fn manage_config(strategy: &Value, _risk: &Value) -> crate::manage::ManageConfig {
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
            role_reviewer: std::sync::Mutex::new(None),
            ai,
            reviewing: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            review_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            isolated_until: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            leverage_until: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            cycle_phases: Arc::new(std::sync::Mutex::new(Vec::new())),
            cycle_mode: Arc::new(std::sync::Mutex::new("demo".to_string())),
            exec_client: None,
            model_client: tokio::sync::Mutex::new(None),
            model_failures: AtomicU32::new(0),
            funding_percentile_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            candles_4h_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 解析当前 AI 复核器：运行模型页选定 AI 模型优先，否则使用默认 AI 复核。
    fn resolve_role_reviewer(&self) -> Option<Arc<dyn crate::review::AiReviewer>> {
        let handle = tokio::runtime::Handle::try_current().ok();
        let selected = self.db.conn.lock().ok().and_then(|conn| {
            crate::ai_role_models::load(&conn, crate::signal_model::MODEL_ROLE_AI_REVIEW)
        });
        let key = selected
            .as_ref()
            .map(|row| format!("ai:{}", row.model))
            .unwrap_or_else(|| "fallback".to_string());
        let mut cache = match self.role_reviewer.lock() {
            Ok(cache) => cache,
            Err(_) => return None,
        };
        if let Some((cached_key, reviewer)) = cache.as_ref() {
            if cached_key == &key {
                return reviewer.clone();
            }
        }
        let reviewer = match (&self.ai, selected) {
            (Some(state), Some(row)) => Some(Arc::new(
                crate::ai_review::EngineAiReviewer::new(state.clone(), handle)
                    .with_model(row.model),
            ) as Arc<dyn crate::review::AiReviewer>),
            (Some(state), None) => Some(Arc::new(crate::ai_review::EngineAiReviewer::new(
                state.clone(),
                handle,
            )) as Arc<dyn crate::review::AiReviewer>),
            _ => None,
        };
        *cache = Some((key, reviewer.clone()));
        reviewer
    }

    /// 风险判断：运行模型页选定的 AI 模型。
    fn cached_risk_gate(&self) -> Option<Arc<crate::ai_role_gate::AiRiskGate>> {
        let handle = tokio::runtime::Handle::try_current().ok();
        let selected = self.db.conn.lock().ok().and_then(|conn| {
            crate::ai_role_models::load(&conn, crate::signal_model::MODEL_ROLE_RISK)
        })?;
        let state = self.ai.clone()?;
        Some(Arc::new(crate::ai_role_gate::AiRiskGate::new(
            state,
            selected.model,
            handle,
        )))
    }

    /// 执行优化：运行模型页选定的 AI 模型。
    fn cached_execution_gate(&self) -> Option<Arc<crate::ai_role_gate::AiExecutionGate>> {
        let handle = tokio::runtime::Handle::try_current().ok();
        let selected = self.db.conn.lock().ok().and_then(|conn| {
            crate::ai_role_models::load(&conn, crate::signal_model::MODEL_ROLE_EXECUTION)
        })?;
        let state = self.ai.clone()?;
        Some(Arc::new(crate::ai_role_gate::AiExecutionGate::new(
            state,
            selected.model,
            handle,
        )))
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
        let open_positions: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM positions WHERE mode=?1 AND status='open'",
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
        Self::validate_snapshot(mode, snapshot)?;
        let payload = serde_json::to_string(snapshot).map_err(|error| error.to_string())?;
        let strategy_raw = self
            .db
            .setting("strategy")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        // 行情留存用的周期与策略取数口径一致；缺失时按 15m 兜底。
        let interval = strategy_raw
            .get("timeframe")
            .and_then(Value::as_str)
            .unwrap_or("15m");
        let atr_period = match strategy_raw.get("atr_period") {
            None => 14,
            // ATR 周期与 AI 特征快照、回测、证据门共用同一个来源。
            Some(_) => crate::param_registry::strategy_int(&strategy_raw, "atr_period")
                .ok_or_else(|| "策略 ATR 周期必须是 2 到 100 的整数".to_string())?,
        };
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
        let (mut preview_value, report, symbols, positions, rejected_rows, risk_halt) =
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
            &report,
            snapshot,
            engine_is_enabled,
        )?;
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
        let drafts = if engine_is_enabled && !strategy_symbols.is_empty() {
            Self::collect_entries(
                &tx,
                mode,
                &config,
                snapshot,
                &metrics,
                &strategy_symbols,
                &candles_4h,
                &funding_percentiles,
            )?
        } else {
            Vec::new()
        };

        // 败率共同点硬门禁先于 AI 复核：命中即拒，不消耗 AI 调用。
        let drafts = Self::loss_signature_gate(&tx, mode, drafts)?;
        // 1ms.news 负面事件在 AI 复核前否决同向候选。
        let drafts = Self::filter_news_vetoes(&tx, mode, drafts)?;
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
        tx.commit().map_err(|error| error.to_string())?;
        drop(conn);
        // AI 总开关开启时，复核固定启用；关闭时量化信号独立开仓，只按 fail-open 系数降仓。
        let ai_required = ai_review_required(&ai_cfg);
        let role_reviewer = if ai_required {
            self.resolve_role_reviewer()
        } else {
            None
        };
        let reviewer = self.reviewer.as_deref().or(role_reviewer.as_deref());
        // 边界：止损、保护单与熔断平仓都已在复核之前完成，
        // AI 只能影响「本轮新开仓」，新发起的复核还受 review_budget_sec 约束。
        let t_review = Instant::now();
        let reviewed = run_blocking_review(|| {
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
        self.record_phase("review", elapsed_ms(t_review));

        let t_apply = Instant::now();
        let risk_gate = self.cached_risk_gate();
        let execution_gate = self.cached_execution_gate();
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
            risk_gate.as_deref(),
            execution_gate.as_deref(),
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

    /// 执行优化模型返回的限价必须通过同一套方向、容差与 tick 归整校验；
    /// 坏模型输出（离谱价格、穿过标记价、非法数值）一律回退盘口价。
    fn validated_model_limit_price(
        side: &str,
        mark: f64,
        price: Option<f64>,
        tick: f64,
    ) -> Option<f64> {
        let price = price?;
        Self::limit_price_with_tolerance(side, mark, price, tick, MODEL_LIMIT_TOLERANCE)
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
                    crate::manage::ManageAction::PartialTakeProfit { qty } => (
                        *qty,
                        crate::exit_reason::ExitReason::PartialTakeProfit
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

    /// 扫描闸门配置。点差上限只认 `max_spread_bps`，缺失时按 8bp 兜底。
    fn scan_gates_of(strategy: &Value) -> crate::scan::ScanGates {
        let spread_bps_max = strategy["max_spread_bps"].as_f64().unwrap_or(8.0);
        crate::scan::ScanGates {
            atr_pct_min: strategy["atr_pct_min"].as_f64().unwrap_or(0.05),
            atr_pct_max: strategy["atr_pct_max"].as_f64().unwrap_or(4.0),
            volume_ratio_min: strategy["volume_ratio_min"].as_f64().unwrap_or(0.8),
            min_24h_quote_volume: strategy["min_24h_quote_volume"]
                .as_f64()
                .unwrap_or(3_000_000.0),
            spread_bps_max,
            funding_veto_bps: strategy["funding_veto_bps"].as_f64().unwrap_or(5.0),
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
        // 合并默认组：新增的配置键（如 min_reward_risk_ratio / correlation_clusters）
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
        max_age_ms: f64,
    ) -> Result<(Vec<String>, Vec<crate::manage::ManagedPosition>), String> {
        let model_state: Option<ModelSignalState> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                rusqlite::params![format!("model_signals.{mode}")],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let rows = {
            let mut stmt = tx
                .prepare(
"SELECT id,symbol,side,qty,entry_price,sl_price,tp_price,peak_price,COALESCE(trough_price,0),\
                     initial_sl_price,signal_score,partial_taken_at,opened_at,COALESCE(leverage,1) \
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
                    ))
                })
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let mut symbols = Vec::new();
        let mut positions = Vec::new();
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

            symbols.push(symbol);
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
        Ok((symbols, positions))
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
            // 查询失败只影响归因，不能阻塞平仓，按标记价回退 venue_sync。
            let start_ms = opened_at.saturating_mul(1000).saturating_sub(60_000);
            let mut attributed = None;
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
                    tracing::warn!(%symbol, %error, "交易所成交查询失败，按标记价回退 venue_sync");
                }
            }
            let (reason, exit_price, evidence) = match attributed {
                Some(exit) => (exit.reason, exit.exit_price, Some(exit.evidence)),
                None => ("venue_sync".to_string(), mark, None),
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
        let risk = crate::risk::RiskInput {
            equity: snapshot.account.equity,
            day_start_equity: if state("day_anchor")?.as_deref() == Some(today.as_str()) {
                equity_state("day_start_equity")?
            } else {
                0.0
            },
            peak_equity: equity_state("equity_peak")?,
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
        let max_age_ms = interval_ms as f64
            * strategy["data_stale_mult"]
                .as_f64()
                .unwrap_or(2.0)
                .clamp(1.0, 20.0);
        let max_gaps = strategy["max_data_gaps"].as_u64().unwrap_or(1).min(20) as usize;

        let concurrency = Self::scan_concurrency_of(&engine);
        // 扫描排序直接使用本轮 NQ-QXQY 模型输出；模型不可用时 strength=0。
        let model_state: Option<ModelSignalState> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                rusqlite::params![format!("model_signals.{mode}")],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let model_signals = model_state.as_ref().filter(|state| state.available);
        let candidates: Vec<_> = Self::map_bounded(&snapshot.markets, concurrency, |market| {
            let metric = &metrics[market.symbol.as_str()];
            let recent = &market.candles[market.candles.len() - 20..];
            let fresh = recent.last().is_some_and(|candle| {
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
        let (symbols, positions) = Self::managed_positions(tx, mode, snapshot, now_ms, max_age_ms)?;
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
        let risk_halt =
            engine_enabled && (sl_guard_active || (risk_gate.risk_halt && !risk_gate.ok));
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
            rejected_rows,
            risk_halt,
        ))
    }

    fn collect_entries(
        tx: &rusqlite::Transaction<'_>,
        mode: &str,
        _engine: &Value,

        snapshot: &crate::providers::TradingSnapshot,
        metrics: &std::collections::BTreeMap<&str, crate::providers::CandleMetrics>,
        scanned: &[String],
        candles_4h: &std::collections::HashMap<String, Vec<crate::providers::CandleSnapshot>>,
        funding_percentiles: &std::collections::HashMap<String, f64>,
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
        let gates = crate::scan::ScanGates {
            atr_pct_min: strategy["atr_pct_min"].as_f64().unwrap_or(0.05),
            atr_pct_max: strategy["atr_pct_max"].as_f64().unwrap_or(4.0),
            volume_ratio_min: strategy["volume_ratio_min"].as_f64().unwrap_or(0.8),
            min_24h_quote_volume: strategy["min_24h_quote_volume"]
                .as_f64()
                .unwrap_or(3_000_000.0),
            spread_bps_max: strategy["max_spread_bps"].as_f64().unwrap_or(8.0),
            funding_veto_bps: strategy["funding_veto_bps"].as_f64().unwrap_or(5.0),
        };
        let model_state: Option<ModelSignalState> = tx
            .query_row(
                "SELECT value FROM engine_state WHERE key=?1",
                rusqlite::params![format!("model_signals.{mode}")],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str(&raw).ok());
        // 开仓语境门禁依赖交易池备注识别 TradFi；备注由换池扫描定期回填。
        // 老库/精简测试库可能没有 trading_symbols，此时按“无 TradFi 标记”放行。
        let tradfi_notes = Self::load_tradfi_notes(tx).unwrap_or_default();
        let regime = current_regime(tx, mode)?;
        let filters = crate::live::load_filters(tx, scanned);
        // 截面/趋势因子需要的全池上下文：24h 收益、排名、ATR 排名与 BTC 同期收益。
        let context_interval_ms = Self::timeframe_ms(&strategy).unwrap_or(3_600_000).max(1);
        let context_lookback = ((24 * 3600 * 1000) / context_interval_ms).max(2) as usize;
        let returns_24h: std::collections::BTreeMap<String, f64> = snapshot
            .markets
            .iter()
            .filter_map(|market| {
                if market.candles.len() <= context_lookback {
                    return None;
                }
                let last = market.candles.last()?.close;
                let base = market.candles[market.candles.len() - 1 - context_lookback].close;
                (base > 0.0).then_some((market.symbol.clone(), (last / base - 1.0) * 100.0))
            })
            .collect();
        let cross_ranks = crate::signal_model::features::cross_section_rank(&returns_24h);
        let cross_zscores = crate::signal_model::features::cross_section_zscore(&returns_24h);
        let btc_return_24h = returns_24h.get("BTCUSDT").copied();
        let breadth_pct = if returns_24h.is_empty() {
            None
        } else {
            let btc = btc_return_24h.unwrap_or(0.0);
            let winners = returns_24h.values().filter(|value| **value > btc).count();
            Some(winners as f64 / returns_24h.len() as f64)
        };
        let market_regime = match (btc_return_24h, breadth_pct) {
            (Some(btc), Some(breadth)) if btc > 2.0 && breadth > 0.6 => {
                crate::entry_strategies::MarketRegime::RiskOn
            }
            (Some(btc), Some(breadth)) if btc < -2.0 && breadth < 0.4 => {
                crate::entry_strategies::MarketRegime::RiskOff
            }
            _ => crate::entry_strategies::MarketRegime::Neutral,
        };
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
        let btc_returns = return_series.get("BTCUSDT");
        let now_ms = crate::now_millis();
        let fear_greed = crate::market_context::fear_greed(now_ms).map(|value| value.value);
        let liquidation_ready = crate::market_context::liquidation_ready();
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
            let prior = &market.candles[market.candles.len().saturating_sub(lookback)..];
            let (range_low, range_high, prior_trend_pct) = if prior.is_empty() {
                (0.0, 0.0, 0.0)
            } else {
                let low = prior
                    .iter()
                    .map(|candle| candle.low)
                    .filter(|value| value.is_finite())
                    .fold(f64::MAX, f64::min);
                let high = prior
                    .iter()
                    .map(|candle| candle.high)
                    .filter(|value| value.is_finite())
                    .fold(f64::MIN, f64::max);
                let base = prior[0].close;
                (
                    low,
                    high,
                    if base > 0.0 {
                        (price / base - 1.0) * 100.0
                    } else {
                        0.0
                    },
                )
            };
            let range_pos = if range_high > range_low && range_low.is_finite() {
                ((price - range_low) / (range_high - range_low)).clamp(0.0, 1.0)
            } else {
                0.5
            };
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
            let news = crate::news::event_signal(
                tx,
                symbol,
                news_cfg.i64_of("window_min", 120),
                news_cfg.i64_of("min_importance", 2),
            )
            .map(|(side, score, title, importance, count)| {
                crate::entry_strategies::NewsInput {
                    side: if side == "long" { "long" } else { "short" },
                    score,
                    title,
                    importance,
                    count,
                }
            });
            let flow = crate::entry_strategies::FlowInput {
                imbalance: crate::book_stream::imbalance(symbol),
                taker_delta: crate::book_stream::taker_delta(symbol),
                cvd_usd: crate::book_stream::cvd_usd(symbol),
                vpin: crate::book_stream::vpin(symbol),
                footprint: crate::book_stream::footprint(symbol, 5),
            };
            let model_view = model_signal
                .filter(|signal| signal.action.is_directional())
                .map(|signal| crate::entry_strategies::ModelSignalInput {
                    side: signal.action.as_str(),
                    score: signal.score,
                });
            let external = crate::market_context::symbol_snapshot(symbol, now_ms);
            let liquidation = crate::market_context::liquidation_stats(symbol, now_ms);
            let (cluster_above, cluster_below) =
                crate::market_context::liquidation_clusters(symbol, now_ms, price);
            let btc_correlation = btc_returns.and_then(|benchmark| {
                return_series
                    .get(symbol)
                    .and_then(|series| crate::market_context::pearson(series, benchmark))
            });
            let context = crate::entry_strategies::MarketContextInput {
                fear_greed,
                global_long_short_ratio: external.global_long_short_ratio,
                taker_buy_sell_ratio: external.taker_buy_sell_ratio,
                taker_buy_sell_ratio_fast: external.taker_buy_sell_ratio_fast,
                basis_pct: external.basis_pct,
                liquidation_ready,
                liquidation: (liquidation.count_15m > 0).then_some(
                    crate::entry_strategies::LiquidationInput {
                        long_usd_5m: liquidation.long_usd_5m,
                        short_usd_5m: liquidation.short_usd_5m,
                        long_usd_15m: liquidation.long_usd_15m,
                        short_usd_15m: liquidation.short_usd_15m,
                        count_15m: liquidation.count_15m,
                        last_ts_ms: liquidation.last_ts_ms,
                    },
                ),
                liquidation_cluster: crate::entry_strategies::LiquidationClusterInput {
                    above_pct: cluster_above.map(|cluster| cluster.distance_pct),
                    below_pct: cluster_below.map(|cluster| cluster.distance_pct),
                    above_usd: cluster_above.map(|cluster| cluster.usd),
                    below_usd: cluster_below.map(|cluster| cluster.usd),
                },
                bid_wall: crate::entry_strategies::WallInput {
                    usd: external.bid_wall_usd,
                    distance_pct: external.bid_wall_distance_pct,
                    ratio: external.bid_wall_ratio,
                },
                ask_wall: crate::entry_strategies::WallInput {
                    usd: external.ask_wall_usd,
                    distance_pct: external.ask_wall_distance_pct,
                    ratio: external.ask_wall_ratio,
                },
                macro_context: crate::entry_strategies::MacroInput {
                    stablecoin_change_7d_pct: macro_context.stablecoin_change_7d_pct,
                    btc_mvrv: macro_context.btc_mvrv,
                    dxy_change_5d_pct: macro_context.dxy_change_5d_pct,
                    us10y_change_bp: macro_context.us10y_change_bp,
                    vix: macro_context.vix,
                },
                average_correlation,
                btc_correlation,
            };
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
                universe_size: snapshot.markets.len(),
                vol_rank: atr_ranks.get(symbol.as_str()).copied(),
                funding_rate: Some(market.funding_rate),
                funding_percentile: funding_percentiles.get(symbol).copied(),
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
            };
            let signals = crate::entry_strategies::evaluate(&strategy_input, &ensemble);
            let candidates = crate::entry_strategies::dedup_by_family(&signals);
            let Some(mut winner) = crate::entry_strategies::best(&candidates).cloned() else {
                // 保留模型 flat 的既有审计口径，同时标注多策略已评估。
                let (reason, available) = match model_state.as_ref() {
                    Some(state) if state.available => {
                        ("模型无信号，按 fail-closed 不开仓".to_string(), true)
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
            // 高位 100% 反手（v1.1）：区间上沿附近把方向反转为相反方向，
            // 止损/止盈围绕标记价镜像，评分符号翻转；shadow 只记录不改单。
            let (entry_reverse, reversed) =
                apply_high_position_reverse(&mut signal, &strategy, range_pos, guard_pct, price);
            // 旧 guard 只对未反手信号生效，避免反手后再叠加一次风险调整。
            let guard_capped =
                !reversed && guard_enabled && signal.side == "long" && range_pos >= guard_pct;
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
            // 自动逆势空单否决：不依赖固定阈值，用模型趋势因子 + 24h 趋势，
            // 并用 ATR 给 24h 趋势一个随波动变化的死区，避免零轴噪声误杀。
            let model_trend = model_signal
                .and_then(|signal| {
                    signal
                        .factor_scores
                        .iter()
                        .find(|(name, _)| name == "trend")
                        .map(|(_, score)| *score)
                })
                .unwrap_or(0.0);
            let trend_buffer_pct = (metric.atr_pct * 0.25).clamp(0.2, 1.5);
            if signal.side == "short" && model_trend >= 0.10 && prior_trend_pct >= trend_buffer_pct
            {
                let reason = format!(
                    "空单逆势：模型趋势因子 {model_trend:+.2}，24h 趋势 {prior_trend_pct:+.1}% ≥ {trend_buffer_pct:.1}%"
                );
                let row = crate::signal_audit::AuditSignal::new(symbol)
                    .with_direction("short")
                    .with_score(signal.preview_score.unwrap_or(0.0))
                    .with_stage("evaluate")
                    .with_features(serde_json::json!({
                        "mark_price": price,
                        "atr_pct": metric.atr_pct,
                        "vol_ratio": metric.vol_ratio,
                        "trend_consistency": trend_consistency,
                        "chase_distance_pct": chase_distance_pct,
                        "model_trend_factor": model_trend,
                        "prior_24h_trend_pct": prior_trend_pct,
                        "trend_buffer_pct": trend_buffer_pct,
                    }))
                    .with_decision("rejected")
                    .with_reject_reason(&reason);
                if let Err(error) = crate::signal_audit::record(tx, mode, crate::now(), &[row]) {
                    tracing::warn!(%error, "空单逆势审计写入失败，不影响本轮周期");
                }
                continue;
            }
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
                        }
                        features_text = value.to_string();
                    }
                }
            }
            // 高位反手审计：signal 审计与持仓 features 都能看到原始/最终方向。
            if let Ok(mut value) = serde_json::from_str::<Value>(&features_text) {
                if let Some(object) = value.as_object_mut() {
                    object.insert("entry_reverse".into(), entry_reverse.clone());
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
                    "entry_reverse": entry_reverse,
                    "entry_guard": {
                        "enabled": guard_enabled,
                        "capped": guard_capped,
                        "max_leverage": guard_max_leverage,
                    },
                }),
                score: signal.score,
                mark_price: price,
                filter: *filter,
                scale: signal.scale,
                features_text,

                client_id: entry.client_id,
                decision_id: entry.decision_id,

                gate_hits: Value::Null,
                ai_side: String::new(),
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
        risk_gate: Option<&crate::ai_role_gate::AiRiskGate>,
        execution_gate: Option<&crate::ai_role_gate::AiExecutionGate>,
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
            // 保证金 = 量化中枢 × ATR 波动缩放 × 时段保证金系数；AI 的 scale 只作用于下单数量。
            let margin_minutes = {
                let offset = engine["timezone_offset"]
                    .as_i64()
                    .unwrap_or(8)
                    .clamp(-12, 14);
                (now + offset * 3600).rem_euclid(86_400) / 60
            };
            let margin_window_mult = crate::risk::margin_window_multiplier(
                engine["margin_windows"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                margin_minutes,
            );
            let raw_margin_pct =
                (draft.margin_pct * draft.scale.clamp(0.25, 2.0) * margin_window_mult)
                    .clamp(0.0, 100.0);
            // 单笔止损风险上限：margin% × leverage × stop%，避免高波动/高杠杆下单笔
            // 就吃掉过大比例权益；与 max_positions 配合把总风险压在日亏上限内。
            let stop_pct = if draft.mark_price > 0.0 {
                (draft.mark_price - stop_price).abs() / draft.mark_price * 100.0
            } else {
                0.0
            };
            let margin_pct = crate::risk::cap_margin_pct_by_risk(
                raw_margin_pct,
                leverage,
                stop_pct,
                cfg["max_trade_risk_pct"].as_f64().unwrap_or(8.0),
            );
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
            let (base_qty, _) = crate::risk::estimate_qty(
                snapshot.account.equity,
                draft.mark_price,
                leverage,
                &crate::risk::SizeParams {
                    margin_pct,
                    min_notional_buffer: cfg["min_notional_buffer"].as_f64().unwrap_or(1.05),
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
            if let Some(gate) = risk_gate {
                let request = nanoquant_model_sdk::RiskRequest {
                    symbol: draft.symbol.clone(),
                    side: final_side.clone(),
                    qty,
                    price: draft.mark_price,
                    notional: qty * draft.mark_price,
                    leverage,
                    margin_pct,
                    equity: snapshot.account.equity,
                    available,
                    stop_price,
                    take_profit,
                    score: draft.score,
                    regime: draft.regime.clone(),
                    strategy_type: draft.strategy_type.clone(),
                };
                match gate.review(&request) {
                    Ok(reply)
                        if matches!(
                            reply.action.as_str(),
                            "reject" | "deny" | "veto" | "block"
                        ) =>
                    {
                        audit.push(draft.audit_row(
                            "rejected",
                            draft.quant_side.as_deref().unwrap_or(final_side.as_str()),
                            &reply.reason,
                            &reviewed.action,
                            &reviewed.reason,
                            Some(&crate::review::AiMeta::from(&reviewed)),
                        ));
                        continue;
                    }
                    Ok(reply) => {
                        if let Some(scale) = reply.scale {
                            qty = draft.filter.floor_qty(qty * scale.clamp(0.0, 1.0));
                        }
                    }
                    Err(error) => {
                        let _ = tx.execute(
                            "INSERT INTO engine_events(ts,level,category,message,payload) \
                             VALUES(?1,'warn','risk','风险判断模型失败，回退内置风控',?2)",
                            rusqlite::params![
                                now,
                                serde_json::json!({"symbol": draft.symbol, "error": error, "model": gate.version()})
                                    .to_string()
                            ],
                        );
                    }
                }
            }
            let target_margin = snapshot.account.equity * margin_pct / 100.0;
            // 先走持仓/冷却/敞口门禁：同标的已有仓位时，直接给出「已有持仓」，
            // 不能被后面的「仓位过小」抢先，导致审计原因看起来像仓位计算错误。
            let blocked = if qty <= 0.0 {
                Some("可用余额或风险预算不足，下单量为 0".to_string())
            } else if let Some(reason) = Self::entry_allowed(
                tx,
                mode,
                engine,
                &cfg,
                snapshot,
                &draft.symbol,
                &final_side,
                qty * draft.mark_price,
                now,
            )? {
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
                let row = draft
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
                let resolved = if let Some(gate) = execution_gate {
                    let quote = crate::book_stream::quote(&draft.symbol);
                    let (bid_qty, ask_qty) = quote
                        .map(|book| (book.bid_qty, book.ask_qty))
                        .unwrap_or((0.0, 0.0));
                    let spread_bps = book.map(|market| market.spread_bps).unwrap_or(0.0);
                    let atr_pct = features_value
                        .get("atr_pct")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let request = nanoquant_model_sdk::ExecutionRequest {
                        symbol: draft.symbol.clone(),
                        side: side.to_string(),
                        qty,
                        price: draft.mark_price,
                        notional: qty * draft.mark_price,
                        bid,
                        ask,
                        bid_qty,
                        ask_qty,
                        spread_bps,
                        atr_pct,
                        equity: snapshot.account.equity,
                        default_kind: match entry_order_type {
                            LiveOrderType::Market => "market",
                            LiveOrderType::LimitPostOnly => "limit",
                        }
                        .into(),
                        max_wait_ms: rl_cfg.max_wait_ms,
                    };
                    match gate.decide(&request) {
                        Ok(reply) => {
                            let note = Some(reply.reason.clone());
                            match reply.action.as_str() {
                                "market" | "default" => crate::rl_exec::ResolvedExecution {
                                    kind: default_kind,
                                    price: None,
                                    action_key: "model:market".into(),
                                    degraded: false,
                                    note,
                                    parts: 1,
                                },
                                "limit" | "post_only" | "maker" => {
                                    let model_price = reply.price;
                                    let price = Self::validated_model_limit_price(
                                        side,
                                        draft.mark_price,
                                        model_price,
                                        draft.filter.price_tick,
                                    );
                                    if model_price.is_some() && price.is_none() {
                                        let _ = tx.execute(
                                            "INSERT INTO engine_events(ts,level,category,message,payload) \
                                             VALUES(?1,'warn','execution','执行优化模型限价不合理，已回退盘口价',?2)",
                                            rusqlite::params![
                                                now,
                                                serde_json::json!({
                                                    "symbol": draft.symbol,
                                                    "side": side,
                                                    "model_price": model_price,
                                                    "mark_price": draft.mark_price,
                                                })
                                                .to_string()
                                            ],
                                        );
                                    }
                                    crate::rl_exec::ResolvedExecution {
                                        kind: crate::rl_exec::OrderKind::Limit,
                                        price: price.or(Some(configured_limit)),
                                        action_key: "model:limit".into(),
                                        degraded: false,
                                        note,
                                        parts: 1,
                                    }
                                }
                                "wait" => crate::rl_exec::ResolvedExecution {
                                    kind: crate::rl_exec::OrderKind::Wait,
                                    price: None,
                                    action_key: "model:wait".into(),
                                    degraded: false,
                                    note,
                                    parts: 1,
                                },
                                "split" => {
                                    let parts = reply.parts.unwrap_or(2).clamp(2, 3);
                                    crate::rl_exec::ResolvedExecution {
                                        kind: default_kind,
                                        price: if matches!(
                                            default_kind,
                                            crate::rl_exec::OrderKind::Limit
                                        ) {
                                            Some(configured_limit)
                                        } else {
                                            None
                                        },
                                        action_key: format!("model:split:{parts}"),
                                        degraded: false,
                                        note,
                                        parts,
                                    }
                                }
                                _ => crate::rl_exec::resolve_execution(
                                    rl_cfg.enabled,
                                    default_kind,
                                    Some(configured_limit),
                                    action,
                                    side,
                                    rl_cfg.max_wait_ms,
                                ),
                            }
                        }
                        Err(error) => {
                            let _ = tx.execute(
                                "INSERT INTO engine_events(ts,level,category,message,payload) \
                                 VALUES(?1,'warn','execution','执行优化模型失败，回退内置执行',?2)",
                                rusqlite::params![
                                    now,
                                    serde_json::json!({
                                        "symbol": draft.symbol,
                                        "error": error,
                                        "model": gate.version(),
                                    })
                                    .to_string()
                                ],
                            );
                            crate::rl_exec::resolve_execution(
                                rl_cfg.enabled,
                                default_kind,
                                Some(configured_limit),
                                action,
                                side,
                                rl_cfg.max_wait_ms,
                            )
                        }
                    }
                } else {
                    crate::rl_exec::resolve_execution(
                        rl_cfg.enabled,
                        default_kind,
                        Some(configured_limit),
                        action,
                        side,
                        rl_cfg.max_wait_ms,
                    )
                };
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
        engine: &Value,
        cfg: &Value,
        snapshot: &crate::providers::TradingSnapshot,
        symbol: &str,
        side: &str,
        notional: f64,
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
        let category = |symbol: &str| {
            if symbol.contains("BTC") {
                0
            } else if symbol.contains("ETH") {
                1
            } else if [
                "SOL", "BNB", "XRP", "ADA", "DOGE", "LTC", "AVAX", "LINK", "DOT", "TRX", "TON",
                "SUI", "MATIC", "POL",
            ]
            .iter()
            .any(|base| symbol.contains(base))
            {
                2
            } else {
                3
            }
        };
        let mut stmt = tx.prepare("SELECT symbol,side,qty,COALESCE(NULLIF(mark_price,0),entry_price) FROM positions WHERE mode=?1 AND status='open'").map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([mode], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let (mut count, mut same, mut correlated, mut same_notional) = (0, 0, 0, notional);
        let (mut total, mut group) = (notional, notional);
        let clusters = correlation_clusters(&cfg);
        for row in rows {
            let (held, direction, qty, fallback) = row.map_err(|e| e.to_string())?;
            if held == symbol {
                return Ok(Some(format!("{symbol} 已有持仓")));
            }
            // 同一标的的杠杆/反向 ETF 不能同时持有两条腿：方向看似对冲，
            // 但两条腿各自带止损，一次插针会把两边同时扫掉（SOXL/SOXS 双杀）。
            if same_equity_cluster(&held, symbol, &clusters) {
                return Ok(Some(format!(
                    "{held} 与 {symbol} 属于同一标的的杠杆/反向组合，禁止同时持有"
                )));
            }
            let price = snapshot
                .markets
                .iter()
                .find(|m| m.symbol == held)
                .map_or(fallback, |m| m.mark_price);
            let value = qty * price;
            if !value.is_finite() || value <= 0.0 {
                return Ok(Some(format!("{held} 仓位价值异常")));
            }
            count += 1;
            total += value;
            if direction == side {
                same += 1;
                same_notional += value;
                if correlated_symbols(&held, symbol) {
                    correlated += 1;
                }
            }
            if category(&held) == category(symbol) {
                group += value;
            }
        }
        let side_cap = cfg["max_same_direction"].as_i64().unwrap_or(0);
        let correlation_cap = cfg["correlation_limit"].as_i64().unwrap_or(2);
        let category_cap = cfg["category_exposure_limit_pct"].as_f64().unwrap_or(500.0);
        let max_positions = engine["max_positions"].as_i64().unwrap_or(2);
        let equity = snapshot.account.equity;
        if !equity.is_finite() || equity <= 0.0 {
            return Ok(Some("账户权益为 0，无法开仓".to_string()));
        }
        if count >= max_positions {
            return Ok(Some(format!("持仓数 {count} 已达上限 {max_positions}")));
        }
        if side_cap > 0 && same >= side_cap {
            return Ok(Some(format!("同向持仓 {same} 达到上限 {side_cap}")));
        }
        if correlation_cap > 0 && correlated >= correlation_cap {
            return Ok(Some(format!(
                "高相关同向持仓 {correlated} 达到上限 {correlation_cap}"
            )));
        }
        let exposure_pct = total / equity * 100.0;
        let max_exposure_pct = cfg["max_exposure_pct"].as_f64().unwrap_or(2000.0);
        if exposure_pct > max_exposure_pct {
            return Ok(Some(format!(
                "总敞口 {exposure_pct:.1}% 超过上限 {max_exposure_pct:.1}%"
            )));
        }
        let direction_pct = same_notional / equity * 100.0;
        let direction_cap = cfg["direction_exposure_limit_pct"]
            .as_f64()
            .unwrap_or(200.0);
        if direction_cap > 0.0 && direction_pct > direction_cap {
            return Ok(Some(format!(
                "同向敞口 {direction_pct:.1}% 超过上限 {direction_cap:.1}%"
            )));
        }
        let group_pct = group / equity * 100.0;
        if category_cap > 0.0 && group_pct > category_cap {
            return Ok(Some(format!(
                "同类敞口 {group_pct:.1}% 超过上限 {category_cap:.1}%"
            )));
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
        let rows: Vec<(String, String, f64, f64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT symbol,side,qty,mark_price FROM positions \
                     WHERE mode=?1 AND status='open' AND qty>0 ORDER BY id",
                )
                .map_err(|error| error.to_string())?;
            let mapped = stmt
                .query_map([mode], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, f64>(2)?,
                        row.get::<_, f64>(3)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        for (symbol, side, qty, mark_price) in rows {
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
                &cycle_id, &symbol, &side, qty, mark, &action,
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
        for ((symbol, position), action) in symbols
            .iter()
            .zip(positions.iter())
            .zip(report.manage.iter())
        {
            let id: i64 = tx
                .query_row(
                    "SELECT id FROM positions WHERE symbol=?1 AND side=?2 AND mode=?3 AND status='open' ORDER BY id LIMIT 1",
                    (symbol, &position.side, mode),
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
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

    pub(crate) fn exchange_credentials(&self, mode: &str) -> Result<(String, String), String> {
        let data = self
            .db
            .setting("data")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
        let key =
            std::str::from_utf8(&self.master_key).map_err(|_| "主密钥格式无效".to_string())?;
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
        let until = self
            .db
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

    pub(crate) fn save_ban_gate(&self, gate: &crate::submit::BanGate) {
        if let Ok(conn) = self.db.conn.lock() {
            let _ = upsert_state(&conn, "execution_ban_until", &gate.until_ms().to_string());
        }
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
        if matches!(plan.purpose.as_str(), "entry") {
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
                let entry: EntryTerms = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                let features_key = format!("entry_features.{client_order_id}");
                let features: Option<String> = tx
                    .query_row(
                        "SELECT value FROM engine_state WHERE key=?1",
                        [&features_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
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
            let t_total = Instant::now();
            let t_plan = Instant::now();
            // 限频或 RTT 超阈值只暂停开仓，平仓照常走完。
            if matches!(plan.purpose.as_str(), "entry") && self.entry_pause_active() {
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
            if matches!(plan.purpose.as_str(), "entry") && self.isolated_only() {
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
            if matches!(plan.purpose.as_str(), "entry")
                && max_order_rtt > 0
                && latency_ms > max_order_rtt
            {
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
            let plan = LivePlan {
                symbol: symbol.clone(),
                position_side: if (side == "BUY") == (purpose == "entry") {
                    "long"
                } else {
                    "short"
                }
                .to_string(),
                side,
                qty: 0.0,
                purpose,
                mark_price: 0.0,
                order_type: LiveOrderType::from_setting(Some(&order_type)),
                price: None,
                entry: None,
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

    async fn ensure_protection(
        &self,
        creds: &LiveCreds,
        gateway: &dyn crate::live::Gateway,
        dual_side: bool,
    ) -> Result<Vec<String>, String> {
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
        let model_state = self.model_signals(mode, &snapshot, provider).await;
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
        let model_params_json =
            serde_json::from_str::<nanoquant_model_sdk::ModelManifest>(&version.manifest_json)
                .ok()
                .filter(|manifest| !manifest.parameters.is_empty())
                .and_then(|manifest| serde_json::to_string(&manifest.parameters).ok());
        let binary = PathBuf::from(&version.binary_path);
        if !binary.is_file() {
            return model_unavailable(format!("模型二进制不存在: {}", binary.display()));
        }
        let strategy = self
            .db
            .setting("strategy")
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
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
        // 4h K 线同时缓存给多策略使用；拉取失败时策略自动退回 1h 代理。
        let candles_4h = Self::fetch_candles(provider, &symbols, "4h", 200).await;
        if let Ok(mut cache) = self.candles_4h_cache.lock() {
            *cache = candles_4h.clone();
        }
        // 策略周期是唯一主周期；模型只用主周期做指标。
        let candles_1d = std::collections::HashMap::new();
        let extras = self
            .load_universe_extras(mode, provider, &snapshot.markets)
            .await;
        let as_of = crate::now_millis();
        let build = match crate::signal_model::adapter::build_frame(
            as_of,
            "live",
            &snapshot.markets,
            &timeframe,
            &candles_primary,
            &candles_4h,
            &candles_1d,
            "unknown",
            &extras,
        ) {
            Ok(build) => build,
            Err(error) => return model_unavailable(format!("特征帧构建失败: {error}")),
        };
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
        let restart = guard.as_ref().map_or(true, |client| {
            client.version() != full_version || client.params_json() != model_params_json.as_deref()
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
            let mut cache = self.funding_percentile_cache.lock().ok();
            for market in markets {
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
                if let Some(percentile) =
                    funding_percentile_from_history(&conn, &market.symbol, market.funding_rate)
                {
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
        // REST 兜底每轮最多补 10 个，失败不阻塞本轮模型评估。
        for symbol in pending.into_iter().take(10) {
            match provider.funding_percentile(&symbol, 100).await {
                Ok(percentile) if percentile.is_finite() => {
                    extras.funding_percentile.insert(symbol.clone(), percentile);
                    if let Ok(mut cache) = self.funding_percentile_cache.lock() {
                        cache.insert(symbol, (crate::now(), percentile));
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::debug!(%symbol, ?error, "资金费分位 REST 兜底失败"),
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
        upsert_state(&conn, &format!("model_signals.{mode}"), &payload)
    }

    /// 连续 3 次失败自动回滚到上一版本；没有上一版本时只记录事件。
    fn record_model_failure(
        &self,
        mode: &str,
        failures: u32,
        error: &nanoquant_model_sdk::ModelError,
    ) {
        tracing::warn!(%error, failures, "模型请求失败");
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
            Ok(activation) => (
                "error",
                "模型连续失败已自动回滚",
                json!({
                    "mode": mode,
                    "from_version_id": activation.retired_version_id,
                    "to_version_id": activation.version_id,
                    "error": error.to_string(),
                }),
            ),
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
            let equity = conn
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
        let strategy = self
            .db
            .setting("strategy")
            .map_err(|error| error.to_string())?
            .unwrap_or(Value::Null);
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
    ) -> Result<(), String> {
        use std::collections::BTreeSet;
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

/// 只读记录每个标的与整体市场的 regime，键按交易环境隔离（`symbol_regime.{mode}` / `market_regime.{mode}`）。
/// 当前资金费率在最近样本中的分位 `[0,1]`；样本不足 30 期视为无法判定。
fn funding_percentile_of(rates: &[f64], current: f64) -> Option<f64> {
    if !current.is_finite() {
        return None;
    }
    let valid: Vec<f64> = rates
        .iter()
        .copied()
        .filter(|rate| rate.is_finite())
        .collect();
    if valid.len() < 30 {
        return None;
    }
    let below = valid.iter().filter(|rate| **rate <= current).count();
    Some(below as f64 / valid.len() as f64)
}

/// 从本地 `funding_history` 读取最近 100 期并计算当前费率分位；表缺失或不足时返回 None。
fn funding_percentile_from_history(
    conn: &rusqlite::Connection,
    symbol: &str,
    current: f64,
) -> Option<f64> {
    let mut stmt = conn
        .prepare("SELECT rate FROM funding_history WHERE symbol=?1 ORDER BY ts DESC LIMIT 100")
        .ok()?;
    let rates: Vec<f64> = stmt
        .query_map([symbol], |row| row.get::<_, f64>(0))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    let current = if current.is_finite() {
        current
    } else {
        *rates.first()?
    };
    funding_percentile_of(&rates, current)
}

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
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED =
            unsafe { std::mem::zeroed() };
        let result = unsafe {
            LockFileEx(
                file.as_raw_handle() as _,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

pub(crate) fn stop_channel() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

/// 同向持仓的相关性判定：三大主流视为同一风险簇，
/// 其余标的按去掉 USDT 后的基础资产归组。
fn correlated_symbols(a: &str, b: &str) -> bool {
    fn major(s: &str) -> bool {
        s.starts_with("BTC") || s.starts_with("ETH") || s.starts_with("SOL")
    }
    if major(a) && major(b) {
        return true;
    }
    let base = |s: &str| s.strip_suffix("USDT").unwrap_or(s).to_string();
    let (a, b) = (base(a), base(b));
    !a.is_empty() && a == b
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

/// 同一标的的杠杆/反向组合名单来自 risk.correlation_clusters 配置，
/// 代码只负责匹配，不再内置任何标的。
fn correlation_clusters(cfg: &Value) -> Vec<Vec<String>> {
    cfg["correlation_clusters"]
        .as_array()
        .map(|clusters| {
            clusters
                .iter()
                .filter_map(|cluster| {
                    let symbols: Vec<String> = cluster
                        .as_array()?
                        .iter()
                        .filter_map(|symbol| {
                            symbol.as_str().map(|text| {
                                let text = text.trim().to_ascii_uppercase();
                                text.strip_suffix("USDT").unwrap_or(&text).to_string()
                            })
                        })
                        .collect();
                    (!symbols.is_empty()).then_some(symbols)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 同一标的的杠杆/反向 ETF 组合。两条腿同时在场等于把两笔仓位绑在同一个
/// 价格上：方向看似对冲，但各自带止损，一次插针会同时扫掉两边。
fn same_equity_cluster(a: &str, b: &str, clusters: &[Vec<String>]) -> bool {
    fn base(symbol: &str) -> &str {
        symbol.strip_suffix("USDT").unwrap_or(symbol)
    }
    let (a, b) = (base(a), base(b));
    if a == b {
        return true;
    }
    clusters.iter().any(|cluster| {
        cluster.iter().any(|symbol| symbol == a) && cluster.iter().any(|symbol| symbol == b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn model_limit_price_rejects_crossing_or_far_prices() {
        // 买单限价必须低于标记价且偏离不超过 1%；卖单相反。
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, Some(99.5), 0.0),
            Some(99.5)
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, Some(101.0), 0.0),
            None
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, Some(98.0), 0.0),
            None
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("SELL", 100.0, Some(100.5), 0.0),
            Some(100.5)
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("SELL", 100.0, Some(99.5), 0.0),
            None
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("SELL", 100.0, Some(102.0), 0.0),
            None
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, Some(f64::NAN), 0.0),
            None
        );
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, None, 0.0),
            None
        );
        // tick 归整后仍须满足方向与容差。
        assert_eq!(
            EngineRuntime::validated_model_limit_price("BUY", 100.0, Some(99.55), 0.1),
            Some(99.5)
        );
    }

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

        let changed =
            crate::fast_risk::apply_position_mark(&conn, id, 105.0, 100.0, 2.0, 1.0).unwrap();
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
        let (_symbols, positions) =
            EngineRuntime::managed_positions(&tx, "demo", &snapshot, now_ms, 1.0).unwrap();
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
        let serial =
            EngineRuntime::map_bounded(&candidates, 1, |candidate| candidate.symbol.clone());
        let parallel =
            EngineRuntime::map_bounded(&candidates, 4, |candidate| candidate.symbol.clone());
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
    fn max_spread_bps_setting_rejects_a_wide_book() {
        let gates = EngineRuntime::scan_gates_of(&serde_json::json!({"max_spread_bps": 2.0}));
        assert_eq!(
            gates.spread_bps_max, 2.0,
            "界面字段 max_spread_bps 必须生效"
        );
        let candidate = crate::scan::Candidate {
            symbol: "BTCUSDT".into(),
            data_ok: true,
            atr_pct: gates.atr_pct_min + 0.1,
            vol_ratio: gates.volume_ratio_min + 0.1,
            quote_volume: gates.min_24h_quote_volume + 1.0,
            spread_bps: 3.0,
            funding_rate: 0.0,
            strength: 0.5,
            preview_side: None,
        };
        assert!(
            crate::scan::risk_gate(&candidate, &gates).contains("盘口点差过大"),
            "点差 3bp 超过上限 2bp 必须被闸门拒绝"
        );

        let legacy = EngineRuntime::scan_gates_of(&serde_json::json!({"spread_bps_max": 4.0}));
        assert_eq!(
            legacy.spread_bps_max, 8.0,
            "旧键已退役，缺失 max_spread_bps 时按默认值"
        );
        let fallback = EngineRuntime::scan_gates_of(&serde_json::json!({}));
        assert_eq!(fallback.spread_bps_max, 8.0, "缺失时缺省 8bp");
        let both = EngineRuntime::scan_gates_of(
            &serde_json::json!({"max_spread_bps": 2.0, "spread_bps_max": 9.0}),
        );
        assert_eq!(both.spread_bps_max, 2.0, "只认 max_spread_bps");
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
                    side: None,

                    reason: "flat 候选不自动开仓".to_string(),
                    gate_hits: Vec::new(),

                    invalidation_price: None,
                    valid_bars: None,
                    data_quality: None,
                    rr_target: None,
                    entry_price: None,
                    invalidation_text: None,
                    risk_text: None,
                    scale: None,
                    latency: Default::default(),
                    prompt_profile: None,
                    provider: None,
                    model: None,
                });
            };
            Ok(crate::review::ReviewDecision {
                action: crate::review::ReviewAction::Agree,
                side: None,

                reason: "test approve".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: None,
                valid_bars: None,
                data_quality: None,
                rr_target: None,
                entry_price: self.0,
                invalidation_text: None,
                risk_text: None,
                scale: None,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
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
        runtime.persist_snapshot("demo", &snapshot).unwrap();
        assert_eq!(read_scan()["scan_candidates"], serde_json::json!([]));
        assert!(read_scan()["rejected"]["BTCUSDT"]
            .as_str()
            .unwrap()
            .contains("行情"));
        let audited: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM signals WHERE mode='demo' AND decision='rejected'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(audited > 0, "行情闸门挡下的标的也要进信号审计");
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
                    crate::providers::candle_metrics(
                        &market.candles,
                        crate::ai_analysis::atr_period_of(&serde_json::json!({})),
                    )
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
            .prepare(
                "SELECT symbol, decision, reject_reason, repeats FROM signals WHERE mode='demo'",
            )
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
                // 模型无方向时不得调用 AI、不得开仓，但仍要留 flat 审计。
                "SELECT direction, decision, reject_reason, features, ai_action \
                 FROM signals WHERE mode='demo' AND reject_reason LIKE '%模型无信号%' \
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
        assert!(reason.contains("模型无信号"), "拒绝原因: {reason}");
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
        assert!((qty - 50.0).abs() < 1e-9);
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
            EngineRuntime::plan_fee_rate(
                &plan(LiveOrderType::LimitPostOnly, "entry"),
                0.0005,
                0.0002
            ),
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
        let runtime =
            test_runtime(&db).with_reviewer(Arc::new(TestApproveReviewer(ai_entry_price)));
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
            format!(
                r#"{{"orderId":66,"status":"FILLED","executedQty":"{scaled}","avgPrice":"99.5"}}"#
            )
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
    async fn demo_entry_rejects_active_cooldown_and_projected_category_limit() {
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
        db.lock().execute_batch("UPDATE cooldowns SET until_ts=0; UPDATE app_settings SET value=json_set(value,'$.category_exposure_limit_pct',60) WHERE key='risk'; INSERT INTO positions(symbol,side,qty,entry_price,mark_price,mode,status) VALUES('BTCDOMUSDT','short',20,100,100,'demo','open');").unwrap();
        runtime.persist_snapshot("demo", &snapshot).unwrap();
        assert_eq!(entries(), 0);
        db.lock()
            .execute("UPDATE positions SET symbol='ETHUSDT'", [])
            .unwrap();
        runtime.persist_snapshot("demo", &snapshot).unwrap();
        assert_eq!(entries(), 1);
    }

    struct RejectReviewer;

    impl crate::review::AiReviewer for RejectReviewer {
        fn review(
            &self,
            _proposal: &crate::review::EntryProposal,
        ) -> Result<crate::review::ReviewDecision, String> {
            Ok(crate::review::ReviewDecision {
                action: crate::review::ReviewAction::Reject,
                side: None,

                reason: "test reject".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: Some(97.5),
                valid_bars: Some(6),
                data_quality: Some(0.3),
                rr_target: Some(0.5),
                entry_price: Some(99.8),
                invalidation_text: Some("跌破 97.5 失效".to_string()),
                risk_text: Some("高位放量；资金费率抬升".to_string()),
                scale: None,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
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
                INSERT INTO app_settings VALUES('risk','{"cooldown_minutes":7,"symbol_cooldown_minutes":5}',0);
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
                 VALUES('ai','{\"enabled\":true,\"scale_on_confidence\":false,\"fail_open_scale\":0.5}',0) \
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
                 VALUES('ai','{\"enabled\":false,\"fail_open_scale\":0.5}',0) \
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
                side: None,

                reason: "counted approve".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: None,
                valid_bars: None,
                data_quality: None,
                rr_target: None,
                entry_price: None,
                invalidation_text: None,
                risk_text: None,
                scale: None,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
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
            scale: 1.0,
            features_text: "{}".to_string(),

            client_id: "test-entry".to_string(),
            decision_id: "demo:BTCUSDT:0:long".to_string(),

            gate_hits: serde_json::Value::Null,
            ai_side: String::new(),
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
                side: None,

                reason: "slow approve".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: None,
                valid_bars: None,
                data_quality: None,
                rr_target: None,
                entry_price: None,
                invalidation_text: None,
                risk_text: None,
                scale: None,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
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
                side: None,
                reason: "alternating approve".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: None,
                valid_bars: None,
                data_quality: None,
                rr_target: None,
                entry_price: None,
                invalidation_text: None,
                risk_text: None,
                scale: None,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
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
            review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0),
            "demo:BTCUSDT:long:12:100.0000:95.0000:110.0000",
            "评分按 0.05 粒度分桶并带价格/止损/止盈"
        );
        assert_ne!(
            review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0),
            review_cache_key("demo", "BTCUSDT", "long", 0.6, 101.0, 95.0, 110.0),
            "价格变化后不得复用旧复核结论"
        );
        assert_ne!(
            review_cache_key("demo", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0),
            review_cache_key("live", "BTCUSDT", "long", 0.6, 100.0, 95.0, 110.0),
            "demo 与 live 不得共用缓存结论"
        );
    }

    #[test]
    fn review_event_message_classifies_rejections() {
        assert_eq!(
            EngineRuntime::review_event_message(
                "败率特征门禁拒: 波动不足 atr_pct 0.5（阈值< 1.47）"
            ),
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
                side: None,

                reason: "scale test".to_string(),
                gate_hits: Vec::new(),
                invalidation_price: None,
                valid_bars: None,
                data_quality: None,
                rr_target: None,
                entry_price: None,
                invalidation_text: None,
                risk_text: None,
                scale: self.scale,
                latency: Default::default(),
                prompt_profile: None,
                provider: None,
                model: None,
            })
        }
    }

    async fn entry_with_scales(ai_scale: f64, vol_target_atr_pct: f64) -> (Db, f64, Value) {
        let (db, snapshot) = entry_fixture().await;
        db.lock()
            .execute(
                "INSERT INTO app_settings(key,value,updated_at) \
                 VALUES('ai','{\"enabled\":true,\"scale_on_confidence\":false,\"fail_open_scale\":0.5}',0) \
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
    async fn quant_scale_affects_margin() {
        let (_base_db, base_qty, base_features) = entry_with_scales(1.0, 0.0).await;
        let (_boost_db, boost_qty, boost_features) = entry_with_scales(1.0, 1e9).await;
        assert_eq!(
            base_features["ai_review"]["margin_pct"],
            serde_json::json!(10.0),
            "draft.scale=1 时保证金等于量化中枢"
        );
        assert_eq!(
            boost_features["ai_review"]["margin_pct"],
            serde_json::json!(10.0),
            "ATR 波动缩放已删除，保证金不再随 vol_target 放大"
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
            "保证金来自量化中枢 × ATR 缩放"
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
            r#"            UPDATE app_settings SET value='{"enabled":true,"mode":"demo"}' WHERE key='engine';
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
        runtime.persist_snapshot("demo", &snapshot).unwrap();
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

    fn combo_check(
        db: &Db,
        cfg: serde_json::Value,
        symbol: &str,
        side: &str,
        notional: f64,
    ) -> Result<Option<String>, String> {
        let mut conn = db.lock();
        let tx = conn.transaction().unwrap();
        EngineRuntime::entry_allowed(
            &tx,
            "demo",
            &serde_json::json!({"max_positions": 10}),
            &cfg,
            &combo_snapshot(),
            symbol,
            side,
            notional,
            1_000,
        )
    }

    #[test]
    fn same_direction_limit_rejects_third_long() {
        let db = combo_db(&[
            ("ETHUSDT", "long", 1.0, 1_000.0),
            ("XRPUSDT", "long", 1.0, 100.0),
        ]);
        let cfg = serde_json::json!({
            "max_same_direction": 2,
            "correlation_limit": 5,
            "direction_exposure_limit_pct": 1000.0,
            "max_exposure_pct": 10000.0,
            "category_exposure_limit_pct": 0.0,
        });
        let reason = combo_check(&db, cfg, "BTCUSDT", "long", 100.0).unwrap();
        assert!(
            reason.as_deref().unwrap_or("").contains("同向持仓"),
            "第三个多单必须被同向上限挡下: {reason:?}"
        );
    }

    #[test]
    fn correlation_limit_rejects_second_major() {
        let db = combo_db(&[("ETHUSDT", "long", 1.0, 1_000.0)]);
        let cfg = serde_json::json!({
            "max_same_direction": 0,
            "correlation_limit": 1,
            "direction_exposure_limit_pct": 1000.0,
            "max_exposure_pct": 10000.0,
            "category_exposure_limit_pct": 0.0,
        });
        let reason = combo_check(&db, cfg, "BTCUSDT", "long", 100.0).unwrap();
        assert!(
            reason.as_deref().unwrap_or("").contains("高相关"),
            "同向第二个主流币必须被相关性上限挡下: {reason:?}"
        );
    }

    #[test]
    fn reverse_side_not_affected() {
        let db = combo_db(&[
            ("ETHUSDT", "long", 1.0, 1_000.0),
            ("BTCUSDT", "long", 1.0, 1_000.0),
        ]);
        let cfg = serde_json::json!({
            "max_same_direction": 2,
            "correlation_limit": 1,
            "direction_exposure_limit_pct": 100.0,
            "max_exposure_pct": 10000.0,
            "category_exposure_limit_pct": 0.0,
        });
        let reason = combo_check(&db, cfg, "SOLUSDT", "short", 100.0).unwrap();
        assert_eq!(reason, None, "反向开仓不受同向与相关性限制: {reason:?}");
    }

    #[test]
    fn inverse_etf_symbols_share_one_cluster() {
        let cfg = serde_json::json!({
            "correlation_clusters": [
                ["SOXL", "SOXS"],
                ["TQQQ", "SQQQ"],
                ["SKHYNIX", "CSOPSKHYNIX2L"]
            ]
        });
        let clusters = correlation_clusters(&cfg);
        assert!(same_equity_cluster("SOXLUSDT", "SOXSUSDT", &clusters));
        assert!(same_equity_cluster("TQQQUSDT", "SQQQUSDT", &clusters));
        assert!(same_equity_cluster(
            "SKHYNIXUSDT",
            "CSOPSKHYNIX2LUSDT",
            &clusters
        ));
        assert!(same_equity_cluster("SOXLUSDT", "SOXLUSDT", &clusters));
        assert!(!same_equity_cluster("SOXLUSDT", "BTCUSDT", &clusters));
    }

    #[test]
    fn inverse_etf_pair_is_rejected_regardless_of_side() {
        let db = combo_db(&[("SOXLUSDT", "long", 1.0, 100.0)]);
        let cfg = serde_json::json!({
            "max_same_direction": 0,
            "correlation_limit": 0,
            "direction_exposure_limit_pct": 1000.0,
            "max_exposure_pct": 10000.0,
            "category_exposure_limit_pct": 0.0,
            "correlation_clusters": [["SOXL", "SOXS"]],
        });
        let reason = combo_check(&db, cfg, "SOXSUSDT", "short", 100.0).unwrap();
        assert!(
            reason.unwrap_or_default().contains("同一标的"),
            "反向 ETF 的另一条腿必须被拒绝"
        );
    }

    #[test]
    fn direction_exposure_limit_rejects_oversized_side() {
        let db = combo_db(&[("BTCUSDT", "long", 100.0, 100.0)]);
        let cfg = serde_json::json!({
            "max_same_direction": 0,
            "correlation_limit": 5,
            "direction_exposure_limit_pct": 200.0,
            "max_exposure_pct": 10000.0,
            "category_exposure_limit_pct": 0.0,
        });
        let reason = combo_check(&db, cfg, "ETHUSDT", "long", 10_001.0).unwrap();
        assert!(
            reason.as_deref().unwrap_or("").contains("同向敞口"),
            "同向名义额超过权益 200% 必须被挡下: {reason:?}"
        );
    }

    #[test]
    fn funding_percentile_uses_rank_of_current_rate() {
        let rates: Vec<f64> = (0..100).map(|index| index as f64 * 1e-5).collect();
        assert_eq!(funding_percentile_of(&rates, 0.0), Some(0.01));
        assert_eq!(funding_percentile_of(&rates, 0.00099), Some(1.0));
        assert_eq!(
            funding_percentile_of(&rates[..29], 0.001),
            None,
            "样本不足 30 期不得给分位"
        );
        assert_eq!(funding_percentile_of(&rates, f64::NAN), None);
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

                btc_return_24h: None,
                universe_size: 1,
                median_spread_bps: None,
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

    fn entry_signal(side: &str) -> crate::quant::EntrySignal {
        let score = if side == "long" { 0.63 } else { -0.63 };
        crate::quant::EntrySignal {
            side: side.to_string(),
            score,
            quant_side: Some(side.to_string()),
            quant_score: Some(score),
            preview_side: Some(side.to_string()),
            preview_score: Some(score),
            quant_passed: true,
            reason: None,
            leverage: 10.0,
            margin_pct: 20.0,
            stop_price: if side == "long" { 97.0 } else { 103.0 },
            take_profit: if side == "long" { 104.0 } else { 96.0 },
            scale: 1.0,
            journal_snapshot: serde_json::json!({}),
        }
    }

    fn reverse_strategy(enabled: bool, shadow: bool) -> Value {
        serde_json::json!({
            "entry_high_reverse_enabled": enabled,
            "entry_high_reverse_shadow": shadow,
        })
    }

    #[test]
    fn high_position_long_is_reversed_to_short_with_mirrored_terms() {
        let mut signal = entry_signal("long");
        let (audit, reversed) = apply_high_position_reverse(
            &mut signal,
            &reverse_strategy(true, false),
            0.83,
            0.75,
            100.0,
        );
        assert!(reversed);
        assert_eq!(signal.side, "short");
        assert!(
            (signal.stop_price - 103.0).abs() < 1e-9,
            "多头止损镜像为空头止损"
        );
        assert!(
            (signal.take_profit - 96.0).abs() < 1e-9,
            "多头止盈镜像为空头止盈"
        );
        assert!((signal.score + 0.63).abs() < 1e-9, "方向分符号必须翻转");
        assert!((signal.quant_score.unwrap() + 0.63).abs() < 1e-9);
        assert!((signal.preview_score.unwrap() + 0.63).abs() < 1e-9);
        assert_eq!(
            signal.quant_side.as_deref(),
            Some("short"),
            "量化方向必须跟随最终方向"
        );
        assert_eq!(
            signal.preview_side.as_deref(),
            Some("short"),
            "预览方向必须跟随最终方向"
        );
        assert_eq!(audit["triggered"], true);
        assert_eq!(audit["shadow"], false);
        assert_eq!(audit["original_side"], "long");
        assert_eq!(audit["final_side"], "short");
    }

    #[test]
    fn high_position_short_is_reversed_to_long_with_mirrored_terms() {
        let mut signal = entry_signal("short");
        let (audit, reversed) = apply_high_position_reverse(
            &mut signal,
            &reverse_strategy(true, false),
            0.9,
            0.75,
            100.0,
        );
        assert!(reversed);
        assert_eq!(signal.side, "long");
        assert!((signal.stop_price - 97.0).abs() < 1e-9);
        assert!((signal.take_profit - 104.0).abs() < 1e-9);
        assert!((signal.score - 0.63).abs() < 1e-9);
        assert_eq!(audit["original_side"], "short");
        assert_eq!(audit["final_side"], "long");
        assert_eq!(
            signal.quant_side.as_deref(),
            Some("long"),
            "量化方向必须跟随最终方向"
        );
        assert_eq!(
            signal.preview_side.as_deref(),
            Some("long"),
            "预览方向必须跟随最终方向"
        );
    }

    #[test]
    fn below_threshold_or_disabled_keeps_the_original_direction() {
        let mut low = entry_signal("long");
        let (audit, reversed) = apply_high_position_reverse(
            &mut low,
            &reverse_strategy(true, false),
            0.70,
            0.75,
            100.0,
        );
        assert!(!reversed);
        assert_eq!(low.side, "long");
        assert_eq!(audit["triggered"], false);

        let mut disabled = entry_signal("long");
        let (audit, reversed) = apply_high_position_reverse(
            &mut disabled,
            &reverse_strategy(false, false),
            0.90,
            0.75,
            100.0,
        );
        assert!(!reversed);
        assert_eq!(disabled.side, "long");
        assert_eq!(audit["enabled"], false);
        assert_eq!(audit["triggered"], false);
    }

    #[test]
    fn shadow_mode_records_trigger_without_changing_the_signal() {
        let mut signal = entry_signal("long");
        let (audit, reversed) = apply_high_position_reverse(
            &mut signal,
            &reverse_strategy(true, true),
            0.90,
            0.75,
            100.0,
        );
        assert!(!reversed);
        assert_eq!(signal.side, "long");
        assert!((signal.score - 0.63).abs() < 1e-9, "影子模式不能改评分");
        assert_eq!(audit["triggered"], true);
        assert_eq!(audit["shadow"], true);
        assert_eq!(audit["original_side"], "long");
        assert_eq!(audit["final_side"], "long");
    }

    #[test]
    fn flat_signal_is_never_reversed() {
        let mut signal = entry_signal("long");
        signal.quant_side = None;
        signal.quant_score = None;
        let (audit, reversed) = apply_high_position_reverse(
            &mut signal,
            &reverse_strategy(true, false),
            0.90,
            0.75,
            100.0,
        );
        assert!(!reversed);
        assert_eq!(signal.side, "long");
        assert_eq!(audit["triggered"], false);
    }

    fn test_db() -> Db {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY, until_ts INTEGER, reason TEXT, kind TEXT); CREATE TABLE engine_state(key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER); CREATE TABLE positions(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, mark_price REAL, leverage REAL, margin REAL, sl_price REAL, tp_price REAL, peak_price REAL, trough_price REAL, initial_sl_price REAL, signal_score REAL, opened_at INTEGER, closed_at INTEGER, exit_price REAL, exit_reason TEXT, realized_pnl REAL, fees REAL, status TEXT, mode TEXT, venue_unrealized REAL, venue_ts INTEGER, partial_taken_at INTEGER, features TEXT, trade_id INTEGER DEFAULT 0, invalidation_price REAL); CREATE TABLE orders(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, side TEXT, order_type TEXT, qty REAL, price REAL, status TEXT, purpose TEXT, client_order_id TEXT, exchange_order_id TEXT, reduce_only INTEGER, mode TEXT, latency_ms INTEGER NOT NULL DEFAULT 0); CREATE TABLE engine_events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, category TEXT, message TEXT, payload TEXT); CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, entry_price REAL, exit_price REAL, leverage REAL, notional REAL, pnl REAL, pnl_pct REAL, roi_pct REAL, fees REAL, opened_at INTEGER, closed_at INTEGER, hold_seconds INTEGER, exit_reason TEXT, ai_confidence REAL, ai_reason TEXT, signal_score REAL, slippage_bps REAL, mode TEXT, reviewed INTEGER, review_note TEXT, features TEXT); CREATE TABLE signals(id INTEGER PRIMARY KEY, ts INTEGER, symbol TEXT, direction TEXT, score REAL, features TEXT, ai_action TEXT, ai_confidence REAL, ai_reason TEXT, decision TEXT, reject_reason TEXT, mode TEXT, repeats INTEGER); CREATE TABLE evolution_runs(id INTEGER PRIMARY KEY, ts INTEGER, kind TEXT, input_count INTEGER, produced INTEGER, replaced INTEGER, ok INTEGER, summary TEXT, raw TEXT); INSERT INTO app_settings VALUES('engine','{\"enabled\":false,\"cycle_interval_sec\":0,\"mode\":\"demo\"}',0); INSERT INTO engine_state VALUES('enabled','false',0); INSERT INTO engine_state VALUES('mode','demo',0);").unwrap();
        Db {
            path: String::new(),
            conn: Arc::new(std::sync::Mutex::new(conn)),
        }
    }
}
