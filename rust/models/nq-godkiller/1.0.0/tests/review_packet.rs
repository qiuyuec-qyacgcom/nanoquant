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
        calibration: None,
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
fn ai_packet_exposes_bucket_reference_and_prompt_states_the_semantics() {
    let mut packet = ReviewPacket {
        signal_id: "gk-2".into(),
        symbol: "BTCUSDT".into(),
        as_of: 1,
        strategy_direction: Direction::Long,
        strategy_score: 0.22,
        strategy_confidence: 0.22,
        regime: "trend_up".into(),
        market: serde_json::json!({}),
        market_context: serde_json::json!({}),
        news: serde_json::json!({}),
        votes: vec![vote("UP", Direction::Long)],
        analyses: vec![],
        analysis_coverage: 0.3,
        voted_strategies: 1,
        total_strategies: 4,
        inference_scale: 1.0,
        analysis_status_counts: std::collections::BTreeMap::new(),
        neural_direction: None,
        neural_confidence: 0.0,
        neural_probs: vec![],
        neural_override: false,
        calibration: None,
    };
    // 未注入时不出现校准块：AI 不得凭空拿到一个胜率数字。
    assert!(packet.to_ai_json()["quant"]["calibration"].is_null());

    packet.calibration = Some(serde_json::json!({
        "bucket_low": 0.20,
        "bucket_high": 0.25,
        "n": 24,
        "wins": 14,
        "win_rate": 0.5833,
        "avg_pnl": 1.25,
        "sufficient": true,
    }));
    let json = packet.to_ai_json();
    assert_eq!(json["quant"]["calibration"]["n"], 24);
    assert_eq!(json["quant"]["calibration"]["win_rate"], 0.5833);
    assert_eq!(json["quant"]["calibration"]["sufficient"], true);

    // 提示词必须说明这是分桶参考数据，且 confidence 不是概率。
    let prompt = packet.prompt();
    assert!(prompt.contains("quant.calibration"), "{prompt}");
    assert!(prompt.contains("分桶参考数据"), "{prompt}");
    assert!(prompt.contains("不是概率"), "{prompt}");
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
        calibration: None,
    };
    let json = packet.to_ai_json();
    let signals = json["market_context"]["signals"].as_array().unwrap();
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0]["symbol"], "BTCUSDT");
    assert!(json["market_context"].get("breadth").is_none());
    assert!(json["market_context"].get("universe_size").is_none());
    assert_eq!(json["market_context"]["review_symbol_count"], 1);
}
