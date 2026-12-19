//! Risk-sensitive action policy for NQ-Exit calibrated probabilities.

use crate::unified::ExitOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyAction {
    Hold,
    Reduce,
    Close,
}

#[derive(Debug, Clone, Copy)]
pub struct ExitPolicy {
    pub hold_threshold: f32,
    pub reduce_threshold: f32,
    pub reduce_fraction: f32,
}

impl Default for ExitPolicy {
    fn default() -> Self {
        Self { hold_threshold: 0.5, reduce_threshold: 0.5, reduce_fraction: 0.5 }
    }
}

impl ExitPolicy {
    pub fn decide(&self, out: &ExitOutput) -> (PolicyAction, f32) {
        if out.p_hold >= self.hold_threshold {
            (PolicyAction::Hold, 0.0)
        } else if out.p_reduce >= self.reduce_threshold {
            (PolicyAction::Reduce, self.reduce_fraction)
        } else {
            (PolicyAction::Close, 1.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(hold: f32, reduce: f32, close: f32) -> ExitOutput {
        ExitOutput {
            p_hold: hold,
            p_reduce: reduce,
            p_close: close,
            logits: [0.0; 3],
            quant: [0.0; 12],
            mae: [0.0; 3],
            hazard: vec![],
            consensus: 0.0,
            dispersion: 0.0,
            gate: [0.0; 8],
        }
    }

    #[test]
    fn policy_thresholds_select_actions() {
        let p = ExitPolicy::default();
        assert_eq!(p.decide(&out(0.6, 0.2, 0.2)).0, PolicyAction::Hold);
        assert_eq!(p.decide(&out(0.2, 0.6, 0.2)), (PolicyAction::Reduce, 0.5));
        assert_eq!(p.decide(&out(0.2, 0.2, 0.6)), (PolicyAction::Close, 1.0));
    }
}
