//! 全市场 universe 准入策略。
//!
//! 纯函数：输入是按 `as_of` 采样的候选快照，函数本身不读取系统当前时间，
//! 因此历史回放与实盘使用同一套判定，不会引入未来数据。

use serde::{Deserialize, Serialize};

/// 默认最低上市天数：新上线合约波动大、历史不足，默认排除。
pub const DEFAULT_MIN_LISTING_DAYS: i64 = 30;
/// 默认 24 小时最低成交额（USDT）。
pub const DEFAULT_MIN_QUOTE_VOLUME_24H: f64 = 3_000_000.0;
/// 默认最大盘口点差（bp）。
pub const DEFAULT_MAX_SPREAD_BPS: f64 = 8.0;
/// 默认盘口 ±1% 最低名义深度（USD）。
pub const DEFAULT_MIN_DEPTH_USD: f64 = 50_000.0;

/// universe 准入阈值；任意一项 <= 0 表示关闭该项过滤。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UniversePolicy {
    /// 最低上市天数（UTC 日差）。
    pub min_listing_days: i64,
    /// 最低 24 小时成交额（USDT）。
    pub min_quote_volume_24h: f64,
    /// 最大点差（bp）。
    pub max_spread_bps: f64,
    /// 最低盘口深度（USD）。
    pub min_depth_usd: f64,
}

impl Default for UniversePolicy {
    fn default() -> Self {
        Self {
            min_listing_days: DEFAULT_MIN_LISTING_DAYS,
            min_quote_volume_24h: DEFAULT_MIN_QUOTE_VOLUME_24H,
            max_spread_bps: DEFAULT_MAX_SPREAD_BPS,
            min_depth_usd: DEFAULT_MIN_DEPTH_USD,
        }
    }
}

/// 单个标的的准入快照。
///
/// 所有字段都必须是在 `as_of` 时点可见的数据；`listing_age_days < 0`
/// 表示上市日期未知，按放行处理，避免因缺少元数据误杀可交易标的。
#[derive(Debug, Clone, PartialEq)]
pub struct UniverseCandidate {
    pub symbol: String,
    /// 交易所合约状态是否可交易（`TRADING`）。
    pub trading: bool,
    /// 截至 `as_of` 的上市天数。
    pub listing_age_days: i64,
    /// 24 小时成交额，USDT。
    pub quote_volume_24h: f64,
    /// 盘口点差，bp。
    pub spread_bps: f64,
    /// 盘口 ±1% 名义深度，USD。
    pub depth_usd: f64,
}

/// 准入拒绝原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// 合约非 `TRADING`（停牌、交割或退市）。
    NotTrading,
    /// 上市天数不足。
    NewListing,
    /// 24 小时成交额不足。
    LowVolume,
    /// 点差过宽或缺失。
    WideSpread,
    /// 盘口深度不足或缺失。
    ThinDepth,
}

impl RejectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotTrading => "not_trading",
            Self::NewListing => "new_listing",
            Self::LowVolume => "low_volume",
            Self::WideSpread => "wide_spread",
            Self::ThinDepth => "thin_depth",
        }
    }
}

/// 准入结果；保留全部拒绝原因便于审计。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Admission {
    pub reasons: Vec<RejectReason>,
}

impl Admission {
    pub fn admitted(&self) -> bool {
        self.reasons.is_empty()
    }
}

/// 判定单个标的是否进入 NQ-QXQY universe。
///
/// 边界按「等于阈值即通过」处理；NaN/无限值一律视为数据缺失并拒绝。
pub fn admit(policy: &UniversePolicy, candidate: &UniverseCandidate) -> Admission {
    let mut reasons = Vec::new();
    if !candidate.trading {
        reasons.push(RejectReason::NotTrading);
    }
    if policy.min_listing_days > 0
        && candidate.listing_age_days >= 0
        && candidate.listing_age_days < policy.min_listing_days
    {
        reasons.push(RejectReason::NewListing);
    }
    if policy.min_quote_volume_24h > 0.0
        && (!candidate.quote_volume_24h.is_finite()
            || candidate.quote_volume_24h < policy.min_quote_volume_24h)
    {
        reasons.push(RejectReason::LowVolume);
    }
    if policy.max_spread_bps > 0.0
        && (!candidate.spread_bps.is_finite()
            || candidate.spread_bps <= 0.0
            || candidate.spread_bps > policy.max_spread_bps)
    {
        reasons.push(RejectReason::WideSpread);
    }
    if policy.min_depth_usd > 0.0
        && (!candidate.depth_usd.is_finite() || candidate.depth_usd < policy.min_depth_usd)
    {
        reasons.push(RejectReason::ThinDepth);
    }
    Admission { reasons }
}

/// 批量过滤；返回值保持输入顺序，便于与快照记录一一对应。
pub fn admitted_symbols<'a>(
    policy: &UniversePolicy,
    candidates: &'a [UniverseCandidate],
) -> Vec<&'a UniverseCandidate> {
    candidates
        .iter()
        .filter(|candidate| admit(policy, candidate).admitted())
        .collect()
}

/// 新版本生成触发条件。任一命中即生成候选；同一事件由调用方去重。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationTrigger {
    /// 自当前版本激活后新增 30 笔闭环交易。
    TradeCount,
    /// 从激活起账户回撤 ≥5%。
    Drawdown,
    /// 确认 regime 切换。
    RegimeSwitch,
    /// 滚动 7 天净 Sharpe <0 且样本 ≥30 笔。
    SharpeDecay,
    /// 当前版本年龄 ≥7 天。
    VersionAge,
    /// 管理员手动触发。
    Manual,
}

#[derive(Debug, Clone, Default)]
pub struct TriggerInput {
    pub trades_since_activation: i64,
    pub drawdown_pct: f64,
    /// regime 与激活时不同（由调用方确认，避免抖动）。
    pub regime_switched: bool,
    /// 滚动 7 天净 Sharpe；样本不足时 None。
    pub rolling_sharpe_7d: Option<f64>,
    pub version_age_days: i64,
    pub manual: bool,
}

/// 按文档顺序返回命中的触发原因；手动优先级最高。
pub fn generation_trigger(input: &TriggerInput) -> Option<GenerationTrigger> {
    if input.manual {
        return Some(GenerationTrigger::Manual);
    }
    if input.trades_since_activation >= 30 {
        return Some(GenerationTrigger::TradeCount);
    }
    if input.drawdown_pct.is_finite() && input.drawdown_pct >= 5.0 {
        return Some(GenerationTrigger::Drawdown);
    }
    if input.regime_switched {
        return Some(GenerationTrigger::RegimeSwitch);
    }
    if input.trades_since_activation >= 30
        && input.rolling_sharpe_7d.is_some_and(|sharpe| sharpe < 0.0)
    {
        return Some(GenerationTrigger::SharpeDecay);
    }
    if input.version_age_days >= 7 {
        return Some(GenerationTrigger::VersionAge);
    }
    None
}

#[cfg(test)]
mod trigger_tests {
    use super::*;

    #[test]
    fn manual_trigger_has_priority() {
        let input = TriggerInput {
            manual: true,
            ..TriggerInput::default()
        };
        assert_eq!(generation_trigger(&input), Some(GenerationTrigger::Manual));
    }

    #[test]
    fn each_event_triggers_exactly_once() {
        assert_eq!(
            generation_trigger(&TriggerInput {
                trades_since_activation: 30,
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::TradeCount)
        );
        assert_eq!(
            generation_trigger(&TriggerInput {
                drawdown_pct: 5.0,
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::Drawdown)
        );
        assert_eq!(
            generation_trigger(&TriggerInput {
                regime_switched: true,
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::RegimeSwitch)
        );
        assert_eq!(
            generation_trigger(&TriggerInput {
                trades_since_activation: 30,
                rolling_sharpe_7d: Some(-0.2),
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::TradeCount)
        );
        assert_eq!(
            generation_trigger(&TriggerInput {
                trades_since_activation: 40,
                rolling_sharpe_7d: Some(-0.2),
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::TradeCount),
            "30 笔事件优先于衰减事件"
        );
        assert_eq!(
            generation_trigger(&TriggerInput {
                version_age_days: 7,
                ..TriggerInput::default()
            }),
            Some(GenerationTrigger::VersionAge)
        );
    }

    #[test]
    fn quiet_version_does_not_trigger() {
        assert_eq!(
            generation_trigger(&TriggerInput {
                trades_since_activation: 10,
                drawdown_pct: 2.0,
                rolling_sharpe_7d: Some(-0.1),
                version_age_days: 3,
                ..TriggerInput::default()
            }),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(symbol: &str) -> UniverseCandidate {
        UniverseCandidate {
            symbol: symbol.into(),
            trading: true,
            listing_age_days: 400,
            quote_volume_24h: 100_000_000.0,
            spread_bps: 1.5,
            depth_usd: 500_000.0,
        }
    }

    #[test]
    fn normal_symbol_is_admitted() {
        let admission = admit(&UniversePolicy::default(), &candidate("BTCUSDT"));
        assert!(admission.admitted(), "{admission:?}");
    }

    #[test]
    fn new_listing_is_rejected() {
        let mut candidate = candidate("NEWUSDT");
        candidate.listing_age_days = 29;
        assert_eq!(
            admit(&UniversePolicy::default(), &candidate).reasons,
            vec![RejectReason::NewListing]
        );
    }

    #[test]
    fn exactly_min_listing_days_is_admitted() {
        let mut candidate = candidate("EDGEUSDT");
        candidate.listing_age_days = 30;
        assert!(admit(&UniversePolicy::default(), &candidate).admitted());
    }

    #[test]
    fn unknown_listing_age_is_not_killed() {
        let mut candidate = candidate("UNKNOWNUSDT");
        candidate.listing_age_days = -1;
        assert!(admit(&UniversePolicy::default(), &candidate).admitted());
    }

    #[test]
    fn low_liquidity_and_wide_spread_are_rejected() {
        let mut candidate = candidate("THINUSDT");
        candidate.quote_volume_24h = 2_999_999.0;
        candidate.spread_bps = 8.1;
        candidate.depth_usd = 10_000.0;
        assert_eq!(
            admit(&UniversePolicy::default(), &candidate).reasons,
            vec![
                RejectReason::LowVolume,
                RejectReason::WideSpread,
                RejectReason::ThinDepth
            ]
        );
    }

    #[test]
    fn suspended_symbol_is_rejected() {
        let mut candidate = candidate("BREAKUSDT");
        candidate.trading = false;
        assert_eq!(
            admit(&UniversePolicy::default(), &candidate).reasons,
            vec![RejectReason::NotTrading]
        );
    }

    #[test]
    fn non_finite_market_values_are_rejected() {
        let mut candidate = candidate("NANUSDT");
        candidate.quote_volume_24h = f64::NAN;
        candidate.spread_bps = f64::INFINITY;
        candidate.depth_usd = f64::NAN;
        assert_eq!(
            admit(&UniversePolicy::default(), &candidate).reasons,
            vec![
                RejectReason::LowVolume,
                RejectReason::WideSpread,
                RejectReason::ThinDepth
            ]
        );
    }

    #[test]
    fn zero_thresholds_disable_filters() {
        let policy = UniversePolicy {
            min_listing_days: 0,
            min_quote_volume_24h: 0.0,
            max_spread_bps: 0.0,
            min_depth_usd: 0.0,
        };
        let mut candidate = candidate("ANYUSDT");
        candidate.listing_age_days = 1;
        candidate.quote_volume_24h = 0.0;
        candidate.spread_bps = 0.0;
        candidate.depth_usd = 0.0;
        assert!(admit(&policy, &candidate).admitted());
    }

    #[test]
    fn batch_keeps_input_order() {
        let candidates = vec![candidate("AUSDT"), {
            let mut rejected = candidate("BUSDT");
            rejected.trading = false;
            rejected
        }, candidate("CUSDT")];
        let admitted = admitted_symbols(&UniversePolicy::default(), &candidates);
        assert_eq!(
            admitted.iter().map(|c| c.symbol.as_str()).collect::<Vec<_>>(),
            vec!["AUSDT", "CUSDT"]
        );
    }
}