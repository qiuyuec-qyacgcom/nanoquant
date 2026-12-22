//! NQ-全新全异（NQ-Godkiller）信号模型 SDK。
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
pub const SDK_VERSION: &str = "1.2.0";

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
    /// 计价资产成交额（USDT）；`0.0` 表示逐 K 线成交额缺失。
    #[serde(default)]
    pub quote_volume: f64,
    /// 主动买入的计价资产成交额（USDT）；`0.0` 表示缺失。
    #[serde(default)]
    pub taker_buy_quote_volume: f64,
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
        if !self.open.is_finite() || self.open < 0.0 {
            return Err(ModelError::invalid_frame(format!(
                "bar open 非法: {}",
                self.open
            )));
        }
        if !self.high.is_finite() || self.high < 0.0 {
            return Err(ModelError::invalid_frame(format!(
                "bar high 非法: {}",
                self.high
            )));
        }
        if !self.low.is_finite() || self.low < 0.0 {
            return Err(ModelError::invalid_frame(format!(
                "bar low 非法: {}",
                self.low
            )));
        }
        if !self.close.is_finite() || self.close < 0.0 {
            return Err(ModelError::invalid_frame(format!(
                "bar close 非法: {}",
                self.close
            )));
        }
        if !self.volume.is_finite() || self.volume < 0.0 {
            return Err(ModelError::invalid_frame(format!(
                "bar volume 非法: {}",
                self.volume
            )));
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

/// 一个价格档位上的主动买卖成交额（订单流 footprint）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FootprintLevel {
    /// 档位价格，USDT。
    pub price: f64,
    /// 该档位主动买入成交额，USD。
    pub buy_usd: f64,
    /// 该档位主动卖出成交额，USD。
    pub sell_usd: f64,
}

/// 单标的特征。多周期 K 线均只包含已收盘 bar。
///
/// 所有 `Option<f64>` 字段的 `None` 都表示数据缺失，调用方不得填 0 冒充有效值。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SymbolFeatures {
    /// Binance USDT-M 永续合约符号，例如 `BTCUSDT`。
    pub symbol: String,
    /// 1 小时已收盘 K 线，按时间升序。
    pub candles_1h: Vec<Bar>,
    /// 4 小时已收盘 K 线，按时间升序。
    pub candles_4h: Vec<Bar>,
    #[serde(default)]
    pub candles_15m: Vec<Bar>,
    #[serde(default)]
    pub candles_30m: Vec<Bar>,
    /// 1 天已收盘 K 线，按时间升序。
    pub candles_1d: Vec<Bar>,
    /// 最近一次资金费结算费率，小数；`0.0001` = 0.01%。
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
    /// 最优买卖点差（%）。
    pub spread_pct: Option<f64>,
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
    /// 标记价相对指数价的基差（%）。
    #[serde(default)]
    pub basis_pct: Option<f64>,
    /// 溢价指数（%）；缺失为 None。
    #[serde(default)]
    pub premium_pct: Option<f64>,
}

impl SymbolFeatures {
    /// 校验标的自身字段，不检查跨标的去重。
    pub fn validate(&self) -> Result<(), ModelError> {
        self.validate_with_as_of(None)
    }

    /// 单次遍历同时完成字段校验与点时约束检查；
    /// 错误优先级与原实现一致：字段错误先于未来 bar 错误。
    fn validate_with_as_of(&self, as_of: Option<i64>) -> Result<(), ModelError> {
        if self.symbol.trim().is_empty() {
            return Err(ModelError::invalid_frame("symbol 为空"));
        }
        let mut future: Option<(&'static str, &Bar)> = None;
        for (timeframe, bars) in [
            ("1h", &self.candles_1h),
            ("4h", &self.candles_4h),
            ("1d", &self.candles_1d),
        ] {
            for bar in bars {
                bar.validate().map_err(|error| {
                    ModelError::invalid_frame(format!(
                        "{} {timeframe}: {}",
                        self.symbol, error.message
                    ))
                })?;
                if future.is_none() {
                    if let Some(limit) = as_of {
                        if bar.close_time > limit {
                            future = Some((timeframe, bar));
                        }
                    }
                }
            }
        }
        check_optional_range(&self.symbol, "funding_rate", self.funding_rate, None)?;
        check_optional_range(
            &self.symbol,
            "funding_percentile",
            self.funding_percentile,
            Some((0.0, 1.0)),
        )?;
        check_optional_range(
            &self.symbol,
            "open_interest",
            self.open_interest,
            Some((0.0, f64::MAX)),
        )?;
        check_optional_range(
            &self.symbol,
            "book_imbalance",
            self.book_imbalance,
            Some((-1.0, 1.0)),
        )?;
        check_optional_range(
            &self.symbol,
            "taker_buy_sell_delta",
            self.taker_buy_sell_delta,
            Some((-1.0, 1.0)),
        )?;
        check_optional_range(
            &self.symbol,
            "spread_pct",
            self.spread_pct,
            Some((0.0, f64::MAX)),
        )?;
        check_optional_range(
            &self.symbol,
            "depth_usd",
            self.depth_usd,
            Some((0.0, f64::MAX)),
        )?;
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
        check_optional_range(
            &self.symbol,
            "cross_section_zscore",
            self.cross_section_zscore,
            None,
        )?;
        if let Some(days) = self.listing_age_days {
            if days < 0 {
                return Err(ModelError::invalid_frame(format!(
                    "{} listing_age_days 非法: {days}",
                    self.symbol
                )));
            }
        }
        if let (Some(limit), Some((timeframe, bar))) = (as_of, future) {
            return Err(ModelError::invalid_frame(format!(
                "{} {timeframe} 含未来 bar: close_time {} > as_of {}",
                self.symbol, bar.close_time, limit
            )));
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
        return Err(ModelError::invalid_frame(format!(
            "{symbol} {name} 非有限值"
        )));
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketContext {
    /// 主导行情状态：`trend_up` / `trend_down` / `range` / `chaos` / `unknown`。
    pub regime: String,

    /// BTC 24 小时收益率，百分比；`None` = 数据缺失。
    pub btc_return_24h: Option<f64>,
    /// 本帧进入特征面的标的数量。
    pub universe_size: i64,
    /// 全市场点差中位数（%）；`None` = 数据缺失。
    pub median_spread_pct: Option<f64>,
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

        check_optional_range("market", "btc_return_24h", self.btc_return_24h, None)?;
        check_optional_range(
            "market",
            "median_spread_pct",
            self.median_spread_pct,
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

/// `FeatureFrame::extras` 中承载市场级输入的保留键。
pub const MARKET_EXTRAS_KEY: &str = "__market__";
/// 单标的 footprint 的最大档位数；超出视为帧异常。
pub const MAX_FOOTPRINT_LEVELS: usize = 64;

/// 特征帧：主进程 -> 模型进程。
///
/// `as_of` 是点时数据的唯一基准；任何晚于 `as_of` 的 bar 都属于未来数据。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeatureFrame {
    /// 帧时间戳，UTC 毫秒。
    pub as_of: i64,
    /// 运行模式：`live`（实盘）或 `replay`（历史回放）。
    pub mode: String,
    /// 全市场标的特征。
    pub symbols: Vec<SymbolFeatures>,
    /// 全市场上下文。
    pub market: MarketContext,
    /// 扩展输入：`标的符号 → 键 → 数值`；市场级输入放在保留键 [`MARKET_EXTRAS_KEY`] 下。
    ///
    /// 承载策略/因子插件需要、但无法由 `SymbolFeatures` 表达的上下文（如 VPIN、
    /// 清算流、新闻、宏观、盘口墙）。缺失键一律按 `None` 处理，不得当作 0。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<String, BTreeMap<String, f64>>,
    /// 标的级订单流 footprint：`标的符号 → 价格档位`（可选，按主动成交额降序）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub footprints: BTreeMap<String, Vec<FootprintLevel>>,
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
            symbol.validate_with_as_of(Some(self.as_of))?;
        }
        self.market.validate()?;
        for (key, values) in &self.extras {
            if key.trim().is_empty() {
                return Err(ModelError::invalid_frame("extras 含空键"));
            }
            for (name, value) in values {
                if name.trim().is_empty() || !value.is_finite() {
                    return Err(ModelError::invalid_frame(format!(
                        "extras {key}.{name} 非法"
                    )));
                }
            }
        }
        for (key, levels) in &self.footprints {
            if key.trim().is_empty() {
                return Err(ModelError::invalid_frame("footprints 含空键"));
            }
            if levels.len() > MAX_FOOTPRINT_LEVELS {
                return Err(ModelError::invalid_frame(format!(
                    "footprints {key} 档位过多: {} > {MAX_FOOTPRINT_LEVELS}",
                    levels.len()
                )));
            }
            for level in levels {
                if !level.price.is_finite()
                    || level.price <= 0.0
                    || !level.buy_usd.is_finite()
                    || level.buy_usd < 0.0
                    || !level.sell_usd.is_finite()
                    || level.sell_usd < 0.0
                {
                    return Err(ModelError::invalid_frame(format!(
                        "footprints {key} 档位非法"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 模糊交易计划：只给区间，不给任何具体价格。
///
/// 距离一律以 ATR 倍数表达，时间以 bar 区间表达；区间宽度来自方向不确定度
/// （方向概率熵与证据分歧）。只在方向性信号上出现，`flat` 信号不带计划。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlanBand {
    /// 目标距离区间（ATR 倍数，相对入场）：`0 < low ≤ high`。
    pub target_atr_band: [f64; 2],
    /// 入场偏移区间（ATR 倍数，相对现价，恒 ≤ 0）：`low ≤ high ≤ 0`。
    pub entry_offset_atr_band: [f64; 2],
    /// 止损/失效距离区间（ATR 倍数，相对入场）：`0 < low ≤ high`。
    pub stop_atr_band: [f64; 2],
    /// 预期持有区间（bar）：`1 ≤ min ≤ max`。
    pub expected_hold_bars_band: [i64; 2],
    /// 计划盈亏比区间（目标距离 / 止损距离）：`0 < low ≤ high`。
    pub reward_risk_band: [f64; 2],
    /// 时机分 `[0,1]`：现在入场相对等待的优势。
    pub timing_score: f64,
}

/// 单标的信号。方向、评分与风险建议均由模型给出，风险层保留裁剪权。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    /// 标的符号。
    pub symbol: String,
    /// 方向动作。
    pub action: Action,
    /// 信号评分，`[0,1]`。
    pub score: f64,
    /// 共识线性缩放值（confidence×50），**不是期望边际**（不含手续费/滑点/波动）。
    /// 字段保留仅为协议兼容：宿主不得据此做门槛、仓位或 AI 语义判断。
    pub consensus_confidence_x50: f64,
    /// 预期持有周期数，以输入主周期 bar 计；1h 周期下即 1h bar。
    pub horizon_bars: i64,
    /// 最长持有分钟数。
    pub max_hold_minutes: i64,
    /// 方向概率 `[p_up, p_down, p_flat]`；旧模型不回该字段时为全 0。
    #[serde(default)]
    pub direction_probs: [f64; 3],
    /// 方向强度分档：`0` 中性、`1` 弱、`2` 中、`3` 强。
    #[serde(default)]
    pub direction_strength: u8,
    /// 止损/失效距离区间（ATR 倍数，相对入场）；旧模型不回该字段时为全 0。
    #[serde(default)]
    pub stop_atr_band: [f64; 2],
    /// 因子评分：`(因子名, score)`，score ∈ `[-1,1]`。
    pub factor_scores: Vec<(String, f64)>,
    /// 模糊交易计划（区间）；旧模型的精确价格计划不再解析。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_band: Option<PlanBand>,
}

impl Signal {
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.symbol.trim().is_empty() {
            return Err(ModelError::invalid_output("signal symbol 为空"));
        }
        if !(0.0..=1.0).contains(&self.score) {
            return Err(ModelError::invalid_output(format!(
                "{} score 越界: {}",
                self.symbol, self.score
            )));
        }
        if !self.consensus_confidence_x50.is_finite() {
            return Err(ModelError::invalid_output(format!(
                "{} consensus_confidence_x50 非有限值",
                self.symbol
            )));
        }
        if self.horizon_bars < 0 || self.max_hold_minutes < 0 {
            return Err(ModelError::invalid_output(format!(
                "{} horizon/max_hold 非法",
                self.symbol
            )));
        }
        if self.direction_strength > 3 {
            return Err(ModelError::invalid_output(format!(
                "{} direction_strength 越界: {}",
                self.symbol, self.direction_strength
            )));
        }
        // 方向概率：旧模型不回该字段（全 0）时跳过；给了就必须自洽。
        let prob_sum: f64 = self.direction_probs.iter().sum();
        if prob_sum > 0.0 {
            if self
                .direction_probs
                .iter()
                .any(|prob| !prob.is_finite() || !(0.0..=1.0).contains(prob))
            {
                return Err(ModelError::invalid_output(format!(
                    "{} direction_probs 越界: {:?}",
                    self.symbol, self.direction_probs
                )));
            }
            if (prob_sum - 1.0).abs() > 1e-6 {
                return Err(ModelError::invalid_output(format!(
                    "{} direction_probs 之和必须为 1: {prob_sum}",
                    self.symbol
                )));
            }
        }
        if self.action.is_directional() {
            let [low, high] = self.stop_atr_band;
            if !(low.is_finite() && high.is_finite() && low >= 0.0 && low <= high) {
                return Err(ModelError::invalid_output(format!(
                    "{} stop_atr_band 非法: {:?}",
                    self.symbol, self.stop_atr_band
                )));
            }
        }
        let mut names = std::collections::HashSet::with_capacity(self.factor_scores.len());
        for (name, score) in &self.factor_scores {
            if name.trim().is_empty() {
                return Err(ModelError::invalid_output("factor_scores 含空因子名"));
            }
            if !names.insert(name.as_str()) {
                return Err(ModelError::invalid_output(format!(
                    "{} factor_scores 重复: {name}",
                    self.symbol
                )));
            }
            if !score.is_finite() || !(-1.0..=1.0).contains(score) {
                return Err(ModelError::invalid_output(format!(
                    "{} factor {name} score 越界: {score}",
                    self.symbol
                )));
            }
        }
        match (&self.plan_band, self.action) {
            (None, _) => {}
            (Some(_), Action::Flat) => {
                return Err(ModelError::invalid_output(format!(
                    "{} flat 信号不应带交易计划",
                    self.symbol
                )));
            }
            (Some(plan), _) => {
                for (name, band, positive) in [
                    ("target_atr_band", plan.target_atr_band, true),
                    ("stop_atr_band", plan.stop_atr_band, true),
                    ("reward_risk_band", plan.reward_risk_band, true),
                    ("entry_offset_atr_band", plan.entry_offset_atr_band, false),
                ] {
                    let [low, high] = band;
                    let ordered = low.is_finite() && high.is_finite() && low <= high;
                    let sign_ok = if positive { low > 0.0 } else { high <= 0.0 };
                    if !(ordered && sign_ok) {
                        return Err(ModelError::invalid_output(format!(
                            "{} plan.{name} 非法: {band:?}",
                            self.symbol
                        )));
                    }
                }
                let [min_bars, max_bars] = plan.expected_hold_bars_band;
                if min_bars < 1 || min_bars > max_bars {
                    return Err(ModelError::invalid_output(format!(
                        "{} plan.expected_hold_bars_band 非法: {:?}",
                        self.symbol, plan.expected_hold_bars_band
                    )));
                }
                if !(0.0..=1.0).contains(&plan.timing_score) {
                    return Err(ModelError::invalid_output(format!(
                        "{} plan.timing_score 越界",
                        self.symbol
                    )));
                }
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
    /// 输出该批信号的模型版本，例如 `nq-godkiller-1.0.0`。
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

/// 模型权重文件引用；权重本体放在模型版本目录，不塞进 manifest。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelWeightsRef {
    /// 版本目录内的文件名，例如 `weights.json`；不允许路径分隔符。
    pub file: String,
    /// 权重文件内容的 SHA256，小写十六进制。
    pub sha256: String,
    /// 权重格式标识，例如 `nq-seq-tcn-v1`。
    pub format: String,
}

impl ModelWeightsRef {
    pub fn validate(&self) -> Result<(), ModelError> {
        let file = self.file.trim();
        if file.is_empty()
            || file == "."
            || file == ".."
            || file.contains('/')
            || file.contains('\\')
        {
            return Err(ModelError::invalid_output(
                "weights.file 必须是版本目录内的文件名",
            ));
        }
        let sha = self.sha256.trim();
        if sha.len() != 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ModelError::invalid_output(
                "weights.sha256 必须是 64 位十六进制",
            ));
        }
        if self.format.trim().is_empty() {
            return Err(ModelError::invalid_output("weights.format 为空"));
        }
        Ok(())
    }
}

/// 模型版本 manifest，存放在模型目录与 `model_versions.manifest_json`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelManifest {
    /// 模型名，例如 `nq-godkiller`。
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
    /// 可执行文件名（不含路径），例如 `nq-godkiller`。
    pub entrypoint: String,
    /// 允许的依赖包名，构建器按白名单校验。
    pub dependencies: Vec<String>,
    /// 模型参数（此前 AI 可调的 `strategy` 字段），不包含全局风控。
    pub parameters: BTreeMap<String, f64>,
    /// 可选权重文件引用；旧 manifest 缺省为 `None`。
    #[serde(default)]
    pub weights: Option<ModelWeightsRef>,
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
        if self.sdk_version != SDK_VERSION {
            return Err(ModelError::invalid_output(format!(
                "manifest sdk_version 不兼容: {}（当前 SDK {SDK_VERSION}）",
                self.sdk_version
            )));
        }
        if self.entrypoint.contains('/') || self.entrypoint.contains('\\') {
            return Err(ModelError::invalid_output(
                "manifest entrypoint 不允许包含路径",
            ));
        }
        if let Some(weights) = &self.weights {
            weights.validate()?;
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
            quote_volume: 0.0,
            taker_buy_quote_volume: 0.0,
        }
    }

    fn frame(as_of: i64) -> FeatureFrame {
        FeatureFrame {
            as_of,
            mode: "live".into(),
            symbols: vec![SymbolFeatures {
                symbol: "BTCUSDT".into(),
                candles_1h: vec![bar(as_of - 3_600_000, 100.0)],
                book_imbalance: Some(0.1),
                taker_buy_sell_delta: Some(0.2),
                cvd_usd: Some(12_345.0),
                spread_pct: Some(0.015),
                depth_usd: Some(50_000.0),
                quote_volume_24h: Some(1e9),
                listing_age_days: Some(365),
                cross_section_rank: Some(0.9),
                cross_section_zscore: Some(1.4),
                ..Default::default()
            }],
            market: MarketContext {
                regime: "trend_up".into(),

                btc_return_24h: Some(1.2),
                universe_size: 1,
                median_spread_pct: Some(0.02),
            },
            ..Default::default()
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
        frame.symbols[0]
            .candles_1h
            .push(bar(frame.as_of + 1, 101.0));
        let error = frame.validate().unwrap_err();
        assert_eq!(error.code, ModelErrorCode::InvalidFrame);
        assert!(error.message.contains("未来 bar"));
    }

    #[test]
    fn out_of_range_scores_are_rejected() {
        let signal = Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 1.5,
            consensus_confidence_x50: 10.0,
            horizon_bars: 8,
            max_hold_minutes: 480,
            direction_probs: [0.6, 0.3, 0.1],
            direction_strength: 2,
            stop_atr_band: [1.8, 2.2],
            factor_scores: vec![("trend".into(), 0.8)],
            plan_band: None,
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
            score: 0.9,
            consensus_confidence_x50: 0.0,
            horizon_bars: 0,
            max_hold_minutes: 0,
            direction_probs: [0.2, 0.2, 0.6],
            direction_strength: 0,
            stop_atr_band: [0.0, 0.0],
            factor_scores: vec![],
            plan_band: None,
        };
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn direction_probs_must_sum_to_one_when_present() {
        let mut signal = Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 0.7,
            consensus_confidence_x50: 10.0,
            horizon_bars: 8,
            max_hold_minutes: 480,
            direction_probs: [0.6, 0.3, 0.1],
            direction_strength: 2,
            stop_atr_band: [1.8, 2.2],
            factor_scores: vec![],
            plan_band: None,
        };
        assert!(signal.validate().is_ok());
        signal.direction_probs = [0.6, 0.6, 0.1];
        assert!(signal.validate().is_err());
        signal.direction_strength = 4;
        assert!(signal.validate().is_err());
    }

    #[test]
    fn batch_must_match_frame_and_version() {
        let batch = SignalBatch {
            as_of: 1,
            model_version: "nq-godkiller-1.0.0".into(),
            signals: vec![],
        };
        assert!(batch.validate(1, "nq-godkiller-1.0.0").is_ok());
        assert_eq!(
            batch.validate(2, "nq-godkiller-1.0.0").unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
        assert_eq!(
            batch.validate(1, "nq-godkiller-1.0.1").unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }

    #[test]
    fn manifest_rejects_path_in_entrypoint() {
        let manifest = ModelManifest {
            model_name: "nq-godkiller".into(),
            role: "signal_generation".into(),
            version: "1.0.0".into(),
            sdk_version: SDK_VERSION.into(),
            description: "test".into(),
            entrypoint: "../evil".into(),
            dependencies: vec!["serde".into()],
            parameters: BTreeMap::new(),
            weights: None,
        };
        assert_eq!(
            manifest.validate().unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }

    #[test]
    fn manifest_requires_exact_sdk_version() {
        let mut manifest = ModelManifest {
            model_name: "nq-godkiller".into(),
            role: "signal_generation".into(),
            version: "1.0.0".into(),
            sdk_version: SDK_VERSION.into(),
            description: "test".into(),
            entrypoint: "nq-godkiller".into(),
            dependencies: vec!["serde".into()],
            parameters: BTreeMap::new(),
            weights: None,
        };
        assert!(manifest.validate().is_ok());
        for incompatible in ["1.1.0", "1.3.0", "2.0.0"] {
            manifest.sdk_version = incompatible.into();
            let error = manifest.validate().unwrap_err();
            assert_eq!(error.code, ModelErrorCode::InvalidOutput);
            assert!(error.message.contains(incompatible), "{}", error.message);
        }
    }

    #[test]
    fn bundled_model_manifest_matches_sdk_version() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../models/nq-godkiller/1.0.0/manifest.json");
        let text = std::fs::read_to_string(&path).unwrap();
        let manifest: ModelManifest = serde_json::from_str(&text).unwrap();
        assert_eq!(manifest.sdk_version, SDK_VERSION);
        manifest.validate().unwrap();
    }

    #[test]
    fn manifest_weights_are_optional_and_validated() {
        let mut manifest = ModelManifest {
            model_name: "nq-godkiller".into(),
            role: "signal_generation".into(),
            version: "1.0.0".into(),
            sdk_version: SDK_VERSION.into(),
            description: "test".into(),
            entrypoint: "nq-godkiller".into(),
            dependencies: vec!["serde".into()],
            parameters: BTreeMap::new(),
            weights: None,
        };
        assert!(manifest.validate().is_ok());

        manifest.weights = Some(ModelWeightsRef {
            file: "weights.json".into(),
            sha256: "a".repeat(64),
            format: "nq-seq-tcn-v1".into(),
        });
        assert!(manifest.validate().is_ok());

        manifest.weights = Some(ModelWeightsRef {
            file: "../weights.json".into(),
            sha256: "a".repeat(64),
            format: "nq-seq-tcn-v1".into(),
        });
        assert_eq!(
            manifest.validate().unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );

        manifest.weights = Some(ModelWeightsRef {
            file: "weights.json".into(),
            sha256: "not-a-sha".into(),
            format: "nq-seq-tcn-v1".into(),
        });
        assert_eq!(
            manifest.validate().unwrap_err().code,
            ModelErrorCode::InvalidOutput
        );
    }

    fn long_signal_with_plan(plan: Option<PlanBand>) -> Signal {
        Signal {
            symbol: "BTCUSDT".into(),
            action: Action::Long,
            score: 0.7,
            consensus_confidence_x50: 12.0,
            horizon_bars: 8,
            max_hold_minutes: 480,
            direction_probs: [0.6, 0.3, 0.1],
            direction_strength: 2,
            stop_atr_band: [1.8, 2.2],
            factor_scores: vec![("trend".into(), 0.8)],
            plan_band: plan,
        }
    }

    fn valid_plan() -> PlanBand {
        PlanBand {
            target_atr_band: [2.4, 3.6],
            entry_offset_atr_band: [-0.3, 0.0],
            stop_atr_band: [1.8, 2.2],
            expected_hold_bars_band: [3, 7],
            reward_risk_band: [1.2, 1.8],
            timing_score: 0.6,
        }
    }

    #[test]
    fn plan_is_optional_and_backward_compatible() {
        // 旧 JSON 带精确价格字段、没有 plan_band 时必须照常反序列化（未知字段忽略）。
        let json = r#"{"symbol":"BTCUSDT","action":"long","score":0.7,"consensus_confidence_x50":12.0,
            "horizon_bars":8,"stop_distance_pct":1.5,"invalidation_price":98.5,
            "max_hold_minutes":480,"factor_scores":[["trend",0.8]]}"#;
        let signal: Signal = serde_json::from_str(json).unwrap();
        assert!(signal.plan_band.is_none());
        assert!(signal.validate().is_ok());
        // 没有计划时序列化不应出现 plan_band 键。
        let text = serde_json::to_string(&signal).unwrap();
        assert!(!text.contains("\"plan_band\""), "{text}");
    }

    #[test]
    fn valid_plan_passes_and_roundtrips() {
        let signal = long_signal_with_plan(Some(valid_plan()));
        assert!(signal.validate().is_ok());
        let decoded: Signal =
            serde_json::from_str(&serde_json::to_string(&signal).unwrap()).unwrap();
        assert_eq!(decoded, signal);
    }

    #[test]
    fn plan_bands_must_be_ordered_and_signed() {
        let mut plan = valid_plan();
        plan.target_atr_band = [3.6, 2.4]; // 下沿大于上沿
        assert!(long_signal_with_plan(Some(plan)).validate().is_err());

        let mut plan = valid_plan();
        plan.entry_offset_atr_band = [-0.3, 0.5]; // 入场偏移必须 ≤ 0
        assert!(long_signal_with_plan(Some(plan)).validate().is_err());

        let mut plan = valid_plan();
        plan.target_atr_band = [0.0, 2.0]; // 目标距离必须为正
        assert!(long_signal_with_plan(Some(plan)).validate().is_err());

        let mut short = long_signal_with_plan(Some(valid_plan()));
        short.action = Action::Short;
        assert!(short.validate().is_ok(), "区间计划与方向无关");
    }

    #[test]
    fn plan_fields_are_range_checked() {
        for mutate in [
            (|plan: &mut PlanBand| plan.expected_hold_bars_band = [0, 5]) as fn(&mut PlanBand),
            |plan| plan.expected_hold_bars_band = [7, 3],
            |plan| plan.timing_score = 1.5,
            |plan| plan.reward_risk_band = [0.0, 1.0],
            |plan| plan.stop_atr_band = [f64::NAN, 1.0],
        ] {
            let mut plan = valid_plan();
            mutate(&mut plan);
            assert!(long_signal_with_plan(Some(plan)).validate().is_err());
        }
    }

    #[test]
    fn flat_signal_must_not_carry_plan() {
        let mut signal = long_signal_with_plan(Some(valid_plan()));
        signal.action = Action::Flat;
        let error = signal.validate().unwrap_err();
        assert!(error.message.contains("flat"), "{error}");
    }

    #[test]
    fn frame_extras_roundtrip_and_validate() {
        let mut frame = frame(1_800_000_000_000);
        frame
            .extras
            .entry("BTCUSDT".into())
            .or_default()
            .insert("vpin".into(), 0.42);
        frame
            .extras
            .entry(MARKET_EXTRAS_KEY.into())
            .or_default()
            .insert("fear_greed".into(), 55.0);
        assert!(frame.validate().is_ok());
        let decoded: FeatureFrame =
            serde_json::from_str(&serde_json::to_string(&frame).unwrap()).unwrap();
        assert_eq!(decoded, frame);

        frame
            .extras
            .get_mut("BTCUSDT")
            .unwrap()
            .insert("vpin".into(), f64::INFINITY);
        assert_eq!(
            frame.validate().unwrap_err().code,
            ModelErrorCode::InvalidFrame
        );
    }

    #[test]
    fn footprints_roundtrip_and_validate() {
        let mut base = frame(1_800_000_000_000);
        base.footprints.insert(
            "BTCUSDT".into(),
            vec![FootprintLevel {
                price: 100.0,
                buy_usd: 12_000.0,
                sell_usd: 3_000.0,
            }],
        );
        assert!(base.validate().is_ok());
        let decoded: FeatureFrame =
            serde_json::from_str(&serde_json::to_string(&base).unwrap()).unwrap();
        assert_eq!(decoded, base);

        for mutate in [
            (|level: &mut FootprintLevel| level.price = 0.0) as fn(&mut FootprintLevel),
            |level| level.buy_usd = -1.0,
            |level| level.sell_usd = f64::NAN,
        ] {
            let mut bad = frame(1_800_000_000_000);
            let mut level = FootprintLevel {
                price: 100.0,
                buy_usd: 1.0,
                sell_usd: 1.0,
            };
            mutate(&mut level);
            bad.footprints.insert("BTCUSDT".into(), vec![level]);
            assert_eq!(
                bad.validate().unwrap_err().code,
                ModelErrorCode::InvalidFrame
            );
        }

        let mut many = frame(1_800_000_000_000);
        many.footprints.insert(
            "BTCUSDT".into(),
            vec![
                FootprintLevel {
                    price: 100.0,
                    buy_usd: 1.0,
                    sell_usd: 1.0,
                };
                MAX_FOOTPRINT_LEVELS + 1
            ],
        );
        assert!(many.validate().is_err());
    }

    #[test]
    fn frame_without_footprints_omits_the_field() {
        let frame = frame(1_800_000_000_000);
        let text = serde_json::to_string(&frame).unwrap();
        assert!(!text.contains("footprints"), "{text}");
    }

    #[test]
    fn frame_without_extras_omits_the_field() {
        let frame = frame(1_800_000_000_000);
        let text = serde_json::to_string(&frame).unwrap();
        assert!(!text.contains("extras"), "{text}");
        let decoded: FeatureFrame = serde_json::from_str(&text).unwrap();
        assert!(decoded.extras.is_empty());
    }
}
