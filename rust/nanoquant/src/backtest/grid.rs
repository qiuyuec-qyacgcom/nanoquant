//! 参数/成本扫描：按执行与风控字段组合批量回测，结果按总收益排序。
//!
//! 模型版本固定，网格只扫描本地执行参数（保证金、杠杆、止损、止盈、滑点），
//! 不修改 NQ-QXQY 模型内部参数。组合数上限用于保护服务端。

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backtest::data::Dataset;
use crate::backtest::{run_with_cancel, RunConfig};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GridSpec {
    #[serde(default)]
    pub margin_pct: Vec<f64>,
    #[serde(default)]
    pub leverage: Vec<f64>,
    #[serde(default)]
    pub stop_pct: Vec<f64>,
    #[serde(default)]
    pub take_profit_pct: Vec<f64>,
    #[serde(default)]
    pub slippage_bps: Vec<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GridEntry {
    pub params: Value,
    pub metrics: Value,
}

pub fn run(
    dataset: &Dataset,
    base: &RunConfig,
    spec: &GridSpec,
    cancel: &AtomicBool,
    max_combos: usize,
) -> Result<Vec<GridEntry>, String> {
    let margin = non_empty(&spec.margin_pct, base.margin_pct);
    let leverage = non_empty(&spec.leverage, base.leverage);
    let stop = non_empty(&spec.stop_pct, base.global_stop_pct);
    let take_profit = non_empty(&spec.take_profit_pct, base.take_profit_pct);
    let slippage = non_empty(&spec.slippage_bps, base.costs.slippage_bps);
    let mut combos: Vec<Value> = Vec::new();
    for m in &margin {
        for l in &leverage {
            for s in &stop {
                for tp in &take_profit {
                    for slip in &slippage {
                        if combos.len() >= max_combos.max(1) {
                            break;
                        }
                        combos.push(json!({
                            "margin_pct": m,
                            "leverage": l,
                            "stop_pct": s,
                            "take_profit_pct": tp,
                            "slippage_bps": slip,
                        }));
                    }
                }
            }
        }
    }
    let mut entries = Vec::with_capacity(combos.len());
    for params in combos {
        if cancel.load(Ordering::Relaxed) {
            return Err("参数扫描已取消".into());
        }
        let mut config = base.clone();
        config.margin_pct = params["margin_pct"].as_f64().unwrap_or(base.margin_pct);
        config.leverage = params["leverage"].as_f64().unwrap_or(base.leverage);
        config.global_stop_pct = params["stop_pct"].as_f64().unwrap_or(base.global_stop_pct);
        config.take_profit_pct = params["take_profit_pct"]
            .as_f64()
            .unwrap_or(base.take_profit_pct);
        config.costs.slippage_bps = params["slippage_bps"]
            .as_f64()
            .unwrap_or(base.costs.slippage_bps);
        let result = run_with_cancel(dataset, &config, cancel)
            .map_err(|error| format!("参数组合 {params} 失败: {error}"))?;
        entries.push(GridEntry {
            params,
            metrics: result.metrics,
        });
    }
    entries.sort_by(|left, right| {
        let left = left.metrics["total_return_pct"]
            .as_f64()
            .unwrap_or(f64::MIN);
        let right = right.metrics["total_return_pct"]
            .as_f64()
            .unwrap_or(f64::MIN);
        right.total_cmp(&left)
    });
    Ok(entries)
}

fn non_empty(values: &[f64], fallback: f64) -> Vec<f64> {
    let mut output: Vec<f64> = values
        .iter()
        .copied()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .collect();
    if output.is_empty() {
        output.push(fallback);
    }
    output
}
