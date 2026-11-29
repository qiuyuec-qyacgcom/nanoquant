//! 单品种均值回归信号：只在 `regime=range` 启用。
//!
//! 入场需要 RSI 超买/超卖与布林带越界同向共振，并要求量能收敛；
//! 仓位止损止盈使用独立的保证金口径阈值，不复用趋势仓的全局阈值。

use serde_json::Value;

use crate::providers::CandleSnapshot;
use crate::regime::{RegimeSnapshot, SubRegime};

const RSI_PERIOD: usize = 14;
const BAND_PERIOD: usize = 20;

pub(crate) struct MeanReversionSignal {
    pub side: &'static str,
    pub score: f64,
    pub reason: String,
}

/// 当前 regime 是否应走均值回归。
///
/// 对象配置缺 `mr_enabled` 时按 `default_settings.json` 的 `true` 处理，
/// 避免旧库未补键或未重启的窗口期与默认配置行为不一致；
/// 非对象配置（回测的 `Value::Null`）仍默认关闭，保持既有回测语义。
pub(crate) fn mean_reversion_active(regime: Option<&str>, cfg: &Value) -> bool {
    let enabled = match cfg {
        Value::Object(map) => map
            .get("mr_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        _ => false,
    };
    enabled && regime == Some("range")
}

/// 旧入口：不做区间质量与成本约束，保留给回放/单测的兼容路径。
pub(crate) fn mean_reversion_signal(
    candles: &[CandleSnapshot],
    cfg: &Value,
) -> Option<MeanReversionSignal> {
    mean_reversion_signal_with(candles, cfg, None, 0.0)
}

/// 实盘入口：只在 `volatile_range`、非突破风险、边界附近、反转确认与扣费后仍正期望时出信号。
pub(crate) fn mean_reversion_signal_with(
    candles: &[CandleSnapshot],
    cfg: &Value,
    regime: Option<&RegimeSnapshot>,
    cost_pct: f64,
) -> Option<MeanReversionSignal> {
    if candles.len() <= BAND_PERIOD {
        return None;
    }
    if let Some(regime) = regime {
        if regime.sub_regime == SubRegime::Unknown
            || !regime.sub_regime.allows_mean_reversion()
            || regime.breakout_risk
        {
            return None;
        }
    }
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    if !closes.iter().all(|value| value.is_finite() && *value > 0.0) {
        return None;
    }
    let last = *closes.last()?;
    if !last.is_finite() || last <= 0.0 {
        return None;
    }
    let rsi_low = cfg["mr_rsi_low"].as_f64().unwrap_or(30.0);
    let rsi_high = cfg["mr_rsi_high"].as_f64().unwrap_or(70.0);
    let band_k = cfg["mr_band_k"].as_f64().unwrap_or(2.0);
    if !(rsi_low.is_finite() && rsi_high.is_finite() && band_k.is_finite())
        || rsi_low <= 0.0
        || rsi_high >= 100.0
        || rsi_low >= rsi_high
        || band_k <= 0.0
    {
        return None;
    }
    let rsi = rsi(&closes, RSI_PERIOD)?;
    let (mean, lower, upper, width, lower_distance, upper_distance) = if let Some(regime) = regime {
        let width = regime.range_high - regime.range_low;
        if !(width.is_finite() && width > 0.0) {
            return None;
        }
        (
            (regime.range_high + regime.range_low) / 2.0,
            regime.range_low,
            regime.range_high,
            width,
            regime.lower_distance,
            regime.upper_distance,
        )
    } else {
        let window = &closes[closes.len() - BAND_PERIOD..];
        let mean = window.iter().sum::<f64>() / BAND_PERIOD as f64;
        let variance = window
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / BAND_PERIOD as f64;
        let sd = variance.sqrt();
        if !sd.is_finite() || sd <= 0.0 {
            return None;
        }
        let lower = mean - band_k * sd;
        let upper = mean + band_k * sd;
        let width = upper - lower;
        if !width.is_finite() || width <= 0.0 {
            return None;
        }
        (
            mean,
            lower,
            upper,
            width,
            ((last - lower) / width).clamp(0.0, 1.0),
            ((upper - last) / width).clamp(0.0, 1.0),
        )
    };
    let vol_ratio = volume_ratio(candles)?;
    let volume_max = cfg["mr_volume_max"].as_f64().unwrap_or(1.0);
    if vol_ratio >= volume_max {
        return None;
    }
    let boundary_band = cfg["mr_boundary_band"]
        .as_f64()
        .unwrap_or(0.25)
        .clamp(0.05, 0.5);
    let near_lower = if regime.is_some() {
        lower_distance <= boundary_band
    } else {
        last < lower
    };
    let near_upper = if regime.is_some() {
        upper_distance <= boundary_band
    } else {
        last > upper
    };
    let (side, rsi_deviation, boundary_deviation) = if rsi < rsi_low && near_lower {
        (
            "long",
            ((rsi_low - rsi) / rsi_low).clamp(0.0, 1.0),
            if regime.is_some() {
                1.0 - lower_distance
            } else {
                ((lower - last) / width).clamp(0.0, 1.0)
            },
        )
    } else if rsi > rsi_high && near_upper {
        (
            "short",
            ((rsi - rsi_high) / (100.0 - rsi_high)).clamp(0.0, 1.0),
            if regime.is_some() {
                1.0 - upper_distance
            } else {
                ((last - upper) / width).clamp(0.0, 1.0)
            },
        )
    } else {
        return None;
    };
    let previous = closes[closes.len() - 2];
    let require_confirm = cfg
        .get("mr_require_confirm")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if require_confirm {
        let confirmed = match side {
            "long" => last > previous,
            _ => last < previous,
        };
        if !confirmed {
            return None;
        }
    }
    // 边界到中轨的预期空间必须覆盖双边手续费、滑点与资金费并留出缓冲。
    let expected_pct = ((mean - last).abs() / last * 100.0).max(0.0);
    let cost_buffer = cfg["mr_cost_buffer"].as_f64().unwrap_or(1.2).max(1.0);
    if cost_pct > 0.0 && expected_pct < cost_pct * cost_buffer {
        return None;
    }
    let edge_ratio = if cost_pct > 0.0 {
        (expected_pct / cost_pct).clamp(0.0, 2.0) / 2.0
    } else {
        1.0
    };
    let strength = ((rsi_deviation * 0.45) + (boundary_deviation * 0.35) + (edge_ratio * 0.20))
        .clamp(0.0, 1.0);
    let score = (0.5 + 0.5 * strength).clamp(0.5, 1.0);
    Some(MeanReversionSignal {
        side,
        score,
        reason: format!(
            "mean_reversion:side={side}:sub={}:rsi={rsi:.2}:band={band_k:.1}:\
             lower={lower:.4}:upper={upper:.4}:edge={expected_pct:.3}%:cost={cost_pct:.3}%:vol={vol_ratio:.2}",
            regime
                .map(|regime| regime.sub_regime.as_str())
                .unwrap_or("bb")
        ),
    })
}

/// 给出 MR 为什么没开仓的可审计原因；与 `mean_reversion_signal_with` 同口径。
pub(crate) fn reject_reason(
    candles: &[CandleSnapshot],
    cfg: &Value,
    regime: Option<&RegimeSnapshot>,
    cost_pct: f64,
) -> String {
    let Some(regime) = regime else {
        return "MR 缺少区间快照".to_string();
    };
    if !regime.sub_regime.allows_mean_reversion() {
        return format!("MR 子区间不做: {}", regime.sub_regime.as_str());
    }
    if regime.breakout_risk {
        return format!("MR 突破风险: score={:.2}", regime.breakout_score);
    }
    if candles.len() <= BAND_PERIOD {
        return "MR K 线不足".to_string();
    }
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    let Some(last) = closes.last().copied() else {
        return "MR 无收盘价".to_string();
    };
    let Some(rsi_value) = rsi(&closes, RSI_PERIOD) else {
        return "MR RSI 不可用".to_string();
    };
    let rsi_low = cfg["mr_rsi_low"].as_f64().unwrap_or(30.0);
    let rsi_high = cfg["mr_rsi_high"].as_f64().unwrap_or(70.0);
    let band = cfg["mr_boundary_band"]
        .as_f64()
        .unwrap_or(0.25)
        .clamp(0.05, 0.5);
    let near_lower = regime.lower_distance <= band;
    let near_upper = regime.upper_distance <= band;
    if !((rsi_value < rsi_low && near_lower) || (rsi_value > rsi_high && near_upper)) {
        return format!(
            "MR 未到边界或 RSI 未极端: rsi={rsi_value:.1} lower={:.2} upper={:.2}",
            regime.lower_distance, regime.upper_distance
        );
    }
    let volume_max = cfg["mr_volume_max"].as_f64().unwrap_or(1.0);
    if let Some(vol_ratio) = volume_ratio(candles) {
        if vol_ratio >= volume_max {
            return format!("MR 边界量能未收敛: vol={vol_ratio:.2}");
        }
    }
    let require_confirm = cfg
        .get("mr_require_confirm")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if require_confirm {
        let previous = closes[closes.len() - 2];
        let long_side = rsi_value < rsi_low;
        let confirmed = if long_side {
            last > previous
        } else {
            last < previous
        };
        if !confirmed {
            return "MR 缺少反转确认".to_string();
        }
    }
    let expected_pct = ((regime.range_high + regime.range_low) / 2.0 - last).abs() / last * 100.0;
    let cost_buffer = cfg["mr_cost_buffer"].as_f64().unwrap_or(1.2).max(1.0);
    if cost_pct > 0.0 && expected_pct < cost_pct * cost_buffer {
        return format!("MR 扣费后空间不足: edge={expected_pct:.3}% cost={cost_pct:.3}%");
    }
    "MR 无信号".to_string()
}

/// 保证金口径 → 价格止损/止盈。
pub(crate) fn mean_reversion_stops(
    side: &str,
    price: f64,
    leverage: f64,
    cfg: &Value,
) -> (f64, f64) {
    let sl_pct = cfg["mr_sl_pct"].as_f64().unwrap_or(20.0);
    let tp_pct = cfg["mr_tp_pct"].as_f64().unwrap_or(30.0);
    if !price.is_finite() || price <= 0.0 || !leverage.is_finite() || leverage <= 0.0 {
        return (0.0, 0.0);
    }
    let direction = if side == "long" { 1.0 } else { -1.0 };
    let stop = if sl_pct > 0.0 {
        price * (1.0 - direction * sl_pct / leverage / 100.0)
    } else {
        0.0
    };
    let take_profit = if tp_pct > 0.0 {
        price * (1.0 + direction * tp_pct / leverage / 100.0)
    } else {
        0.0
    };
    (stop, take_profit)
}

/// 从 positions.features 读取均值回归仓的独立保证金阈值。
pub(crate) fn position_margin_limits(features: Option<&str>) -> Option<(f64, f64)> {
    let features: Value = serde_json::from_str(features?).ok()?;
    if !features["mean_reversion"].as_bool().unwrap_or(false) {
        return None;
    }
    let sl = features["mr_sl_pct"].as_f64()?;
    let tp = features["mr_tp_pct"].as_f64()?;
    (sl.is_finite() && tp.is_finite() && sl > 0.0 && tp > 0.0).then_some((sl, tp))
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
    Some(100.0 - 100.0 / (1.0 + average_gain / average_loss))
}

fn volume_ratio(candles: &[CandleSnapshot]) -> Option<f64> {
    let recent = &candles[candles.len() - BAND_PERIOD..];
    if recent
        .iter()
        .any(|candle| !candle.volume.is_finite() || candle.volume < 0.0)
    {
        return None;
    }
    let average = recent.iter().map(|candle| candle.volume).sum::<f64>() / BAND_PERIOD as f64;
    (average > 0.0).then(|| recent.last().map_or(0.0, |candle| candle.volume) / average)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(close: f64, volume: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time: 0,
            open: close,
            high: close + 0.1,
            low: close - 0.1,
            close,
            volume,
        }
    }

    /// 25 根平盘 + 5 根等速下跌：RSI 触底，收盘跌破布林下轨。
    fn oversold_series(last_volume: f64) -> Vec<CandleSnapshot> {
        let mut values = vec![100.0; 25];
        values.extend([96.0, 92.0, 88.0, 84.0, 80.0]);
        let last = values.len() - 1;
        values
            .into_iter()
            .enumerate()
            .map(|(index, close)| candle(close, if index == last { last_volume } else { 100.0 }))
            .collect()
    }

    /// 25 根平盘 + 5 根等速上涨：RSI 触顶，收盘突破布林上轨。
    fn overbought_series(last_volume: f64) -> Vec<CandleSnapshot> {
        let mut values = vec![100.0; 25];
        values.extend([104.0, 108.0, 112.0, 116.0, 120.0]);
        let last = values.len() - 1;
        values
            .into_iter()
            .enumerate()
            .map(|(index, close)| candle(close, if index == last { last_volume } else { 100.0 }))
            .collect()
    }

    fn cfg() -> Value {
        serde_json::json!({
            "mr_enabled": true,
            "mr_rsi_low": 30,
            "mr_rsi_high": 70,
            "mr_band_k": 2.0,
            "mr_sl_pct": 20,
            "mr_tp_pct": 30,
            "mr_require_confirm": false,
        })
    }

    #[test]
    fn confirmation_blocks_falling_knife() {
        let mut cfg = cfg();
        cfg["mr_require_confirm"] = Value::Bool(true);
        assert!(
            mean_reversion_signal(&oversold_series(50.0), &cfg).is_none(),
            "最后一根继续下跌时不能接飞刀"
        );
    }

    #[test]
    fn confirmation_accepts_reversal_bar() {
        let mut series = oversold_series(50.0);
        let last = series.len() - 1;
        let previous = series[last - 1].close;
        series[last] = candle(previous + 1.0, 50.0);
        let mut cfg = cfg();
        cfg["mr_require_confirm"] = Value::Bool(true);
        let signal =
            mean_reversion_signal(&series, &cfg).expect("最后一根收回并高于前收，应允许 MR 入场");
        assert_eq!(signal.side, "long");
    }

    #[test]
    fn mean_reversion_buys_oversold_in_range() {
        assert!(mean_reversion_active(Some("range"), &cfg()));
        let signal = mean_reversion_signal(&oversold_series(50.0), &cfg())
            .expect("range 内超卖 + 跌破下轨 + 缩量应给出做多信号");
        assert_eq!(signal.side, "long");
        assert!((0.5..=1.0).contains(&signal.score));
        assert!(signal.reason.contains("mean_reversion"));
    }

    #[test]
    fn mean_reversion_sells_overbought_in_range() {
        assert!(mean_reversion_active(Some("range"), &cfg()));
        let signal = mean_reversion_signal(&overbought_series(50.0), &cfg())
            .expect("range 内超买 + 突破上轨 + 缩量应给出做空信号");
        assert_eq!(signal.side, "short");
        assert!((0.5..=1.0).contains(&signal.score));
    }

    #[test]
    fn mean_reversion_disabled_outside_range() {
        assert!(!mean_reversion_active(Some("trend"), &cfg()));
        assert!(!mean_reversion_active(Some("chaos"), &cfg()));
        assert!(!mean_reversion_active(None, &cfg()));
        let mut disabled = cfg();
        disabled["mr_enabled"] = serde_json::json!(false);
        assert!(!mean_reversion_active(Some("range"), &disabled));
        assert!(
            !mean_reversion_active(Some("range"), &Value::Null),
            "空配置必须默认关闭，避免回测误启用"
        );
    }

    #[test]
    fn missing_mr_enabled_defaults_to_true() {
        let legacy = serde_json::json!({
            "mr_rsi_low": 30,
            "mr_rsi_high": 70,
            "mr_band_k": 2.0,
            "mr_sl_pct": 20,
            "mr_tp_pct": 30,
        });
        assert!(
            mean_reversion_active(Some("range"), &legacy),
            "旧库缺 mr_enabled 时应与 default_settings 一致，默认 true"
        );
        assert!(!mean_reversion_active(Some("trend"), &legacy));
        assert!(
            !mean_reversion_active(Some("range"), &Value::Null),
            "非对象配置（回测空配置）仍保持默认关闭"
        );
    }

    #[test]
    fn mean_reversion_requires_volume_contraction() {
        assert!(
            mean_reversion_signal(&oversold_series(300.0), &cfg()).is_none(),
            "放量下跌是趋势/恐慌，不是缩量均值回归"
        );
        assert!(
            mean_reversion_signal(&overbought_series(300.0), &cfg()).is_none(),
            "放量上涨不构成均值回归做空"
        );
    }

    #[test]
    fn mean_reversion_uses_independent_stop_take_profit() {
        let (stop, take_profit) = mean_reversion_stops("long", 100.0, 10.0, &cfg());
        assert!(
            (stop - 98.0).abs() < 1e-9,
            "20% 保证金止损 / 10x = 2% 价格距离"
        );
        assert!((take_profit - 103.0).abs() < 1e-9);
        let (short_stop, short_tp) = mean_reversion_stops("short", 100.0, 10.0, &cfg());
        assert!((short_stop - 102.0).abs() < 1e-9);
        assert!((short_tp - 97.0).abs() < 1e-9);
        // 全局 10%/20% 在 10x 下是 99.0 / 102.0，必须与独立阈值区分开。
        assert_ne!(
            (stop, take_profit),
            (99.0, 102.0),
            "不能退回全局 10%/20% 阈值"
        );
    }

    #[test]
    fn position_margin_limits_only_reads_mean_reversion_positions() {
        let features = serde_json::json!({
            "mean_reversion": true,
            "mr_sl_pct": 20,
            "mr_tp_pct": 30,
            "injected_mantra_ids": [1],
        });
        assert_eq!(
            position_margin_limits(Some(&features.to_string())),
            Some((20.0, 30.0))
        );
        let trend = serde_json::json!({"injected_mantra_ids": [1]});
        assert_eq!(position_margin_limits(Some(&trend.to_string())), None);
        assert_eq!(position_margin_limits(None), None);
    }
}
