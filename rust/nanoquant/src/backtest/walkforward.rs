//! Walk-forward：训练/验证滚动窗口 + embargo，聚合样本外结果。
//!
//! 当前模型版本固定、没有需要拟合的参数，训练窗口用于预热与隔离；
//! 每折只在 test 区间交易，embargo 区间不交易，避免把边界信息带进 OOS。

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backtest::data::Dataset;
use crate::backtest::grid::GridSpec;
use crate::backtest::{metrics, run_with_cancel, RunConfig, RunResult, Trade};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalkForwardConfig {
    /// 每折训练/预热 bar 数。
    pub train_bars: usize,
    /// 每折样本外交易 bar 数。
    pub test_bars: usize,
    /// 折间步长；缺省等于 test_bars。
    #[serde(default)]
    pub step_bars: Option<usize>,
    /// 训练与测试之间的隔离 bar 数（不交易）。
    #[serde(default)]
    pub embargo_bars: usize,
    #[serde(default)]
    pub max_folds: Option<usize>,
    /// 训练段外层参数选择；为空时使用固定配置（仅预热）。
    #[serde(default)]
    pub select: Option<GridSpec>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalkForwardFold {
    pub train_start: i64,
    pub train_end: i64,
    pub test_start: i64,
    pub test_end: i64,
    pub trades: usize,
    pub metrics: Value,
    /// 训练段选出的参数；固定配置时为空。
    pub selected: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalkForwardResult {
    pub config: WalkForwardConfig,
    pub folds: Vec<WalkForwardFold>,
    pub result: RunResult,
}

pub fn run(
    dataset: &Dataset,
    base: &RunConfig,
    wf: &WalkForwardConfig,
    cancel: &AtomicBool,
) -> Result<WalkForwardResult, String> {
    if wf.train_bars == 0 || wf.test_bars == 0 {
        return Err("walk-forward 的 train_bars/test_bars 必须为正".into());
    }
    let interval = crate::history::interval_ms(&base.timeframe)
        .ok_or_else(|| format!("不支持的周期: {}", base.timeframe))?;
    let step = wf.step_bars.unwrap_or(wf.test_bars).max(1);
    let mut cursor = base.start_ts + (wf.train_bars + wf.embargo_bars) as i64 * interval;
    let mut folds = Vec::new();
    let mut combined_equity: Vec<(i64, f64)> = Vec::new();
    let mut all_trades: Vec<Trade> = Vec::new();
    let mut running_equity = base.initial_equity;
    let mut last_test_end = None;
    let mut trials_total = base.trials.max(1);

    while cursor <= base.end_ts {
        if cancel.load(Ordering::Relaxed) {
            return Err("walk-forward 已取消".into());
        }
        if wf
            .max_folds
            .is_some_and(|limit| folds.len() >= limit.max(1))
        {
            break;
        }
        let test_start = cursor;
        let test_end = (test_start + wf.test_bars as i64 * interval - 1).min(base.end_ts);
        if test_end <= test_start {
            break;
        }
        let train_end = test_start - (wf.embargo_bars as i64) * interval;
        let train_start = train_end - wf.train_bars as i64 * interval;
        let mut fold_config = base.clone();
        fold_config.start_ts = test_start;
        fold_config.end_ts = test_end;
        fold_config.initial_equity = running_equity;
        let mut selected = None;
        if let Some(spec) = &wf.select {
            let mut train_config = base.clone();
            train_config.start_ts = train_start;
            train_config.end_ts = train_end;
            train_config.initial_equity = running_equity;
            let entries = crate::backtest::grid::run(dataset, &train_config, spec, cancel, 64)
                .map_err(|error| format!("第 {} 折训练段选参失败: {error}", folds.len() + 1))?;
            trials_total += entries.len();
            if let Some(best) = entries.first() {
                let params = &best.params;
                if let Some(value) = params["margin_pct"].as_f64() {
                    fold_config.margin_pct = value;
                }
                if let Some(value) = params["leverage"].as_f64() {
                    fold_config.leverage = value;
                }
                if let Some(value) = params["stop_pct"].as_f64() {
                    fold_config.global_stop_pct = value;
                }
                if let Some(value) = params["take_profit_pct"].as_f64() {
                    fold_config.take_profit_pct = value;
                }
                if let Some(value) = params["slippage_bps"].as_f64() {
                    fold_config.costs.slippage_bps = value;
                }
                selected = Some(params.clone());
            }
        }
        let result = run_with_cancel(dataset, &fold_config, cancel)
            .map_err(|error| format!("第 {} 折失败: {error}", folds.len() + 1))?;
        for point in &result.equity_curve {
            combined_equity.push(*point);
        }
        all_trades.extend(result.trades.iter().cloned());
        running_equity = result.final_equity;
        last_test_end = Some(test_end);
        folds.push(WalkForwardFold {
            train_start,
            train_end,
            test_start,
            test_end,
            trades: result.trades.len(),
            metrics: result.metrics.clone(),
            selected,
        });
        cursor += step as i64 * interval;
    }
    if folds.is_empty() {
        return Err("没有生成任何 walk-forward 折，检查区间与窗口长度".into());
    }
    let start_ts = folds
        .first()
        .map(|fold| fold.test_start)
        .unwrap_or(base.start_ts);
    let end_ts = last_test_end.unwrap_or(base.end_ts);
    let metrics = metrics::compute(
        &combined_equity,
        &all_trades,
        start_ts,
        end_ts,
        base.initial_equity,
        trials_total.max(base.trials.max(1)),
    );
    let signal_baselines = crate::backtest::engine::build_signal_baselines(
        dataset,
        base,
        &all_trades,
        running_equity,
        start_ts,
        end_ts,
    );
    Ok(WalkForwardResult {
        config: wf.clone(),
        folds,
        result: RunResult {
            data_hash: dataset.hash(),
            model_version: base.model_version.clone(),
            start_ts,
            end_ts,
            initial_equity: base.initial_equity,
            final_equity: running_equity,
            metrics,
            equity_curve: combined_equity,
            trades: all_trades,
            warnings: Vec::new(),
            caliber_notes: crate::backtest::engine::caliber_notes(base),
            random_entry_baseline: None,
            signal_baselines,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_windows() {
        let dataset = Dataset::new(
            Dataset::build_meta("binance", "1h", 0, 1_000, "test"),
            std::collections::BTreeMap::new(),
        );
        let config = RunConfig::default();
        let wf = WalkForwardConfig {
            train_bars: 0,
            test_bars: 0,
            step_bars: None,
            embargo_bars: 0,
            max_folds: None,
            select: None,
        };
        assert!(run(&dataset, &config, &wf, &AtomicBool::new(false)).is_err());
    }
}
