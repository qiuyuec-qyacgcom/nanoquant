use crate::providers::{candle_metrics, CandleSnapshot};

const MIN_BARS_FOR_REGIME: usize = 30;
pub(crate) const MARKET_QUORUM: usize = 6;

/// 区间子类型：只让 `volatile_range` 进入 MR 主流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubRegime {
    QuietRange,
    VolatileRange,
    ChoppyTrend,
    BreakoutRisk,
    Trend,
    Chaos,
    Unknown,
}

impl SubRegime {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SubRegime::QuietRange => "quiet_range",
            SubRegime::VolatileRange => "volatile_range",
            SubRegime::ChoppyTrend => "choppy_trend",
            SubRegime::BreakoutRisk => "breakout_risk",
            SubRegime::Trend => "trend",
            SubRegime::Chaos => "chaos",
            SubRegime::Unknown => "unknown",
        }
    }

    pub(crate) fn allows_mean_reversion(self) -> bool {
        self == SubRegime::VolatileRange
    }
}

/// 一次 regime 判定的完整快照：既给流水线做分类，也给审计/复盘留可解释指标。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RegimeSnapshot {
    pub regime: Regime,
    pub sub_regime: SubRegime,
    pub adx: f64,
    pub atr_pct: f64,
    pub ema_gap_pct: f64,
    pub ema_slope_pct: f64,
    pub bandwidth_pct: f64,
    pub bandwidth_percentile: f64,
    pub efficiency_ratio: f64,
    pub touch_count: i64,
    pub range_high: f64,
    pub range_low: f64,
    pub range_width_pct: f64,
    /// 当前价到下边界 / 上边界的标准化距离（0=边界，1=另一侧边界）。
    pub lower_distance: f64,
    pub upper_distance: f64,
    pub breakout_score: f64,
    pub breakout_risk: bool,
    pub higher_regime: Option<Regime>,
    pub volume_ratio: f64,
    pub spread_bps: f64,
}

impl RegimeSnapshot {
    /// 供 `signals/positions/trades.regime_metrics` 与前端复用的稳定 JSON。
    pub(crate) fn metrics_json(&self) -> serde_json::Value {
        serde_json::json!({
            "adx": round4(self.adx),
            "atr_pct": round4(self.atr_pct),
            "ema_gap_pct": round4(self.ema_gap_pct),
            "ema_slope_pct": round4(self.ema_slope_pct),
            "bandwidth_pct": round4(self.bandwidth_pct),
            "bandwidth_percentile": round4(self.bandwidth_percentile),
            "efficiency_ratio": round4(self.efficiency_ratio),
            "touch_count": self.touch_count,
            "range_high": round4(self.range_high),
            "range_low": round4(self.range_low),
            "range_width_pct": round4(self.range_width_pct),
            "lower_distance": round4(self.lower_distance),
            "upper_distance": round4(self.upper_distance),
            "breakout_score": round4(self.breakout_score),
            "breakout_risk": self.breakout_risk,
            "higher_regime": self.higher_regime.map(|regime| regime.as_str()),
            "volume_ratio": round4(self.volume_ratio),
            "spread_bps": round4(self.spread_bps),
        })
    }
}

/// 区间质量判定：高波动有明确边界与多次触碰时仍是 range，不再被 ATR 直接打成 chaos。
pub(crate) fn analyze(
    candles: &[CandleSnapshot],
    mark: f64,
    atr: f64,
    adx: f64,
    gap_pct: f64,
    volume_ratio: f64,
    higher_regime: Option<Regime>,
    spread_bps: f64,
) -> Option<RegimeSnapshot> {
    if candles.len() < MIN_BARS_FOR_REGIME + 1
        || !mark.is_finite()
        || mark <= 0.0
        || !atr.is_finite()
        || atr <= 0.0
    {
        return None;
    }
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    if !closes.iter().all(|value| value.is_finite() && *value > 0.0) {
        return None;
    }
    let atr_pct = atr / mark * 100.0;
    // 边界必须取当前 bar 之前，否则当前 high/low 会把突破包进区间，永远识别不出 breakout。
    let range_end = candles.len().saturating_sub(1);
    let range_start = range_end.saturating_sub(MIN_BARS_FOR_REGIME);
    let window = &candles[range_start..range_end];
    if window.is_empty() {
        return None;
    }
    let range_high = window
        .iter()
        .map(|candle| candle.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let range_low = window
        .iter()
        .map(|candle| candle.low)
        .fold(f64::INFINITY, f64::min);
    if !(range_high.is_finite() && range_low.is_finite() && range_high > range_low) {
        return None;
    }
    let width = range_high - range_low;
    let range_width_pct = width / mark * 100.0;
    let touch_tolerance = atr * 0.25;
    let touch_count = window
        .iter()
        .filter(|candle| {
            candle.high >= range_high - touch_tolerance || candle.low <= range_low + touch_tolerance
        })
        .count() as i64;
    let last = *closes.last()?;
    let lower_distance = ((last - range_low) / width).clamp(0.0, 1.0);
    let upper_distance = ((range_high - last) / width).clamp(0.0, 1.0);
    let bandwidth_pct = crate::indicators::bollinger(&closes, 20, 2.0)
        .map(|bands| {
            if bands.middle > 0.0 {
                (bands.upper - bands.lower) / bands.middle * 100.0
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);
    let bandwidth_percentile = bandwidth_percentile(&closes).unwrap_or(0.5);
    let efficiency_ratio = efficiency_ratio(&closes, 20).unwrap_or(0.0);
    let ema_slope_pct = ema_slope_pct(&closes, 9).unwrap_or(0.0);
    let close_out = if last > range_high {
        ((last - range_high) / atr).min(1.0)
    } else if last < range_low {
        ((range_low - last) / atr).min(1.0)
    } else {
        0.0
    };
    let volume_break = ((volume_ratio - 1.0) / 1.5).clamp(0.0, 1.0);
    let adx_break = ((adx - 20.0) / 20.0).clamp(0.0, 1.0);
    let efficiency_break = ((efficiency_ratio - 0.3) / 0.4).clamp(0.0, 1.0);
    let breakout_score =
        0.4 * close_out + 0.25 * volume_break + 0.15 * adx_break + 0.2 * efficiency_break;
    let breakout_risk = lower_distance <= 0.02 || upper_distance <= 0.02 || breakout_score >= 0.60;
    let sub_regime = if breakout_risk {
        SubRegime::BreakoutRisk
    } else if adx >= 25.0 && gap_pct.abs() >= 0.15 && efficiency_ratio >= 0.45 {
        SubRegime::Trend
    } else if atr_pct >= 4.0 && efficiency_ratio >= 0.45 {
        SubRegime::Chaos
    } else if adx >= 20.0 && efficiency_ratio >= 0.40 {
        SubRegime::ChoppyTrend
    } else if touch_count >= 2 && range_width_pct >= (atr_pct * 1.5).max(0.6) {
        if atr_pct >= 1.0 {
            SubRegime::VolatileRange
        } else {
            SubRegime::QuietRange
        }
    } else if atr_pct >= 4.0 {
        SubRegime::Chaos
    } else {
        SubRegime::QuietRange
    };
    let regime = match sub_regime {
        SubRegime::Trend | SubRegime::ChoppyTrend | SubRegime::BreakoutRisk => Regime::Trend,
        SubRegime::Chaos => Regime::Chaos,
        SubRegime::QuietRange | SubRegime::VolatileRange | SubRegime::Unknown => Regime::Range,
    };
    Some(RegimeSnapshot {
        regime,
        sub_regime,
        adx,
        atr_pct,
        ema_gap_pct: gap_pct,
        ema_slope_pct,
        bandwidth_pct,
        bandwidth_percentile,
        efficiency_ratio,
        touch_count,
        range_high,
        range_low,
        range_width_pct,
        lower_distance,
        upper_distance,
        breakout_score,
        breakout_risk,
        higher_regime,
        volume_ratio,
        spread_bps,
    })
}

fn efficiency_ratio(closes: &[f64], period: usize) -> Option<f64> {
    if closes.len() < period || period < 2 {
        return None;
    }
    let window = &closes[closes.len() - period..];
    let net = (window.last()? - window.first()?).abs();
    let path: f64 = window
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .sum();
    (path > 0.0).then_some((net / path).clamp(0.0, 1.0))
}

fn ema_slope_pct(closes: &[f64], period: usize) -> Option<f64> {
    let series = crate::indicators::ema_series(closes, period)?;
    let len = series.len();
    if len < 6 {
        return None;
    }
    let prior = series[len - 6];
    (prior.is_finite() && prior > 0.0).then(|| (series[len - 1] / prior - 1.0) * 100.0)
}

fn bandwidth_percentile(closes: &[f64]) -> Option<f64> {
    let len = closes.len();
    let start = len.saturating_sub(60).max(20);
    if start >= len {
        return None;
    }
    let mut widths: Vec<f64> = (start..=len)
        .filter_map(|end| {
            crate::indicators::bollinger(&closes[..end], 20, 2.0).and_then(|bands| {
                (bands.middle > 0.0).then_some((bands.upper - bands.lower) / bands.middle * 100.0)
            })
        })
        .collect();
    if widths.len() < 5 {
        return Some(0.5);
    }
    widths.sort_by(f64::total_cmp);
    let current = *widths.last()?;
    let rank = widths.iter().filter(|width| **width <= current).count();
    Some((rank as f64 / widths.len() as f64).clamp(0.0, 1.0))
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Regime {
    Trend,
    Range,
    Chaos,
}

impl Regime {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Regime::Trend => "trend",
            Regime::Range => "range",
            Regime::Chaos => "chaos",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub(crate) fn from_str(value: &str) -> Option<Self> {
        match value {
            "trend" => Some(Regime::Trend),
            "range" => Some(Regime::Range),
            "chaos" => Some(Regime::Chaos),
            _ => None,
        }
    }
}

pub(crate) fn classify(adx: f64, gap_pct: f64, atr_pct: f64, volume_ratio: f64) -> Regime {
    if adx >= 25.0 && gap_pct.abs() >= 0.15 {
        Regime::Trend
    } else if atr_pct >= 2.0 || volume_ratio >= 2.5 {
        Regime::Chaos
    } else {
        Regime::Range
    }
}

/// regime 确认与冷却状态机。纯内存，调用方负责读写 `engine_state`。
///
/// 首个有 quorum 的 regime 不做确认窗口；之后必须连续保持 `confirm_sec`
/// 且距上次切换不短于 `cooldown_sec` 才生效。
#[derive(Debug, Clone)]
pub(crate) struct RegimeTracker {
    current: Option<Regime>,
    pending: Option<Regime>,
    pending_since: Option<i64>,
    changed_at: i64,
    confirm_sec: i64,
    cooldown_sec: i64,
}

impl RegimeTracker {
    #[cfg(test)]
    pub(crate) fn new(confirm_sec: i64, cooldown_sec: i64) -> Self {
        Self {
            current: None,
            pending: None,
            pending_since: None,
            changed_at: 0,
            confirm_sec,
            cooldown_sec,
        }
    }

    /// 从 `engine_state` 恢复状态；`current` 为空等价于首次启动。
    pub(crate) fn restore(
        current: Option<Regime>,
        pending: Option<Regime>,
        pending_since: Option<i64>,
        changed_at: i64,
        confirm_sec: i64,
        cooldown_sec: i64,
    ) -> Self {
        Self {
            current,
            pending,
            pending_since,
            changed_at,
            confirm_sec,
            cooldown_sec,
        }
    }

    pub(crate) fn current(&self) -> Option<Regime> {
        self.current
    }

    pub(crate) fn pending(&self) -> Option<Regime> {
        self.pending
    }

    pub(crate) fn pending_since(&self) -> Option<i64> {
        self.pending_since
    }

    pub(crate) fn changed_at(&self) -> i64 {
        self.changed_at
    }

    /// 观察本轮的 `market_regime`；返回 `Some` 表示本轮完成一次切换。
    pub(crate) fn observe(&mut self, next: Regime, now: i64) -> Option<Regime> {
        let Some(current) = self.current else {
            self.current = Some(next);
            self.pending = None;
            self.pending_since = None;
            self.changed_at = now;
            return Some(next);
        };
        if next == current {
            self.pending = None;
            self.pending_since = None;
            return None;
        }
        if self.pending != Some(next) {
            self.pending = Some(next);
            self.pending_since = Some(now);
        }
        let since = self.pending_since.unwrap_or(now);
        if now - since >= self.confirm_sec && now - self.changed_at >= self.cooldown_sec {
            self.current = Some(next);
            self.changed_at = now;
            self.pending = None;
            self.pending_since = None;
            return Some(next);
        }
        None
    }
}

/// 启用标的池的等权多数 regime；少于 quorum 无结果，平票取 range。
///
/// 允许调用方按标的池规模下调 quorum（例如回测 basket 存在单标的缺失）。
pub(crate) fn market_regime_with_quorum(regimes: &[Regime], quorum: usize) -> Option<Regime> {
    if quorum == 0 || regimes.len() < quorum {
        return None;
    }
    let trend = regimes
        .iter()
        .filter(|regime| **regime == Regime::Trend)
        .count();
    let range = regimes
        .iter()
        .filter(|regime| **regime == Regime::Range)
        .count();
    let chaos = regimes
        .iter()
        .filter(|regime| **regime == Regime::Chaos)
        .count();
    let highest = trend.max(range).max(chaos);
    let winners = [trend, range, chaos]
        .iter()
        .filter(|count| **count == highest)
        .count();
    if winners != 1 {
        return Some(Regime::Range);
    }
    Some(if trend == highest {
        Regime::Trend
    } else if chaos == highest {
        Regime::Chaos
    } else {
        Regime::Range
    })
}

/// 实盘默认判定：固定要求 `MARKET_QUORUM` 个标的同时投票。
pub(crate) fn market_regime(regimes: &[Regime]) -> Option<Regime> {
    market_regime_with_quorum(regimes, MARKET_QUORUM)
}

/// 逐根 bar 计算前缀的 regime；不足 30 根或指标不可用时为 None。
///
/// A 期只读判定与记录，B 期回测复用。
pub(crate) fn regime_series(
    candles: &[CandleSnapshot],
    atr_period: usize,
    policy: crate::trade_policy::TradePolicy,
) -> Vec<Option<Regime>> {
    (0..candles.len())
        .map(|index| {
            let end = index + 1;
            if end < MIN_BARS_FOR_REGIME {
                return None;
            }
            let prefix = &candles[..end];
            // regime 只用该前缀的 last close 作为 mark；资金费率/相对强弱等 MarketFeatures 不参与判定。
            let mark = candles[index].close;
            let metrics = candle_metrics(prefix, atr_period)?;
            crate::trade_policy::regime_for(
                prefix,
                mark,
                metrics.atr,
                policy,
                crate::trade_policy::MarketFeatures::default(),
            )
        })
        .collect()
}

/// 用本周期 K 线聚合出高周期 K 线，并给出其 regime。
///
/// 高周期与本周期相同时直接用原 K 线判定（高周期过滤跟随 K 线周期）；
/// 更高周期必须能整除本周期。周期非法、聚合后不足 30 根或指标不可用时返回 None；
/// 调用方按「不可判定即放行」处理，避免把系统整体锁死。
pub(crate) fn higher_timeframe_regime(
    candles: &[CandleSnapshot],
    higher: &str,
    base: &str,
    atr_period: usize,
    policy: crate::trade_policy::TradePolicy,
) -> Option<Regime> {
    let higher_ms = crate::history::interval_ms(higher)?;
    let base_ms = crate::history::interval_ms(base)?;
    let aggregated;
    let series: &[CandleSnapshot] = if higher_ms == base_ms {
        candles
    } else if higher_ms > base_ms && higher_ms % base_ms == 0 {
        aggregated = aggregate_candles(candles, higher_ms);
        &aggregated
    } else {
        return None;
    };
    if series.len() < MIN_BARS_FOR_REGIME {
        return None;
    }
    let mark = series.last()?.close;
    let metrics = candle_metrics(series, atr_period)?;
    crate::trade_policy::regime_for(
        series,
        mark,
        metrics.atr,
        policy,
        crate::trade_policy::MarketFeatures::default(),
    )
}

/// 高周期过滤结果。
///
/// `Off`：未启用（空字符串）；`Ready`：已判定；
/// `InsufficientData`：已配置但聚合后 K 线不足或周期不可用，调用方必须显式展示后放行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HtfGate {
    Off,
    Ready(Regime),
    InsufficientData,
}

impl HtfGate {
    pub(crate) fn regime(self) -> Option<Regime> {
        match self {
            HtfGate::Ready(regime) => Some(regime),
            HtfGate::Off | HtfGate::InsufficientData => None,
        }
    }

    /// 审计/特征里的稳定状态串。
    pub(crate) fn status(self) -> &'static str {
        match self {
            HtfGate::Off => "off",
            HtfGate::Ready(_) => "ok",
            HtfGate::InsufficientData => "insufficient_htf_data",
        }
    }
}

/// 高周期过滤入口：把「未启用 / 已判定 / 行情不足」三态显式区分开。
///
/// 行情不足时仍返回可放行结果，但状态必须是 `InsufficientData`，
/// 由调用方写进特征并告警，避免静默 fail-open。
pub(crate) fn higher_timeframe_gate(
    candles: &[CandleSnapshot],
    higher: &str,
    base: &str,
    atr_period: usize,
    policy: crate::trade_policy::TradePolicy,
) -> HtfGate {
    if higher.trim().is_empty() {
        return HtfGate::Off;
    }
    match higher_timeframe_regime(candles, higher, base, atr_period, policy) {
        Some(regime) => HtfGate::Ready(regime),
        None => HtfGate::InsufficientData,
    }
}

/// 按 close_time 所在的高周期桶聚合 K 线；输入需按时间升序。
fn aggregate_candles(candles: &[CandleSnapshot], bucket_ms: i64) -> Vec<CandleSnapshot> {
    let mut out: Vec<CandleSnapshot> = Vec::new();
    let mut bucket = i64::MIN;
    for candle in candles {
        let key = candle.close_time / bucket_ms.max(1);
        match out.last_mut() {
            Some(last) if key == bucket => {
                last.high = last.high.max(candle.high);
                last.low = last.low.min(candle.low);
                last.close = candle.close;
                last.close_time = candle.close_time;
                last.volume += candle.volume;
            }
            _ => {
                bucket = key;
                out.push(candle.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthesized_candles(count: usize) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| {
                let price = 100.0 + index as f64 * 0.2;
                CandleSnapshot {
                    open: price,
                    high: price + 0.5,
                    low: price - 0.5,
                    close: price,
                    volume: 100.0 + index as f64,
                    close_time: index as i64 * 3_600_000,
                }
            })
            .collect()
    }

    #[test]
    fn high_atr_with_boundaries_is_volatile_range_not_chaos() {
        let candles = range_candles(40, 95.0, 105.0, 100.0, 100.5, 99.5);
        let snapshot = analyze(&candles, 100.0, 2.5, 16.0, 0.02, 1.0, None, 2.0).unwrap();
        assert_eq!(
            snapshot.sub_regime,
            SubRegime::VolatileRange,
            "高 ATR 但有明确边界和多次触碰必须仍可做 MR"
        );
        assert_eq!(snapshot.regime, Regime::Range);
        assert!(!snapshot.breakout_risk);
        assert!(snapshot.touch_count >= 2);
    }

    #[test]
    fn quiet_range_is_classified_but_not_mr_eligible() {
        let candles = range_candles(40, 99.7, 100.3, 100.0, 100.05, 99.95);
        let snapshot = analyze(&candles, 100.0, 0.2, 12.0, 0.01, 1.0, None, 1.0).unwrap();
        assert_eq!(snapshot.sub_regime, SubRegime::QuietRange);
        assert!(!snapshot.sub_regime.allows_mean_reversion());
    }

    #[test]
    fn close_outside_prior_range_is_breakout_risk() {
        let candles = range_candles(40, 95.0, 105.0, 108.0, 108.5, 104.0);
        let snapshot = analyze(&candles, 108.0, 2.0, 22.0, 0.1, 2.0, None, 3.0).unwrap();
        assert_eq!(snapshot.sub_regime, SubRegime::BreakoutRisk);
        assert!(snapshot.breakout_risk);
        assert!(!snapshot.sub_regime.allows_mean_reversion());
    }

    #[test]
    fn steady_rise_with_prior_high_is_choppy_trend_not_mr() {
        let candles = trend_candles(40);
        let snapshot = analyze(&candles, 109.0, 2.0, 22.0, 0.2, 1.2, None, 2.0).unwrap();
        assert_eq!(snapshot.sub_regime, SubRegime::ChoppyTrend);
        assert_eq!(snapshot.regime, Regime::Trend);
        assert!(!snapshot.sub_regime.allows_mean_reversion());
    }

    #[test]
    fn strong_trend_is_trend() {
        let candles = trend_candles(40);
        let snapshot = analyze(&candles, 109.0, 2.0, 30.0, 0.3, 1.2, None, 2.0).unwrap();
        assert_eq!(snapshot.sub_regime, SubRegime::Trend);
    }

    fn range_candles(
        count: usize,
        low: f64,
        high: f64,
        last_close: f64,
        last_high: f64,
        last_low: f64,
    ) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| {
                let final_bar = index + 1 == count;
                let close = if final_bar {
                    last_close
                } else if index % 2 == 0 {
                    low + (high - low) * 0.25
                } else {
                    high - (high - low) * 0.25
                };
                CandleSnapshot {
                    open: close,
                    high: if final_bar { last_high } else { high },
                    low: if final_bar { last_low } else { low },
                    close,
                    volume: 100.0,
                    close_time: index as i64 * 3_600_000,
                }
            })
            .collect()
    }

    fn trend_candles(count: usize) -> Vec<CandleSnapshot> {
        (0..count)
            .map(|index| {
                let close = 96.0 + index as f64 * 0.35;
                CandleSnapshot {
                    open: close,
                    high: close + 1.0,
                    low: close - 1.0,
                    close,
                    volume: 100.0,
                    close_time: index as i64 * 3_600_000,
                }
            })
            .collect()
    }

    #[test]
    fn classify_boundaries_are_stable() {
        assert_eq!(classify(25.0, 0.15, 1.0, 1.0), Regime::Trend);
        assert_eq!(classify(24.9, 0.15, 1.0, 1.0), Regime::Range);
        assert_eq!(classify(25.0, 0.149, 1.0, 1.0), Regime::Range);
        assert_eq!(classify(25.0, -0.15, 1.0, 1.0), Regime::Trend);
        assert_eq!(classify(24.0, 0.0, 2.0, 1.0), Regime::Chaos);
        assert_eq!(classify(24.0, 0.0, 1.99, 1.0), Regime::Range);
        assert_eq!(classify(24.0, 0.0, 1.0, 2.5), Regime::Chaos);
        assert_eq!(classify(24.0, 0.0, 1.0, 2.49), Regime::Range);
        assert_eq!(classify(24.0, 0.0, 1.0, 1.0), Regime::Range);
        assert_eq!(
            classify(f64::NAN, 0.0, 1.0, 1.0),
            Regime::Range,
            "NaN 的 ADX 不满足趋势条件，也不触发 chaos，应落到 range"
        );
    }

    #[test]
    fn majority_requires_six_and_ties_to_range() {
        assert_eq!(market_regime(&[Regime::Range; 5]), None);
        assert_eq!(
            market_regime(&[
                Regime::Trend,
                Regime::Trend,
                Regime::Range,
                Regime::Range,
                Regime::Chaos,
                Regime::Chaos,
            ]),
            Some(Regime::Range),
            "三向平票应取 range"
        );
        assert_eq!(
            market_regime(&[
                Regime::Trend,
                Regime::Trend,
                Regime::Trend,
                Regime::Trend,
                Regime::Range,
                Regime::Range,
            ]),
            Some(Regime::Trend)
        );
        assert_eq!(
            market_regime(&[
                Regime::Trend,
                Regime::Trend,
                Regime::Trend,
                Regime::Range,
                Regime::Range,
                Regime::Range,
            ]),
            Some(Regime::Range),
            "trend 与 range 平票应取 range"
        );
        assert_eq!(
            market_regime(&[
                Regime::Chaos,
                Regime::Chaos,
                Regime::Chaos,
                Regime::Chaos,
                Regime::Range,
                Regime::Trend,
            ]),
            Some(Regime::Chaos)
        );
    }

    #[test]
    fn market_regime_with_lower_quorum_tolerates_missing_symbol() {
        let votes = [
            Regime::Trend,
            Regime::Trend,
            Regime::Trend,
            Regime::Trend,
            Regime::Trend,
            Regime::Range,
        ];
        assert_eq!(market_regime(&votes), Some(Regime::Trend));
        assert_eq!(market_regime_with_quorum(&votes, 5), Some(Regime::Trend));
        assert_eq!(
            market_regime_with_quorum(&votes[..5], 5),
            Some(Regime::Trend),
            "6 票中 5 票同向时，低 quorum 应仍给出结果"
        );
        assert_eq!(
            market_regime_with_quorum(&votes[..2], 3),
            None,
            "票数少于 quorum 时应无结果"
        );
        assert_eq!(
            market_regime_with_quorum(&votes, 0),
            None,
            "quorum 为 0 属于无效配置，应无结果"
        );
    }

    #[test]
    fn regime_series_aligns_to_candles() {
        let candles = synthesized_candles(80);
        let series = regime_series(
            &candles,
            14,
            crate::trade_policy::TradePolicy {
                base_threshold: 0.3,
                volume_ratio_min: 0.8,
                atr_pct_min: 0.05,
                atr_pct_max: 4.0,
                ema: crate::trade_policy::EmaPeriods { fast: 9, slow: 21 },
                adx_period: 14,
            },
        );
        assert_eq!(series.len(), candles.len());
        assert!(
            series[..MIN_BARS_FOR_REGIME - 1]
                .iter()
                .all(Option::is_none),
            "不足 30 根 K 线的前缀不应给出 regime"
        );
        assert!(
            series[MIN_BARS_FOR_REGIME - 2].is_none(),
            "第 29 根 K 线仍不足 30 根，应为 None"
        );
        assert!(
            series[MIN_BARS_FOR_REGIME - 1].is_some(),
            "第 30 根 K 线起应能给出 regime"
        );
        assert!(
            series[MIN_BARS_FOR_REGIME - 1..]
                .iter()
                .any(Option::is_some),
            "稳定合成序列在 30 根后至少应有一个 regime"
        );
    }

    #[test]
    fn higher_timeframe_regime_aggregates_and_rejects_bad_inputs() {
        let candles = synthesized_candles(240);
        let policy = crate::trade_policy::TradePolicy {
            base_threshold: 0.3,
            volume_ratio_min: 0.8,
            atr_pct_min: 0.05,
            atr_pct_max: 4.0,
            ema: crate::trade_policy::EmaPeriods { fast: 9, slow: 21 },
            adx_period: 14,
        };
        assert_eq!(
            higher_timeframe_regime(&candles, "4h", "1h", 14, policy),
            Some(Regime::Trend),
            "单边上涨聚合后应判为趋势"
        );
        assert_eq!(
            higher_timeframe_regime(&candles, "1h", "1h", 14, policy),
            Some(Regime::Trend),
            "跟随本周期时直接用原 K 线判定"
        );
        assert!(
            higher_timeframe_regime(&candles, "1h", "4h", 14, policy).is_none(),
            "更高周期必须大于本周期"
        );
        assert!(
            higher_timeframe_regime(&candles, "7m", "1h", 14, policy).is_none(),
            "非法周期必须放行"
        );
        assert!(
            higher_timeframe_regime(&candles[..60], "4h", "1h", 14, policy).is_none(),
            "聚合后不足 30 根必须放行"
        );
    }

    #[test]
    fn higher_timeframe_gate_distinguishes_off_ready_and_insufficient_data() {
        let candles = synthesized_candles(240);
        let policy = crate::trade_policy::TradePolicy {
            base_threshold: 0.3,
            volume_ratio_min: 0.8,
            atr_pct_min: 0.05,
            atr_pct_max: 4.0,
            ema: crate::trade_policy::EmaPeriods { fast: 9, slow: 21 },
            adx_period: 14,
        };
        assert_eq!(
            higher_timeframe_gate(&candles, "", "1h", 14, policy),
            HtfGate::Off,
            "空字符串表示关闭"
        );
        assert_eq!(
            higher_timeframe_gate(&candles, "1h", "1h", 14, policy),
            HtfGate::Ready(Regime::Trend),
            "同周期直接跟随本周期 K 线判定"
        );
        assert_eq!(
            higher_timeframe_gate(&candles, "4h", "1h", 14, policy),
            HtfGate::Ready(Regime::Trend)
        );
        assert_eq!(
            higher_timeframe_gate(&candles[..60], "4h", "1h", 14, policy),
            HtfGate::InsufficientData,
            "聚合后不足 30 根必须显式标记，而不是静默放行"
        );
        assert_eq!(
            higher_timeframe_gate(&candles, "7m", "1h", 14, policy),
            HtfGate::InsufficientData,
            "非法周期同样不可判定"
        );
        assert_eq!(HtfGate::Off.status(), "off");
        assert_eq!(HtfGate::Ready(Regime::Trend).status(), "ok");
        assert_eq!(HtfGate::InsufficientData.status(), "insufficient_htf_data");
    }

    #[test]
    fn regime_strings_round_trip() {
        for regime in [Regime::Trend, Regime::Range, Regime::Chaos] {
            assert_eq!(Regime::from_str(regime.as_str()), Some(regime));
        }
        assert_eq!(Regime::from_str("unknown"), None);
    }

    #[test]
    fn regime_tracker_first_observation_is_immediate() {
        let mut tracker = RegimeTracker::new(1_800, 1_800);
        assert_eq!(tracker.current(), None);
        assert_eq!(tracker.observe(Regime::Range, 1_000), Some(Regime::Range));
        assert_eq!(tracker.current(), Some(Regime::Range));
        assert_eq!(tracker.changed_at(), 1_000);
        assert_eq!(tracker.pending(), None, "首次生效不应留下 pending");
    }

    #[test]
    fn regime_tracker_requires_confirmation_window() {
        let mut tracker = RegimeTracker::new(1_800, 0);
        assert_eq!(tracker.observe(Regime::Range, 0), Some(Regime::Range));

        assert_eq!(
            tracker.observe(Regime::Trend, 60),
            None,
            "刚出现的新 regime 不能立即切换"
        );
        assert_eq!(tracker.current(), Some(Regime::Range));
        assert_eq!(tracker.pending(), Some(Regime::Trend));
        assert_eq!(tracker.pending_since(), Some(60));

        assert_eq!(
            tracker.observe(Regime::Trend, 1_859),
            None,
            "确认窗口未满 1800 秒"
        );
        assert_eq!(
            tracker.observe(Regime::Trend, 1_860),
            Some(Regime::Trend),
            "连续保持达到 confirm_sec 应切换"
        );
        assert_eq!(tracker.changed_at(), 1_860);
        assert_eq!(tracker.pending(), None);
    }

    #[test]
    fn regime_tracker_resets_pending_when_regime_returns() {
        let mut tracker = RegimeTracker::new(1_800, 0);
        tracker.observe(Regime::Range, 0);
        tracker.observe(Regime::Chaos, 60);
        assert_eq!(tracker.pending(), Some(Regime::Chaos));

        assert_eq!(tracker.observe(Regime::Range, 120), None);
        assert_eq!(tracker.pending(), None, "回到当前 regime 应清空 pending");
        assert_eq!(tracker.pending_since(), None);
    }

    #[test]
    fn regime_tracker_respects_cooldown_after_switch() {
        let mut tracker = RegimeTracker::new(1_800, 3_600);
        tracker.observe(Regime::Range, 0);
        tracker.observe(Regime::Trend, 60);
        assert_eq!(
            tracker.observe(Regime::Trend, 1_860),
            None,
            "确认窗口已满但冷却未到，仍保持当前"
        );
        assert_eq!(tracker.current(), Some(Regime::Range));
        assert_eq!(
            tracker.observe(Regime::Trend, 3_600),
            Some(Regime::Trend),
            "冷却期满后允许切换"
        );
    }

    #[test]
    fn regime_tracker_keeps_state_when_quorum_missing() {
        let mut tracker = RegimeTracker::new(0, 0);
        tracker.observe(Regime::Range, 0);
        // 本轮 market_regime 无结果时调用方不调用 observe，状态必须原样保留。
        assert_eq!(tracker.current(), Some(Regime::Range));
        assert_eq!(tracker.pending(), None);
        assert_eq!(tracker.changed_at(), 0);
    }

    #[test]
    fn regime_tracker_restore_continues_pending_window() {
        let mut tracker = RegimeTracker::restore(
            Some(Regime::Range),
            Some(Regime::Trend),
            Some(60),
            0,
            1_800,
            0,
        );
        assert_eq!(
            tracker.observe(Regime::Trend, 1_860),
            Some(Regime::Trend),
            "跨周期恢复后仍按原 pending_since 计算确认窗口"
        );
        assert_eq!(tracker.changed_at(), 1_860);
    }
}
