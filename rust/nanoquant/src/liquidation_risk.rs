//! 清算级联风控开关（S5）。
//!
//! 原先的 `LiquidationReversal` 开仓策略已退役：清算级联本身没有稳健样本外 edge，
//! 且 ADL 会优先减掉浮盈高杠杆仓位，反转仓位无法对冲。现在只保留为风控输入：
//! 级联期间暂停开仓、市价单滑点 ×N、对级联方向的持仓主动降仓。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backtest::data::Dataset;

/// 清算风控配置（风险组 `risk.liquidation_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiquidationRiskCfg {
    pub enabled: bool,
    /// 单笔强平金额达到该下限才视为级联（绝对金额）。
    pub min_usd: f64,
    /// 强平金额相对 24h 成交额折算 5 分钟均额的比例门槛。
    pub volume_ratio: f64,
    /// 强平方向金额相对反向金额的倍数门槛。
    pub cascade_ratio: f64,
    /// 级联期间滑点倍数。
    pub slippage_mult: f64,
    /// 主动降仓比例（0..1）。
    pub reduce_ratio: f64,
    /// 暂停开仓 / 降仓冷却的时长（分钟）。
    pub cooldown_minutes: f64,
    /// 无真实清算流时回测代理：4h OI 下降幅度门槛（正数，%）。
    pub oi_drop_pct: f64,
    /// 无真实清算流时回测代理：2 根 K 线价格波动门槛（正数，%）。
    pub price_move_pct: f64,
}

impl Default for LiquidationRiskCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            min_usd: 100_000.0,
            volume_ratio: 0.2,
            cascade_ratio: 1.5,
            slippage_mult: 5.0,
            reduce_ratio: 0.25,
            cooldown_minutes: 30.0,
            oi_drop_pct: 2.0,
            price_move_pct: 2.0,
        }
    }
}

impl LiquidationRiskCfg {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn from_risk(risk: &Value) -> Self {
        let default = Self::default();
        let read_f64 = |key: &str, fallback: f64| {
            risk.get(key)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(fallback)
        };
        Self {
            enabled: risk
                .get("liquidation_risk_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(default.enabled),
            min_usd: read_f64("liquidation_cascade_min_usd", default.min_usd).max(0.0),
            volume_ratio: read_f64(
                "liquidation_cascade_volume_ratio",
                default.volume_ratio,
            )
            .clamp(0.0, 10.0),
            cascade_ratio: read_f64("liquidation_cascade_ratio", default.cascade_ratio)
                .max(1.0),
            slippage_mult: read_f64(
                "liquidation_cascade_slippage_mult",
                default.slippage_mult,
            )
            .clamp(1.0, 50.0),
            reduce_ratio: read_f64(
                "liquidation_cascade_reduce_ratio",
                default.reduce_ratio,
            )
            .clamp(0.0, 0.95),
            cooldown_minutes: read_f64(
                "liquidation_cascade_cooldown_minutes",
                default.cooldown_minutes,
            )
            .clamp(0.0, 1440.0),
            oi_drop_pct: read_f64(
                "liquidation_cascade_oi_drop_pct",
                default.oi_drop_pct,
            )
            .max(0.0),
            price_move_pct: read_f64(
                "liquidation_cascade_price_move_pct",
                default.price_move_pct,
            )
            .max(0.0),
        }
    }
}

/// 一次级联触发。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CascadeTrigger {
    /// 被强平的方向：`long` = 多头清算瀑布（价格下跌），`short` = 空头清算瀑布。
    pub side: &'static str,
    /// 触发方向的 5m 强平金额；代理模式为 0。
    pub liquidated_usd: f64,
    pub threshold_usd: f64,
    pub source: &'static str,
}

/// 实时级联检测：优先用真实强平流，未连接时退回 OI+价格代理。
pub fn live_cascade(
    symbol: &str,
    now_ms: i64,
    quote_volume_24h: f64,
    oi_change_4h_pct: Option<f64>,
    price_change_pct: Option<f64>,
    liquidation_ready: bool,
    cfg: &LiquidationRiskCfg,
) -> Option<CascadeTrigger> {
    if !cfg.enabled {
        return None;
    }
    if liquidation_ready {
        let stats = crate::market_context::liquidation_stats(symbol, now_ms);
        let expected_5m = if quote_volume_24h.is_finite() && quote_volume_24h > 0.0 {
            quote_volume_24h / 288.0
        } else {
            0.0
        };
        let threshold = (expected_5m * cfg.volume_ratio).max(cfg.min_usd).max(1.0);
        let long_cascade = stats.long_usd_5m >= threshold
            && stats.long_usd_5m > stats.short_usd_5m * cfg.cascade_ratio;
        let short_cascade = stats.short_usd_5m >= threshold
            && stats.short_usd_5m > stats.long_usd_5m * cfg.cascade_ratio;
        if long_cascade || short_cascade {
            let (side, usd) = if stats.long_usd_5m >= stats.short_usd_5m {
                ("long", stats.long_usd_5m)
            } else {
                ("short", stats.short_usd_5m)
            };
            return Some(CascadeTrigger {
                side,
                liquidated_usd: usd,
                threshold_usd: threshold,
                source: "force_order",
            });
        }
        return None;
    }
    proxy_cascade(
        oi_change_4h_pct,
        price_change_pct,
        quote_volume_24h,
        cfg,
    )
}

fn proxy_cascade(
    oi_change_4h_pct: Option<f64>,
    price_change_pct: Option<f64>,
    quote_volume_24h: f64,
    cfg: &LiquidationRiskCfg,
) -> Option<CascadeTrigger> {
    let oi = oi_change_4h_pct.filter(|value| value.is_finite())?;
    let price = price_change_pct.filter(|value| value.is_finite())?;
    if oi > -cfg.oi_drop_pct || price.abs() < cfg.price_move_pct {
        return None;
    }
    let expected_5m = if quote_volume_24h.is_finite() && quote_volume_24h > 0.0 {
        quote_volume_24h / 288.0
    } else {
        0.0
    };
    let threshold = (expected_5m * cfg.volume_ratio).max(cfg.min_usd).max(1.0);
    Some(CascadeTrigger {
        side: if price < 0.0 { "long" } else { "short" },
        liquidated_usd: 0.0,
        threshold_usd: threshold,
        source: "oi_price_proxy",
    })
}

/// 2 根 K 线价格变动（%）：最后一根收盘相对倒数第 3 根收盘。
pub fn two_bar_change_pct(candles: &[crate::providers::CandleSnapshot]) -> Option<f64> {
    if candles.len() < 3 {
        return None;
    }
    let last = candles.last()?.close;
    let base = candles[candles.len() - 3].close;
    if !last.is_finite() || !base.is_finite() || base <= 0.0 || last <= 0.0 {
        return None;
    }
    let value = (last / base - 1.0) * 100.0;
    value.is_finite().then_some(value)
}

/// 回测级联检测：`as_of` 时点的 4h OI 变化 + 2 根 K 线价格变化（无未来数据）。
pub fn backtest_cascade(
    dataset: &Dataset,
    symbol: &str,
    as_of: i64,
    cfg: &LiquidationRiskCfg,
) -> Option<CascadeTrigger> {
    if !cfg.enabled {
        return None;
    }
    let oi_change = {
        let points = dataset.open_interest_points_at(symbol, as_of);
        let points = points.as_ref();
        let end = points.partition_point(|point| point.ts <= as_of);
        if end == 0 {
            None
        } else {
            let target = as_of - 4 * 3_600_000;
            let base_end = points[..end].partition_point(|point| point.ts <= target);
            base_end.checked_sub(1).and_then(|index| {
                let base = points[index].value;
                let last = points[end - 1].value;
                (base.is_finite() && base > 0.0 && last.is_finite())
                    .then_some((last - base) / base * 100.0)
            })
        }
    }?;
    let bars = dataset.window(symbol, as_of, 3)?;
    if bars.len() < 3 {
        return None;
    }
    let last = bars.last()?.close;
    let base = bars[bars.len() - 3].close;
    if !last.is_finite() || !base.is_finite() || base <= 0.0 || last <= 0.0 {
        return None;
    }
    let price_change = (last / base - 1.0) * 100.0;
    let quote_volume: f64 = dataset
        .window(symbol, as_of, 24)
        .map(|window| window.iter().map(|bar| bar.close * bar.volume).sum())
        .unwrap_or(0.0);
    proxy_cascade(Some(oi_change), Some(price_change), quote_volume, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::data::{Bar, Dataset, DatasetMeta, OiPoint};
    use std::collections::BTreeMap;

    #[test]
    fn risk_cfg_reads_risk_group_overrides() {
        let cfg = LiquidationRiskCfg::from_risk(&serde_json::json!({
            "liquidation_risk_enabled": false,
            "liquidation_cascade_slippage_mult": 8.0,
            "liquidation_cascade_reduce_ratio": 0.5,
            "liquidation_cascade_cooldown_minutes": 15.0,
            "liquidation_cascade_oi_drop_pct": 3.0,
            "liquidation_cascade_price_move_pct": 4.0,
        }));
        assert!(!cfg.enabled);
        assert!((cfg.slippage_mult - 8.0).abs() < 1e-9);
        assert!((cfg.reduce_ratio - 0.5).abs() < 1e-9);
        assert!((cfg.cooldown_minutes - 15.0).abs() < 1e-9);
        assert!((cfg.oi_drop_pct - 3.0).abs() < 1e-9);
        assert!((cfg.price_move_pct - 4.0).abs() < 1e-9);
    }

    #[test]
    fn proxy_cascade_requires_oi_drop_and_price_move_with_direction() {
        let cfg = LiquidationRiskCfg::default();
        let down = proxy_cascade(Some(-3.0), Some(-2.5), 100_000_000.0, &cfg)
            .expect("OI 下降 + 价格下杀应触发多头清算级联");
        assert_eq!(down.side, "long");
        assert_eq!(down.source, "oi_price_proxy");
        let up = proxy_cascade(Some(-3.0), Some(2.5), 100_000_000.0, &cfg)
            .expect("OI 下降 + 价格拉升应触发空头清算级联");
        assert_eq!(up.side, "short");
        assert!(proxy_cascade(Some(-1.0), Some(-3.0), 100_000_000.0, &cfg).is_none());
        assert!(proxy_cascade(Some(-3.0), Some(-1.0), 100_000_000.0, &cfg).is_none());
    }

    #[test]
    fn backtest_cascade_uses_only_data_up_to_as_of() {
        let hour = 3_600_000_i64;
        let mut bars = BTreeMap::new();
        bars.insert(
            "BTCUSDT".to_string(),
            vec![
                Bar {
                    open_time: 0,
                    close_time: hour,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    close: 100.0,
                    volume: 100.0,
                },
                Bar {
                    open_time: hour,
                    close_time: 2 * hour,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    close: 100.0,
                    volume: 100.0,
                },
                Bar {
                    open_time: 2 * hour,
                    close_time: 3 * hour,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    close: 100.0,
                    volume: 100.0,
                },
                Bar {
                    open_time: 3 * hour,
                    close_time: 4 * hour,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    close: 100.0,
                    volume: 100.0,
                },
                Bar {
                    open_time: 4 * hour,
                    close_time: 5 * hour,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    close: 96.0,
                    volume: 100.0,
                },
            ],
        );
        let mut data = Dataset::new(
            DatasetMeta {
                exchange: "test".into(),
                timeframe: "1h".into(),
                start_ts: 0,
                end_ts: 10 * hour,
                source: "test".into(),
            },
            bars,
        );
        data.open_interest.insert(
            "BTCUSDT".to_string(),
            vec![
                OiPoint {
                    ts: 0,
                    value: 1_000.0,
                    change_pct: 0.0,
                },
                OiPoint {
                    ts: 5 * hour,
                    value: 900.0,
                    change_pct: -10.0,
                },
            ],
        );
        let cfg = LiquidationRiskCfg::default();
        assert!(backtest_cascade(&data, "BTCUSDT", 3 * hour, &cfg).is_none());
        let trigger = backtest_cascade(&data, "BTCUSDT", 5 * hour, &cfg)
            .expect("5h 时点 OI 下降 10% 且 2 根跌 4% 应触发");
        assert_eq!(trigger.side, "long");
    }
}
