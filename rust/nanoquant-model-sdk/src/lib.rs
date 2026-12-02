//! NQ-全新全异（NQ-QXQY）信号模型 SDK。
//!
//! 只包含模型进程与主服务之间的数据契约和序列化类型，不依赖主服务 crate。
//! 模型 crate 只允许依赖本 crate 与 `serde`/`serde_json`。
//!
//! 缺失语义：可选特征统一用 `Option` 表达，`None` 表示该特征本帧不可用；
//! 模型与元组合器必须按缺失降权，**禁止**把 `None` 当作 0 值参与计算。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub mod protocol;

/// SDK 契约版本。主服务与模型 manifest 必须声明同一版本。
pub const SDK_VERSION: &str = "1.1.0";

/// 交易方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Long,
    Short,
    Flat,
}

impl Action {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Flat => "flat",
        }
    }

    /// 是否为带方向的仓位动作。
    pub const fn is_directional(self) -> bool {
        matches!(self, Self::Long | Self::Short)
    }
}

/// 已收盘 K 线。所有 `close_time` 都不允许晚于 `FeatureFrame::as_of`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    /// 开盘时间，UTC 毫秒。
    pub open_time: i64,
    /// 收盘时间，UTC 毫秒；只有 `close_time <= as_of` 的 bar 可以进入特征帧。
    pub close_time: i64,
    /// 开盘价，USDT。
    pub open: f64,
    /// 最高价，USDT。
    pub high: f64,
    /// 最低价，USDT。
    pub low: f64,
    /// 收盘价，USDT。
    pub close: f64,
    /// 基础资产成交量（例如 BTC 数量）。
    pub volume: f64,

}

impl Bar {
    /// 单根 K 线的基础合法性：时间戳与价格/成交量必须有限且非负。
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.close_time < self.open_time {
            return Err(ModelError::invalid_frame(format!(
                "bar close_time {} 早于 open_time {}",
                self.close_time, self.open_time
            )));
        }
        for (name, value) in [
            ("open", self.open),
            ("high", self.high),
            ("low", self.low),
            ("close", self.close),
            ("volume", self.volume),

        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(ModelError::invalid_frame(format!(
                    "bar {name} 非法: {value}"
                )));
            }
        }
        if self.open <= 0.0 || self.close <= 0.0 {
            return Err(ModelError::invalid_frame("bar 价格必须为正"));
        }
        if self.high < self.low {
            return Err(ModelError::invalid_frame(format!(
                "bar high {} 低于 low {}",
                self.high, self.low
            )));
        }
        Ok(())
    }
}

/// 单标的特征。多周期 K 线均只包含已收盘 bar。
///
/// 所有 `Option<f64>` 字段的 `None` 都表示数据缺失，调用方不得填 0 冒充有效值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolFeatures {
    /// Binance USDT-M 永续合约符号，例如 `BTCUSDT`。
    pub symbol: String,
    /// 1 小时已收盘 K 线，按时间升序。
    pub candles_1h: Vec<Bar>,
    /// 4 小时已收盘 K 线，按时间升序。
    pub candles_4h: Vec<Bar>,
    /// 1 天已收盘 K 线，按时间升序。
    pub candles_1d: Vec<Bar>,
    /// 最近一次资金费结算费率，小数；`0.0001` = 1 bp。
    pub funding_rate: Option<f64>,
    /// 资金费率历史分位，`[0,1]`；1 表示历史极高水平。
    pub funding_percentile: Option<f64>,
    /// 持仓量名义价值，USD。
    pub open_interest: Option<f64>,
    /// 持仓量相对 24 小时前的变化，百分比；`1.0` = +1%。
    pub oi_change_pct: Option<f64>,
    /// 盘口深度不平衡，`[-1,1]`；正值表示买盘深度占优。
    pub book_imbalance: Option<f64>,
    /// 滚动窗口主动买卖差占总量比例，`[-1,1]`；正值表示主动买盘占优。
    pub taker_buy_sell_delta: Option<f64>,
    /// 进程内累计主动买卖差（USD）；缺失表示本地订单流未接入。
    pub cvd_usd: Option<f64>,
    /// 最优买卖点差，bp。
    pub spread_bps: Option<f64>,
    /// 盘口 ±1% 范围内买卖名义深度合计，USD。
    pub depth_usd: Option<f64>,
    /// 24 小时成交额，USDT。
    pub quote_volume_24h: Option<f64>,
    /// 截至 `as_of` 的上市天数（UTC 日差）；`None` = 上市日期未知。
    pub listing_age_days: Option<i64>,
    /// 全市场截面强弱排名，`[0,1]`；1 = 最强，0.5 = 中位。
    pub cross_section_rank: Option<f64>,
    /// 全市场截面 24h 收益 z-score；样本不足或标准差近零时为 None。
    pub cross_section_zscore: Option<f64>,
}

impl SymbolFeatures {
    /// 校验标的自身字段，不检查跨标的去重。
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.symbol.trim().is_empty() {
            return Err(ModelError::invalid_frame("symbol 为空"));
        }
        for (timeframe, bars) in [
            ("1h", &self.candles_1h),
            ("4h", &self.candles_4h),
            ("1d", &self.candles_1d),
        ] {
            for bar in bars {
                bar.validate().map_err(|error| {
                    ModelError::invalid_frame(format!("{} {timeframe}: {}", self.symbol, error.message))
                })?;
            }
        }
        check_optional_range(&self.symbol, "funding_rate", self.funding_rate, None)?;
        check_optional_range(
            &self.symbol,
            "funding_percentile",
            self.funding_percentile,
            Some((0.0, 1.0)),
        )?;
        check_optional_range(&self.symbol, "open_interest", self.open_interest, Some((0.0, f64::MAX)))?;
        check_optional_range(&self.symbol, "book_imbalance", self.book_imbalance, Some((-1.0, 1.0)))?;
        check_optional_range(
            &self.symbol,
            "taker_buy_sell_delta",
            self.taker_buy_sell_delta,
            Some((-1.0, 1.0)),
        )?;
        check_optional_range(&self.symbol, "spread_bps", self.spread_bps, Some((0.0, f64::MAX)))?;
        check_optional_range(&self.symbol, "depth_usd", self.depth_usd, Some((0.0, f64::MAX)))?;
        check_optional_range(
            &self.symbol,
            "quote_volume_24h",
            self.quote_volume_24h,
            Some((0.0, f64::MAX)),
        )?;
        check_optional_range(
            &self.symbol,
            "cross_section_rank",
            self.cross_section_rank,
            Some((0.0, 1.0)),
        )?;
        check_optional_range(&self.symbol, "cross_section_zscore", self.cross_section_zscore, None)?;
        if let Some(days) = self.listing_age_days {
            if days < 0 {
                return Err(ModelError::invalid_frame(format!(
                    "{} listing_age_days 非法: {days}",
                    self.symbol
                )));
            }
        }
        Ok(())
    }
}

fn check_optional_range(
    symbol: &str,
    name: &str,
    value: Option<f64>,
    range: Option<(f64, f64)>,
) -> Result<(), ModelError> {
    let Some(value) = value else {
        return Ok(());
    };
    if !value.is_finite() {
        return Err(ModelError::invalid_frame(format!("{symbol} {name} 非有限值")));
    }
    if let Some((min, max)) = range {
        if value < min || value > max {
            return Err(ModelError::invalid_frame(format!(
                "{symbol} {name} 越界: {value} 不在 [{min}, {max}]"
            )));
        }
    }
    Ok(())
}

/// 全市场上下文。只放无法由单标的特征直接推导的聚合信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketContext {
    /// 主导行情状态：`trend_up` / `trend_down` / `range` / `chaos` / `unknown`。
    pub regime: String,
    /// 行情状态置信度，`[0,1]`。
    pub regime_confidence: f64,
    /// BTC 24 小时收益率，百分比；`None` = 数据缺失。
    pub btc_return_24h: Option<f64>,
    /// 本帧进入特征面的标的数量。
    pub universe_size: i64,
    /// 全市场点差中位数，bp；`None` = 数据缺失。
    pub median_spread_bps: Option<f64>,
}

impl MarketContext {
    pub fn validate(&self) -> Result<(), ModelError> {
        const REGIMES: [&str; 5] = ["trend_up", "trend_down", "range", "chaos", "unknown"];
        if !REGIMES.contains(&self.regime.as_str()) {
            return Err(ModelError::invalid_frame(format!(
                "未知 regime: {}",
                self.regime
            )));
        }
        if !(0.0..=1.0).contains(&self.regime_confidence) {
            return Err(ModelError::invalid_frame(format!(
                "regime_confidence 越界: {}",
                self.regime_confidence
            )));
        }
        check_optional_range("market", "btc_return_24h", self.btc_return_24h, None)?;
        check_optional_range(
            "market",
            "median_spread_bps",
            self.median_spread_bps,
            Some((0.0, f64::MAX)),
        )?;
        if self.universe_size < 0 {
            return Err(ModelError::invalid_frame(format!(
                "universe_size 非法: {}",
                self.universe_size
            )));
        }
        Ok(())
    }
}

/// 特征帧：主进程 -> 模型进程。
///
/// `as_of` 是点时数据的唯一基准；任何晚于 `as_of` 的 bar 都属于未来数据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureFrame {
    /// 帧时间戳，UTC 毫秒。
    pub as_of: i64,
    /// 运行模式：`live`（实盘）或 `replay`（历史回放）。
    pub mode: String,
    /// 全市场标的特征。
    pub symbols: Vec<SymbolFeatures>,
    /// 全市场上下文。
    pub market: MarketContext,
}

impl FeatureFrame {
    /// 帧级校验：点时约束、标的唯一性、字段范围。
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.as_of <= 0 {
            return Err(ModelError::invalid_frame(format!(
                "as_of 非法: {}",
                self.as_of
            )));
        }
        if self.mode != "live" && self.mode != "replay" {
            return Err(ModelError::invalid_frame(format!(
                "mode 非法: {}",
                self.mode
            )));
        }
        if self.symbols.is_empty() {
            return Err(ModelError::invalid_frame("symbols 为空"));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.symbols.len());
        for symbol in &self.symbols {
            if !seen.insert(symbol.symbol.as_str()) {
                return Err(ModelError::invalid_frame(format!(
                    "symbol 重复: {}",
                    symbol.symbol
                )));
            }
            symbol.validate()?;
            for (timeframe, bars) in [
                ("1h", &symbol.candles_1h),
                ("4h", &symbol.candles_4h),
                ("1d", &symbol.candles_1d),
            ] {
                if let Some(bar) = bars.iter().find(|bar| bar.close_time > self.as_of) {
                    return Err(ModelError::invalid_frame(format!(
                        "{} {timeframe} 含未来 bar: close_time {} > as_of {}",
                        symbol.symbol, bar.close_time, self.as_of
                    )));
                }
            }
        }
        self.market.validate()?;
        Ok(())
    }
}

/// 单标的信号。方向、置信度与风险建议均由模型给出，风险层保留裁剪权。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    /// 标的符号。
    pub symbol: String,
    /// 方向动作。
    pub action: Action,
    /// 置信度，`[0,1]`。
    pub confidence: f64,
    /// 预期边际（未扣实际成交成本），bp。
    pub expected_edge_bps: f64,
    /// 预期持有周期数，以 1h bar 计。
    pub horizon_bars: i64,
    /// 建议止损距离，百分比；`1.8` = 1.8%。Flat 时为 0。
    pub stop_distance_pct: f64,
    /// 信号失效价，USDT；Flat 时为 0。
    pub invalidation_price: f64,
    /// 最长持有分钟数。
    pub max_hold_minutes: i64,
    /// 专家投票：`(专家名, score)`，score ∈ `[-1,1]`。
    pub expert_votes: Vec<(String, f64)>,
}

impl Signal {
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.symbol.trim().is_empty() {
            return Err(ModelError::invalid_output("signal symbol 为空"));
        }
        if !(0.0..=1.0).contains(&self.confidence) {
            return Err(ModelError::invalid_output(format!(
                "{} confidence 越界: {}",
                self.symbol, self.confidence
            )));
        }
        if !self.expected_edge_bps.is_finite() {
            return Err(ModelError::invalid_output(format!(
                "{} expected_edge_bps 非有限值",
                self.symbol
            )));
        }
        if self.horizon_bars < 0 || self.max_hold_minutes < 0 {
            return Err(ModelError::invalid_output(format!(
                "{} horizon/max_hold 非法",
                self.symbol
            )));
        }
        if self.action.is_directional() {
            if !self.stop_distance_pct.is_finite() || self.stop_distance_pct <= 0.0 {
                return Err(ModelError::invalid_output(format!(
                    "{} stop_distance_pct 必须为正",
                    self.symbol
                )));
            }
            if !self.invalidation_price.is_finite() || self.invalidation_price <= 0.0 {
                return Err(ModelError::invalid_output(format!(
                    "{} invalidation_price 必须为正",
                    self.symbol
                )));
            }
        }
        let mut names = std::collections::HashSet::with_capacity(self.expert_votes.len());
        for (name, score) in &self.expert_votes {
            if name.trim().is_empty() {
                return Err(ModelError::invalid_output("expert_votes 含空专家名"));
            }
            if !names.insert(name.as_str()) {
                return Err(ModelError::invalid_output(format!(
                    "{} expert_votes 重复: {name}",
                    self.symbol
                )));
            }
            if !score.is_finite() || !(-1.0..=1.0).contains(score) {
                return Err(ModelError::invalid_output(format!(
                    "{} expert {name} score 越界: {score}",
                    self.symbol
                )));
            }
        }
        Ok(())
    }
}

/// 模型在一帧上的完整输出：主进程校验 `as_of` 与 `model_version` 后消费。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalBatch {
    /// 与请求 `FeatureFrame::as_of` 完全一致。
    pub as_of: i64,
    /// 输出该批信号的模型版本，例如 `nq-qxqy-1.0.0`。
    pub model_version: String,
    /// 每个标的最多一条信号；未出现的标的按 `flat` 处理。
    pub signals: Vec<Signal>,
}

impl SignalBatch {
    /// 校验批次与请求帧、预期版本的一致性。
    pub fn validate(&self, expected_as_of: i64, expected_version: &str) -> Result<(), ModelError> {
        if self.as_of != expected_as_of {
            return Err(ModelError::invalid_output(format!(
                "batch as_of {} 与请求帧 {} 不一致",
                self.as_of, expected_as_of
            )));
        }
        if self.model_version != expected_version {
            return Err(ModelError::invalid_output(format!(
                "batch model_version {} 与激活版本 {} 不一致",
                self.model_version, expected_version
            )));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.signals.len());
        for signal in &self.signals {
            if !seen.insert(signal.symbol.as_str()) {
                return Err(ModelError::invalid_output(format!(
                    "signal symbol 重复: {}",
                    signal.symbol
                )));
            }
            signal.validate()?;
        }
        Ok(())
    }
}

/// AI 复核模型请求：只包含量化提案与上下文，不包含任何可被模型改写的交易参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub symbol: String,
    pub side: String,
    pub quant_side: Option<String>,
    pub quant_score: Option<f64>,
    pub leverage: f64,
    pub margin_pct: f64,
    pub stop_price: f64,
    pub take_profit: f64,
    pub mark_price: f64,
    pub strategy_type: String,
    pub regime: String,
    pub sub_regime: String,
    pub range_low: f64,
    pub range_high: f64,
    pub breakout_risk: bool,
    pub lower_distance: f64,
    pub upper_distance: f64,
}

/// AI 复核模型只能返回同意/否决/降仓与审计信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewReply {
    pub action: String,
    pub reason: String,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub invalidation_price: Option<f64>,
    #[serde(default)]
    pub valid_bars: Option<i64>,
    #[serde(default)]
    pub data_quality: Option<f64>,
    #[serde(default)]
    pub rr_target: Option<f64>,
    #[serde(default)]
    pub entry_price: Option<f64>,
    #[serde(default)]
    pub invalidation_text: Option<String>,
    #[serde(default)]
    pub risk_text: Option<String>,
    #[serde(default)]
    pub scale: Option<f64>,
}

/// 风险判断职责模型请求：只读量化提案与账户约束，不改方向/杠杆/止损止盈。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskRequest {
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub notional: f64,
    pub leverage: f64,
    pub margin_pct: f64,
    pub equity: f64,
    pub available: f64,
    pub stop_price: f64,
    pub take_profit: f64,
    pub score: f64,
    pub regime: String,
    pub strategy_type: String,
}

/// 风险判断模型只能批准/拒绝/缩量，并给出审计原因。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskReply {
    pub action: String,
    pub reason: String,
    #[serde(default)]
    pub scale: Option<f64>,
}

/// 执行优化职责模型请求：只读订单与盘口/执行环境。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRequest {
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub notional: f64,
    pub bid: f64,
    pub ask: f64,
    pub bid_qty: f64,
    pub ask_qty: f64,
    pub spread_bps: f64,
    pub atr_pct: f64,
    pub equity: f64,
    pub default_kind: String,
    pub max_wait_ms: u32,
}

/// 执行优化模型只能选择下单方式/限价/等待/拆单。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReply {
    pub action: String,
    pub reason: String,
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default)]
    pub parts: Option<u8>,
    #[serde(default)]
    pub wait_ms: Option<u32>,
}

/// 结构化错误码，模型进程与主进程通过 JSON 交换。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorCode {
    /// 输入帧不合法（未来数据、字段越界等）。
    InvalidFrame,
    /// 输出不满足契约。
    InvalidOutput,
    /// 模型内部错误。
    Internal,
    /// 主进程等待模型响应超时。
    Timeout,
}

impl ModelErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidFrame => "invalid_frame",
            Self::InvalidOutput => "invalid_output",
            Self::Internal => "internal",
            Self::Timeout => "timeout",
        }
    }
}

/// 结构化模型错误。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelError {
    pub code: ModelErrorCode,
    pub message: String,
}

impl ModelError {
    pub fn new(code: ModelErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_frame(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::InvalidFrame, message)
    }

    pub fn invalid_output(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::InvalidOutput, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::Internal, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::Timeout, message)
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ModelError {}

/// 模型版本 manifest，存放在模型目录与 `model_versions.manifest_json`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelManifest {
    /// 模型名，例如 `nq-qxqy`。
    pub model_name: String,
    /// 模型职责；旧 manifest 缺省为信号生成。
    #[serde(default = "default_model_role")]
    pub role: String,
    /// 版本号，例如 `1.0.0`。
    pub version: String,
    /// 编译时使用的 SDK 契约版本。
    pub sdk_version: String,
    /// 人类可读说明。
    pub description: String,
    /// 可执行文件名（不含路径），例如 `nq-signal-model`。
    pub entrypoint: String,
    /// 允许的依赖包名，构建器按白名单校验。
    pub dependencies: Vec<String>,
    /// 模型参数（此前 AI 可调的 `strategy` 字段），不包含全局风控。
    pub parameters: BTreeMap<String, f64>,
}

impl ModelManifest {
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.model_name.trim().is_empty() {
            return Err(ModelError::invalid_output("manifest model_name 为空"));
        }
        if !matches!(
            self.role.as_str(),
            "signal_generation" | "ai_review" | "risk_judgement" | "execution_optimization"
        ) {
            return Err(ModelError::invalid_output(format!(
                "manifest role 非法: {}",
                self.role
            )));
        }
        if self.version.trim().is_empty() {
            return Err(ModelError::invalid_output("manifest version 为空"));
        }
        if !self.sdk_version.starts_with("1.") {
            return Err(ModelError::invalid_output(format!(
                "manifest sdk_version 不兼容: {}",
                self.sdk_version
            )));
        }
        if self.entrypoint.contains('/') || self.entrypoint.contains('\\') {
            return Err(ModelError::invalid_output(
                "manifest entrypoint 不允许包含路径",
            ));
        }
        Ok(())
    }
}

/// 模型职责；旧 manifest 缺省为信号生成。
fn default_model_role() -> String {
    "signal_generation".to_string()
}

/// 模型实现：纯函数，输入一帧，输出该帧所有标的的信号（未出现的标的不交易）。
pub trait SignalModel {
    fn evaluate(&self, frame: &FeatureFrame) -> Result<Vec<Signal>, ModelError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(close_time: i64, close: f64) -> Bar {
        Bar {
            open_time: close_time - 3_600_000,
            close_time,
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 10.0,

        }
    }

    fn frame(as_of: i64) -> FeatureFrame {
        FeatureFrame {
            as_of,
            mode: "live".into(),
            symbols: vec![SymbolFeatures {
                symbol: "BTCUSDT".into(),
                candles_1h: vec![bar(as_of - 3_600_000, 100.0)],
                candles_4h: vec![],
                candles_1d: vec![],
                funding_rate: None,
                funding_percentile: None,
                open_interest: None,
                oi_change_pct: None,
                book_imbalance: Some(0.1),
                taker_buy_sell_delta: Some(0.2),
                cvd_usd: Some(12_345.0),
                spread_bps: Some(1.5),
                depth_usd: Some(50_000.0),
                quote_volume_24h: Some(1e9),
                listing_age_days: Some(365),
                cross_section_rank: Some(0.9),
                cross_section_zscore: Some(1.4),
            }],
            market: MarketContext {
                regime: "trend_up".into(),
                regime_confidence: 0.7,
                btc_return_24h: Some(1.2),
                universe_size: 1,
                median_spread_bps: Some(2.0),
            },
        }
    }

    #[test]
    fn frame_roundtrips_with_missing_features() {
        let frame = frame(1_800_000_000_000);
        let json = serde_json::to_string(&frame).unwrap();
        let decoded: FeatureFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(frame, decoded);
        assert!(decoded.symbols[0].funding_rate.is_none());
    }

    #[test]
    fn future_bar_is_rejected() {
        let mut frame = frame(1_800_000_000_000);
        frame.symbols[0].candles_1h.push(bar(frame.as_of + 1, 101.0));
        let error = frame.validate().unwrap_err();
        assert_eq!(error.code, ModelErrorCode::InvalidFrame);
        assert!(error.message.contains("未来 bar"));
    }

    #[test]
    fn out_of_range_confidences_are_rejected() {
        let signal = Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            confidence: 1.5,
            expected_edge_bps: 10.0,
            horizon_bars: 8,
            stop_distance_pct: 1.5,
            invalidation_price: 90.0,
            max_hold_minutes: 480,
            expert_votes: vec![("trend".into(), 0.8)],
        };
        assert_eq!(
            signal.validate().unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }

    #[test]
    fn flat_signal_allows_zero_protection_fields() {
        let signal = Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Flat,
            confidence: 0.9,
            expected_edge_bps: 0.0,
            horizon_bars: 0,
            stop_distance_pct: 0.0,
            invalidation_price: 0.0,
            max_hold_minutes: 0,
            expert_votes: vec![],
        };
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn batch_must_match_frame_and_version() {
        let batch = SignalBatch {
            as_of: 1,
            model_version: "nq-qxqy-1.0.0".into(),
            signals: vec![],
        };
        assert!(batch.validate(1, "nq-qxqy-1.0.0").is_ok());
        assert_eq!(
            batch.validate(2, "nq-qxqy-1.0.0").unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
        assert_eq!(
            batch.validate(1, "nq-qxqy-1.0.1").unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }

    #[test]
    fn manifest_rejects_path_in_entrypoint() {
        let manifest = ModelManifest {
            model_name: "nq-qxqy".into(),
            role: "signal_generation".into(),
            version: "1.0.0".into(),
            sdk_version: SDK_VERSION.into(),
            description: "test".into(),
            entrypoint: "../evil".into(),
            dependencies: vec!["serde".into()],
            parameters: BTreeMap::new(),
        };
        assert_eq!(
            manifest.validate().unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }
}