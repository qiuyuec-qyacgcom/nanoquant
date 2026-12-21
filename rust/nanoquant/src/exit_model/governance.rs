//! Exit-model governance wrapper: retrain triggers, exit-specific gate metrics,
//! approval / rollback state. Mirrors doc §8.5, §9.7 and reuses evolve trigger thresholds.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default)]
pub struct EvolutionState {
    pub closed_trades: u64,
    pub last_drawdown_pct: f64,
    pub version_age_days: f64,
    pub feature_drift_alert: bool,
    pub last_ece: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerReason {
    ClosedTrades,
    Drawdown,
    VersionAge,
    FeatureDrift,
    CalibrationDrift,
}

impl TriggerReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClosedTrades => "closed_trades",
            Self::Drawdown => "drawdown",
            Self::VersionAge => "version_age",
            Self::FeatureDrift => "feature_drift",
            Self::CalibrationDrift => "calibration_drift",
        }
    }
}

pub const MIN_CLOSED_TRADES: u64 = 30;
pub const MAX_DRAWDOWN_PCT: f64 = 5.0;
pub const MAX_VERSION_AGE_DAYS: f64 = 7.0;
pub const MAX_ECE: f64 = 0.08;

pub fn evaluate_triggers(state: &EvolutionState) -> Vec<TriggerReason> {
    let mut out = Vec::new();
    if state.closed_trades >= MIN_CLOSED_TRADES {
        out.push(TriggerReason::ClosedTrades);
    }
    if state.last_drawdown_pct >= MAX_DRAWDOWN_PCT {
        out.push(TriggerReason::Drawdown);
    }
    if state.version_age_days >= MAX_VERSION_AGE_DAYS {
        out.push(TriggerReason::VersionAge);
    }
    if state.feature_drift_alert {
        out.push(TriggerReason::FeatureDrift);
    }
    if state.last_ece.is_some_and(|ece| ece > MAX_ECE) {
        out.push(TriggerReason::CalibrationDrift);
    }
    out
}

/// Exit-specific gate metrics (net utility, drawdown, tail loss, calibration).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExitGateMetrics {
    pub net_utility: f64,
    pub max_drawdown: f64,
    /// Positive tail-loss magnitude (mean of worst 5%); lower is better.
    pub tail_loss_cvar95: f64,
    pub ece: f64,
    pub decisions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateStatus {
    Pass,
    Fail(Vec<&'static str>),
}

/// Doc §8.5 / §11.1: candidate must not worsen net utility, drawdown, tail loss
/// or exceed ECE 0.05. Baseline sample size must be meaningful (>= 30 decisions).
pub fn gate_exit_model(baseline: &ExitGateMetrics, candidate: &ExitGateMetrics) -> GateStatus {
    let mut fails = Vec::new();
    if baseline.decisions < 30 {
        fails.push("baseline_sample_lt_30");
    }
    if candidate.decisions < 30 {
        fails.push("candidate_sample_lt_30");
    }
    if candidate.net_utility < baseline.net_utility {
        fails.push("net_utility_below_baseline");
    }
    if candidate.max_drawdown > baseline.max_drawdown {
        fails.push("drawdown_above_baseline");
    }
    if candidate.tail_loss_cvar95 > baseline.tail_loss_cvar95 {
        fails.push("cvar95_worse_than_baseline");
    }
    if candidate.ece > 0.05 {
        fails.push("ece_gt_0.05");
    }
    if fails.is_empty() {
        GateStatus::Pass
    } else {
        GateStatus::Fail(fails)
    }
}

/// Register a verified exit-model artifact in the shared `model_versions` registry.
pub fn register_version(
    conn: &rusqlite::Connection,
    version: &str,
    source_sha256: &str,
    source_path: &str,
    manifest_json: &str,
    metrics_json: &str,
) -> Result<i64, String> {
    let id = crate::signal_model::registry::register_candidate(
        conn,
        "nq-exit",
        version,
        source_sha256,
        source_path,
        "",
        manifest_json,
        "manual",
    )?;
    let metrics: serde_json::Value =
        serde_json::from_str(metrics_json).unwrap_or_else(|_| serde_json::json!({}));
    let _ = crate::signal_model::registry::set_metrics(conn, id, &metrics);
    Ok(id)
}

pub fn activate_version(
    conn: &rusqlite::Connection,
    version_id: i64,
    trigger: &str,
) -> Result<(), String> {
    crate::signal_model::registry::activate(conn, "nq-exit", version_id, trigger).map(|_| ())
}

pub fn rollback_active(
    conn: &rusqlite::Connection,
    reason: &str,
    trigger: &str,
) -> Result<(), String> {
    crate::signal_model::registry::rollback(conn, "nq-exit", reason, trigger).map(|_| ())
}

pub fn list_versions(
    conn: &rusqlite::Connection,
) -> Result<Vec<crate::signal_model::registry::ModelVersion>, String> {
    crate::signal_model::registry::list(conn, Some("nq-exit"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionStatus {
    Candidate,
    Shadow,
    PendingApproval,
    Active,
    RolledBack,
}

#[derive(Debug, Clone)]
pub struct ModelVersion {
    pub version: String,
    pub status: VersionStatus,
    pub previous_version: Option<String>,
    pub auto_activate: bool,
}

impl ModelVersion {
    pub fn new_candidate(version: impl Into<String>, previous: Option<String>) -> Self {
        Self {
            version: version.into(),
            status: VersionStatus::Candidate,
            previous_version: previous,
            auto_activate: false,
        }
    }

    pub fn mark_shadow(&mut self) {
        self.status = VersionStatus::Shadow;
    }

    pub fn submit_for_approval(&mut self) {
        self.status = VersionStatus::PendingApproval;
    }

    /// Activation is always an explicit human action (`auto_activate=false` per doc §9.7).
    pub fn approve(&mut self) -> Result<(), String> {
        if self.auto_activate {
            return Err("exit model activation requires manual approval".into());
        }
        if self.status != VersionStatus::PendingApproval && self.status != VersionStatus::Shadow {
            return Err(format!("invalid transition from {:?}", self.status));
        }
        self.status = VersionStatus::Active;
        Ok(())
    }

    pub fn rollback(&mut self) {
        self.status = VersionStatus::RolledBack;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_and_gate_follow_doc_thresholds() {
        let state = EvolutionState {
            closed_trades: 30,
            last_drawdown_pct: 5.0,
            version_age_days: 7.0,
            feature_drift_alert: true,
            last_ece: Some(0.09),
        };
        assert_eq!(evaluate_triggers(&state).len(), 5);
        let base = ExitGateMetrics {
            net_utility: -0.0006,
            max_drawdown: 2.0,
            tail_loss_cvar95: 0.001,
            ece: 0.04,
            decisions: 100,
        };
        let good = ExitGateMetrics {
            net_utility: -0.0005,
            ..base
        };
        assert_eq!(gate_exit_model(&base, &good), GateStatus::Pass);
        let bad = ExitGateMetrics {
            net_utility: -0.001,
            ece: 0.08,
            ..base
        };
        assert!(matches!(gate_exit_model(&base, &bad), GateStatus::Fail(_)));
    }

    #[test]
    fn activation_requires_manual_approval() {
        let mut m = ModelVersion::new_candidate("1.0.0", None);
        assert!(m.approve().is_err());
        m.mark_shadow();
        m.submit_for_approval();
        assert!(m.approve().is_ok());
        assert_eq!(m.status, VersionStatus::Active);
        m.rollback();
        assert_eq!(m.status, VersionStatus::RolledBack);
    }
}
