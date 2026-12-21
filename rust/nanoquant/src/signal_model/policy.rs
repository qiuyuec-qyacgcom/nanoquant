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

/// 判定单个标的是否进入 NQ-Godkiller universe。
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
