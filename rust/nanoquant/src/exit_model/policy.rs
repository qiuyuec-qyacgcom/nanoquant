//! Exit policy: thresholds -> HOLD / REDUCE / CLOSE and reduce-quantity constraints.

use serde::{Deserialize, Serialize};

use crate::exit_model::registry::ExitThresholds;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExitModelAction {
    Hold,
    Reduce,
    Close,
}

impl ExitModelAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Reduce => "reduce",
            Self::Close => "close",
        }
    }

    pub fn exit_reason(self) -> Option<&'static str> {
        match self {
            Self::Hold => None,
            Self::Reduce => Some("model_reduce"),
            Self::Close => Some("model_exit"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyDecision {
    pub action: ExitModelAction,
    pub reduce_fraction: f64,
    pub qty: f64,
}

/// Pick action from calibrated probabilities. Protective fallback is handled earlier by
/// the model probes (dispersion/hazard); explicit thresholds come from the manifest.
pub fn decide(
    p_hold: f32,
    p_reduce: f32,
    p_close: f32,
    thresholds: &ExitThresholds,
    position_qty: f64,
) -> PolicyDecision {
    let _ = p_close;
    if p_hold >= thresholds.hold {
        PolicyDecision {
            action: ExitModelAction::Hold,
            reduce_fraction: 0.0,
            qty: 0.0,
        }
    } else if p_reduce >= thresholds.reduce {
        let frac = thresholds.reduce_fraction as f64;
        let qty = position_qty * frac;
        PolicyDecision {
            action: ExitModelAction::Reduce,
            reduce_fraction: frac,
            qty: if qty.is_finite() && qty > 0.0 {
                qty
            } else {
                position_qty
            },
        }
    } else {
        PolicyDecision {
            action: ExitModelAction::Close,
            reduce_fraction: 1.0,
            qty: position_qty,
        }
    }
}

/// Floor reduce quantity to exchange qty step. Returns `None` when the result is below
/// min qty/step, signaling the executor to close the full position instead.
pub fn constrained_reduce_qty(qty: f64, fraction: f64, qty_step: f64, min_qty: f64) -> Option<f64> {
    if !qty.is_finite() || qty <= 0.0 {
        return None;
    }
    let raw = qty * fraction.clamp(0.0, 1.0);
    let step = if qty_step.is_finite() && qty_step > 0.0 {
        qty_step
    } else {
        0.0
    };
    let floored = if step > 0.0 {
        (raw / step + 1e-9).floor() * step
    } else {
        raw
    };
    let min = if min_qty.is_finite() && min_qty > 0.0 {
        min_qty
    } else {
        0.0
    };
    if floored < min || floored <= 0.0 || floored >= qty - 1e-12 {
        None
    } else {
        Some(floored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_thresholds_and_reduce_constraints() {
        let t = ExitThresholds {
            hold: 0.5,
            reduce: 0.5,
            reduce_fraction: 0.5,
        };
        assert_eq!(
            decide(0.7, 0.1, 0.2, &t, 10.0).action,
            ExitModelAction::Hold
        );
        let r = decide(0.2, 0.6, 0.2, &t, 10.0);
        assert_eq!(r.action, ExitModelAction::Reduce);
        assert_eq!(r.qty, 5.0);
        assert_eq!(
            decide(0.1, 0.1, 0.8, &t, 10.0).action,
            ExitModelAction::Close
        );
        assert_eq!(constrained_reduce_qty(10.0, 0.5, 1.0, 1.0), Some(5.0));
        assert_eq!(constrained_reduce_qty(0.1, 0.5, 0.1, 0.1), None);
        assert_eq!(ExitModelAction::Close.exit_reason(), Some("model_exit"));
        assert_eq!(ExitModelAction::Reduce.exit_reason(), Some("model_reduce"));
    }
}
