//! Runtime model runner: verifies artifacts, builds features from market snapshots,
//! runs the in-process UnifiedExit model and returns calibrated head outputs.

use super::features::{self, Bar, ContextValues, Normalizer};
use super::health::ExitHealth;
use super::monitor::ModelOutput;
use super::policy::ExitModelAction;
use super::registry::{ExitRegistry, ExitThresholds, UtilityCalibration, VerifiedExitModel};
use crate::providers::{CandleSnapshot, MarketSnapshot};
use nq_exit::{UnifiedExit, UtilityExit};

pub enum LoadedExitModel {
    Unified(UnifiedExit),
    Utility(UtilityExit),
}

pub fn default_model_root() -> String {
    if let Ok(value) = std::env::var("NANOQUANT_EXIT_MODEL_DIR") {
        if !value.trim().is_empty() {
            return value;
        }
    }
    for candidate in ["data/models/nq-exit", "../../data/models/nq-exit"] {
        if std::path::Path::new(candidate).is_dir() {
            return candidate.to_string();
        }
    }
    "data/models/nq-exit".to_string()
}

pub struct ExitModelRuntime {
    pub verified: VerifiedExitModel,
    pub model: LoadedExitModel,
    pub seq_normalizer: Normalizer,
    pub ctx_normalizer: Normalizer,
    pub thresholds: ExitThresholds,
    pub calibration: Option<UtilityCalibration>,
    pub health: ExitHealth,
}

impl ExitModelRuntime {
    pub fn load(root: &str, version: &str) -> Result<Self, String> {
        let registry = ExitRegistry::new(root);
        let verified = registry.verify(version)?;
        let model = if verified.manifest.model_type.eq_ignore_ascii_case("utility") {
            LoadedExitModel::Utility(UtilityExit::from_json_str(&verified.weights_text)?)
        } else {
            LoadedExitModel::Unified(UnifiedExit::from_json_str(&verified.weights_text)?)
        };
        let normalizer_path = verified.dir.join("normalizer.json");
        let text = std::fs::read_to_string(&normalizer_path)
            .map_err(|e| format!("读取 normalizer 失败 {}: {e}", normalizer_path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let seq_normalizer = Normalizer::from_json_str(&value["seq"].to_string())?;
        let ctx_normalizer = Normalizer::from_json_str(&value["ctx"].to_string())?;
        let thresholds = verified.manifest.thresholds.clone();
        let calibration = verified.manifest.calibration.clone();
        Ok(Self {
            verified,
            model,
            seq_normalizer,
            ctx_normalizer,
            thresholds,
            calibration,
            health: ExitHealth {
                model_loaded: true,
                schema_ok: true,
                ..Default::default()
            },
        })
    }

    pub fn schema_hash(&self) -> &str {
        &self.verified.manifest.feature_schema_hash
    }

    pub fn version(&self) -> &str {
        &self.verified.manifest.version
    }

    pub fn infer(&self, seq_raw: &[f32], ctx_raw: &[f32]) -> Result<ModelOutput, String> {
        if seq_raw.len() != features::SEQ_LEN * features::FEATURE_CHANNELS || ctx_raw.len() != 36 {
            return Err("exit model input shape mismatch".into());
        }
        let mut seq = seq_raw.to_vec();
        self.seq_normalizer.normalize_in_place(&mut seq);
        let mut ctx = ctx_raw.to_vec();
        self.ctx_normalizer.normalize_in_place(&mut ctx);
        let out = match &self.model {
            LoadedExitModel::Unified(model) => model.forward(&seq, &ctx)?,
            LoadedExitModel::Utility(model) => {
                let utilities = model.forward(&seq, &ctx)?;
                let mut order = [0usize, 1, 2];
                order.sort_by(|a, b| {
                    utilities[*b]
                        .partial_cmp(&utilities[*a])
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let argmax = order[0];
                let margin = utilities[order[0]] - utilities[order[1]];
                let confidence = match &self.calibration {
                    Some(cal) => {
                        let z = (margin - cal.margin_mean) / cal.margin_std.max(1e-6);
                        1.0 / (1.0 + (-(cal.a * z + cal.b)).exp())
                    }
                    None => 0.6,
                }
                .clamp(0.05, 0.99);
                let action = match argmax {
                    0 => ExitModelAction::Close,
                    1 => ExitModelAction::Reduce,
                    _ => ExitModelAction::Hold,
                };
                let mut p = [(1.0 - confidence) / 2.0; 3];
                p[argmax] = confidence;
                // utilities order is [close, reduce, hold]
                return Ok(ModelOutput {
                    p_hold: p[2],
                    p_reduce: p[1],
                    p_close: p[0],
                    consensus: 0.0,
                    dispersion: 0.0,
                    tail_risk: (-utilities[0] / 15.0).clamp(0.0, 0.2),
                    adverse_hazard_30: 0.0,
                    adverse_hazard_60: 0.0,
                    preferred_action: Some(action),
                    confidence,
                });
            }
        };
        let cum50 = cumulative_adverse(&out.hazard, 30);
        let cum60 = cumulative_adverse(&out.hazard, 60);
        Ok(ModelOutput {
            p_hold: out.p_hold,
            p_reduce: out.p_reduce,
            p_close: out.p_close,
            consensus: out.consensus,
            dispersion: out.dispersion,
            tail_risk: (-out.quant[0]).clamp(0.0, 0.2),
            adverse_hazard_30: cum50,
            adverse_hazard_60: cum60,
            preferred_action: None,
            confidence: out.p_hold.max(out.p_reduce).max(out.p_close),
        })
    }
}

pub fn cumulative_adverse(hazard: &[f32], bars: usize) -> f32 {
    let mut surv = 1.0f32;
    let mut cum = 0.0f32;
    for k in 0..bars.min(hazard.len() / 2) {
        let p_adv = (1.0 / (1.0 + (-hazard[k * 2]).exp())).clamp(0.0, 1.0);
        let p_fav = (1.0 / (1.0 + (-hazard[k * 2 + 1]).exp())).clamp(0.0, 1.0);
        cum += surv * p_adv;
        surv *= (1.0 - p_adv) * (1.0 - p_fav);
    }
    cum.clamp(0.0, 1.0)
}

pub fn bars_from_candles(candles: &[CandleSnapshot]) -> Vec<Bar> {
    candles
        .iter()
        .map(|c| Bar {
            ts_ms: c.close_time,
            open: c.open,
            high: c.high,
            low: c.low,
            close: c.close,
            volume: c.volume,
            quote_volume: c.volume * c.close,
            trade_count: 0.0,
            taker_buy_volume: c.volume * 0.5,
        })
        .collect()
}

pub fn btc_map_from_snapshot(
    markets: &[MarketSnapshot],
) -> std::collections::HashMap<i64, (f64, f64)> {
    markets
        .iter()
        .find(|m| m.symbol == "BTCUSDT")
        .or_else(|| markets.iter().find(|m| m.symbol.starts_with("BTC")))
        .map(|m| features::btc_returns(&bars_from_candles(&m.candles)))
        .unwrap_or_default()
}

/// Build raw feature sequence + context from runtime position/market state.
pub fn position_features(
    snapshot: &MarketSnapshot,
    position: &crate::manage::ManagedPosition,
    qty: f64,
    btc: &std::collections::HashMap<i64, (f64, f64)>,
    open_positions: usize,
) -> Result<(Vec<f32>, [f32; 36]), String> {
    position_features_with_enrich(snapshot, position, qty, btc, open_positions, None)
}

pub fn position_features_with_enrich(
    snapshot: &MarketSnapshot,
    position: &crate::manage::ManagedPosition,
    qty: f64,
    btc: &std::collections::HashMap<i64, (f64, f64)>,
    open_positions: usize,
    enrich_override: Option<&std::collections::HashMap<i64, [f32; 5]>>,
) -> Result<(Vec<f32>, [f32; 36]), String> {
    let bars = bars_from_candles(&snapshot.candles);
    let seq = if let Some(enrich_map) = enrich_override {
        features::raw_sequence_with_enrich(&bars, Some(btc), Some(enrich_map))?
    } else {
        let oi1 = snapshot.open_interest_change_pct as f32;
        let basis = crate::market_context::symbol_snapshot(&snapshot.symbol, crate::now_millis())
            .basis_pct
            .unwrap_or(0.0) as f32;
        let book = crate::book_stream::imbalance(&snapshot.symbol).unwrap_or(0.0) as f32;
        let enrich_map: std::collections::HashMap<i64, [f32; 5]> = bars
            .iter()
            .map(|b| (b.ts_ms, [oi1 / 12.0, oi1, basis, book, book]))
            .collect();
        features::raw_sequence_with_enrich(&bars, Some(btc), Some(&enrich_map))?
    };
    let side_sign = if position.side == "long" {
        1.0f64
    } else {
        -1.0f64
    };
    let entry = position.entry_price.max(1e-9);
    let mark = position.mark_price.max(1e-9);
    let pnl_pct = side_sign * (mark / entry - 1.0) * 100.0;
    let risk_pct = if position.initial_sl > 0.0 {
        (entry - position.initial_sl).abs() / entry
    } else {
        0.01
    };
    let r_multiple = side_sign * (mark / entry - 1.0) / risk_pct.max(1e-4);
    let peak_r = side_sign * (position.peak_price / entry - 1.0) / risk_pct.max(1e-4);
    let giveback_r = (peak_r - r_multiple).max(0.0);
    let ts = snapshot
        .candles
        .last()
        .map(|c| c.close_time)
        .unwrap_or(snapshot.timestamp);
    let hour = ((ts / 3_600_000) % 24) as f64;
    let weekday = ((ts / 86_400_000 + 4) % 7) as f64;
    let values = ContextValues {
        entry_price: entry as f32,
        mark_price: mark as f32,
        qty: qty as f32,
        leverage: position.leverage.max(1.0) as f32,
        unrealized_pnl_pct: pnl_pct as f32,
        r_multiple: r_multiple as f32,
        mfe_r: peak_r.max(0.0) as f32,
        mae_r: 0.0,
        giveback_r: giveback_r as f32,
        holding_minutes: position.held_minutes as f32,
        entry_atr_pct: (risk_pct * 100.0) as f32,
        entry_risk_price: position.initial_sl as f32,
        reduced_fraction: if position.partial_taken { 0.5 } else { 0.0 },
        open_positions: open_positions as f32,
        btc_regime: 0.0,
        vol_percentile: 0.0,
        funding_percentile: 0.0,
        oi_percentile: 0.0,
        breadth: 0.0,
        hour_utc: hour,
        weekday,
        ..Default::default()
    };
    let ctx = features::position_context(&position.side, &values);
    Ok((seq, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_exported_smoke_model_and_infers() {
        let root = "../../data/models/nq-exit";
        if !std::path::Path::new(root).join("1.0.0").is_dir() {
            return;
        }
        let runtime = ExitModelRuntime::load(root, "1.0.0").unwrap();
        assert_eq!(runtime.version(), "1.0.0");
        assert!(runtime.schema_hash().len() == 64);
        let seq = vec![0.0f32; features::SEQ_LEN * features::FEATURE_CHANNELS];
        let ctx = [0.0f32; 36];
        let out = runtime.infer(&seq, &ctx).unwrap();
        assert!(out.p_hold.is_finite() && out.p_reduce.is_finite() && out.p_close.is_finite());
        assert!(out.adverse_hazard_60 >= out.adverse_hazard_30);
    }

    #[test]
    fn cumulative_adverse_is_monotonic_and_bounded() {
        let hazard = vec![-100.0f32; 120];
        assert_eq!(cumulative_adverse(&hazard, 60), 0.0);
        let hot = vec![10.0f32; 120];
        let c = cumulative_adverse(&hot, 60);
        assert!(c > 0.9 && c <= 1.0);
    }
}
