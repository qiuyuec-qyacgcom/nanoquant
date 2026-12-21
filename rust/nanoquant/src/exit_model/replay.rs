//! Offline replay helpers for exit decisions (metrics over recorded decisions).

use serde::{Deserialize, Serialize};

use crate::exit_model::policy::{decide, ExitModelAction};
use crate::exit_model::registry::ExitThresholds;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReplayDecision {
    pub timestamp_ms: i64,
    pub symbol: String,
    pub p_hold: f32,
    pub p_reduce: f32,
    pub p_close: f32,
    pub qty: f64,
    pub utility_hold: f64,
    pub utility_reduce: f64,
    pub utility_close: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub samples: usize,
    pub hold: usize,
    pub reduce: usize,
    pub close: usize,
    pub utility: f64,
    pub utility_close_all: f64,
    pub utility_hold_all: f64,
    pub utility_oracle: f64,
}

pub fn replay(decisions: &[ReplayDecision], thresholds: &ExitThresholds) -> ReplaySummary {
    let mut summary = ReplaySummary {
        samples: decisions.len(),
        ..Default::default()
    };
    for d in decisions {
        let action = decide(d.p_hold, d.p_reduce, d.p_close, thresholds, d.qty).action;
        let selected = match action {
            ExitModelAction::Hold => {
                summary.hold += 1;
                d.utility_hold
            }
            ExitModelAction::Reduce => {
                summary.reduce += 1;
                d.utility_reduce
            }
            ExitModelAction::Close => {
                summary.close += 1;
                d.utility_close
            }
        };
        summary.utility += selected;
        summary.utility_close_all += d.utility_close;
        summary.utility_hold_all += d.utility_hold;
        summary.utility_oracle += d.utility_hold.max(d.utility_reduce).max(d.utility_close);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_counts_and_utility() {
        let d = vec![
            ReplayDecision {
                timestamp_ms: 1,
                symbol: "A".into(),
                p_hold: 0.8,
                p_reduce: 0.1,
                p_close: 0.1,
                qty: 1.0,
                utility_hold: 0.01,
                utility_reduce: 0.0,
                utility_close: -0.001,
            },
            ReplayDecision {
                timestamp_ms: 2,
                symbol: "B".into(),
                p_hold: 0.1,
                p_reduce: 0.1,
                p_close: 0.8,
                qty: 1.0,
                utility_hold: -0.02,
                utility_reduce: 0.0,
                utility_close: -0.001,
            },
        ];
        let s = replay(&d, &ExitThresholds::default());
        assert_eq!((s.hold, s.reduce, s.close), (1, 0, 1));
        assert!((s.utility - 0.009).abs() < 1e-9);
        assert!((s.utility_oracle - 0.01).abs() < 1e-9);
    }
}
