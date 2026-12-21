//! In-process exit monitor: per-position lifecycle, warm-up, throttling and inflight lock.

use std::collections::HashMap;

use crate::exit_model::policy::{constrained_reduce_qty, decide, ExitModelAction, PolicyDecision};
use crate::exit_model::registry::ExitThresholds;

#[derive(Debug, Clone)]
pub struct MonitoredPosition {
    pub position_id: i64,
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub entry_price: f64,
    pub mark_price: f64,
    pub opened_at_ms: i64,
    pub warmup_bars: usize,
    pub reduced_fraction: f64,
    pub inflight: bool,
    pub last_eval_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ModelOutput {
    pub p_hold: f32,
    pub p_reduce: f32,
    pub p_close: f32,
    pub consensus: f32,
    pub dispersion: f32,
    pub tail_risk: f32,
    pub adverse_hazard_30: f32,
    pub adverse_hazard_60: f32,
    /// Direct utility-model decision (bypasses threshold logic; calibrated confidence in p_*).
    pub preferred_action: Option<ExitModelAction>,
    pub confidence: f32,
}

pub trait ExitModelRunner {
    fn infer(&self, symbol: &str, position_id: i64) -> Result<ModelOutput, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorDecisionKind {
    Hold,
    Reduce,
    Close,
    BlockedInflight,
    NotWarm,
    Throttled,
    ModelError,
}

#[derive(Debug, Clone)]
pub struct MonitorDecision {
    pub kind: MonitorDecisionKind,
    pub action: ExitModelAction,
    pub qty: f64,
    pub reduce_fraction: f64,
    pub output: Option<ModelOutput>,
}

#[derive(Debug, Default)]
pub struct ExitMonitor {
    positions: HashMap<i64, MonitoredPosition>,
}

impl ExitMonitor {
    pub fn register(&mut self, position: MonitoredPosition) {
        self.positions.insert(position.position_id, position);
    }

    pub fn unregister(&mut self, position_id: i64) {
        self.positions.remove(&position_id);
    }

    pub fn update_position(&mut self, position_id: i64, qty: f64, mark_price: f64) -> bool {
        if qty <= 0.0 {
            self.unregister(position_id);
            return false;
        }
        if let Some(pos) = self.positions.get_mut(&position_id) {
            pos.qty = qty;
            pos.mark_price = mark_price;
            true
        } else {
            false
        }
    }

    pub fn get(&self, position_id: i64) -> Option<&MonitoredPosition> {
        self.positions.get(&position_id)
    }

    pub fn is_warm(&self, position_id: i64, available_bars: usize, required_warmup: usize) -> bool {
        self.positions
            .get(&position_id)
            .is_some_and(|p| p.warmup_bars >= required_warmup && available_bars >= required_warmup)
    }

    pub fn len(&self) -> usize {
        self.positions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    pub fn begin_eval(&mut self, position_id: i64, now_ms: i64, min_interval_ms: i64) -> bool {
        let Some(pos) = self.positions.get_mut(&position_id) else {
            return false;
        };
        if pos.inflight || now_ms.saturating_sub(pos.last_eval_ms) < min_interval_ms {
            return false;
        }
        pos.inflight = true;
        pos.last_eval_ms = now_ms;
        true
    }

    pub fn finish_eval(&mut self, position_id: i64) {
        if let Some(pos) = self.positions.get_mut(&position_id) {
            pos.inflight = false;
        }
    }

    /// Evaluate one position with inflight lock, warm-up and throttle checks.
    pub fn evaluate(
        &mut self,
        position_id: i64,
        now_ms: i64,
        available_bars: usize,
        required_warmup: usize,
        min_interval_ms: i64,
        thresholds: &ExitThresholds,
        runner: &dyn ExitModelRunner,
    ) -> MonitorDecision {
        let Some(pos) = self.positions.get(&position_id).cloned() else {
            return MonitorDecision {
                kind: MonitorDecisionKind::NotWarm,
                action: ExitModelAction::Hold,
                qty: 0.0,
                reduce_fraction: 0.0,
                output: None,
            };
        };
        if !self.is_warm(position_id, available_bars, required_warmup) {
            return MonitorDecision {
                kind: MonitorDecisionKind::NotWarm,
                action: ExitModelAction::Hold,
                qty: 0.0,
                reduce_fraction: 0.0,
                output: None,
            };
        }
        if pos.inflight {
            return MonitorDecision {
                kind: MonitorDecisionKind::BlockedInflight,
                action: ExitModelAction::Hold,
                qty: 0.0,
                reduce_fraction: 0.0,
                output: None,
            };
        }
        if now_ms.saturating_sub(pos.last_eval_ms) < min_interval_ms {
            return MonitorDecision {
                kind: MonitorDecisionKind::Throttled,
                action: ExitModelAction::Hold,
                qty: 0.0,
                reduce_fraction: 0.0,
                output: None,
            };
        }
        self.begin_eval(position_id, now_ms, min_interval_ms);
        let result = runner.infer(&pos.symbol, position_id);
        self.finish_eval(position_id);
        match result {
            Err(_) => MonitorDecision {
                kind: MonitorDecisionKind::ModelError,
                action: ExitModelAction::Hold,
                qty: 0.0,
                reduce_fraction: 0.0,
                output: None,
            },
            Ok(out) => {
                let d = decide_from_output(&out, thresholds, pos.qty);
                let kind = match d.action {
                    ExitModelAction::Hold => MonitorDecisionKind::Hold,
                    ExitModelAction::Reduce => MonitorDecisionKind::Reduce,
                    ExitModelAction::Close => MonitorDecisionKind::Close,
                };
                MonitorDecision {
                    kind,
                    action: d.action,
                    qty: d.qty,
                    reduce_fraction: d.reduce_fraction,
                    output: Some(out),
                }
            }
        }
    }
}

/// Protective self-check bias: high dispersion/tail risk shifts mass away from HOLD.
pub fn decide_from_output(
    out: &ModelOutput,
    thresholds: &ExitThresholds,
    qty: f64,
) -> PolicyDecision {
    if let Some(action) = out.preferred_action {
        let frac = thresholds.reduce_fraction as f64;
        return match action {
            ExitModelAction::Hold => PolicyDecision {
                action,
                reduce_fraction: 0.0,
                qty: 0.0,
            },
            ExitModelAction::Reduce => PolicyDecision {
                action,
                reduce_fraction: frac,
                qty: if qty.is_finite() && qty > 0.0 {
                    qty * frac
                } else {
                    qty
                },
            },
            ExitModelAction::Close => PolicyDecision {
                action,
                reduce_fraction: 1.0,
                qty,
            },
        };
    }
    let protect = (out.dispersion.clamp(0.0, 1.0) * 0.25 + out.tail_risk.clamp(0.0, 1.0) * 0.15)
        .clamp(0.0, 0.4);
    let p_hold = (out.p_hold - protect).max(0.0);
    let p_reduce = out.p_reduce + 0.5 * protect;
    let p_close = out.p_close + 0.5 * protect;
    let normalized = (p_hold + p_reduce + p_close).max(1e-6);
    decide(
        p_hold / normalized,
        p_reduce / normalized,
        p_close / normalized,
        thresholds,
        qty,
    )
}

pub fn reduce_or_full_close(qty: f64, fraction: f64, qty_step: f64, min_qty: f64) -> (f64, bool) {
    match constrained_reduce_qty(qty, fraction, qty_step, min_qty) {
        Some(part) => (part, false),
        None => (qty, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRunner(Result<ModelOutput, String>);
    impl ExitModelRunner for FakeRunner {
        fn infer(&self, _symbol: &str, _position_id: i64) -> Result<ModelOutput, String> {
            self.0.clone()
        }
    }

    fn pos() -> MonitoredPosition {
        MonitoredPosition {
            position_id: 1,
            symbol: "BTCUSDT".into(),
            side: "long".into(),
            qty: 4.0,
            entry_price: 100.0,
            mark_price: 101.0,
            opened_at_ms: 0,
            warmup_bars: 180,
            reduced_fraction: 0.0,
            inflight: false,
            last_eval_ms: 1000,
        }
    }

    #[test]
    fn model_error_keeps_position_hold() {
        let mut m = ExitMonitor::default();
        m.register(pos());
        let runner = FakeRunner(Err("timeout".into()));
        let d = m.evaluate(
            1,
            5_000_000,
            180,
            180,
            1000,
            &ExitThresholds::default(),
            &runner,
        );
        assert_eq!(d.kind, MonitorDecisionKind::ModelError);
        assert_eq!(d.action, ExitModelAction::Hold);
        // not warm -> no evaluation, position kept
        let d = m.evaluate(
            1,
            6_000_000,
            10,
            180,
            1000,
            &ExitThresholds::default(),
            &runner,
        );
        assert_eq!(d.kind, MonitorDecisionKind::NotWarm);
    }

    #[test]
    fn monitor_lifecycle_and_inflight_lock() {
        let mut m = ExitMonitor::default();
        m.register(pos());
        let thresholds = ExitThresholds::default();
        let out = ModelOutput {
            p_hold: 0.1,
            p_reduce: 0.7,
            p_close: 0.2,
            consensus: 0.0,
            dispersion: 0.0,
            tail_risk: 0.0,
            adverse_hazard_30: 0.0,
            adverse_hazard_60: 0.0,
            preferred_action: None,
            confidence: 0.0,
        };
        let runner = FakeRunner(Ok(out));
        assert_eq!(
            m.evaluate(1, 1000, 180, 180, 1000, &thresholds, &runner)
                .kind,
            MonitorDecisionKind::Throttled
        );
        let d = m.evaluate(1, 2_000_000, 180, 180, 1000, &thresholds, &runner);
        assert_eq!(d.kind, MonitorDecisionKind::Reduce);
        assert_eq!(d.qty, 2.0);
        assert_eq!(
            m.evaluate(1, 2_000_001, 180, 180, 1000, &thresholds, &runner)
                .kind,
            MonitorDecisionKind::Throttled
        );
        let _ = m.get(1);
        assert!(m.update_position(1, 2.0, 102.0));
        assert!(!m.update_position(1, 0.0, 102.0));
        assert!(m.is_empty());
        assert_eq!(reduce_or_full_close(0.15, 0.5, 0.1, 0.1), (0.15, true));
    }
}
