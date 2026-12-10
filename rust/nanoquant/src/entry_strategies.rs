//! 多策略独立评估：每轮对每个标的分别判断，任一策略通过即可进入开仓链路。
//!
//! 策略之间不共享打分，也不要求共振；这里只负责产出候选信号，
//! 后续的仓位计算、败率门禁、新闻否决、AI 复核与硬风控仍由 runtime 统一执行。

use serde_json::{json, Value};

use crate::providers::CandleSnapshot;

/// 策略枚举。`name()` 会写进信号审计与成交的 `strategy_type`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrategyKind {
    NqQxqy,
    Trend,
    Tsmom,
    RegimeSwitch,
    VolatilityBreakout,
    TrendPullback,
    Breakout,
    MeanReversion,
    CrossSection,
    CarryFunding,
    OrderFlow,
    FlowAbsorption,
    QuarterHour,
    NewsEvent,
    LiquidationReversal,
    /// 8 个内置因子加权合成的独立候选，不修改其他策略的分数。
    CompositeFactor,
}

/// 同族策略只保留最高分，避免趋势/突破/均值回归/订单流重复开仓。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrategyFamily {
    Combined,
    Momentum,
    Breakout,
    MeanReversion,
    RelativeValue,
    Carry,
    Flow,
    News,
    Liquidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarketRegime {
    #[default]
    Neutral,
    RiskOn,
    RiskOff,
}

impl StrategyKind {
    pub const ALL: [StrategyKind; 16] = [
        StrategyKind::NqQxqy,
        StrategyKind::Trend,
        StrategyKind::Tsmom,
        StrategyKind::RegimeSwitch,
        StrategyKind::VolatilityBreakout,
        StrategyKind::TrendPullback,
        StrategyKind::Breakout,
        StrategyKind::MeanReversion,
        StrategyKind::CrossSection,
        StrategyKind::CarryFunding,
        StrategyKind::OrderFlow,
        StrategyKind::FlowAbsorption,
        StrategyKind::QuarterHour,
        StrategyKind::NewsEvent,
        StrategyKind::LiquidationReversal,
        StrategyKind::CompositeFactor,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::NqQxqy => "nq_qxqy",
            Self::Trend => "trend",
            Self::Tsmom => "tsmom",
            Self::RegimeSwitch => "regime_switch",
            Self::VolatilityBreakout => "volatility_breakout",
            Self::TrendPullback => "trend_pullback",
            Self::Breakout => "breakout",
            Self::MeanReversion => "mean_reversion",
            Self::CrossSection => "cross_section",
            Self::CarryFunding => "carry_funding",
            Self::OrderFlow => "order_flow",
            Self::FlowAbsorption => "flow_absorption",
            Self::QuarterHour => "quarter_hour",
            Self::NewsEvent => "news_event",
            Self::LiquidationReversal => "liquidation_reversal",
            Self::CompositeFactor => "composite_factor",
        }
    }

    pub fn family(self) -> StrategyFamily {
        match self {
            Self::NqQxqy => StrategyFamily::Combined,
            Self::Trend | Self::Tsmom | Self::TrendPullback => StrategyFamily::Momentum,
            Self::Breakout | Self::VolatilityBreakout => StrategyFamily::Breakout,
            Self::MeanReversion | Self::RegimeSwitch => StrategyFamily::MeanReversion,
            Self::CrossSection => StrategyFamily::RelativeValue,
            Self::CarryFunding => StrategyFamily::Carry,
            Self::OrderFlow | Self::FlowAbsorption | Self::QuarterHour => StrategyFamily::Flow,
            Self::NewsEvent => StrategyFamily::News,
            Self::LiquidationReversal => StrategyFamily::Liquidation,
            Self::CompositeFactor => StrategyFamily::Combined,
        }
    }

    /// 同分时的优先级：事件类优先，其次突破/趋势，最后均值回归与订单流。
    pub fn priority(self) -> u8 {
        match self {
            Self::NewsEvent => 70,
            Self::LiquidationReversal => 65,
            Self::QuarterHour => 60,
            Self::Breakout => 55,
            Self::VolatilityBreakout => 54,
            Self::Trend => 53,
            Self::Tsmom => 52,
            Self::TrendPullback => 50,
            Self::RegimeSwitch => 48,
            Self::CrossSection => 45,
            Self::FlowAbsorption => 44,
            Self::CarryFunding => 42,
            Self::MeanReversion => 40,
            Self::OrderFlow => 35,
            Self::NqQxqy => 30,
            // 与模型同族；同分时让模型优先，综合因子作为补充候选。
            Self::CompositeFactor => 29,
        }
    }
}

/// 单个策略的开关、最低分与阈值参数。
#[derive(Debug, Clone)]
pub struct StrategyCfg {
    pub enabled: bool,
    pub min_score: f64,
    pub params: Value,
}

impl StrategyCfg {
    pub fn f64_of(&self, key: &str, default: f64) -> f64 {
        self.params
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(default)
    }

    pub fn i64_of(&self, key: &str, default: i64) -> i64 {
        self.params
            .get(key)
            .and_then(Value::as_i64)
            .unwrap_or(default)
    }
}

/// `strategy.ensemble` 配置；缺省时全部策略开启，保证部署后立即生效。
#[derive(Debug, Clone)]
pub struct EnsembleConfig {
    pub enabled: bool,
    /// ensemble 根节点参数：全局修正系数、综合因子权重等。
    pub params: Value,
    pub strategies: Vec<(StrategyKind, StrategyCfg)>,
}

impl EnsembleConfig {
    pub fn from_strategy(strategy: &Value) -> Self {
        let root = &strategy["ensemble"];
        let enabled = root["enabled"].as_bool().unwrap_or(true);
        // 各策略 min_score 相同的不再重复配置：缺省继承 ensemble.min_score。
        let default_min_score = root["min_score"].as_f64().unwrap_or(0.55).clamp(0.0, 1.0);
        let mut strategies = Vec::with_capacity(StrategyKind::ALL.len());
        for kind in StrategyKind::ALL {
            let item = &root[kind.name()];
            strategies.push((
                kind,
                StrategyCfg {
                    enabled: item["enabled"].as_bool().unwrap_or(true),
                    min_score: item["min_score"]
                        .as_f64()
                        .unwrap_or(default_min_score)
                        .clamp(0.0, 1.0),
                    params: item.clone(),
                },
            ));
        }
        Self {
            enabled,
            params: root.clone(),
            strategies,
        }
    }

    /// 读取 ensemble 根节点的数值参数，缺失或非法时用默认值。
    pub fn global_f64(&self, key: &str, default: f64) -> f64 {
        self.params
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(default)
    }

    pub fn cfg(&self, kind: StrategyKind) -> &StrategyCfg {
        self.strategies
            .iter()
            .find(|(name, _)| *name == kind)
            .map(|(_, cfg)| cfg)
            .expect("strategy config must exist")
    }

    pub fn active(&self, kind: StrategyKind) -> bool {
        self.enabled && self.cfg(kind).enabled
    }
}

#[derive(Debug, Clone, Default)]
pub struct FlowInput {
    pub imbalance: Option<f64>,
    pub taker_delta: Option<f64>,
    pub cvd_usd: Option<f64>,
    /// 最近 5 分钟 VPIN，越高代表订单流毒性越强。
    pub vpin: Option<f64>,
    /// 最近 5 分钟 footprint 前几档主动买卖额。
    pub footprint: Vec<crate::book_stream::FootprintLevel>,
}

#[derive(Debug, Clone)]
pub struct NewsInput {
    pub side: &'static str,
    pub score: f64,
    pub title: String,
    pub importance: i64,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct ModelSignalInput {
    pub side: &'static str,
    pub score: f64,
}

/// 真实清算流累计值；仅在行情 WS 已订阅 forceOrder 时可信。
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct LiquidationInput {
    pub long_usd_5m: f64,
    pub short_usd_5m: f64,
    pub long_usd_15m: f64,
    pub short_usd_15m: f64,
    pub count_15m: usize,
    pub last_ts_ms: i64,
}

/// 盘口大单墙摘要。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct WallInput {
    pub usd: Option<f64>,
    pub distance_pct: Option<f64>,
    pub ratio: Option<f64>,
}

/// 当日清算密集区在现价上下的最近距离与金额。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct LiquidationClusterInput {
    pub above_pct: Option<f64>,
    pub below_pct: Option<f64>,
    pub above_usd: Option<f64>,
    pub below_usd: Option<f64>,
}

/// 稳定币供应、MVRV、美元指数、美债收益率与 VIX 的日频宏观输入。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct MacroInput {
    pub stablecoin_change_7d_pct: Option<f64>,
    pub btc_mvrv: Option<f64>,
    pub dxy_change_5d_pct: Option<f64>,
    pub us10y_change_bp: Option<f64>,
    pub vix: Option<f64>,
}

/// 外部行情上下文；所有字段都可选，缺失时策略退回原有规则。
#[derive(Debug, Clone, Copy, Default)]
pub struct MarketContextInput {
    /// 恐惧贪婪指数 0-100。
    pub fear_greed: Option<f64>,
    /// 全局（散户）多空账户比。
    pub global_long_short_ratio: Option<f64>,
    /// 主动买入/卖出成交量比（1h）。
    pub taker_buy_sell_ratio: Option<f64>,
    /// 主动买入/卖出成交量比（5m）。
    pub taker_buy_sell_ratio_fast: Option<f64>,
    /// 标记价相对指数价的基差百分比。
    pub basis_pct: Option<f64>,
    /// 真实清算流是否已连接；连接后不再使用 OI+价格代理。
    pub liquidation_ready: bool,
    pub liquidation: Option<LiquidationInput>,
    pub liquidation_cluster: LiquidationClusterInput,
    pub bid_wall: WallInput,
    pub ask_wall: WallInput,
    pub macro_context: MacroInput,
    /// 全池收益的平均两两相关性；高值代表宏观驱动。
    pub average_correlation: Option<f64>,
    /// 候选标的与 BTC 的收益相关性。
    pub btc_correlation: Option<f64>,
}

/// 因子信号：只携带名称与有符号分数，供综合因子候选合成使用。
///
/// 正分看多、负分看空；缺失的因子表示本轮没有足够数据或未达阈值。
/// 这些因子不会修改其他策略的分数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactorSignal {
    pub name: &'static str,
    pub score: f64,
}

pub struct StrategyInput<'a> {
    pub candles: &'a [CandleSnapshot],
    pub candles_4h: &'a [CandleSnapshot],
    pub atr_pct: f64,
    pub vol_ratio: f64,
    pub spread_bps: f64,
    pub quote_volume: f64,
    pub oi_change_pct: f64,
    pub oi_change_4h_pct: Option<f64>,
    pub range_pos_24h: f64,
    pub prior_24h_trend_pct: f64,
    pub return_24h_pct: Option<f64>,
    pub atr_pct_24h: Option<f64>,
    pub btc_return_24h: Option<f64>,
    pub cross_section_rank: Option<f64>,
    pub cross_section_zscore: Option<f64>,
    pub universe_size: usize,
    pub vol_rank: Option<f64>,
    pub funding_rate: Option<f64>,
    pub funding_percentile: Option<f64>,
    pub interval_hours: f64,
    pub now_sec: i64,
    pub atr_percentile: Option<f64>,
    pub bb_width_percentile: Option<f64>,
    pub breadth_pct: Option<f64>,
    pub market_regime: MarketRegime,
    pub flow: FlowInput,
    pub news: Option<NewsInput>,
    pub model_signal: Option<ModelSignalInput>,
    pub context: MarketContextInput,
    /// 信号模型的 8 个内置因子；只有综合因子候选消费，其他策略不受影响。
    pub factor_signals: &'a [FactorSignal],
}

#[derive(Debug, Clone)]
pub struct StrategySignal {
    pub strategy: StrategyKind,
    pub side: &'static str,
    pub score: f64,
    pub reason: String,
    pub features: Value,
}

impl StrategySignal {
    fn new(
        strategy: StrategyKind,
        side: &'static str,
        score: f64,
        reason: String,
        features: Value,
    ) -> Self {
        Self {
            strategy,
            side,
            score: if score.is_finite() {
                score.clamp(0.0, 1.0)
            } else {
                0.0
            },
            reason,
            features,
        }
    }
}

/// 综合因子的固定权重；8 个因子先按该权重加权平均，再作为独立候选参与竞争。
/// 运行时可由 `ensemble.weight_<因子名>` 覆盖。
const COMPOSITE_FACTOR_WEIGHTS: [(&str, f64); 8] = [
    ("trend", 0.20),
    ("mean_reversion", 0.15),
    ("cross_section", 0.15),
    ("breakout", 0.15),
    ("carry_funding", 0.10),
    ("flow", 0.10),
    ("reversal", 0.075),
    ("volume_vol", 0.075),
];
/// 至少覆盖 40% 的因子权重才生成综合候选，避免一两个弱因子决定方向。
const COMPOSITE_MIN_COVERAGE: f64 = 0.40;
/// 加权平均绝对值低于该阈值时视为没有方向。
const COMPOSITE_MIN_SCORE: f64 = 0.15;

/// 把 8 个内置因子加权合成一个独立候选；不修改任何策略的评分。
fn composite_factor(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let mut weighted = 0.0;
    let mut coverage = 0.0;
    let mut used = Vec::new();
    for (name, default_weight) in COMPOSITE_FACTOR_WEIGHTS {
        // 显式列出配置键，保证配置审计能确认每个权重都已接线。
        let key = match name {
            "trend" => "weight_trend",
            "mean_reversion" => "weight_mean_reversion",
            "cross_section" => "weight_cross_section",
            "breakout" => "weight_breakout",
            "carry_funding" => "weight_carry_funding",
            "flow" => "weight_flow",
            "reversal" => "weight_reversal",
            "volume_vol" => "weight_volume_vol",
            _ => "weight_unknown",
        };
        let weight = cfg.f64_of(key, default_weight).max(0.0);
        let Some(factor) = input
            .factor_signals
            .iter()
            .find(|factor| factor.name == name)
        else {
            continue;
        };
        weighted += factor.score * weight;
        coverage += weight;
        used.push(json!({
            "name": name,
            "score": (factor.score * 100.0).round() / 100.0,
        }));
    }
    if coverage < cfg.f64_of("min_coverage", COMPOSITE_MIN_COVERAGE) {
        return None;
    }
    let composite = (weighted / coverage).clamp(-1.0, 1.0);
    if composite.abs() < cfg.f64_of("direction_min_score", COMPOSITE_MIN_SCORE) {
        return None;
    }
    let side = if composite > 0.0 { "long" } else { "short" };
    Some(StrategySignal::new(
        StrategyKind::CompositeFactor,
        side,
        composite.abs(),
        format!("综合因子 {composite:+.2}（覆盖 {:.0}%）", coverage * 100.0),
        json!({
            "composite": (composite * 100.0).round() / 100.0,
            "coverage": (coverage * 100.0).round() / 100.0,
            "factors": used,
        }),
    ))
}

/// 评估所有启用的策略；返回分数达到各自 `min_score` 的信号。
pub fn evaluate(input: &StrategyInput<'_>, cfg: &EnsembleConfig) -> Vec<StrategySignal> {
    if !cfg.enabled {
        return Vec::new();
    }
    let mut out = Vec::new();
    if cfg.active(StrategyKind::NqQxqy) {
        if let Some(model) = &input.model_signal {
            let score = model.score.clamp(0.0, 1.0);
            out.push(StrategySignal::new(
                StrategyKind::NqQxqy,
                model.side,
                score,
                format!("nq-qxqy 模型方向 {}", model.side),
                json!({"source": "nq_qxqy", "model_score": score}),
            ));
        }
    }
    if cfg.active(StrategyKind::CompositeFactor) {
        if let Some(signal) = composite_factor(input, cfg.cfg(StrategyKind::CompositeFactor)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::TrendPullback) {
        if let Some(signal) = trend_pullback(input, cfg.cfg(StrategyKind::TrendPullback)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::Trend) {
        if let Some(signal) = factor_trend(input, cfg.cfg(StrategyKind::Trend)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::Tsmom) {
        if let Some(signal) = tsmom(input, cfg.cfg(StrategyKind::Tsmom)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::RegimeSwitch) {
        if let Some(signal) = regime_switch(input, cfg.cfg(StrategyKind::RegimeSwitch)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::VolatilityBreakout) {
        if let Some(signal) = volatility_breakout(input, cfg.cfg(StrategyKind::VolatilityBreakout))
        {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::CrossSection) {
        if let Some(signal) = factor_cross_section(input, cfg.cfg(StrategyKind::CrossSection)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::CarryFunding) {
        if let Some(signal) = factor_carry_funding(input, cfg.cfg(StrategyKind::CarryFunding)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::Breakout) {
        if let Some(signal) = breakout(input, cfg.cfg(StrategyKind::Breakout)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::MeanReversion) {
        if let Some(signal) = mean_reversion(input, cfg.cfg(StrategyKind::MeanReversion)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::OrderFlow) {
        if let Some(signal) = order_flow(input, cfg.cfg(StrategyKind::OrderFlow)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::FlowAbsorption) {
        if let Some(signal) = flow_absorption(input, cfg.cfg(StrategyKind::FlowAbsorption)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::QuarterHour) {
        if let Some(signal) = quarter_hour(input, cfg.cfg(StrategyKind::QuarterHour)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::NewsEvent) {
        if let Some(signal) = news_event(input, cfg.cfg(StrategyKind::NewsEvent)) {
            out.push(signal);
        }
    }
    if cfg.active(StrategyKind::LiquidationReversal) {
        if let Some(signal) =
            liquidation_reversal(input, cfg.cfg(StrategyKind::LiquidationReversal))
        {
            out.push(signal);
        }
    }
    // 行情上下文修正：risk-off 压制多单、risk-on 压制空单；极端波动降置信度。
    // 所有系数与阈值都从 ensemble 根节点读取，缺省值保持原有行为。
    let regime_multiplier = |side: &str| -> f64 {
        match input.market_regime {
            MarketRegime::RiskOff if side == "long" => cfg.global_f64("regime_risk_off_mult", 0.80),
            MarketRegime::RiskOn if side == "short" => cfg.global_f64("regime_risk_on_mult", 0.80),
            _ => 1.0,
        }
    };
    let atr_pctile = input.atr_percentile.unwrap_or(0.5);
    let bb_pctile = input.bb_width_percentile.unwrap_or(0.5);
    // 两个波动指标只取较高者做一次修正，避免重复惩罚。
    let volatility_multiplier =
        if atr_pctile.max(bb_pctile) > cfg.global_f64("volatility_extreme_pctile", 0.9) {
            cfg.global_f64("volatility_extreme_mult", 0.90)
        } else if atr_pctile < cfg.global_f64("volatility_low_pctile", 0.1) {
            cfg.global_f64("volatility_low_mult", 0.95)
        } else {
            1.0
        };
    // 情绪极端时做逆向降温：极度贪婪压多单、极度恐惧压空单。
    let fear_greed_multiplier = |side: &str| -> f64 {
        let high = cfg.global_f64("fear_greed_extreme_high", 85.0);
        let low = cfg.global_f64("fear_greed_extreme_low", 15.0);
        let mult = cfg.global_f64("fear_greed_mult", 0.90);
        match (input.context.fear_greed, side) {
            (Some(value), "long") if value >= high => mult,
            (Some(value), "short") if value <= low => mult,
            _ => 1.0,
        }
    };
    // 散户多空账户比越高，多单越拥挤；只做软修正，不改变方向。
    let crowd_bias = input
        .context
        .global_long_short_ratio
        .map(|ratio| {
            ((ratio - 1.0) / cfg.global_f64("crowd_bias_scale", 1.5).max(0.1)).clamp(-1.0, 1.0)
        })
        .unwrap_or(0.0);
    let crowd_weight = cfg.global_f64("crowd_bias_weight", 0.08).max(0.0);
    let crowd_min = cfg.global_f64("crowd_mult_min", 0.92);
    let crowd_max = cfg.global_f64("crowd_mult_max", 1.08);
    let crowd_multiplier = |side: &str| -> f64 {
        match side {
            "long" => (1.0 - crowd_weight * crowd_bias).clamp(crowd_min, crowd_max),
            "short" => (1.0 + crowd_weight * crowd_bias).clamp(crowd_min, crowd_max),
            _ => 1.0,
        }
    };
    // 日频宏观只做风险开关：至少两个指标同向才生效，避免单指标噪声。
    let macro_context = input.context.macro_context;
    let stablecoin_drop = cfg.global_f64("macro_stablecoin_drop_pct", 1.0);
    let mvrv_high = cfg.global_f64("macro_mvrv_high", 3.5);
    let dxy_rise = cfg.global_f64("macro_dxy_rise_pct", 1.0);
    let us10y_rise = cfg.global_f64("macro_us10y_rise_bp", 20.0);
    let vix_high = cfg.global_f64("macro_vix_high", 30.0);
    let stablecoin_rise = cfg.global_f64("macro_stablecoin_rise_pct", 1.0);
    let mvrv_low = cfg.global_f64("macro_mvrv_low", 1.5);
    let dxy_drop = cfg.global_f64("macro_dxy_drop_pct", 1.0);
    let vix_low = cfg.global_f64("macro_vix_low", 20.0);
    let risk_off_votes = [
        macro_context
            .stablecoin_change_7d_pct
            .is_some_and(|value| value <= -stablecoin_drop),
        macro_context
            .btc_mvrv
            .is_some_and(|value| value >= mvrv_high),
        macro_context
            .dxy_change_5d_pct
            .is_some_and(|value| value >= dxy_rise),
        macro_context
            .us10y_change_bp
            .is_some_and(|value| value >= us10y_rise),
        macro_context.vix.is_some_and(|value| value >= vix_high),
    ]
    .into_iter()
    .filter(|hit| *hit)
    .count();
    let risk_on_votes = [
        macro_context
            .stablecoin_change_7d_pct
            .is_some_and(|value| value >= stablecoin_rise),
        macro_context
            .btc_mvrv
            .is_some_and(|value| value <= mvrv_low),
        macro_context
            .dxy_change_5d_pct
            .is_some_and(|value| value <= -dxy_drop),
        macro_context.vix.is_some_and(|value| value <= vix_low),
    ]
    .into_iter()
    .filter(|hit| *hit)
    .count();
    let macro_vote_threshold = cfg.global_f64("macro_vote_threshold", 2.0).max(1.0) as usize;
    let macro_multiplier = |side: &str| -> f64 {
        match side {
            "long" if risk_off_votes >= macro_vote_threshold => {
                cfg.global_f64("macro_risk_off_long_mult", 0.90)
            }
            "short" if risk_on_votes >= macro_vote_threshold => {
                cfg.global_f64("macro_risk_on_short_mult", 0.95)
            }
            _ => 1.0,
        }
    };
    let mvrv_extreme_high = cfg.global_f64("mvrv_extreme_high", 4.0);
    let mvrv_extreme_low = cfg.global_f64("mvrv_extreme_low", 1.0);
    let mvrv_multiplier = |side: &str| -> f64 {
        match (macro_context.btc_mvrv, side) {
            (Some(value), "long") if value >= mvrv_extreme_high => {
                cfg.global_f64("mvrv_high_long_mult", 0.85)
            }
            (Some(value), "short") if value <= mvrv_extreme_low => {
                cfg.global_f64("mvrv_low_short_mult", 0.90)
            }
            _ => 1.0,
        }
    };
    for signal in &mut out {
        signal.score = (signal.score
            * regime_multiplier(signal.side)
            * volatility_multiplier
            * fear_greed_multiplier(signal.side)
            * crowd_multiplier(signal.side)
            * macro_multiplier(signal.side)
            * mvrv_multiplier(signal.side))
        .clamp(0.0, 1.0);
        if let Some(object) = signal.features.as_object_mut() {
            object.insert(
                "market_context".into(),
                json!({
                    "regime": format!("{:?}", input.market_regime).to_lowercase(),
                    "atr_percentile": input.atr_percentile,
                    "bb_width_percentile": input.bb_width_percentile,
                    "breadth_pct": input.breadth_pct,
                    "fear_greed": input.context.fear_greed,
                    "global_long_short_ratio": input.context.global_long_short_ratio,
                    "basis_pct": input.context.basis_pct,
                    "average_correlation": input.context.average_correlation,
                    "btc_correlation": input.context.btc_correlation,
                    "liquidation_ready": input.context.liquidation_ready,
                    "liquidation_cluster": input.context.liquidation_cluster,
                    "bid_wall": input.context.bid_wall,
                    "ask_wall": input.context.ask_wall,
                    "stablecoin_change_7d_pct": macro_context.stablecoin_change_7d_pct,
                    "btc_mvrv": macro_context.btc_mvrv,
                    "dxy_change_5d_pct": macro_context.dxy_change_5d_pct,
                    "us10y_change_bp": macro_context.us10y_change_bp,
                    "vix": macro_context.vix,
                    "risk_off_votes": risk_off_votes,
                    "risk_on_votes": risk_on_votes,
                }),
            );
        }
    }
    out.retain(|signal| signal.score >= cfg.cfg(signal.strategy).min_score);
    out
}

/// 同族去重：同一族只保留分数最高的信号，避免趋势/突破/均值回归/订单流重复触发。
pub fn dedup_by_family(signals: &[StrategySignal]) -> Vec<StrategySignal> {
    let mut best: std::collections::HashMap<StrategyFamily, StrategySignal> =
        std::collections::HashMap::new();
    for signal in signals {
        let family = signal.strategy.family();
        match best.get(&family) {
            Some(current) if current.score >= signal.score => {}
            _ => {
                best.insert(family, signal.clone());
            }
        }
    }
    let mut deduped: Vec<StrategySignal> = best.into_values().collect();
    deduped.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(right.strategy.priority().cmp(&left.strategy.priority()))
    });
    deduped
}

/// 同标的竞争：分数高者胜；同分按策略优先级。
pub fn best(signals: &[StrategySignal]) -> Option<&StrategySignal> {
    signals.iter().max_by(|left, right| {
        left.score
            .total_cmp(&right.score)
            .then(left.strategy.priority().cmp(&right.strategy.priority()))
    })
}

fn closes(candles: &[CandleSnapshot]) -> Vec<f64> {
    candles.iter().map(|candle| candle.close).collect()
}

fn ema(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() < period {
        return None;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut value = values[..period].iter().sum::<f64>() / period as f64;
    for point in &values[period..] {
        value = point * alpha + value * (1.0 - alpha);
    }
    Some(value)
}

fn rsi(closes: &[f64], period: usize) -> Option<f64> {
    if period == 0 || closes.len() <= period {
        return None;
    }
    let (mut gains, mut losses) = (0.0, 0.0);
    for pair in closes[closes.len() - period - 1..].windows(2) {
        let delta = pair[1] - pair[0];
        if delta >= 0.0 {
            gains += delta;
        } else {
            losses -= delta;
        }
    }
    let average_gain = gains / period as f64;
    let average_loss = losses / period as f64;
    if average_loss <= 0.0 {
        return Some(100.0);
    }
    let rs = average_gain / average_loss;
    Some(100.0 - 100.0 / (1.0 + rs))
}

/// 简化 ADX：用最近 `period` 根的方向运动与真实波幅估算趋势强度。
fn adx(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
    if period == 0 || candles.len() <= period + 1 {
        return None;
    }
    let tail = &candles[candles.len() - period - 1..];
    let (mut tr_sum, mut plus_dm, mut minus_dm) = (0.0, 0.0, 0.0);
    for pair in tail.windows(2) {
        let (previous, current) = (&pair[0], &pair[1]);
        let up_move = current.high - previous.high;
        let down_move = previous.low - current.low;
        if up_move > down_move && up_move > 0.0 {
            plus_dm += up_move;
        }
        if down_move > up_move && down_move > 0.0 {
            minus_dm += down_move;
        }
        let true_range = (current.high - current.low)
            .max((current.high - previous.close).abs())
            .max((current.low - previous.close).abs());
        tr_sum += true_range;
    }
    if tr_sum <= 0.0 {
        return None;
    }
    let plus_di = 100.0 * plus_dm / tr_sum;
    let minus_di = 100.0 * minus_dm / tr_sum;
    let sum = plus_di + minus_di;
    if sum <= 0.0 {
        return Some(0.0);
    }
    Some(100.0 * (plus_di - minus_di).abs() / sum)
}

fn bollinger_z(closes: &[f64], period: usize) -> Option<f64> {
    if period == 0 || closes.len() < period {
        return None;
    }
    let window = &closes[closes.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let variance = window
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / period as f64;
    let stddev = variance.sqrt();
    if stddev <= 0.0 {
        return None;
    }
    closes.last().map(|last| (last - mean) / stddev)
}

/// 收盘价在最近 `period` 根（不含最后一根）高低区间中的位置。
fn donchian_position(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
    if period == 0 || candles.len() < period + 1 {
        return None;
    }
    let window = &candles[candles.len() - period - 1..candles.len() - 1];
    let high = window
        .iter()
        .map(|candle| candle.high)
        .fold(f64::MIN, f64::max);
    let low = window
        .iter()
        .map(|candle| candle.low)
        .fold(f64::MAX, f64::min);
    let last = candles.last()?.close;
    if high <= low {
        return None;
    }
    Some((last - low) / (high - low))
}

fn change_pct(candles: &[CandleSnapshot], bars: usize) -> Option<f64> {
    if bars == 0 || candles.len() <= bars {
        return None;
    }
    let last = candles.last()?.close;
    let base = candles[candles.len() - 1 - bars].close;
    if base <= 0.0 {
        return None;
    }
    Some((last / base - 1.0) * 100.0)
}

/// 当前 ATR% 在最近 `lookback` 根中的分位（0-1）。
pub fn atr_percentile(candles: &[CandleSnapshot], period: usize, lookback: usize) -> Option<f64> {
    if period == 0 || lookback == 0 || candles.len() < period + lookback + 1 {
        return None;
    }
    let mut true_ranges = Vec::with_capacity(candles.len());
    let mut previous_close = candles[0].close;
    for candle in candles {
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        true_ranges.push(true_range);
        previous_close = candle.close;
    }
    let mut values = Vec::new();
    for end in period..=true_ranges.len() {
        let atr = true_ranges[end - period..end].iter().sum::<f64>() / period as f64;
        let close = candles[end - 1].close;
        if close > 0.0 {
            values.push(atr / close * 100.0);
        }
    }
    if values.len() < lookback {
        return None;
    }
    let window = &values[values.len() - lookback..];
    let last = *window.last()?;
    let rank = window.iter().filter(|value| **value <= last).count();
    Some(rank as f64 / window.len() as f64)
}

/// 当前布林带宽（std/mean）在最近 `lookback` 根中的分位（0-1）。
pub fn bb_width_percentile(
    candles: &[CandleSnapshot],
    period: usize,
    lookback: usize,
) -> Option<f64> {
    if period == 0 || lookback == 0 || candles.len() < period + lookback {
        return None;
    }
    let closing = closes(candles);
    let mut widths = Vec::new();
    for end in period..=closing.len() {
        let window = &closing[end - period..end];
        let mean = window.iter().sum::<f64>() / period as f64;
        if mean <= 0.0 {
            continue;
        }
        let variance = window
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / period as f64;
        widths.push(variance.sqrt() / mean);
    }
    if widths.len() < lookback {
        return None;
    }
    let window = &widths[widths.len() - lookback..];
    let last = *window.last()?;
    let rank = window.iter().filter(|value| **value <= last).count();
    Some(rank as f64 / window.len() as f64)
}

fn last_bullish(candles: &[CandleSnapshot]) -> bool {
    candles
        .last()
        .is_some_and(|candle| candle.close >= candle.open)
}

fn last_bearish(candles: &[CandleSnapshot]) -> bool {
    candles
        .last()
        .is_some_and(|candle| candle.close <= candle.open)
}

fn stddev(values: &[f64], period: usize) -> Option<f64> {
    if period == 0 || values.len() < period {
        return None;
    }
    let window = &values[values.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let variance = window
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / period as f64;
    Some(variance.sqrt())
}

fn bollinger_bands(values: &[f64], period: usize) -> Option<(f64, f64)> {
    if period == 0 || values.len() < period {
        return None;
    }
    let window = &values[values.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let stddev = stddev(values, period)?;
    Some((mean, stddev))
}

/// 随机指标 %K：收盘价在最近 N 根高低区间中的位置。
fn stochastic_k(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
    if period == 0 || candles.len() < period {
        return None;
    }
    let window = &candles[candles.len() - period..];
    let high = window
        .iter()
        .map(|candle| candle.high)
        .fold(f64::MIN, f64::max);
    let low = window
        .iter()
        .map(|candle| candle.low)
        .fold(f64::MAX, f64::min);
    if high <= low {
        return None;
    }
    candles
        .last()
        .map(|candle| (candle.close - low) / (high - low) * 100.0)
}

/// 波动率压缩指数：高值=震荡，低值=趋势。
fn choppiness(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
    if period < 2 || candles.len() < period + 1 {
        return None;
    }
    let window = &candles[candles.len() - period..];
    let mut true_range_sum = 0.0;
    let mut previous_close = candles[candles.len() - period - 1].close;
    for candle in window {
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        true_range_sum += true_range;
        previous_close = candle.close;
    }
    let high = window
        .iter()
        .map(|candle| candle.high)
        .fold(f64::MIN, f64::max);
    let low = window
        .iter()
        .map(|candle| candle.low)
        .fold(f64::MAX, f64::min);
    if high <= low || true_range_sum <= 0.0 {
        return None;
    }
    let ratio = (true_range_sum / (high - low)).max(1e-9);
    Some((100.0 * ratio.ln() / (period as f64).ln()).clamp(0.0, 100.0))
}

/// 多周期时序动量：6h/24h/72h 同向，按 ATR 缩放。
fn tsmom(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    let interval = input.interval_hours.max(0.1);
    let horizon_short = cfg.f64_of("horizon_short_h", 6.0).max(0.1);
    let horizon_mid = cfg.f64_of("horizon_mid_h", 24.0).max(0.1);
    let horizon_long = cfg.f64_of("horizon_long_h", 72.0).max(0.1);
    let bars_6 = ((horizon_short / interval).round() as usize).max(2);
    let bars_24 = ((horizon_mid / interval).round() as usize).max(3);
    let bars_72 = ((horizon_long / interval).round() as usize).max(4);
    if bars.len() < bars_72 + 1 {
        return None;
    }
    let r6 = change_pct(bars, bars_6)?;
    let r24 = change_pct(bars, bars_24)?;
    let r72 = change_pct(bars, bars_72)?;
    let atr_floor = cfg.f64_of("atr_floor_pct", 0.5).max(0.0);
    let atr24 = input
        .atr_pct_24h
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(input.atr_pct * cfg.f64_of("atr_fallback_hours", 24.0).max(0.0))
        .max(atr_floor);
    let s6 = (r6 / (atr24 * cfg.f64_of("atr_scale_short", 0.35)).max(atr_floor)).clamp(-1.0, 1.0);
    let s24 = (r24 / (atr24 * cfg.f64_of("atr_scale_mid", 1.0)).max(atr_floor)).clamp(-1.0, 1.0);
    let s72 = (r72 / (atr24 * cfg.f64_of("atr_scale_long", 2.5)).max(atr_floor)).clamp(-1.0, 1.0);
    let score = cfg.f64_of("weight_short", 0.2) * s6
        + cfg.f64_of("weight_mid", 0.3) * s24
        + cfg.f64_of("weight_long", 0.5) * s72;
    if score.abs() < cfg.f64_of("signal_min_score", 0.12) {
        return None;
    }
    let direction = score.signum();
    let agree = [s6, s24, s72]
        .iter()
        .filter(|value| value.signum() == direction)
        .count();
    if agree < cfg.i64_of("min_agree", 2).clamp(1, 3) as usize {
        return None;
    }
    let side = if score > 0.0 { "long" } else { "short" };
    Some(StrategySignal::new(
        StrategyKind::Tsmom,
        side,
        score.abs(),
        format!("多周期时序动量：6h {r6:+.2}%，24h {r24:+.2}%，72h {r72:+.2}%"),
        json!({
            "return_6h_pct": r6,
            "return_24h_pct": r24,
            "return_72h_pct": r72,
            "horizon_agreement": agree,
            "atr_24h_pct": atr24,
        }),
    ))
}

/// Regime 切换：低波动率压缩=趋势，高压缩=震荡。
fn regime_switch(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    if bars.len() < cfg.i64_of("min_bars", 60).clamp(20, 500) as usize {
        return None;
    }
    let choppiness = choppiness(bars, cfg.i64_of("chop_period", 14).clamp(5, 50) as usize)?;
    let closing = closes(bars);
    let (mean, stddev) = bollinger_bands(
        &closing,
        cfg.i64_of("bollinger_period", 20).clamp(5, 100) as usize,
    )?;
    if stddev <= 0.0 {
        return None;
    }
    let last = *closing.last()?;
    let base = cfg.f64_of("score_base", 0.55);
    let bonus = cfg.f64_of("score_bonus", 0.10);
    let chop_range_min = cfg.f64_of("chop_range_min", 55.0);
    if choppiness >= chop_range_min {
        // 震荡：随机指标从超卖/超买回归。
        let stoch_period = cfg.i64_of("stoch_period", 14).clamp(5, 50) as usize;
        let oversold = cfg.f64_of("stoch_oversold", 25.0);
        let overbought = cfg.f64_of("stoch_overbought", 75.0);
        let k = stochastic_k(bars, stoch_period)?;
        let previous_k = stochastic_k(&bars[..bars.len() - 1], stoch_period)?;
        let long = k <= oversold && k > previous_k;
        let short = k >= overbought && k < previous_k;
        let side = if long {
            "long"
        } else if short {
            "short"
        } else {
            return None;
        };
        let score = base
            + cfg.f64_of("score_range_weight", 0.20)
                * ((choppiness - chop_range_min) / (100.0 - chop_range_min).max(1.0))
                    .clamp(0.0, 1.0)
            + bonus;
        return Some(StrategySignal::new(
            StrategyKind::RegimeSwitch,
            side,
            score,
            format!("Regime 震荡：CHOP {choppiness:.0}，%K {k:.0} 回归"),
            json!({"regime": "range", "choppiness": choppiness, "stochastic_k": k}),
        ));
    }
    let chop_trend_max = cfg.f64_of("chop_trend_max", 45.0);
    if choppiness <= chop_trend_max {
        // 趋势：收盘突破布林带外轨；量能和 ADX 必须确认，避免低量假突破。
        let adx = adx(bars, cfg.i64_of("adx_period", 14).clamp(5, 50) as usize).unwrap_or(0.0);
        let volume_ok = input.vol_ratio >= cfg.f64_of("trend_volume_ratio", 1.2);
        let adx_ok = adx >= cfg.f64_of("trend_adx_min", 20.0);
        if !volume_ok || !adx_ok {
            return None;
        }
        let long = last > mean + stddev && last_bullish(bars);
        let short = last < mean - stddev && last_bearish(bars);
        let side = if long {
            "long"
        } else if short {
            "short"
        } else {
            return None;
        };
        let score = base
            + cfg.f64_of("score_trend_weight", 0.20)
                * ((chop_trend_max - choppiness) / chop_trend_max.max(1.0)).clamp(0.0, 1.0)
            + bonus;
        return Some(StrategySignal::new(
            StrategyKind::RegimeSwitch,
            side,
            score,
            format!("Regime 趋势：CHOP {choppiness:.0}，价格突破布林带"),
            json!({
                "regime": "trend",
                "choppiness": choppiness,
                "bollinger_upper": mean + stddev,
                "bollinger_lower": mean - stddev,
            }),
        ));
    }
    None
}

/// 波动率突破：布林带压缩后放量突破。
fn volatility_breakout(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    if bars.len() < cfg.i64_of("min_bars", 60).clamp(20, 500) as usize {
        return None;
    }
    let period = cfg.i64_of("bollinger_period", 20).clamp(5, 100) as usize;
    let closing = closes(bars);
    let (mean, band_stddev) = bollinger_bands(&closing, period)?;
    if band_stddev <= 0.0 || mean <= 0.0 {
        return None;
    }
    // 最近若干根的最窄带宽在窗口中的分位；只有压缩后才允许突破。
    let bandwidth_window = cfg.i64_of("bandwidth_window", 50).clamp(10, 500) as usize;
    let mut widths = Vec::new();
    for end in (period..=closing.len()).rev().take(bandwidth_window) {
        let window = &closing[end - period..end];
        let window_mean = window.iter().sum::<f64>() / period as f64;
        if window_mean <= 0.0 {
            continue;
        }
        let window_stddev = stddev(&closing[..end], period)?;
        widths.push(window_stddev / window_mean);
    }
    if widths.len() < cfg.i64_of("bandwidth_min_samples", 10).clamp(2, 500) as usize {
        return None;
    }
    let recent = cfg.i64_of("bandwidth_recent", 5).clamp(1, 100) as usize;
    let recent_min = widths.iter().take(recent).copied().fold(f64::MAX, f64::min);
    let mut sorted = widths.clone();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let rank = sorted
        .iter()
        .position(|width| (*width - recent_min).abs() < 1e-12)
        .unwrap_or(sorted.len() / 2);
    let percentile: f64 = rank as f64 / sorted.len().max(1) as f64;
    if percentile > cfg.f64_of("bandwidth_percentile_max", 0.35) {
        return None;
    }
    let last = *closing.last()?;
    let band_k = cfg.f64_of("band_k", 2.0).max(0.1);
    let upper = mean + band_k * band_stddev;
    let lower = mean - band_k * band_stddev;
    let atr = last * input.atr_pct.max(0.01) / 100.0;
    let trend24_max = cfg.f64_of("trend24_max", 15.0);
    let volume_min = cfg.f64_of("volume_ratio", 1.2);
    let long = last > upper
        && input.vol_ratio >= volume_min
        && last_bullish(bars)
        && input.prior_24h_trend_pct <= trend24_max;
    let short = last < lower
        && input.vol_ratio >= volume_min
        && last_bearish(bars)
        && input.prior_24h_trend_pct >= -trend24_max;
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    // 突破离带外轨越远，追高和回撤风险越大；超过上限直接放弃。
    let extension = if long {
        (last - upper).max(0.0) / atr.max(1e-9)
    } else {
        (lower - last).max(0.0) / atr.max(1e-9)
    };
    let max_extension = cfg.f64_of("max_extension_atr", 1.0).max(0.1);
    if extension > max_extension {
        return None;
    }
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_bandwidth_weight", 0.15) * (1.0 - percentile).clamp(0.0, 1.0)
        + cfg.f64_of("score_volume_weight", 0.10) * ((input.vol_ratio - 1.0) / 1.0).clamp(0.0, 1.0)
        + cfg.f64_of("score_bonus", 0.10)
        - cfg.f64_of("score_extension_weight", 0.10) * (extension / max_extension).min(1.0);
    Some(StrategySignal::new(
        StrategyKind::VolatilityBreakout,
        side,
        score,
        format!(
            "波动率压缩突破：带宽分位 {:.2}，量比 {:.2}",
            percentile, input.vol_ratio
        ),
        json!({
            "bandwidth_percentile": percentile,
            "vol_ratio": input.vol_ratio,
            "bollinger_upper": upper,
            "bollinger_lower": lower,
            "extension_atr": extension,
            "max_extension_atr": max_extension,
        }),
    ))
}

/// 季度小时订单流：只在整点/15/30/45 分钟附近评估。
fn quarter_hour(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let minute = input.now_sec.rem_euclid(3600) / 60;
    let offset = minute % 15;
    let window = cfg.i64_of("window_min", 2).clamp(1, 4);
    if offset > window && offset < 15 - window {
        return None;
    }
    let imbalance = input.flow.imbalance.filter(|value| value.is_finite())?;
    let taker = input.flow.taker_delta.unwrap_or(0.0);
    let cvd = input.flow.cvd_usd.unwrap_or(0.0);
    let closing = closes(input.candles);
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        &closing,
        cfg.i64_of("ema_period", 20).clamp(2, 200) as usize,
    )?;
    let last = *closing.last()?;
    let threshold = cfg.f64_of("imbalance", 0.20).max(0.01);
    let long = imbalance >= threshold && taker > 0.0 && cvd >= 0.0 && last > ema20;
    let short = imbalance <= -threshold && taker < 0.0 && cvd <= 0.0 && last < ema20;
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_imbalance_weight", 0.20) * imbalance.abs().min(1.0)
        + cfg.f64_of("score_bonus", 0.15);
    Some(StrategySignal::new(
        StrategyKind::QuarterHour,
        side,
        score,
        format!("季度小时订单流：分钟 {minute}，盘口不平衡 {imbalance:.2}，主动差 {taker:.2}"),
        json!({
            "minute_of_hour": minute,
            "imbalance": imbalance,
            "taker_delta": taker,
            "cvd_usd": cvd,
            "source": "quarter_hour_open",
        }),
    ))
}

fn factor_trend(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    if bars.len() < cfg.i64_of("min_bars", 60).clamp(20, 500) as usize {
        return None;
    }
    let closing = closes(bars);
    let fast = ema(&closing, cfg.i64_of("ema_fast", 12).clamp(2, 200) as usize)?;
    let slow = ema(&closing, cfg.i64_of("ema_slow", 48).clamp(3, 400) as usize)?;
    if slow <= 0.0 || !input.atr_pct.is_finite() || input.atr_pct <= 0.0 {
        return None;
    }
    let atr_24h = input
        .atr_pct_24h
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(input.atr_pct * cfg.f64_of("atr_fallback_hours", 24.0).max(0.0));
    let adx = adx(bars, cfg.i64_of("adx_period", 14).clamp(5, 50) as usize)
        .unwrap_or(cfg.f64_of("adx_fallback", 15.0));
    if adx < cfg.f64_of("adx_min", 18.0) {
        return None;
    }
    let donchian = donchian_position(
        bars,
        cfg.i64_of("donchian_period", 20).clamp(5, 100) as usize,
    )?;
    let momentum = input
        .return_24h_pct
        .filter(|value| value.is_finite())
        .or_else(|| change_pct(bars, 24))?;
    let ema_scale = cfg.f64_of("ema_scale_pct", 1.5).max(0.01);
    let momentum_scale = cfg.f64_of("momentum_scale", 0.5);
    let atr_floor = cfg.f64_of("atr_floor_pct", 0.2).max(0.0);
    let ema_score = (((fast / slow - 1.0) * 100.0) / ema_scale).clamp(-1.0, 1.0);
    let momentum_score = (momentum / atr_24h.max(atr_floor) * momentum_scale).clamp(-1.0, 1.0);
    let residual_score = match input.btc_return_24h {
        Some(btc) if btc.is_finite() => {
            ((momentum - btc) / atr_24h.max(atr_floor) * momentum_scale).clamp(-1.0, 1.0)
        }
        _ => momentum_score,
    };
    let score = cfg.f64_of("weight_ema", 0.35) * ema_score
        + cfg.f64_of("weight_momentum", 0.25) * momentum_score
        + cfg.f64_of("weight_donchian", 0.20) * donchian
        + cfg.f64_of("weight_residual", 0.20) * residual_score;
    if score.abs() < cfg.f64_of("signal_min_score", 0.15) {
        return None;
    }
    let side = if score > 0.0 { "long" } else { "short" };
    let confidence = (score.abs()
        * (cfg.f64_of("confidence_base", 0.6).max(0.0)
            + cfg.f64_of("confidence_adx_weight", 0.4).max(0.0)
                * (adx / cfg.f64_of("confidence_adx_scale", 30.0).max(0.1)).min(1.0)))
    .clamp(0.0, 1.0);
    Some(StrategySignal::new(
        StrategyKind::Trend,
        side,
        confidence,
        format!(
            "原模型 trend 因子：EMA12/48 {ema_score:+.2}，动量 {momentum_score:+.2}，ADX {adx:.1}"
        ),
        json!({
            "ema_score": ema_score,
            "momentum_score": momentum_score,
            "donchian": donchian,
            "residual_score": residual_score,
            "adx": adx,
        }),
    ))
}

fn factor_cross_section(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    if input.universe_size < cfg.i64_of("min_universe", 10).clamp(1, 1000) as usize
        || input.quote_volume < cfg.f64_of("min_quote_volume", 10_000_000.0).max(0.0)
    {
        return None;
    }
    let rank = input.cross_section_rank?;
    let result_24h = input.return_24h_pct?;
    let atr = input
        .atr_pct_24h
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(input.atr_pct * cfg.f64_of("atr_fallback_hours", 24.0).max(0.0))
        .max(cfg.f64_of("atr_floor_pct", 0.5).max(0.0));
    let rank_score = (rank - 0.5) * 2.0;
    let low_vol = 0.5 - input.vol_rank.unwrap_or(0.5);
    let residual_score = match input.btc_return_24h {
        Some(btc) if btc.is_finite() => {
            ((result_24h - btc) / atr * cfg.f64_of("residual_scale", 0.4)).clamp(-1.0, 1.0)
        }
        _ => 0.0,
    };
    let score = match input.cross_section_zscore.filter(|value| value.is_finite()) {
        Some(zscore) => {
            cfg.f64_of("weight_rank", 0.35) * rank_score
                + cfg.f64_of("weight_zscore", 0.15)
                    * (zscore / cfg.f64_of("zscore_scale", 2.0).max(0.1)).clamp(-1.0, 1.0)
                + cfg.f64_of("weight_low_vol", 0.20) * low_vol
                + cfg.f64_of("weight_residual", 0.30) * residual_score
        }
        None => {
            cfg.f64_of("no_z_weight_rank", 0.50) * rank_score
                + cfg.f64_of("no_z_weight_low_vol", 0.20) * low_vol
                + cfg.f64_of("no_z_weight_residual", 0.30) * residual_score
        }
    };
    // 全池高相关=系统性行情，截面选股边际下降；低相关时给小幅加成。
    let corr_high = cfg.f64_of("corr_high", 0.75);
    let corr_low = cfg.f64_of("corr_low", 0.30);
    let correlation_multiplier = match input.context.average_correlation {
        Some(value) if value >= corr_high => cfg.f64_of("corr_high_mult", 0.85),
        Some(value) if value <= corr_low => cfg.f64_of("corr_low_mult", 1.05),
        _ => 1.0,
    };
    let score = score * correlation_multiplier;
    if score.abs() < cfg.f64_of("signal_min_score", 0.08) {
        return None;
    }
    let side = if score > 0.0 { "long" } else { "short" };
    Some(StrategySignal::new(
        StrategyKind::CrossSection,
        side,
        score.abs(),
        format!(
            "原模型 cross_section 因子：排名 {rank:.2}，残差 {residual_score:+.2}，平均相关 {}",
            input
                .context
                .average_correlation
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "-".into())
        ),
        json!({
            "rank": rank,
            "zscore": input.cross_section_zscore,
            "low_vol": low_vol,
            "residual_score": residual_score,
            "universe_size": input.universe_size,
            "average_correlation": input.context.average_correlation,
        }),
    ))
}

fn factor_carry_funding(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let percentile = input.funding_percentile?;
    let rate = input.funding_rate.filter(|value| value.is_finite())?;
    let result_24h = input.return_24h_pct?;
    let crowd = (-(percentile - 0.5) * cfg.f64_of("crowd_scale", 1.4)).clamp(-1.0, 1.0);
    let heat = (rate.abs() * 10_000.0 / cfg.f64_of("heat_rate_bps", 5.0).max(0.01)).min(1.0);
    let mut score = crowd * (cfg.f64_of("heat_base", 0.6) + cfg.f64_of("heat_weight", 0.2) * heat);
    let oi_change_min = cfg.f64_of("oi_change_min_pct", 5.0);
    let oi_return_min = cfg.f64_of("oi_return_min_pct", 0.2);
    if input.oi_change_pct.is_finite()
        && input.oi_change_pct.abs() > oi_change_min
        && result_24h.abs() > oi_return_min
    {
        score += (input.oi_change_pct / cfg.f64_of("oi_scale", 25.0).max(0.01)).clamp(-0.6, 0.6)
            * result_24h.signum()
            * cfg.f64_of("oi_weight", 0.3);
    }
    // 基差：期货升水（正基差）偏空，贴水偏多；极端基差阈值可配置。
    let basis_bias = input
        .context
        .basis_pct
        .filter(|value| value.is_finite())
        .map(|basis| (-basis / cfg.f64_of("basis_extreme_pct", 0.15).max(0.01)).clamp(-1.0, 1.0))
        .unwrap_or(0.0);
    score += basis_bias * cfg.f64_of("basis_weight", 0.20);
    if score.abs() < cfg.f64_of("signal_min_score", 0.05) {
        return None;
    }
    let side = if score > 0.0 { "long" } else { "short" };
    Some(StrategySignal::new(
        StrategyKind::CarryFunding,
        side,
        score.abs(),
        format!(
            "原模型 carry_funding 因子：费率分位 {percentile:.2}，费率 {:.4}%，基差 {:+.4}%",
            rate * 100.0,
            input.context.basis_pct.unwrap_or(0.0)
        ),
        json!({
            "funding_percentile": percentile,
            "funding_rate": rate,
            "crowd_score": crowd,
            "oi_change_pct": input.oi_change_pct,
            "basis_pct": input.context.basis_pct,
            "basis_bias": basis_bias,
        }),
    ))
}

fn trend_pullback(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    if bars.len() < cfg.i64_of("min_bars", 60).clamp(20, 500) as usize {
        return None;
    }
    let closing = closes(bars);
    let ema_fast = cfg.i64_of("ema_fast", 20).clamp(2, 200) as usize;
    let ema_slow = cfg.i64_of("ema_slow", 50).clamp(3, 400) as usize;
    let ema_long = cfg.i64_of("ema_long", 200).clamp(3, 400) as usize;
    let ema20 = ema(&closing, ema_fast)?;
    let ema50 = ema(&closing, ema_slow)?;
    let ema200 =
        ema(&closing, ema_long).or_else(|| ema(&closing, closing.len().min(ema_slow + 70)))?;
    let adx_period = cfg.i64_of("adx_period", 14).clamp(5, 50) as usize;
    let rsi_period = cfg.i64_of("rsi_period", 14).clamp(2, 100) as usize;
    let adx = adx(bars, adx_period).unwrap_or(0.0);
    let rsi = rsi(&closing, rsi_period)?;
    let last = *closing.last()?;
    if !(last.is_finite() && ema20.is_finite() && ema50.is_finite() && input.atr_pct > 0.0) {
        return None;
    }
    let adx_min = cfg.f64_of("adx_min", 20.0);
    if adx < adx_min {
        return None;
    }
    let pullback_atr = cfg.f64_of("pullback_atr", 0.8).max(0.1);
    let distance_atr = ((last / ema20 - 1.0).abs() * 100.0) / input.atr_pct.max(0.01);
    if distance_atr > pullback_atr {
        return None;
    }
    // 4h 趋势过滤：有 4h 数据时要求同向；否则用 1h 长期均线代理。
    let htf_min_bars = cfg.i64_of("htf_min_bars", 50).clamp(10, 500) as usize;
    let htf_up = if input.candles_4h.len() >= htf_min_bars {
        let htf = closes(input.candles_4h);
        match (ema(&htf, ema_fast), ema(&htf, ema_slow)) {
            (Some(fast), Some(slow)) => fast > slow,
            _ => last > ema200,
        }
    } else {
        last > ema200
    };
    let htf_down = if input.candles_4h.len() >= htf_min_bars {
        let htf = closes(input.candles_4h);
        match (ema(&htf, ema_fast), ema(&htf, ema_slow)) {
            (Some(fast), Some(slow)) => fast < slow,
            _ => last < ema200,
        }
    } else {
        last < ema200
    };
    let rsi_long_min = cfg.f64_of("rsi_long_min", 38.0);
    let rsi_long_max = cfg.f64_of("rsi_long_max", 65.0);
    let rsi_short_min = cfg.f64_of("rsi_short_min", 35.0);
    let rsi_short_max = cfg.f64_of("rsi_short_max", 62.0);
    let long = htf_up
        && ema20 > ema50
        && (rsi_long_min..=rsi_long_max).contains(&rsi)
        && last_bullish(bars)
        && input.prior_24h_trend_pct <= cfg.f64_of("trend24_max", 15.0)
        && input.prior_24h_trend_pct >= cfg.f64_of("trend24_min", -10.0)
        && input.range_pos_24h <= cfg.f64_of("range_pos_max", 0.9);
    let short = htf_down
        && ema20 < ema50
        && (rsi_short_min..=rsi_short_max).contains(&rsi)
        && last_bearish(bars)
        && input.prior_24h_trend_pct >= -cfg.f64_of("trend24_max", 15.0)
        && input.prior_24h_trend_pct <= -cfg.f64_of("trend24_min", -10.0)
        && input.range_pos_24h >= cfg.f64_of("range_pos_min", 0.1);
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_adx_weight", 0.15)
            * (adx / cfg.f64_of("score_adx_scale", 50.0).max(0.1)).min(1.0)
        + cfg.f64_of("score_pullback_weight", 0.15)
            * (1.0 - (distance_atr / pullback_atr).min(1.0))
        + cfg.f64_of("score_bonus", 0.10);
    Some(StrategySignal::new(
        StrategyKind::TrendPullback,
        side,
        score,
        format!("4h/1h 趋势回调：ADX {adx:.1}，距 EMA20 {distance_atr:.2} ATR，RSI {rsi:.1}"),
        json!({
            "adx": adx,
            "rsi": rsi,
            "ema20": ema20,
            "ema50": ema50,
            "ema200": ema200,
            "distance_atr": distance_atr,
            "htf_up": htf_up,
        }),
    ))
}

fn breakout(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    let period = cfg.i64_of("period", 20).clamp(5, 100) as usize;
    if bars.len() < period + 2 {
        return None;
    }
    let position = donchian_position(bars, period)?;
    let adx = adx(bars, cfg.i64_of("adx_period", 14).clamp(5, 50) as usize).unwrap_or(0.0);
    let adx_min = cfg.f64_of("adx_min", 20.0);
    let volume_min = cfg.f64_of("volume_ratio", 1.2);
    let last = bars.last()?;
    let window = &bars[bars.len() - period - 1..bars.len() - 1];
    let high = window
        .iter()
        .map(|candle| candle.high)
        .fold(f64::MIN, f64::max);
    let low = window
        .iter()
        .map(|candle| candle.low)
        .fold(f64::MAX, f64::min);
    let atr = input.atr_pct.max(0.01) / 100.0 * last.close;
    let long = last.close > high
        && input.vol_ratio >= volume_min
        && adx >= adx_min
        && input.prior_24h_trend_pct <= cfg.f64_of("trend24_max", 15.0)
        && last_bullish(bars);
    let short = last.close < low
        && input.vol_ratio >= volume_min
        && adx >= adx_min
        && input.prior_24h_trend_pct >= -cfg.f64_of("trend24_max", 15.0)
        && last_bearish(bars);
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    let distance = if long {
        (last.close - high).max(0.0)
    } else {
        (low - last.close).max(0.0)
    } / atr.max(1e-9);
    // 只接贴近突破位的入场；离突破位越远，追高和插针回撤风险越大。
    let max_distance = cfg.f64_of("max_distance_atr", 0.8).max(0.1);
    if distance > max_distance {
        return None;
    }
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_distance_weight", 0.20) * (1.0 - (distance / max_distance).min(1.0))
        + cfg.f64_of("score_volume_weight", 0.15) * ((input.vol_ratio - 1.0) / 1.0).clamp(0.0, 1.0)
        + cfg.f64_of("score_adx_weight", 0.10)
            * (adx / cfg.f64_of("score_adx_scale", 40.0).max(0.1)).min(1.0);
    Some(StrategySignal::new(
        StrategyKind::Breakout,
        side,
        score,
        format!(
            "Donchian{period} 突破：量比 {:.2}，ADX {adx:.1}，区间位置 {position:.2}",
            input.vol_ratio
        ),
        json!({
            "period": period,
            "donchian_position": position,
            "breakout_distance_atr": distance,
            "max_distance_atr": max_distance,
            "vol_ratio": input.vol_ratio,
            "adx": adx,
        }),
    ))
}

fn mean_reversion(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    let period = cfg.i64_of("period", 20).clamp(5, 100) as usize;
    if bars.len() < period + 20 {
        return None;
    }
    let closing = closes(bars);
    let z = bollinger_z(&closing, period)?;
    let rsi_period = cfg.i64_of("rsi_period", 14).clamp(2, 100) as usize;
    let rsi = rsi(&closing, rsi_period)?;
    let adx = adx(bars, cfg.i64_of("adx_period", 14).clamp(5, 50) as usize).unwrap_or(100.0);
    if adx > cfg.f64_of("adx_max", 22.0) {
        return None;
    }
    let z_entry = cfg.f64_of("z_entry", 2.0).max(0.5);
    let rsi_low = cfg.f64_of("rsi_low", 32.0);
    let rsi_high = cfg.f64_of("rsi_high", 68.0);
    let last = *closing.last()?;
    let ema20 = ema(
        &closing,
        cfg.i64_of("ema_period", 20).clamp(2, 200) as usize,
    )
    .unwrap_or(last);
    let long = z <= -z_entry
        && rsi <= rsi_low
        && last_bullish(bars)
        && input.prior_24h_trend_pct >= cfg.f64_of("trend24_min", -15.0)
        && input.range_pos_24h <= cfg.f64_of("range_pos_max", 0.5);
    let short = z >= z_entry
        && rsi >= rsi_high
        && last_bearish(bars)
        && input.prior_24h_trend_pct <= cfg.f64_of("trend24_max", 15.0)
        && input.range_pos_24h >= cfg.f64_of("range_pos_min", 0.5);
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    let extreme = if long {
        (rsi_low - rsi).max(0.0)
    } else {
        (rsi - rsi_high).max(0.0)
    };
    let score = cfg.f64_of("score_base", 0.50)
        + cfg.f64_of("score_z_weight", 0.20)
            * ((z.abs() - z_entry) / cfg.f64_of("score_z_scale", 2.0).max(0.01)).clamp(0.0, 1.0)
        + cfg.f64_of("score_rsi_weight", 0.20)
            * (extreme / cfg.f64_of("score_rsi_scale", 20.0).max(0.01)).clamp(0.0, 1.0)
        + cfg.f64_of("score_bonus", 0.10);
    Some(StrategySignal::new(
        StrategyKind::MeanReversion,
        side,
        score,
        format!("区间均值回归：z {z:.2}，RSI {rsi:.1}，ADX {adx:.1}"),
        json!({
            "zscore": z,
            "rsi": rsi,
            "adx": adx,
            "ema20": ema20,
        }),
    ))
}

fn footprint_bias(levels: &[crate::book_stream::FootprintLevel]) -> f64 {
    let mut buy = 0.0;
    let mut sell = 0.0;
    for level in levels {
        buy += level.buy_usd;
        sell += level.sell_usd;
    }
    let total = buy + sell;
    if !total.is_finite() || total <= 0.0 {
        return 0.0;
    }
    ((buy - sell) / total).clamp(-1.0, 1.0)
}

fn wall_bias(side: &str, bid: WallInput, ask: WallInput, cfg: &StrategyCfg) -> f64 {
    let (support, resistance) = if side == "long" {
        (bid, ask)
    } else {
        (ask, bid)
    };
    let max_distance = cfg.f64_of("wall_max_distance_pct", 0.6);
    let resistance_distance = cfg.f64_of("wall_resistance_distance_pct", 0.4);
    let min_ratio = cfg.f64_of("wall_min_ratio", 3.0);
    let min_usd = cfg.f64_of("wall_min_usd", 20_000.0);
    let bias_weight = cfg.f64_of("wall_bias_weight", 0.03);
    let valid = |wall: WallInput| {
        wall.distance_pct
            .is_some_and(|distance| distance <= max_distance)
            && wall.ratio.is_some_and(|ratio| ratio >= min_ratio)
            && wall.usd.is_some_and(|usd| usd >= min_usd)
    };
    let mut bias = 0.0;
    if valid(support) {
        bias += bias_weight;
    }
    if resistance
        .distance_pct
        .is_some_and(|distance| distance <= resistance_distance)
        && resistance.ratio.is_some_and(|ratio| ratio >= min_ratio)
        && resistance.usd.is_some_and(|usd| usd >= min_usd)
    {
        bias -= bias_weight;
    }
    bias
}

fn order_flow(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let imbalance = input.flow.imbalance.filter(|value| value.is_finite())?;
    let taker = input.flow.taker_delta.filter(|value| value.is_finite());
    let cvd = input.flow.cvd_usd.filter(|value| value.is_finite());
    if input.spread_bps > cfg.f64_of("spread_max", 8.0) {
        return None;
    }
    let closing = closes(input.candles);
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        &closing,
        cfg.i64_of("ema_period", 20).clamp(2, 200) as usize,
    )?;
    let last = *closing.last()?;
    let threshold = cfg.f64_of("imbalance", 0.25).max(0.01);
    let cvd_norm = cvd
        .filter(|_| input.quote_volume > 0.0)
        .map(|value| (value / input.quote_volume * cfg.f64_of("cvd_scale", 20.0)).clamp(-1.0, 1.0))
        .unwrap_or(0.0);
    let long = imbalance >= threshold
        && taker.unwrap_or(0.0) > 0.0
        && cvd.unwrap_or(0.0) >= 0.0
        && last > ema20;
    let short = imbalance <= -threshold
        && taker.unwrap_or(0.0) < 0.0
        && cvd.unwrap_or(0.0) <= 0.0
        && last < ema20;
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    // 全市场主动买卖比只做同向加分/逆向小幅减分，避免和逐笔主动差重复惩罚。
    let taker_ratio = input
        .context
        .taker_buy_sell_ratio_fast
        .or(input.context.taker_buy_sell_ratio);
    let taker_ratio_bias = taker_ratio
        .filter(|ratio| ratio.is_finite())
        .map(|ratio| {
            ((ratio - 1.0) / cfg.f64_of("taker_ratio_scale", 0.5).max(0.01)).clamp(-1.0, 1.0)
        })
        .unwrap_or(0.0);
    let side_sign = if side == "long" { 1.0 } else { -1.0 };
    let vpin = input
        .flow
        .vpin
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let footprint = footprint_bias(&input.flow.footprint);
    let walls = wall_bias(side, input.context.bid_wall, input.context.ask_wall, cfg);
    let score = cfg.f64_of("score_base", 0.50)
        + cfg.f64_of("score_imbalance_weight", 0.25) * imbalance.abs().min(1.0)
        + cfg.f64_of("score_cvd_weight", 0.15) * cvd_norm.abs()
        + cfg.f64_of("score_taker_weight", 0.05) * taker_ratio_bias * side_sign
        + cfg.f64_of("score_vpin_weight", 0.05) * vpin * imbalance.abs().min(1.0)
        + cfg.f64_of("score_footprint_weight", 0.03) * footprint * side_sign
        + walls
        + cfg.f64_of("score_bonus", 0.10);
    Some(StrategySignal::new(
        StrategyKind::OrderFlow,
        side,
        score,
        format!(
            "订单流同向：盘口不平衡 {imbalance:.2}，主动差 {:.2}，CVD {:.0}，VPIN {vpin:.2}",
            taker.unwrap_or(0.0),
            cvd.unwrap_or(0.0)
        ),
        json!({
            "imbalance": imbalance,
            "taker_delta": taker,
            "cvd_usd": cvd,
            "cvd_norm": cvd_norm,
            "taker_buy_sell_ratio": taker_ratio,
            "vpin": vpin,
            "footprint_bias": footprint,
            "footprint_levels": input.flow.footprint,
            "wall_bias": walls,
            "bid_wall": input.context.bid_wall,
            "ask_wall": input.context.ask_wall,
            "ema20": ema20,
        }),
    ))
}

fn flow_absorption(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let taker = input.flow.taker_delta.filter(|value| value.is_finite())?;
    let imbalance = input.flow.imbalance.unwrap_or(0.0);
    let cvd = input.flow.cvd_usd.unwrap_or(0.0);
    let price_change = change_pct(input.candles, 1)?;
    let atr = input.atr_pct.max(0.01);
    let threshold = cfg.f64_of("taker_delta", 20.0).max(1.0);
    let hold = cfg.f64_of("price_atr", 0.1).max(0.01) * atr;
    // 主动卖出很大但价格不跌，且买盘回补 → 吸收做多；反向为做空。
    let long = taker <= -threshold && price_change >= -hold && imbalance > 0.0;
    let short = taker >= threshold && price_change <= hold && imbalance < 0.0;
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    let vpin = input
        .flow
        .vpin
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_taker_weight", 0.20)
            * ((taker.abs() / threshold) / cfg.f64_of("score_taker_scale", 3.0).max(0.01))
                .clamp(0.0, 1.0)
        + cfg.f64_of("score_imbalance_weight", 0.15) * imbalance.abs().min(1.0)
        + cfg.f64_of("score_vpin_weight", 0.05) * vpin
        + cfg.f64_of("score_bonus", 0.10);
    Some(StrategySignal::new(
        StrategyKind::FlowAbsorption,
        side,
        score,
        format!(
            "订单流吸收：主动差 {taker:+.1}，价格 {price_change:+.2}%，盘口不平衡 {imbalance:+.2}，VPIN {vpin:.2}"
        ),
        json!({
            "taker_delta": taker,
            "price_change_pct": price_change,
            "imbalance": imbalance,
            "cvd_usd": cvd,
            "vpin": vpin,
            "footprint_levels": input.flow.footprint,
            "source": "order_flow_absorption",
        }),
    ))
}

fn news_event(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let news = input.news.as_ref()?;
    if news.importance < cfg.i64_of("min_importance", 2) {
        return None;
    }
    let closing = closes(input.candles);
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        &closing,
        cfg.i64_of("ema_period", 20).clamp(2, 200) as usize,
    )?;
    let last = *closing.last()?;
    let confirmed = match news.side {
        "long" => last > ema20 && last_bullish(input.candles),
        "short" => last < ema20 && last_bearish(input.candles),
        _ => false,
    };
    if !confirmed {
        return None;
    }
    let score =
        (news.score + cfg.f64_of("score_bonus", 0.10)).clamp(0.0, cfg.f64_of("score_cap", 0.95));
    Some(StrategySignal::new(
        StrategyKind::NewsEvent,
        news.side,
        score,
        format!(
            "新闻事件 {}（重要性 {}，命中 {} 条）：{}",
            news.side, news.importance, news.count, news.title
        ),
        json!({
            "news_title": news.title,
            "importance": news.importance,
            "count": news.count,
            "ema20": ema20,
        }),
    ))
}

fn liquidation_reversal(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let bars = input.candles;
    if bars.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let closing = closes(bars);
    let rsi = rsi(
        &closing,
        cfg.i64_of("rsi_period", 14).clamp(2, 100) as usize,
    )?;
    let change_bars = cfg.i64_of("change_bars", 2).clamp(1, 20) as usize;
    let price_change = change_pct(bars, change_bars)?;
    let atr_move = input.atr_pct.max(0.01) * cfg.f64_of("price_atr", 1.5);
    let expected_5m = if input.quote_volume > 0.0 {
        input.quote_volume / cfg.f64_of("expected_5m_divisor", 288.0).max(1.0)
    } else {
        0.0
    };
    let min_liq_usd = if expected_5m > 0.0 {
        expected_5m * cfg.f64_of("liq_volume_ratio", 0.2).max(0.01)
    } else {
        cfg.f64_of("min_liq_usd", 100_000.0).max(1.0)
    };
    // 真实清算可用时以 WS 强平流为准；未连接时退回 OI+价格代理。
    let cascade_ratio = cfg.f64_of("cascade_ratio", 1.5).max(1.0);
    let strength_scale = cfg.f64_of("strength_scale", 3.0).max(0.01);
    let (long_liquidation, short_liquidation, liq_strength, source) =
        if input.context.liquidation_ready {
            let liquidation = input.context.liquidation.unwrap_or_default();
            let long_cascade = liquidation.long_usd_5m >= min_liq_usd
                && liquidation.long_usd_5m > liquidation.short_usd_5m * cascade_ratio;
            let short_cascade = liquidation.short_usd_5m >= min_liq_usd
                && liquidation.short_usd_5m > liquidation.long_usd_5m * cascade_ratio;
            let strongest = liquidation.long_usd_5m.max(liquidation.short_usd_5m);
            let strength = if expected_5m > 0.0 {
                (strongest / expected_5m / strength_scale).clamp(0.0, 1.0)
            } else {
                (strongest / min_liq_usd / strength_scale).clamp(0.0, 1.0)
            };
            (long_cascade, short_cascade, strength, "force_order")
        } else {
            let liquidation_like = input.oi_change_pct.is_finite()
                && input.oi_change_pct <= cfg.f64_of("oi_drop_pct", -2.0);
            let strength = (input.oi_change_pct.abs()
                / cfg.f64_of("oi_strength_scale", 10.0).max(0.01))
            .clamp(0.0, 1.0);
            (
                liquidation_like,
                liquidation_like,
                strength,
                "oi_price_proxy",
            )
        };
    // 清算瀑布反转：价格快速下杀 + 强平/减仓 + 最后一根出现反包。
    let long = long_liquidation
        && price_change <= -atr_move
        && last_bullish(bars)
        && rsi <= cfg.f64_of("rsi_long_max", 42.0);
    let short = short_liquidation
        && price_change >= atr_move
        && last_bearish(bars)
        && rsi >= cfg.f64_of("rsi_short_min", 58.0);
    let side = if long {
        "long"
    } else if short {
        "short"
    } else {
        return None;
    };
    // 当日清算密集区：顺方向的大额档位是磁吸目标，逆方向过近则视为风险。
    let cluster = input.context.liquidation_cluster;
    let cluster_min_usd = cfg.f64_of("cluster_min_usd", 25_000.0).max(0.0);
    let cluster_bonus_weight = cfg.f64_of("cluster_bonus", 0.05);
    let magnet_atr = cfg.f64_of("cluster_magnet_atr", 2.0).max(0.0);
    let risk_atr = cfg.f64_of("cluster_risk_atr", 1.0).max(0.0);
    let significant = |usd: Option<f64>| usd.is_some_and(|value| value >= cluster_min_usd);
    let cluster_bonus = if side == "long" {
        let magnet = cluster
            .above_pct
            .is_some_and(|distance| distance <= atr_move * magnet_atr)
            && significant(cluster.above_usd);
        let risk = cluster
            .below_pct
            .is_some_and(|distance| distance <= atr_move * risk_atr)
            && significant(cluster.below_usd);
        (if magnet { cluster_bonus_weight } else { 0.0 })
            - (if risk { cluster_bonus_weight } else { 0.0 })
    } else {
        let magnet = cluster
            .below_pct
            .is_some_and(|distance| distance <= atr_move * magnet_atr)
            && significant(cluster.below_usd);
        let risk = cluster
            .above_pct
            .is_some_and(|distance| distance <= atr_move * risk_atr)
            && significant(cluster.above_usd);
        (if magnet { cluster_bonus_weight } else { 0.0 })
            - (if risk { cluster_bonus_weight } else { 0.0 })
    };
    let score = cfg.f64_of("score_base", 0.55)
        + cfg.f64_of("score_move_weight", 0.20)
            * ((price_change.abs() / atr_move.max(0.01))
                / cfg.f64_of("score_move_scale", 3.0).max(0.01))
            .clamp(0.0, 1.0)
        + cfg.f64_of("score_strength_weight", 0.15) * liq_strength
        + cluster_bonus
        + cfg.f64_of("score_bonus", 0.10);
    Some(StrategySignal::new(
        StrategyKind::LiquidationReversal,
        side,
        score,
        format!(
            "清算瀑布反转（{source}）：2 根价格 {price_change:+.2}%，OI {:.2}%，RSI {rsi:.1}",
            input.oi_change_pct
        ),
        json!({
            "source": source,
            "price_change_pct": price_change,
            "oi_change_pct": input.oi_change_pct,
            "oi_change_4h_pct": input.oi_change_4h_pct,
            "rsi": rsi,
            "atr_move_pct": atr_move,
            "min_liq_usd": min_liq_usd,
            "cluster_bonus": cluster_bonus,
            "liquidation_cluster": cluster,
            "liquidation": input.context.liquidation,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_cfg() -> StrategyCfg {
        StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({}),
        }
    }

    fn candles(prices: &[f64]) -> Vec<CandleSnapshot> {
        prices
            .iter()
            .enumerate()
            .map(|(index, price)| CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open: if index == 0 {
                    *price
                } else {
                    prices[index - 1]
                },
                high: price * 1.003,
                low: price * 0.997,
                close: *price,
                volume: 100.0,
            })
            .collect()
    }

    fn cfg() -> EnsembleConfig {
        EnsembleConfig::from_strategy(&json!({}))
    }

    fn base_input<'a>(_symbol: &str, bars: &'a [CandleSnapshot]) -> StrategyInput<'a> {
        StrategyInput {
            candles: bars,
            candles_4h: &[],
            atr_pct: 1.0,
            vol_ratio: 1.5,
            spread_bps: 2.0,
            quote_volume: 100_000_000.0,
            oi_change_pct: 0.0,
            oi_change_4h_pct: Some(1.0),
            range_pos_24h: 0.5,
            prior_24h_trend_pct: 2.0,
            return_24h_pct: Some(1.0),
            atr_pct_24h: Some(24.0),
            btc_return_24h: Some(0.5),
            cross_section_rank: None,
            cross_section_zscore: None,
            universe_size: 12,
            vol_rank: None,
            funding_rate: Some(0.0001),
            funding_percentile: None,
            interval_hours: 1.0,
            now_sec: 1_699_999_200,
            atr_percentile: None,
            bb_width_percentile: None,
            breadth_pct: None,
            market_regime: MarketRegime::Neutral,
            flow: FlowInput::default(),
            news: None,
            model_signal: None,
            context: MarketContextInput::default(),
            factor_signals: &[],
        }
    }

    #[test]
    fn ensemble_can_be_disabled_as_a_whole() {
        let bars = candles(&vec![100.0; 80]);
        let input = base_input("BTCUSDT", &bars);
        let mut config = cfg();
        config.enabled = false;
        assert!(evaluate(&input, &config).is_empty());
    }

    #[test]
    fn order_flow_requires_all_flow_components() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 - index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.flow = FlowInput {
            imbalance: Some(-0.6),
            taker_delta: Some(-30.0),
            cvd_usd: Some(-5_000_000.0),
            ..FlowInput::default()
        };
        let signals = evaluate(&input, &cfg());
        assert!(signals
            .iter()
            .any(|signal| signal.strategy == StrategyKind::OrderFlow));
        assert!(signals
            .iter()
            .find(|signal| signal.strategy == StrategyKind::OrderFlow)
            .is_some_and(|signal| signal.side == "short"));
    }

    #[test]
    fn liquidation_reversal_needs_price_oi_and_bullish_reversal() {
        let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
        prices.push(90.0);
        prices.push(91.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.oi_change_pct = -6.0;
        input.atr_pct = 1.0;
        let signals = evaluate(&input, &cfg());
        let signal = signals
            .iter()
            .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
            .expect("清算代理应触发");
        assert_eq!(signal.side, "long");
        assert!(signal.features["source"] == "oi_price_proxy");
    }

    #[test]
    fn liquidation_reversal_uses_real_force_order_flow() {
        let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
        prices.push(90.0);
        prices.push(91.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.oi_change_pct = 0.0;
        input.quote_volume = 100_000_000.0;
        input.context.liquidation_ready = true;
        input.context.liquidation = Some(LiquidationInput {
            long_usd_5m: 5_000_000.0,
            short_usd_5m: 100_000.0,
            long_usd_15m: 6_000_000.0,
            short_usd_15m: 200_000.0,
            count_15m: 12,
            last_ts_ms: 1_700_000_000_000,
        });
        let signals = evaluate(&input, &cfg());
        let signal = signals
            .iter()
            .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
            .expect("真实强平流应触发");
        assert_eq!(signal.side, "long");
        assert!(signal.features["source"] == "force_order");
    }

    #[test]
    fn liquidation_reversal_stops_using_proxy_after_stream_connects() {
        let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
        prices.push(90.0);
        prices.push(91.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.oi_change_pct = -6.0;
        input.context.liquidation_ready = true;
        input.context.liquidation = None;
        assert!(!evaluate(&input, &cfg())
            .iter()
            .any(|signal| signal.strategy == StrategyKind::LiquidationReversal));
    }

    #[test]
    fn extreme_greed_reduces_long_scores() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.flow = FlowInput {
            imbalance: Some(0.6),
            taker_delta: Some(30.0),
            cvd_usd: Some(5_000_000.0),
            ..FlowInput::default()
        };
        let baseline = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
            .expect("订单流多单应触发");
        input.context.fear_greed = Some(92.0);
        let adjusted = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
            .expect("订单流多单仍应触发");
        assert!(adjusted.score < baseline.score);
    }

    #[test]
    fn basis_bias_steers_carry_funding_direction() {
        let bars = candles(&vec![100.0; 80]);
        let mut input = base_input("BTCUSDT", &bars);
        input.funding_percentile = Some(0.5);
        input.funding_rate = Some(0.0001);
        input.return_24h_pct = Some(0.0);
        input.oi_change_pct = 0.0;
        input.context.basis_pct = Some(-0.30);
        let long = factor_carry_funding(&input, &default_cfg()).expect("贴水应给出多单");
        assert_eq!(long.side, "long");
        input.context.basis_pct = Some(0.30);
        let short = factor_carry_funding(&input, &default_cfg()).expect("升水应给出空单");
        assert_eq!(short.side, "short");
    }

    #[test]
    fn macro_risk_off_reduces_long_scores() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.flow = FlowInput {
            imbalance: Some(0.6),
            taker_delta: Some(30.0),
            cvd_usd: Some(5_000_000.0),
            ..FlowInput::default()
        };
        let baseline = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
            .expect("订单流多单应触发");
        input.context.macro_context = MacroInput {
            stablecoin_change_7d_pct: Some(-2.0),
            dxy_change_5d_pct: Some(2.0),
            ..MacroInput::default()
        };
        let adjusted = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
            .expect("订单流多单仍应触发");
        assert!(adjusted.score < baseline.score);
    }

    #[test]
    fn wall_bias_rewards_support_and_penalizes_resistance() {
        let wall = WallInput {
            usd: Some(200_000.0),
            distance_pct: Some(0.3),
            ratio: Some(6.0),
        };
        let empty = WallInput::default();
        assert!(wall_bias("long", wall, empty, &default_cfg()) > 0.0);
        assert!(wall_bias("long", empty, wall, &default_cfg()) < 0.0);
        assert!(wall_bias("short", empty, wall, &default_cfg()) > 0.0);
        assert_eq!(wall_bias("long", empty, empty, &default_cfg()), 0.0);
    }

    #[test]
    fn liquidation_cluster_bonus_uses_direction_and_distance() {
        let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
        prices.push(90.0);
        prices.push(91.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.oi_change_pct = 0.0;
        input.quote_volume = 100_000_000.0;
        input.context.liquidation_ready = true;
        input.context.liquidation = Some(LiquidationInput {
            long_usd_5m: 5_000_000.0,
            short_usd_5m: 100_000.0,
            long_usd_15m: 6_000_000.0,
            short_usd_15m: 200_000.0,
            count_15m: 12,
            last_ts_ms: 1_700_000_000_000,
        });
        input.context.liquidation_cluster = LiquidationClusterInput {
            above_pct: Some(0.5),
            below_pct: Some(3.0),
            above_usd: Some(500_000.0),
            below_usd: Some(500_000.0),
        };
        let boosted = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
            .expect("清算反转应触发");
        input.context.liquidation_cluster = LiquidationClusterInput {
            above_pct: Some(10.0),
            below_pct: Some(0.3),
            above_usd: Some(500_000.0),
            below_usd: Some(500_000.0),
        };
        let penalized = evaluate(&input, &cfg())
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
            .expect("清算反转应触发");
        assert!(boosted.score > penalized.score);
    }

    #[test]
    fn news_event_requires_price_confirmation() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.2)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("SOLUSDT", &bars);
        input.news = Some(NewsInput {
            side: "long",
            score: 0.7,
            title: "ETF approved".into(),
            importance: 3,
            count: 2,
        });
        let signals = evaluate(&input, &cfg());
        assert!(signals
            .iter()
            .any(|signal| signal.strategy == StrategyKind::NewsEvent));

        input.news = Some(NewsInput {
            side: "short",
            score: 0.7,
            title: "Hack".into(),
            importance: 3,
            count: 2,
        });
        let signals = evaluate(&input, &cfg());
        assert!(!signals
            .iter()
            .any(|signal| signal.strategy == StrategyKind::NewsEvent));
    }

    #[test]
    fn mean_reversion_fires_on_range_extreme() {
        let mut prices = vec![100.0; 80];
        prices.push(96.0);
        prices.push(96.5);
        let bars = candles(&prices);
        let mut input = base_input("X", &bars);
        input.atr_pct = 1.0;
        input.prior_24h_trend_pct = -3.5;
        input.range_pos_24h = 0.2;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({
                "adx_max": 100.0,
                "z_entry": 1.5,
                "rsi_low": 45.0,
                "rsi_high": 55.0,
                "trend24_min": -15.0,
                "range_pos_max": 0.5,
            }),
        };
        let signal = mean_reversion(&input, &cfg).expect("均值回归应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn breakout_fires_on_new_high_with_volume() {
        let mut prices = vec![100.0; 80];
        prices.push(102.0);
        let bars = candles(&prices);
        let mut input = base_input("X", &bars);
        input.atr_pct = 1.0;
        input.vol_ratio = 2.0;
        input.prior_24h_trend_pct = 2.0;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({
                "period": 20,
                "adx_min": 0.0,
                "volume_ratio": 1.2,
                "trend24_max": 30.0,
                "max_distance_atr": 5.0,
            }),
        };
        let signal = breakout(&input, &cfg).expect("突破应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn indicators_are_sane() {
        let constant = vec![100.0; 50];
        assert!((ema(&constant, 20).unwrap() - 100.0).abs() < 1e-9);
        let rising: Vec<f64> = (0..50).map(|index| 100.0 + index as f64).collect();
        assert!(rsi(&rising, 14).unwrap() > 90.0);
        assert!(bollinger_z(&rising, 20).unwrap() > 1.0);
    }

    #[test]
    fn original_trend_factor_fires_on_aligned_uptrend() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 * 1.003f64.powi(index))
                .collect::<Vec<_>>(),
        );
        let closing = closes(&bars);
        let mut input = base_input("BTCUSDT", &bars);
        input.return_24h_pct =
            Some((closing[closing.len() - 1] / closing[closing.len() - 25] - 1.0) * 100.0);
        input.atr_pct_24h = Some(24.0);
        input.btc_return_24h = Some(2.0);
        let signal = factor_trend(
            &input,
            &StrategyCfg {
                enabled: true,
                min_score: 0.0,
                params: json!({"signal_min_score": 0.0, "adx_min": 0.0}),
            },
        )
        .expect("原模型 trend 因子应触发");
        assert_eq!(signal.side, "long");
        assert!(signal.score >= 0.55);
    }

    #[test]
    fn composite_factor_is_an_independent_candidate() {
        let bars = candles(&vec![100.0; 80]);
        let factors = [
            FactorSignal {
                name: "trend",
                score: 0.8,
            },
            FactorSignal {
                name: "mean_reversion",
                score: -0.8,
            },
            FactorSignal {
                name: "cross_section",
                score: 0.6,
            },
            FactorSignal {
                name: "breakout",
                score: 0.7,
            },
        ];
        let mut input = base_input("BTCUSDT", &bars);
        input.factor_signals = &factors;
        let mut zero_cfg = cfg();
        for (_, item) in &mut zero_cfg.strategies {
            item.min_score = 0.0;
        }
        let signal = evaluate(&input, &zero_cfg)
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::CompositeFactor)
            .expect("综合因子应成为独立候选");
        assert_eq!(signal.side, "long");
        assert!(
            (signal.score - 0.36).abs() < 0.02,
            "综合分应为加权平均: {}",
            signal.score
        );
    }

    #[test]
    fn factor_signals_do_not_modify_strategy_scores() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 * 1.003f64.powi(index))
                .collect::<Vec<_>>(),
        );
        let closing = closes(&bars);
        let return_24h = (closing[closing.len() - 1] / closing[closing.len() - 25] - 1.0) * 100.0;
        let factors = [
            FactorSignal {
                name: "trend",
                score: 0.9,
            },
            FactorSignal {
                name: "volume_vol",
                score: 0.8,
            },
        ];
        let mut zero_cfg = cfg();
        for (_, item) in &mut zero_cfg.strategies {
            item.min_score = 0.0;
        }
        let mut plain = base_input("BTCUSDT", &bars);
        plain.return_24h_pct = Some(return_24h);
        plain.btc_return_24h = Some(2.0);
        plain.atr_pct_24h = Some(24.0);
        let mut with_factors = base_input("BTCUSDT", &bars);
        with_factors.return_24h_pct = Some(return_24h);
        with_factors.btc_return_24h = Some(2.0);
        with_factors.atr_pct_24h = Some(24.0);
        with_factors.factor_signals = &factors;
        let score = |input: &StrategyInput<'_>| {
            evaluate(input, &zero_cfg)
                .into_iter()
                .find(|signal| signal.strategy == StrategyKind::Trend)
                .expect("趋势策略应触发")
                .score
        };
        assert!(
            (score(&plain) - score(&with_factors)).abs() < 1e-9,
            "因子只能形成独立候选，不能再修改策略分数"
        );
    }

    #[test]
    fn original_cross_section_factor_fires_on_top_rank() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("SOLUSDT", &bars);
        input.cross_section_rank = Some(0.95);
        input.cross_section_zscore = Some(1.5);
        input.vol_rank = Some(0.2);
        input.return_24h_pct = Some(6.0);
        input.btc_return_24h = Some(1.0);
        input.atr_pct_24h = Some(12.0);
        let signal =
            factor_cross_section(&input, &default_cfg()).expect("原模型 cross_section 因子应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn original_carry_factor_fires_on_negative_funding_extreme() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 - index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("ETHUSDT", &bars);
        input.funding_percentile = Some(0.05);
        input.funding_rate = Some(-0.001);
        input.return_24h_pct = Some(-5.0);
        input.oi_change_pct = -6.0;
        let signal =
            factor_carry_funding(&input, &default_cfg()).expect("原模型 carry_funding 因子应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn tsmom_fires_on_persistent_uptrend() {
        let bars = candles(
            &(0..120)
                .map(|index| 100.0 * 1.01f64.powi(index))
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.atr_pct = 1.0;
        input.atr_pct_24h = Some(24.0);
        let signal = tsmom(&input, &default_cfg()).expect("多周期时序动量应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn regime_switch_fires_on_low_choppiness_breakout() {
        let bars = candles(
            &(0..120)
                .map(|index| 100.0 * 1.004f64.powi(index))
                .collect::<Vec<_>>(),
        );
        let signal = regime_switch(
            &base_input("BTCUSDT", &bars),
            &StrategyCfg {
                enabled: true,
                min_score: 0.0,
                params: json!({"trend_volume_ratio": 0.0, "trend_adx_min": 0.0}),
            },
        );
        let signal = signal.expect("低 CHOP 趋势应触发");
        assert_eq!(signal.side, "long");
        assert_eq!(signal.features["regime"], "trend");
    }

    #[test]
    fn regime_switch_trend_rejects_low_volume() {
        let bars = candles(
            &(0..120)
                .map(|index| 100.0 * 1.004f64.powi(index))
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.vol_ratio = 0.5;
        let signal = regime_switch(
            &input,
            &StrategyCfg {
                enabled: true,
                min_score: 0.0,
                params: json!({"trend_volume_ratio": 1.2, "trend_adx_min": 0.0}),
            },
        );
        assert!(signal.is_none(), "低量假突破不得开仓");
    }

    #[test]
    fn breakout_rejects_overextended_entry() {
        let mut prices = vec![100.0; 80];
        prices.push(110.0);
        let bars = candles(&prices);
        let mut input = base_input("X", &bars);
        input.atr_pct = 1.0;
        input.vol_ratio = 2.0;
        input.prior_24h_trend_pct = 2.0;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({
                "period": 20,
                "adx_min": 0.0,
                "volume_ratio": 1.2,
                "trend24_max": 30.0,
                "max_distance_atr": 0.5,
            }),
        };
        assert!(
            breakout(&input, &cfg).is_none(),
            "离突破位超过 0.5 ATR 属于追高，应放弃"
        );
    }

    #[test]
    fn volatility_breakout_rejects_overextended_entry() {
        let mut prices = vec![100.0; 80];
        prices.push(104.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.vol_ratio = 2.0;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({"max_extension_atr": 0.1, "trend24_max": 100.0}),
        };
        assert!(volatility_breakout(&input, &cfg).is_none());
    }

    #[test]
    fn volatility_breakout_respects_volume_ratio_cfg() {
        let mut prices = vec![100.0; 80];
        prices.push(104.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.vol_ratio = 1.5;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({
                "volume_ratio": 2.0,
                "max_extension_atr": 10.0,
                "trend24_max": 100.0
            }),
        };
        assert!(
            volatility_breakout(&input, &cfg).is_none(),
            "量比未达配置门槛应放弃"
        );
    }

    #[test]
    fn volatility_breakout_fires_after_squeeze() {
        let mut prices = vec![100.0; 80];
        prices.push(104.0);
        let bars = candles(&prices);
        let mut input = base_input("ETHUSDT", &bars);
        input.vol_ratio = 2.0;
        let signal = volatility_breakout(
            &input,
            &StrategyCfg {
                enabled: true,
                min_score: 0.0,
                params: json!({"max_extension_atr": 10.0, "trend24_max": 100.0}),
            },
        )
        .expect("压缩后放量突破应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn quarter_hour_only_fires_near_opening_marks() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.2)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("SOLUSDT", &bars);
        input.flow = FlowInput {
            imbalance: Some(0.8),
            taker_delta: Some(100.0),
            cvd_usd: Some(5_000_000.0),
            ..FlowInput::default()
        };
        input.now_sec = 1_699_999_200; // 整点
        assert!(quarter_hour(&input, &cfg().cfg(StrategyKind::QuarterHour)).is_some());
        input.now_sec = 1_699_999_200 + 7 * 60; // 第 7 分钟
        assert!(quarter_hour(&input, &cfg().cfg(StrategyKind::QuarterHour)).is_none());
    }

    #[test]
    fn nq_qxqy_model_signal_passes_through_as_strategy() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.model_signal = Some(ModelSignalInput {
            side: "long",
            score: 0.7,
        });
        let signals = evaluate(&input, &cfg());
        let signal = signals
            .iter()
            .find(|signal| signal.strategy == StrategyKind::NqQxqy)
            .expect("nq_qxqy 模型信号应进入策略池");
        assert_eq!(signal.side, "long");
        assert!((signal.score - 0.7).abs() < 1e-9);
    }

    #[test]
    fn trend_pullback_fires_on_uptrend_pullback() {
        let mut prices: Vec<f64> = (0..200).map(|index| 100.0 * 1.001f64.powi(index)).collect();
        for _ in 0..5 {
            let last = *prices.last().unwrap();
            prices.push(last * 0.999);
        }
        for _ in 0..5 {
            let last = *prices.last().unwrap();
            prices.push(last * 1.001);
        }
        let bars = candles(&prices);
        let mut input = base_input("BTCUSDT", &bars);
        input.atr_pct = 1.0;
        input.prior_24h_trend_pct = 0.0;
        input.range_pos_24h = 0.5;
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({
                "adx_min": 0.0,
                "pullback_atr": 10.0,
                "trend24_max": 100.0,
                "trend24_min": -100.0,
                "range_pos_max": 1.0,
            }),
        };
        let signal = trend_pullback(&input, &cfg).expect("趋势回调应触发");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn flow_absorption_fires_when_aggressive_sells_are_absorbed() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + (index as f64 * 0.05).min(0.4))
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.atr_pct = 1.0;
        input.flow = FlowInput {
            imbalance: Some(0.45),
            taker_delta: Some(-60.0),
            cvd_usd: Some(-2_000_000.0),
            ..FlowInput::default()
        };
        let cfg = StrategyCfg {
            enabled: true,
            min_score: 0.0,
            params: json!({"taker_delta": 20.0, "price_atr": 0.1}),
        };
        let signal = flow_absorption(&input, &cfg).expect("主动卖出被吸收应触发");
        assert_eq!(signal.side, "long");
        assert_eq!(signal.features["source"], "order_flow_absorption");
    }

    #[test]
    fn dedup_by_family_keeps_only_the_best_signal() {
        let strong = StrategySignal::new(
            StrategyKind::Tsmom,
            "long",
            0.82,
            "strong".into(),
            json!({}),
        );
        let weak =
            StrategySignal::new(StrategyKind::Trend, "short", 0.60, "weak".into(), json!({}));
        let event = StrategySignal::new(
            StrategyKind::NewsEvent,
            "long",
            0.70,
            "event".into(),
            json!({}),
        );
        let deduped = dedup_by_family(&[strong, weak, event]);
        assert_eq!(deduped.len(), 2, "动量族只保留一条，事件族另算");
        assert!(deduped
            .iter()
            .any(|signal| signal.strategy == StrategyKind::Tsmom && signal.score == 0.82));
        assert!(!deduped
            .iter()
            .any(|signal| signal.strategy == StrategyKind::Trend));
    }

    #[test]
    fn market_regime_penalizes_counter_trend_signals() {
        let bars = candles(
            &(0..80)
                .map(|index| 100.0 + index as f64 * 0.1)
                .collect::<Vec<_>>(),
        );
        let mut input = base_input("BTCUSDT", &bars);
        input.model_signal = Some(ModelSignalInput {
            side: "long",
            score: 0.7,
        });
        input.market_regime = MarketRegime::RiskOff;
        let signals = evaluate(&input, &cfg());
        let model = signals
            .iter()
            .find(|signal| signal.strategy == StrategyKind::NqQxqy)
            .expect("模型信号应保留");
        assert!(model.score < 0.7, "risk-off 必须压低多单分数");
        assert_eq!(model.features["market_context"]["regime"], "riskoff");
    }

    #[test]
    fn best_signal_prefers_score_then_priority() {
        let high = StrategySignal::new(
            StrategyKind::MeanReversion,
            "long",
            0.8,
            "a".into(),
            json!({}),
        );
        let event =
            StrategySignal::new(StrategyKind::NewsEvent, "short", 0.8, "b".into(), json!({}));
        let low = StrategySignal::new(StrategyKind::Breakout, "long", 0.6, "c".into(), json!({}));
        let signals = [high, event, low];
        let winner = best(&signals).unwrap();
        assert_eq!(winner.strategy, StrategyKind::NewsEvent);
    }
}
