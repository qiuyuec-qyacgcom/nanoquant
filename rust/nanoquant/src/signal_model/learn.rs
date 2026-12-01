//! 在线学习：从实盘平仓结果生成小步参数候选。
//!
//! 这里只做纯计算与读取；候选是否上线由回测门禁决定。

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde_json::Value;

/// 至少 30 笔平仓才允许学习，避免小样本噪声。
pub const MIN_SAMPLES: usize = 30;
/// 单个 regime 行的最小样本；不足则只更新阈值。
const MIN_ROW_SAMPLES: usize = 10;
const LEARNING_RATE: f64 = 1.0;
const MAX_STEP: f64 = 0.05;
const MIN_WEIGHT: f64 = 0.02;
const MAX_WEIGHT: f64 = 0.60;
const MIN_DELTA: f64 = 0.005;

#[derive(Debug, Clone)]
pub struct TradeSample {
    pub side: String,
    pub regime: String,
    /// 保证金收益率；正数为盈利。
    pub roi_pct: f64,
    pub signal_score: f64,
    /// 专家票：正=看多，负=看空。
    pub votes: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamProposal {
    pub params: BTreeMap<String, f64>,
    pub changes: Vec<String>,
}

/// 读取最近实盘平仓交易；没有 trades 表或字段时返回空。
pub fn load_samples(conn: &Connection, mode: &str, limit: usize) -> Vec<TradeSample> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT side, roi_pct, pnl_pct, signal_score, features FROM trades \
         WHERE closed_at>0 AND mode=?1 ORDER BY closed_at DESC LIMIT ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![mode, limit as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<f64>>(1)?,
            row.get::<_, Option<f64>>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    rows.flatten()
        .map(|(side, roi, pnl, score, features)| {
            let parsed = features
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or(Value::Null);
            TradeSample {
                side,
                regime: parsed
                    .get("regime")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_string(),
                roi_pct: roi
                    .filter(|value| value.is_finite())
                    .or_else(|| pnl.filter(|value| value.is_finite()))
                    .unwrap_or(0.0),
                signal_score: score.unwrap_or(0.0),
                votes: votes_from_features(&parsed),
            }
        })
        .collect()
}

fn votes_from_features(value: &Value) -> BTreeMap<String, f64> {
    let mut votes = BTreeMap::new();
    let Some(items) = value
        .get("journal_snapshot")
        .and_then(|snapshot| snapshot.get("expert_votes"))
        .and_then(Value::as_array)
    else {
        return votes;
    };
    for item in items {
        let Some(pair) = item.as_array() else {
            continue;
        };
        let (Some(name), Some(score)) = (
            pair.first().and_then(Value::as_str),
            pair.get(1).and_then(Value::as_f64),
        ) else {
            continue;
        };
        if score.is_finite() {
            votes.insert(name.to_string(), score.clamp(-1.0, 1.0));
        }
    }
    votes
}

fn regime_row(regime: &str) -> &'static str {
    match regime {
        "trend_up" | "trend_down" => "trend",
        "range" => "range",
        _ => "default",
    }
}

fn bump(
    params: &mut BTreeMap<String, f64>,
    changes: &mut Vec<String>,
    key: &str,
    delta: f64,
    min: f64,
    max: f64,
) {
    let Some(old) = params.get(key).copied() else {
        return;
    };
    let new = (old + delta).clamp(min, max);
    if (new - old).abs() >= MIN_DELTA {
        changes.push(format!("{key} {old:.3}→{new:.3}"));
    }
    params.insert(key.to_string(), new);
}

/// 从当前参数与最近交易生成候选；无有效变化时返回 None（不生成空版本）。
pub fn learn_params(
    current: &BTreeMap<String, f64>,
    samples: &[TradeSample],
) -> Option<ParamProposal> {
    if samples.len() < MIN_SAMPLES {
        return None;
    }
    let mut params = nq_qxqy::meta::MetaParams::from_map(current).to_map();
    let mut changes = Vec::new();

    for row in nq_qxqy::meta::REGIME_ROWS {
        let row_samples: Vec<&TradeSample> = samples
            .iter()
            .filter(|sample| regime_row(&sample.regime) == row)
            .collect();
        if row_samples.len() < MIN_ROW_SAMPLES {
            continue;
        }
        for expert in nq_qxqy::meta::EXPERT_ORDER {
            let mut contribution = 0.0;
            let mut used = 0usize;
            for sample in &row_samples {
                let Some(vote) = sample.votes.get(expert) else {
                    continue;
                };
                let outcome = (sample.roi_pct / 100.0).clamp(-1.0, 1.0);
                let side_sign = if sample.side == "long" { 1.0 } else { -1.0 };
                contribution += vote * side_sign * outcome;
                used += 1;
            }
            if used == 0 {
                continue;
            }
            let key = format!("weight.{row}.{expert}");
            let Some(old) = params.get(&key).copied() else {
                continue;
            };
            let delta = (LEARNING_RATE * contribution / used as f64).clamp(-MAX_STEP, MAX_STEP);
            let updated = (old * delta.exp()).clamp(MIN_WEIGHT, MAX_WEIGHT);
            if (updated - old).abs() >= MIN_DELTA {
                changes.push(format!("{key} {old:.3}→{updated:.3}"));
            }
            params.insert(key, updated);
        }
        // 行内归一化，保持元组合器权重语义。
        let keys: Vec<String> = nq_qxqy::meta::EXPERT_ORDER
            .iter()
            .map(|expert| format!("weight.{row}.{expert}"))
            .collect();
        let sum: f64 = keys
            .iter()
            .filter_map(|key| params.get(key).copied())
            .sum();
        if sum > 0.0 {
            for key in &keys {
                if let Some(value) = params.get_mut(key) {
                    *value /= sum;
                }
            }
        }
    }

    let wins = samples
        .iter()
        .filter(|sample| sample.roi_pct > 0.0)
        .count();
    let win_rate = wins as f64 / samples.len() as f64;
    let avg_roi = samples.iter().map(|sample| sample.roi_pct).sum::<f64>()
        / samples.len() as f64;
    if win_rate < 0.45 {
        bump(
            &mut params,
            &mut changes,
            "entry_threshold",
            0.02,
            0.35,
            0.60,
        );
    } else if win_rate > 0.55 {
        bump(
            &mut params,
            &mut changes,
            "entry_threshold",
            -0.01,
            0.35,
            0.60,
        );
    }
    if avg_roi < -1.0 {
        bump(
            &mut params,
            &mut changes,
            "stop_atr_multiple",
            -0.05,
            0.8,
            1.6,
        );
    } else if avg_roi > 1.0 {
        bump(
            &mut params,
            &mut changes,
            "stop_atr_multiple",
            0.05,
            0.8,
            1.6,
        );
    }

    if changes.is_empty() {
        return None;
    }
    Some(ParamProposal { params, changes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(side: &str, roi: f64, trend_vote: f64) -> TradeSample {
        let mut votes = BTreeMap::new();
        votes.insert("trend".to_string(), trend_vote);
        TradeSample {
            side: side.to_string(),
            regime: "trend_up".to_string(),
            roi_pct: roi,
            signal_score: 0.5,
            votes,
        }
    }

    #[test]
    fn correct_experts_gain_weight_from_profitable_trades() {
        let samples: Vec<TradeSample> = (0..30).map(|_| sample("long", 2.0, 0.8)).collect();
        let current = nq_qxqy::meta::MetaParams::default().to_map();
        let before = current["weight.trend.trend"];
        let proposal = learn_params(&current, &samples).expect("应有参数变化");
        assert!(proposal.params["weight.trend.trend"] > before);
        assert!(proposal.changes.iter().any(|item| item.contains("weight.trend.trend")));
    }

    #[test]
    fn wrong_experts_lose_weight_on_losing_trades() {
        // 专家一直看多，但交易全部亏损：该专家应被降权。
        let samples: Vec<TradeSample> = (0..30).map(|_| sample("long", -2.0, 0.8)).collect();
        let current = nq_qxqy::meta::MetaParams::default().to_map();
        let before = current["weight.trend.trend"];
        let proposal = learn_params(&current, &samples).expect("应有参数变化");
        assert!(proposal.params["weight.trend.trend"] < before);
    }

    #[test]
    fn insufficient_samples_do_not_generate_candidates() {
        let samples: Vec<TradeSample> = (0..29).map(|_| sample("long", 2.0, 0.8)).collect();
        let current = nq_qxqy::meta::MetaParams::default().to_map();
        assert!(learn_params(&current, &samples).is_none());
    }

    #[test]
    fn neutral_evidence_returns_none_instead_of_empty_version() {
        let mut samples: Vec<TradeSample> = (0..15).map(|_| sample("long", 1.0, 0.0)).collect();
        samples.extend((0..15).map(|_| sample("short", -1.0, 0.0)));
        let current = nq_qxqy::meta::MetaParams::default().to_map();
        assert!(learn_params(&current, &samples).is_none());
    }

    #[test]
    fn weights_stay_normalized_after_learning() {
        let samples: Vec<TradeSample> = (0..30).map(|_| sample("long", 2.0, 0.8)).collect();
        let current = nq_qxqy::meta::MetaParams::default().to_map();
        let proposal = learn_params(&current, &samples).unwrap();
        let sum: f64 = proposal
            .params
            .iter()
            .filter(|(key, _)| key.starts_with("weight.trend."))
            .map(|(_, value)| value)
            .sum();
        assert!((sum - 1.0).abs() < 1e-9);
    }

    #[test]
    fn votes_parse_from_signal_features() {
        let value: Value = serde_json::json!({
            "journal_snapshot": {
                "expert_votes": [["trend", 0.7], ["flow", -0.2]]
            }
        });
        let votes = votes_from_features(&value);
        assert_eq!(votes["trend"], 0.7);
        assert_eq!(votes["flow"], -0.2);
    }
}