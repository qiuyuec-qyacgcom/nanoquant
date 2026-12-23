use std::fs;

use nq_godkiller::compact::{pack, unpack};
use nq_godkiller::strategy::StrategyRegistry;

fn root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("strategies")
}

#[test]
fn compact_roundtrip() {
    let registry = StrategyRegistry::load(root()).unwrap();
    let strategy = registry.get("mainstream_oversold_reversion").unwrap();
    let token = pack(strategy).unwrap();
    assert!(token.starts_with("NQG1."));
    let decoded = unpack(&token).unwrap();
    assert_eq!(decoded.id, strategy.id);
    assert_eq!(decoded.weight, strategy.weight);
    assert_eq!(decoded.long_when, strategy.long_when);
}

#[test]
fn duplicate_code_rejected() {
    let dir = std::env::temp_dir().join(format!("nq-godkiller-dup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut value = serde_json::json!({
        "schema":"nq-godkiller.strategy/v1","id":"one","name":"One","code":"DU","family":"trend",
        "long_when":"close > ema(20)","short_when":"close < ema(20)","compact":"DU:1",
        "source":{"title":"t","url":"https://example.com","kind":"test"}
    });
    fs::write(dir.join("one.json"), value.to_string()).unwrap();
    let mut registry = StrategyRegistry::load(&dir).unwrap();
    value["id"] = serde_json::json!("two");
    let error = registry.add_json(&value.to_string(), false).unwrap_err();
    assert!(format!("{error}").contains("code"));
}

#[test]
fn review_feedback_produces_patch_suggestion() {
    use nq_godkiller::feedback::{Evolver, ModelState, StrategyStat};
    let mut state = ModelState::default();
    state.stats.insert(
        "x".into(),
        StrategyStat {
            ai_opposite: 2,
            review_disagreements: 2,
            ..Default::default()
        },
    );
    let patches = Evolver::default().suggest_patches(&state);
    assert!(patches
        .iter()
        .any(|(id, patch)| id == "x" && patch.weight.is_some()));
}
