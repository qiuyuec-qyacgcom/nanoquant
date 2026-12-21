use nq_godkiller::review::{AiReviewResponse, ReviewGate, ReviewPacket};
use nq_godkiller::types::{Direction, StrategyVote};

fn vote(code: &str, direction: Direction) -> StrategyVote {
    StrategyVote {
        strategy_id: code.to_lowercase(),
        code: code.into(),
        family: "trend".into(),
        direction,
        score: 0.8,
        raw_score: 0.8,
        weight: 1.0,
        weighted: 0.8,
        reason: "test".into(),
    }
}

#[test]
fn ai_packet_only_contains_proposed_direction() {
    let packet = ReviewPacket {
        signal_id: "gk-1".into(),
        symbol: "BTCUSDT".into(),
        as_of: 1,
        strategy_direction: Direction::Long,
        strategy_score: 0.8,
        strategy_confidence: 0.7,
        regime: "trend_up".into(),
        market: serde_json::json!({}),
        market_context: serde_json::json!({"breadth":{"long":1,"short":0,"flat":0}}),
        news: serde_json::json!({}),
        votes: vec![vote("UP", Direction::Long), vote("DOWN", Direction::Short)],
        analyses: vec![],
        analysis_coverage: 0.0,
        voted_strategies: 0,
        total_strategies: 0,
        inference_scale: 1.0,
        analysis_status_counts: std::collections::BTreeMap::new(),
        neural_direction: Some(Direction::Long),
        neural_confidence: 0.73,
        neural_probs: vec![0.27, 0.73],
        neural_override: true,
    };
    let json = packet.to_ai_json();
    assert_eq!(json["quant"]["neural"]["direction"], "long");
    assert_eq!(
        json["quant"]["neural"]["probs"].as_array().unwrap().len(),
        2
    );
    let votes = json["quant"]["supporting_votes"].as_array().unwrap();
    assert_eq!(votes.len(), 1);
    assert_eq!(votes[0]["code"], "UP");
    assert!(packet.prompt().contains("只分析 quant.direction"));
}

#[test]
fn missing_ai_direction_fails_closed() {
    let gate = ReviewGate::default();
    let decision = gate.check(
        Direction::Long,
        AiReviewResponse {
            summary: "ok".into(),
            direction: None,
            worth_trading: true,
            confidence: 0.9,
            reason: "long".into(),
            invalidation: None,
        },
    );
    assert!(!decision.allowed);
}

#[test]
fn ai_packet_never_leaks_other_symbols() {
    let packet = ReviewPacket {
        signal_id: "gk-1".into(),
        symbol: "BTCUSDT".into(),
        as_of: 1,
        strategy_direction: Direction::Long,
        strategy_score: 0.8,
        strategy_confidence: 0.7,
        regime: "trend_up".into(),
        market: serde_json::json!({}),
        market_context: serde_json::json!({
            "breadth": {"long": 2, "short": 1, "flat": 0},
            "signals": [
                {"symbol": "BTCUSDT", "direction": "long"},
                {"symbol": "ETHUSDT", "direction": "short"}
            ]
        }),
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
    };
    let json = packet.to_ai_json();
    let signals = json["market_context"]["signals"].as_array().unwrap();
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0]["symbol"], "BTCUSDT");
    assert!(json["market_context"].get("breadth").is_none());
    assert!(json["market_context"].get("universe_size").is_none());
    assert_eq!(json["market_context"]["review_symbol_count"], 1);
}
