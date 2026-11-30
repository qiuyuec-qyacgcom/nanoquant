//! AI/GA 调参共用历史窗口与回测配置。
//!
//! 这里只负责取历史、对齐窗口和构建回测配置；不包含证据门、不过滤候选、
//! 不决定是否激活。

use rusqlite::Connection;
use serde_json::Value;

use crate::backtest_engine::{self, EngineConfig};
use crate::history::{self, HistoryBar, HistorySource};
use crate::runtime::EngineRuntime;

pub(crate) const DEFAULT_TIMEFRAME: &str = "1h";

/// 调参回测窗口（根数）：按周期缩放，避免 1d 被固定 2000 根等价成 5.5 年。
pub(crate) fn bars_limit_for(timeframe: &str) -> i64 {
    match timeframe {
        "15m" | "30m" | "1h" => 2_000,
        "4h" => 1_200,
        "1d" => 500,
        _ => 2_000,
    }
}

/// walk-forward 训练窗口（根数）：与 bars_limit 同步缩放，保证 3 折 OOS 有足够样本。
pub(crate) fn train_bars_for(timeframe: &str) -> i64 {
    match timeframe {
        "15m" | "30m" | "1h" => 800,
        "4h" => 400,
        "1d" => 200,
        _ => 800,
    }
}

/// 请求窗口：结束时间对齐到上一根已收盘 bar，起点额外覆盖 2 段 warmup。
pub(crate) fn aligned_window(now_ms: i64, step_ms: i64, bars_limit: i64) -> (i64, i64) {
    let step = step_ms.max(1);
    let end = (now_ms / step) * step - step;
    let requested = bars_limit.max(1) + 2 * backtest_engine::WARMUP as i64;
    (end - requested * step, end)
}

/// 只保留最近 `bars_limit` 根；升序时间序列直接截尾部。
fn trim_bars(bars: Vec<HistoryBar>, bars_limit: i64) -> Vec<HistoryBar> {
    let keep = bars_limit.max(1) as usize;
    if bars.len() <= keep {
        return bars;
    }
    bars[bars.len() - keep..].to_vec()
}

pub(crate) async fn load_basket(
    source: &dyn HistorySource,
    symbols: &[String],
    timeframe: &str,
    start_ms: i64,
    end_ms: i64,
    bars_limit: i64,
) -> (Vec<(String, Vec<HistoryBar>)>, Vec<(String, String)>) {
    let mut basket = Vec::new();
    let mut skipped = Vec::new();
    for symbol in symbols {
        match source.load(symbol, timeframe, start_ms, end_ms).await {
            Ok(series) if series.truncated => {
                skipped.push((symbol.clone(), "历史区间被截断".to_string()));
            }
            Ok(series) if series.bars.len() < bars_limit as usize => {
                skipped.push((
                    symbol.clone(),
                    format!("历史 K 线不足: {} < {bars_limit}", series.bars.len()),
                ));
            }
            Ok(series) => {
                if !series.gaps.is_empty() {
                    tracing::info!(
                        symbol = %symbol,
                        gaps = series.gaps.len(),
                        "调参历史存在缺口，按原样回测"
                    );
                }
                basket.push((symbol.clone(), trim_bars(series.bars, bars_limit)));
            }
            Err(error) => {
                skipped.push((symbol.clone(), format!("历史不可用: {error}")));
            }
        }
    }
    (basket, skipped)
}

pub(crate) fn pool_symbols(conn: &Connection) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare(
            "SELECT symbol FROM trading_symbols WHERE enabled=1 \
             ORDER BY sort_order ASC, symbol ASC",
        )
        .map_err(|error| format!("读取启用标的失败: {error}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取启用标的失败: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取启用标的失败: {error}"))
}

/// 回测参数口径与实盘成交一致：费率取 risk，其余按固定成本压力设定。
pub(crate) fn build_config(
    params: &Value,
    risk: &Value,
    timeframe: &str,
) -> Result<EngineConfig, String> {
    let interval_ms =
        history::interval_ms(timeframe).ok_or_else(|| format!("不支持的回测周期: {timeframe}"))?;
    let taker = risk
        .get("fee_rate_taker")
        .and_then(Value::as_f64)
        .unwrap_or(0.0005);
    let policy = EngineRuntime::trade_policy(params);
    let manage = EngineRuntime::manage_config(params, risk);
    Ok(EngineConfig {
        interval_ms,
        fill: std::sync::Arc::new(crate::behavior::DefaultFill {
            slippage_bps: 2.0,
            spread_bps: 0.0,
        }),
        fee: std::sync::Arc::new(crate::behavior::DefaultFee {
            taker_bps: taker * 10_000.0,
        }),
        margin: std::sync::Arc::new(crate::behavior::DefaultMargin {
            maintenance_margin_rate: 0.005,
        }),
        latency: std::sync::Arc::new(crate::behavior::NoLatency),
        funding_bps_8h: 1.0,
        funding_points: Vec::new(),
        initial_equity: 100.0,

        margin_pct: risk
            .get("margin_pct")
            .and_then(Value::as_f64)
            .unwrap_or(50.0),
        leverage: risk
            .get("min_leverage")
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
        max_bars_hold: None,
        policy,
        manage,
        stop_distance_atr_mult: risk
            .get("stop_distance_atr_mult")
            .and_then(Value::as_f64)
            .unwrap_or(1.3),
        atr_period: crate::ai_analysis::atr_period_of(params),
        mr: params.clone(),
        signal_shift_bars: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(open_time: i64) -> HistoryBar {
        HistoryBar {
            open_time,
            close_time: open_time + 3_599_999,
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: 1.0,
        }
    }

    #[test]
    fn aligned_window_excludes_current_bar_and_covers_warmup() {
        let step = 3_600_000;
        let now = 10 * step + 1_234;
        let bars_limit = bars_limit_for("1h");
        let (start, end) = aligned_window(now, step, bars_limit);

        assert_eq!(end, 9 * step, "end 必须是上一根已收盘 bar");
        assert!(end < now);
        let requested = bars_limit + 2 * crate::backtest_engine::WARMUP as i64;
        assert_eq!(end - start, requested * step, "窗口要额外覆盖 warmup");
    }

    #[test]
    fn trim_bars_keeps_newest_limit() {
        let bars_limit = bars_limit_for("1h");
        let bars: Vec<HistoryBar> = (0..bars_limit + 7).map(bar).collect();
        let trimmed = trim_bars(bars, bars_limit);

        assert_eq!(trimmed.len(), bars_limit as usize);
        assert_eq!(trimmed.first().unwrap().open_time, 7);
        assert_eq!(trimmed.last().unwrap().open_time, bars_limit + 6);

        let short = vec![bar(1), bar(2)];
        assert_eq!(trim_bars(short, bars_limit).len(), 2, "不足上限时原样保留");
    }

    #[test]
    fn one_day_window_is_small_enough_for_real_listing_history() {
        assert_eq!(bars_limit_for("1d"), 500);
        assert!(bars_limit_for("1d") < bars_limit_for("1h"));
        assert_eq!(train_bars_for("1d"), 200);
        assert!(train_bars_for("1d") < train_bars_for("1h"));
        assert_eq!(bars_limit_for("4h"), 1_200);
        assert_eq!(train_bars_for("4h"), 400);
    }
}
