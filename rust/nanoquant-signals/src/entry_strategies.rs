//! 多策略独立评估：每轮对每个标的分别判断，任一策略通过即可进入开仓链路。
//!
//! 策略之间不共享打分，也不要求共振；这里只负责产出候选信号，
//! 后续的仓位计算、败率门禁、新闻否决、AI 复核与硬风控仍由 runtime 统一执行。

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::CandleSnapshot;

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

impl StrategyFamily {
    /// T8 允许被族头替代的六个族；Combined（模型/综合因子）与事件类永不在此列。
    pub const MIGRATABLE: [StrategyFamily; 6] = [
        StrategyFamily::Momentum,
        StrategyFamily::Breakout,
        StrategyFamily::MeanReversion,
        StrategyFamily::RelativeValue,
        StrategyFamily::Carry,
        StrategyFamily::Flow,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Combined => "combined",
            Self::Momentum => "momentum",
            Self::Breakout => "breakout",
            Self::MeanReversion => "mean_reversion",
            Self::RelativeValue => "relative_value",
            Self::Carry => "carry",
            Self::Flow => "flow",
            Self::News => "news",
            Self::Liquidation => "liquidation",
        }
    }

    /// 只解析可迁移的六族；其他名字（含 news/liquidation/combined）一律忽略。
    pub fn from_name(value: &str) -> Option<Self> {
        Self::MIGRATABLE
            .iter()
            .copied()
            .find(|family| family.name() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MarketRegime {
    #[default]
    Neutral,
    RiskOn,
    RiskOff,
}

impl MarketRegime {

    /// 兼容配置里的 `risk_on/risk_off` 与日志里的 `riskon/riskoff` 写法。
    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "neutral" => Some(Self::Neutral),
            "risk_on" | "riskon" => Some(Self::RiskOn),
            "risk_off" | "riskoff" => Some(Self::RiskOff),
            _ => None,
        }
    }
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

    /// 在 `StrategyKind::ALL` 中的下标；`EnsembleConfig::strategies` 按该顺序构建。
    pub(crate) fn slot(self) -> usize {
        match self {
            Self::NqQxqy => 0,
            Self::Trend => 1,
            Self::Tsmom => 2,
            Self::RegimeSwitch => 3,
            Self::VolatilityBreakout => 4,
            Self::TrendPullback => 5,
            Self::Breakout => 6,
            Self::MeanReversion => 7,
            Self::CrossSection => 8,
            Self::CarryFunding => 9,
            Self::OrderFlow => 10,
            Self::FlowAbsorption => 11,
            Self::QuarterHour => 12,
            Self::NewsEvent => 13,
            Self::LiquidationReversal => 14,
            Self::CompositeFactor => 15,
        }
    }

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

/// 单个策略的开关与阈值参数。
///
/// 这里不再有 `min_score`：分数已不再作为开仓拦截条件（见 `evaluate`），
/// 旧配置里的 `min_score` 字段会被忽略，只保留读取兼容。
#[derive(Debug, Clone)]
pub struct StrategyCfg {
    pub enabled: bool,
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

/// P3b：单个族的连续条件权重（BTC 24h 收益/广度双阈值）。
#[derive(Debug, Clone, Copy)]
pub struct FamilyConditionWeight {
    pub family: StrategyFamily,
    pub btc_return_24h_max: f64,
    pub breadth_max: f64,
    pub weight: f64,
}

/// `strategy.ensemble` 配置；缺省时全部策略开启，保证部署后立即生效。
#[derive(Debug, Clone)]
pub struct EnsembleConfig {
    pub enabled: bool,
    /// ensemble 根节点参数：全局修正系数、综合因子权重等。
    pub params: Value,
    pub strategies: Vec<(StrategyKind, StrategyCfg)>,
    /// T8：被族头替代而停用的族；只能包含 `MIGRATABLE` 六族。
    pub disabled_families: Vec<StrategyFamily>,
    /// P3：按市场 regime 调整六族分数；缺省 1.0，事件类与 Combined 永远不受影响。
    pub family_regime_weights: HashMap<(StrategyFamily, MarketRegime), f64>,
    /// P3b：按连续市场条件调整六族分数；空 = 不调整。
    pub family_condition_weights: Vec<FamilyConditionWeight>,
}

impl EnsembleConfig {
    pub fn from_strategy(strategy: &Value) -> Self {
        let root = &strategy["ensemble"];
        let enabled = root["enabled"].as_bool().unwrap_or(true);
        // `ensemble.min_score` 与各策略的 `min_score` 已不再作为开仓门槛，
        // 旧配置里这两个字段会被忽略（保留读取兼容，避免历史配置写入时报错）。
        let mut strategies = Vec::with_capacity(StrategyKind::ALL.len());
        for kind in StrategyKind::ALL {
            let item = &root[kind.name()];
            strategies.push((
                kind,
                StrategyCfg {
                    enabled: item["enabled"].as_bool().unwrap_or(true),
                    params: item.clone(),
                },
            ));
        }
        let disabled_families = root["disabled_families"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().and_then(StrategyFamily::from_name))
                    .collect()
            })
            .unwrap_or_default();
        let family_regime_weights = root["family_regime_weights"]
            .as_object()
            .map(|families| {
                let mut weights: HashMap<(StrategyFamily, MarketRegime), f64> = HashMap::new();
                for (family_name, regimes) in families {
                    let Some(family) = StrategyFamily::from_name(family_name) else {
                        continue;
                    };
                    let Some(regimes) = regimes.as_object() else {
                        continue;
                    };
                    for (regime_name, value) in regimes {
                        let Some(regime) = MarketRegime::from_name(regime_name) else {
                            continue;
                        };
                        let Some(weight) = value.as_f64().filter(|value| value.is_finite()) else {
                            continue;
                        };
                        weights.insert((family, regime), weight.clamp(0.0, 2.0));
                    }
                }
                weights
            })
            .unwrap_or_default();
        let family_condition_weights = root["family_condition_weights"]
            .as_object()
            .map(|families| {
                let mut rules = Vec::new();
                for (family_name, rule) in families {
                    let Some(family) = StrategyFamily::from_name(family_name) else {
                        continue;
                    };
                    let Some(rule) = rule.as_object() else {
                        continue;
                    };
                    let Some(btc_return_24h_max) =
                        rule.get("btc_return_24h_max").and_then(Value::as_f64)
                    else {
                        continue;
                    };
                    let Some(breadth_max) = rule.get("breadth_max").and_then(Value::as_f64) else {
                        continue;
                    };
                    let Some(weight) = rule.get("weight").and_then(Value::as_f64) else {
                        continue;
                    };
                    if !btc_return_24h_max.is_finite()
                        || !breadth_max.is_finite()
                        || !weight.is_finite()
                    {
                        continue;
                    }
                    rules.push(FamilyConditionWeight {
                        family,
                        btc_return_24h_max,
                        breadth_max: breadth_max.clamp(0.0, 1.0),
                        weight: weight.clamp(0.0, 2.0),
                    });
                }
                rules
            })
            .unwrap_or_default();
        Self {
            enabled,
            params: root.clone(),
            strategies,
            disabled_families,
            family_regime_weights,
            family_condition_weights,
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
        // 常规路径直接按 ALL 顺序取下标；万一调用方打乱了顺序，再退回线性查找。
        if let Some((name, cfg)) = self.strategies.get(kind.slot()) {
            if *name == kind {
                return cfg;
            }
        }
        self.strategies
            .iter()
            .find(|(name, _)| *name == kind)
            .map(|(_, cfg)| cfg)
            .expect("strategy config must exist")
    }

    pub fn active(&self, kind: StrategyKind) -> bool {
        self.enabled
            && self.cfg(kind).enabled
            && !self.disabled_families.contains(&kind.family())
    }

    /// P3：按族与市场 regime 读取分数乘数；只对六族生效，事件类与 Combined 恒为 1.0。
    pub fn family_regime_weight(&self, family: StrategyFamily, regime: MarketRegime) -> f64 {
        self.family_regime_weights
            .get(&(family, regime))
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 2.0)
    }

    /// P3b：按连续条件读取分数乘数；数据缺失时不触发（保持 1.0）。
    pub fn family_condition_weight(&self, family: StrategyFamily, input: &StrategyInput<'_>) -> f64 {
        let mut multiplier: f64 = 1.0;
        for rule in &self.family_condition_weights {
            if rule.family != family {
                continue;
            }
            let btc_return = input.btc_return_24h.unwrap_or(f64::INFINITY);
            let breadth = input.breadth_pct.unwrap_or(f64::INFINITY);
            if btc_return <= rule.btc_return_24h_max && breadth <= rule.breadth_max {
                multiplier = multiplier.min(rule.weight);
            }
        }
        multiplier.clamp(0.0, 2.0)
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
    pub footprint: Vec<crate::FootprintLevel>,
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
    /// 短回看横截面反转的标准化分数（全池短周期收益 zscore；越低越倾向做多反转）。
    pub reversal_zscore: Option<f64>,
    /// 慢速横截面动量的标准化分数（全池 4h 长窗口收益 zscore；越高越倾向做多动量）。
    pub slow_momentum_zscore: Option<f64>,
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
    /// 与 `candles` 等长的收盘价序列，由调用方预先提取一次供所有策略复用。
    pub closing: Vec<f64>,
    /// 是否在每个信号的 features 中写入 `market_context` 审计快照。
    /// 实盘与诊断保持 true；回测只用分数与校准字段，可传 false 省去逐信号构造 JSON。
    pub emit_market_context: bool,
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

/// 综合因子各因子的配置键；显式列出，保证配置审计能确认每个权重都已接线。
fn composite_weight_key(name: &str) -> &'static str {
    match name {
        "trend" => "weight_trend",
        "mean_reversion" => "weight_mean_reversion",
        "cross_section" => "weight_cross_section",
        "breakout" => "weight_breakout",
        "carry_funding" => "weight_carry_funding",
        "flow" => "weight_flow",
        "reversal" => "weight_reversal",
        "volume_vol" => "weight_volume_vol",
        _ => "weight_unknown",
    }
}

/// 综合因子的有效权重（配置覆盖后的实际值），供面板展示与审计。
pub fn composite_factor_weights(cfg: &StrategyCfg) -> Vec<(&'static str, f64)> {
    COMPOSITE_FACTOR_WEIGHTS
        .iter()
        .map(|(name, default_weight)| {
            (
                *name,
                cfg.f64_of(composite_weight_key(name), *default_weight).max(0.0),
            )
        })
        .collect()
}

/// 把 8 个内置因子加权合成一个独立候选；不修改任何策略的评分。
fn composite_factor(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    let mut weighted = 0.0;
    let mut coverage = 0.0;
    let mut matched: [Option<f64>; COMPOSITE_FACTOR_WEIGHTS.len()] =
        [None; COMPOSITE_FACTOR_WEIGHTS.len()];
    for (index, (name, default_weight)) in COMPOSITE_FACTOR_WEIGHTS.iter().enumerate() {
        let Some(factor) = input
            .factor_signals
            .iter()
            .find(|factor| factor.name == *name)
        else {
            continue;
        };
        let weight = cfg
            .f64_of(composite_weight_key(name), *default_weight)
            .max(0.0);
        weighted += factor.score * weight;
        coverage += weight;
        matched[index] = Some(factor.score);
    }
    if coverage < cfg.f64_of("min_coverage", COMPOSITE_MIN_COVERAGE) {
        return None;
    }
    let composite = (weighted / coverage).clamp(-1.0, 1.0);
    if composite.abs() < cfg.f64_of("direction_min_score", COMPOSITE_MIN_SCORE) {
        return None;
    }
    // 只有真正产出信号时才构造特征 JSON，避免为未达阈值的候选白分配对象。
    let used: Vec<Value> = matched
        .iter()
        .enumerate()
        .filter_map(|(index, score)| {
            score.map(|score| {
                json!({
                    "name": COMPOSITE_FACTOR_WEIGHTS[index].0,
                    "score": (score * 100.0).round() / 100.0,
                })
            })
        })
        .collect();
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

/// 单个策略的评测入口：统一签名后按固定顺序调度。
type StrategyFn = for<'a> fn(&StrategyInput<'a>, &StrategyCfg) -> Option<StrategySignal>;

/// 评测顺序必须与历史硬编码顺序一致：输出顺序会传递到下游的同分排序与族内去重。
const EVALUATION_ORDER: [(StrategyKind, StrategyFn); 16] = [
    (StrategyKind::NqQxqy, nq_qxqy),
    (StrategyKind::CompositeFactor, composite_factor),
    (StrategyKind::TrendPullback, trend_pullback),
    (StrategyKind::Trend, factor_trend),
    (StrategyKind::Tsmom, tsmom),
    (StrategyKind::RegimeSwitch, regime_switch),
    (StrategyKind::VolatilityBreakout, volatility_breakout),
    (StrategyKind::CrossSection, factor_cross_section),
    (StrategyKind::CarryFunding, factor_carry_funding),
    (StrategyKind::Breakout, breakout),
    (StrategyKind::MeanReversion, mean_reversion),
    (StrategyKind::OrderFlow, order_flow),
    (StrategyKind::FlowAbsorption, flow_absorption),
    (StrategyKind::QuarterHour, quarter_hour),
    (StrategyKind::NewsEvent, news_event),
    (StrategyKind::LiquidationReversal, liquidation_reversal),
];

/// 模型方向直接作为候选：分数即模型置信度。
fn nq_qxqy(input: &StrategyInput<'_>, _cfg: &StrategyCfg) -> Option<StrategySignal> {
    let model = input.model_signal.as_ref()?;
    let score = model.score.clamp(0.0, 1.0);
    Some(StrategySignal::new(
        StrategyKind::NqQxqy,
        model.side,
        score,
        format!("nq-qxqy 模型方向 {}", model.side),
        json!({"source": "nq_qxqy", "model_score": score}),
    ))
}

/// 评估所有启用的策略；返回全部触发的候选信号（不再按分数过滤）。
pub fn evaluate(input: &StrategyInput<'_>, cfg: &EnsembleConfig) -> Vec<StrategySignal> {
    if !cfg.enabled {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (kind, run) in EVALUATION_ORDER {
        if !cfg.active(kind) {
            continue;
        }
        let signal = run(input, cfg.cfg(kind));
        if let Some(signal) = signal {
            out.push(signal);
        }
    }
    // 行情上下文修正：极端波动降置信度。regime 只作为策略输入与诊断字段，
    // 不再按 24h 方向对多空评分做顺势加减分。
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
    // 以下乘数只依赖全局配置与 market context，与具体信号无关：
    // 配置读取提到循环外，循环内只按方向取数。
    let fear_greed_high = cfg.global_f64("fear_greed_extreme_high", 85.0);
    let fear_greed_low = cfg.global_f64("fear_greed_extreme_low", 15.0);
    let fear_greed_mult = cfg.global_f64("fear_greed_mult", 0.90);
    // 情绪极端时做逆向降温：极度贪婪压多单、极度恐惧压空单。
    let (fear_greed_long, fear_greed_short) = match input.context.fear_greed {
        Some(value) if value >= fear_greed_high => (fear_greed_mult, 1.0),
        Some(value) if value <= fear_greed_low => (1.0, fear_greed_mult),
        _ => (1.0, 1.0),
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
    let crowd_long = (1.0 - crowd_weight * crowd_bias).clamp(crowd_min, crowd_max);
    let crowd_short = (1.0 + crowd_weight * crowd_bias).clamp(crowd_min, crowd_max);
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
    let macro_long = if risk_off_votes >= macro_vote_threshold {
        cfg.global_f64("macro_risk_off_long_mult", 0.90)
    } else {
        1.0
    };
    let macro_short = if risk_on_votes >= macro_vote_threshold {
        cfg.global_f64("macro_risk_on_short_mult", 0.95)
    } else {
        1.0
    };
    let mvrv_extreme_high = cfg.global_f64("mvrv_extreme_high", 4.0);
    let mvrv_extreme_low = cfg.global_f64("mvrv_extreme_low", 1.0);
    let mvrv_long = match macro_context.btc_mvrv {
        Some(value) if value >= mvrv_extreme_high => cfg.global_f64("mvrv_high_long_mult", 0.85),
        _ => 1.0,
    };
    let mvrv_short = match macro_context.btc_mvrv {
        Some(value) if value <= mvrv_extreme_low => cfg.global_f64("mvrv_low_short_mult", 0.90),
        _ => 1.0,
    };
    for signal in &mut out {
        let family_regime_multiplier =
            cfg.family_regime_weight(signal.strategy.family(), input.market_regime);
        let family_condition_multiplier =
            cfg.family_condition_weight(signal.strategy.family(), input);
        let family_multiplier = family_regime_multiplier * family_condition_multiplier;
        let (fear_greed_multiplier, crowd_multiplier, macro_multiplier, mvrv_multiplier) =
            match signal.side {
                "long" => (fear_greed_long, crowd_long, macro_long, mvrv_long),
                "short" => (fear_greed_short, crowd_short, macro_short, mvrv_short),
                _ => (1.0, 1.0, 1.0, 1.0),
            };
        signal.score = (signal.score
            * volatility_multiplier
            * fear_greed_multiplier
            * crowd_multiplier
            * macro_multiplier
            * mvrv_multiplier
            * family_multiplier)
        .clamp(0.0, 1.0);
        if input.emit_market_context {
            if let Some(object) = signal.features.as_object_mut() {
                object.insert(
                    "market_context".into(),
                    json!({
                        "regime": format!("{:?}", input.market_regime).to_lowercase(),
                        "family_regime_weight": family_regime_multiplier,
                        "family_condition_weight": family_condition_multiplier,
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
    }
    // 分数不再作为开仓门槛。
    //
    // 线上 250 笔归因显示分数没有区分度（盈利单 |score| 0.606 / 亏损单 0.614），
    // 回测加权组同样如此（胜单 0.501 / 败单 0.502）：拿一个没有信息的量去拦截
    // 开仓，只会在无意义的位置裁掉成交量。
    //
    // 分数仍然承担三件事：同轮多策略排序取最高分、杠杆缩放输入、AI 复核事实与审计记录。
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

/// 同族去重（消费所有权版本）：语义与 `dedup_by_family` 一致，
/// 但在已不再需要原始信号的调用方可省去每个候选的特征 JSON 克隆。
pub fn dedup_by_family_owned(signals: Vec<StrategySignal>) -> Vec<StrategySignal> {
    let mut best: std::collections::HashMap<StrategyFamily, StrategySignal> =
        std::collections::HashMap::new();
    for signal in signals {
        let family = signal.strategy.family();
        match best.get(&family) {
            Some(current) if current.score >= signal.score => {}
            _ => {
                best.insert(family, signal);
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

pub fn closes(candles: &[CandleSnapshot]) -> Vec<f64> {
    candles.iter().map(|candle| candle.close).collect()
}

pub fn ema(values: &[f64], period: usize) -> Option<f64> {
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

pub fn rsi(closes: &[f64], period: usize) -> Option<f64> {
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
pub fn adx(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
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

pub fn bollinger_z(closes: &[f64], period: usize) -> Option<f64> {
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
pub fn donchian_position(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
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

pub fn change_pct(candles: &[CandleSnapshot], bars: usize) -> Option<f64> {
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
    // 只用最后 `lookback` 个 ATR 窗口：尾部 `period + lookback` 根就够，
    // 不必对整段历史求真实波幅（回测的 slice 可达上万根，整段扫描会主导耗时）。
    let start = candles.len() - (period + lookback);
    let mut true_ranges = Vec::with_capacity(period + lookback);
    let mut previous_close = candles[start - 1].close;
    for candle in &candles[start..] {
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        true_ranges.push(true_range);
        previous_close = candle.close;
    }
    let mut values = Vec::with_capacity(lookback + 1);
    for end in period..=true_ranges.len() {
        let atr = true_ranges[end - period..end].iter().sum::<f64>() / period as f64;
        let close = candles[start + end - 1].close;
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
    // 同 `atr_percentile`：只算最后 `lookback` 个窗口，不扫整段历史。
    // 直接在蜡烛切片上取 close，避免每轮为分位单独复制一份收盘价数组。
    let offset = candles.len() - (period + lookback);
    let closing = &candles[offset..];
    let mut widths = Vec::with_capacity(lookback + 1);
    for end in period..=closing.len() {
        let window = &closing[end - period..end];
        let mean = window.iter().map(|candle| candle.close).sum::<f64>() / period as f64;
        if mean <= 0.0 {
            continue;
        }
        let variance = window
            .iter()
            .map(|candle| (candle.close - mean).powi(2))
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

pub fn last_bullish(candles: &[CandleSnapshot]) -> bool {
    candles
        .last()
        .is_some_and(|candle| candle.close >= candle.open)
}

pub fn last_bearish(candles: &[CandleSnapshot]) -> bool {
    candles
        .last()
        .is_some_and(|candle| candle.close <= candle.open)
}

pub fn stddev(values: &[f64], period: usize) -> Option<f64> {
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

pub fn bollinger_bands(values: &[f64], period: usize) -> Option<(f64, f64)> {
    if period == 0 || values.len() < period {
        return None;
    }
    let window = &values[values.len() - period..];
    let mean = window.iter().sum::<f64>() / period as f64;
    let stddev = stddev(values, period)?;
    Some((mean, stddev))
}

/// 随机指标 %K：收盘价在最近 N 根高低区间中的位置。
pub fn stochastic_k(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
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
pub fn choppiness(candles: &[CandleSnapshot], period: usize) -> Option<f64> {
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
    let closing = input.closing.as_slice();
    let (mean, stddev) = bollinger_bands(
        closing,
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
    let closing = input.closing.as_slice();
    let (mean, band_stddev) = bollinger_bands(closing, period)?;
    if band_stddev <= 0.0 || mean <= 0.0 {
        return None;
    }
    // 最近若干根的最窄带宽在窗口中的分位；只有压缩后才允许突破。
    let bandwidth_window = cfg.i64_of("bandwidth_window", 50).clamp(10, 500) as usize;
    let mut widths = Vec::with_capacity(bandwidth_window);
    for end in (period..=closing.len()).rev().take(bandwidth_window) {
        let window = &closing[end - period..end];
        let window_mean = window.iter().sum::<f64>() / period as f64;
        if window_mean <= 0.0 {
            continue;
        }
        // 与 `stddev(&closing[..end], period)` 逐项一致：窗口相同、均值复用同一累加顺序。
        let variance = window
            .iter()
            .map(|value| (value - window_mean).powi(2))
            .sum::<f64>()
            / period as f64;
        widths.push(variance.sqrt() / window_mean);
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
    let closing = input.closing.as_slice();
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        closing,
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
    let closing = input.closing.as_slice();
    let fast = ema(closing, cfg.i64_of("ema_fast", 12).clamp(2, 200) as usize)?;
    let slow = ema(closing, cfg.i64_of("ema_slow", 48).clamp(3, 400) as usize)?;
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

/// 短回看横截面反转的原始收益（%）：最近 `bars` 根主周期 K 线的收盘价变化。
/// 默认 k=3 根（参考区间 2–4 根）；调用方对全池原始值做 zscore 后传入。
pub fn short_reversal_return_pct(closing: &[f64], bars: usize) -> Option<f64> {
    let bars = bars.max(1);
    if closing.len() <= bars {
        return None;
    }
    let current = *closing.last()?;
    let base = *closing.get(closing.len() - 1 - bars)?;
    if !current.is_finite() || !base.is_finite() || base <= 0.0 || current <= 0.0 {
        return None;
    }
    let value = (current / base - 1.0) * 100.0;
    value.is_finite().then_some(value)
}

/// 慢速横截面动量的原始收益（%）：使用 4h K 线的 `momentum_hours` 窗口。
/// 参考窗口 k≈336–500 小时（84–125 根 4h）；默认 336 小时（14 天）。
pub fn slow_momentum_return_pct(candles_4h: &[CandleSnapshot], momentum_hours: f64) -> Option<f64> {
    if !momentum_hours.is_finite() || momentum_hours <= 0.0 {
        return None;
    }
    let bars = ((momentum_hours / 4.0).round() as usize).max(1);
    if candles_4h.len() <= bars {
        return None;
    }
    let current = candles_4h.last()?.close;
    let base = candles_4h.get(candles_4h.len() - 1 - bars)?.close;
    if !current.is_finite() || !base.is_finite() || base <= 0.0 || current <= 0.0 {
        return None;
    }
    let value = (current / base - 1.0) * 100.0;
    value.is_finite().then_some(value)
}

/// `CrossSection` 新实现：短回看横截面反转 + 慢速动量等波动 50/50 混合。
///
/// 两手信号都已由调用方按全池截面做了 zscore（等波动尺度），此处按 `weight_reversal`
/// / `weight_momentum`（默认各 0.5）加权；`reversal_band`（默认 2.5σ）为两端饱和带。
/// 反转方向与近期收益相反：近期跌得越多（z 越低）多头分越高；慢速动量同向。
fn factor_cross_section(input: &StrategyInput<'_>, cfg: &StrategyCfg) -> Option<StrategySignal> {
    if input.universe_size < cfg.i64_of("min_universe", 10).clamp(1, 1000) as usize
        || input.quote_volume < cfg.f64_of("min_quote_volume", 10_000_000.0).max(0.0)
    {
        return None;
    }
    let reversal_z = input
        .reversal_zscore
        .filter(|value| value.is_finite())?;
    let momentum_z = input
        .slow_momentum_zscore
        .filter(|value| value.is_finite())?;
    let band = cfg.f64_of("reversal_band", 2.5).max(0.1);
    let weight_reversal = cfg.f64_of("weight_reversal", 0.5).max(0.0);
    let weight_momentum = cfg.f64_of("weight_momentum", 0.5).max(0.0);
    let total_weight = weight_reversal + weight_momentum;
    if total_weight <= 0.0 {
        return None;
    }
    // 反转腿取负号：短期跌得多（z 为负）→ 反转做多；涨得多 → 反转做空。
    let reversal_leg = (-reversal_z / band).clamp(-1.0, 1.0);
    let momentum_leg = (momentum_z / band).clamp(-1.0, 1.0);
    let score =
        (weight_reversal * reversal_leg + weight_momentum * momentum_leg) / total_weight;
    if score.abs() < cfg.f64_of("signal_min_score", 0.08) {
        return None;
    }
    let side = if score > 0.0 { "long" } else { "short" };
    Some(StrategySignal::new(
        StrategyKind::CrossSection,
        side,
        score.abs(),
        format!(
            "横截面反转 {reversal_z:+.2}σ + 慢速动量 {momentum_z:+.2}σ（带 {band:.1}σ，反转/动量 {:.0}/{:.0}）",
            weight_reversal / total_weight * 100.0,
            weight_momentum / total_weight * 100.0
        ),
        json!({
            "reversal_zscore": reversal_z,
            "slow_momentum_zscore": momentum_z,
            "reversal_leg": reversal_leg,
            "momentum_leg": momentum_leg,
            "reversal_band": band,
            "weight_reversal": weight_reversal / total_weight,
            "weight_momentum": weight_momentum / total_weight,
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
    let closing = input.closing.as_slice();
    let ema_fast = cfg.i64_of("ema_fast", 20).clamp(2, 200) as usize;
    let ema_slow = cfg.i64_of("ema_slow", 50).clamp(3, 400) as usize;
    let ema_long = cfg.i64_of("ema_long", 200).clamp(3, 400) as usize;
    let ema20 = ema(closing, ema_fast)?;
    let ema50 = ema(closing, ema_slow)?;
    let ema200 =
        ema(closing, ema_long).or_else(|| ema(closing, closing.len().min(ema_slow + 70)))?;
    let adx_period = cfg.i64_of("adx_period", 14).clamp(5, 50) as usize;
    let rsi_period = cfg.i64_of("rsi_period", 14).clamp(2, 100) as usize;
    let adx = adx(bars, adx_period).unwrap_or(0.0);
    let rsi = rsi(closing, rsi_period)?;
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
    let htf_relation = if input.candles_4h.len() >= htf_min_bars {
        let htf = closes(input.candles_4h);
        match (ema(&htf, ema_fast), ema(&htf, ema_slow)) {
            (Some(fast), Some(slow)) => Some((fast > slow, fast < slow)),
            _ => None,
        }
    } else {
        None
    };
    let htf_up = match htf_relation {
        Some((fast_gt, _)) => fast_gt,
        None => last > ema200,
    };
    let htf_down = match htf_relation {
        Some((_, fast_lt)) => fast_lt,
        None => last < ema200,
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
    let closing = input.closing.as_slice();
    let z = bollinger_z(closing, period)?;
    let rsi_period = cfg.i64_of("rsi_period", 14).clamp(2, 100) as usize;
    let rsi = rsi(closing, rsi_period)?;
    let adx = adx(bars, cfg.i64_of("adx_period", 14).clamp(5, 50) as usize).unwrap_or(100.0);
    if adx > cfg.f64_of("adx_max", 22.0) {
        return None;
    }
    let z_entry = cfg.f64_of("z_entry", 2.0).max(0.5);
    let rsi_low = cfg.f64_of("rsi_low", 32.0);
    let rsi_high = cfg.f64_of("rsi_high", 68.0);
    let last = *closing.last()?;
    let ema20 = ema(
        closing,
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

fn footprint_bias(levels: &[crate::FootprintLevel]) -> f64 {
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
    let closing = input.closing.as_slice();
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        closing,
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
    let closing = input.closing.as_slice();
    if closing.len() < cfg.i64_of("min_bars", 20).clamp(5, 200) as usize {
        return None;
    }
    let ema20 = ema(
        closing,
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
    let closing = input.closing.as_slice();
    let rsi = rsi(
        closing,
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
mod tests;
