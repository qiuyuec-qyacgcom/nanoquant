//! NQ-Exit 1.0.0 Phase 0 contracts.
//!
//! Frozen feature/label schema for the position exit model described in
//! `docs/EXIT_MODEL_DESIGN.md`. Runtime integration starts in Phase 1.

use serde::{Deserialize, Serialize};

pub mod dlinear;
pub mod gbdt;
pub mod hazard_net;
pub mod heads;
pub mod logreg;
pub mod mixer;
pub mod moe;
pub mod nbeats;
pub mod nhits;
pub mod nn;
pub mod p2_heads;
pub mod policy;
pub mod tcn;
pub mod tcn_model;
pub mod unified;
pub mod utility;
pub mod weights;

pub use dlinear::DLinearExit;
pub use gbdt::GbdtModel;
pub use hazard_net::{HazardNet, HazardOutput};
pub use logreg::LogRegExit;
pub use mixer::MixerExit;
pub use moe::RegimeMoe;
pub use nbeats::NBeatsExit;
pub use nhits::NHitsExit;
pub use tcn::{tcn_trunk, TCN_EMB_DIM, SEQ_LEN, CHANNELS};
pub use tcn_model::TcnExit;
pub use unified::{ExitOutput, UnifiedExit};
pub use utility::UtilityExit;
pub use weights::Weights;
pub use policy::{ExitPolicy, PolicyAction};

pub const FEATURE_SCHEMA_JSON: &str = include_str!("../feature_schema.json");
pub const LABEL_SPEC_JSON: &str = include_str!("../label_spec.json");
pub const FEATURE_SCHEMA_HASH: &str = "79a0df25d958e1aeeff332b07884f2f0cadddfde3dfb49679d1235f94ed79511";
pub const LABEL_SPEC_HASH: &str = "31cbbcb8fff1aab4b50c065838f68585c79e16f8f1e8591956e5d0099c58c5b0";
pub const MODEL_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FeatureSchema {
    pub schema_version: String,
    pub seq_len: usize,
    pub interval: String,
    pub channels: Vec<String>,
    pub position_context: Vec<String>,
    pub missing_policy: String,
    pub normalization: String,
    pub feature_schema_hash: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LabelSpec {
    pub label_spec_version: String,
    pub horizons_minutes: Vec<u32>,
    pub actions: Vec<String>,
    pub weights: Vec<f64>,
    pub reduce_fraction: f64,
    pub label_spec_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExitAction { Hold, Reduce, Close }

impl ExitAction {
    pub fn for_weight(w: f64) -> Self {
        if !w.is_finite() || w <= 0.0 { Self::Hold }
        else if w < 0.75 { Self::Reduce }
        else { Self::Close }
    }
}

pub fn feature_schema() -> Result<FeatureSchema, serde_json::Error> {
    serde_json::from_str(FEATURE_SCHEMA_JSON)
}

pub fn label_spec() -> Result<LabelSpec, serde_json::Error> {
    serde_json::from_str(LABEL_SPEC_JSON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase0_schema_and_label_are_frozen() {
        let schema = feature_schema().unwrap();
        let label = label_spec().unwrap();
        assert_eq!(schema.schema_version, "nq-exit-feature-v1");
        assert_eq!(schema.feature_schema_hash, FEATURE_SCHEMA_HASH);
        assert_eq!(schema.seq_len, 120);
        assert_eq!(schema.channels.len(), 36);
        assert_eq!(schema.position_context.len(), 36);
        assert_eq!(label.label_spec_hash, LABEL_SPEC_HASH);
        assert_eq!(label.horizons_minutes, vec![5, 15, 30, 60]);
    }

    #[test]
    fn action_mapping_is_fixed() {
        assert_eq!(ExitAction::for_weight(0.0), ExitAction::Hold);
        assert_eq!(ExitAction::for_weight(0.5), ExitAction::Reduce);
        assert_eq!(ExitAction::for_weight(1.0), ExitAction::Close);
    }
}
