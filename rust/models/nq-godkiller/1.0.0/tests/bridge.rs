use std::time::Duration;

use nq_godkiller::review::{AiReviewer, FileReviewBridge, ReviewPacket};
use nq_godkiller::types::Direction;

#[test]
fn file_bridge_waits_for_project_ai_response() {
    let path =
        std::env::temp_dir().join(format!("nq-godkiller-review-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, "{\"signal_id\":\"gk-test\",\"response\":{\"summary\":\"同向\",\"direction\":\"long\",\"worth_trading\":true,\"confidence\":0.8,\"reason\":\"ok\"}}\n").unwrap();
    let bridge = FileReviewBridge {
        path: path.clone(),
        timeout: Duration::from_secs(1),
        poll: Duration::from_millis(10),
    };
    let packet = ReviewPacket {
        signal_id: "gk-test".into(),
        symbol: "BTCUSDT".into(),
        as_of: 1,
        strategy_direction: Direction::Long,
        strategy_score: 0.8,
        strategy_confidence: 0.8,
        regime: "trend_up".into(),
        market: serde_json::json!({}),
        market_context: serde_json::json!({}),
        news: serde_json::json!({}),
        votes: vec![],
        analyses: vec![],
        analysis_coverage: 0.0,
        voted_strategies: 0,
        total_strategies: 0,
        inference_scale: 1.0,
        analysis_status_counts: std::collections::BTreeMap::new(),
        neural_direction: None,
        neural_confidence: 0.0,
        neural_probs: vec![],
        neural_override: false,
        calibration: None,
    };
    let response = bridge.review(&packet).unwrap();
    assert_eq!(response.direction, Some(Direction::Long));
    assert!(response.worth_trading);
    let _ = std::fs::remove_file(path);
}
