use super::*;

fn default_cfg() -> StrategyCfg {
    StrategyCfg {
        enabled: true,
        params: json!({}),
    }
}

fn candles(prices: &[f64]) -> Vec<CandleSnapshot> {
    prices
        .iter()
        .enumerate()
        .map(|(index, price)| CandleSnapshot {
            close_time: index as i64 * 3_600_000,
            open: if index == 0 {
                *price
            } else {
                prices[index - 1]
            },
            high: price * 1.003,
            low: price * 0.997,
            close: *price,
            volume: 100.0,
        })
        .collect()
}

fn cfg() -> EnsembleConfig {
    EnsembleConfig::from_strategy(&json!({}))
}

#[test]
fn disabled_families_only_cover_migratable_six() {
    let config = EnsembleConfig::from_strategy(&json!({
        "ensemble": {
            "disabled_families": [
                "momentum", "breakout", "mean_reversion",
                "relative_value", "carry", "flow",
                "news", "liquidation", "combined", "unknown"
            ]
        }
    }));
    assert_eq!(config.disabled_families.len(), 6);
    assert!(!config.active(StrategyKind::Trend));
    assert!(!config.active(StrategyKind::Tsmom));
    assert!(!config.active(StrategyKind::Breakout));
    assert!(!config.active(StrategyKind::CrossSection));
    assert!(!config.active(StrategyKind::CarryFunding));
    assert!(!config.active(StrategyKind::OrderFlow));
    // 事件类与模型/综合因子不受族停用影响，保证 veto 与替代者仍在。
    assert!(config.active(StrategyKind::NewsEvent));
    assert!(config.active(StrategyKind::LiquidationReversal));
    assert!(config.active(StrategyKind::NqQxqy));
    assert!(config.active(StrategyKind::CompositeFactor));
}

#[test]
fn empty_disabled_families_keep_all_strategies() {
    let config = cfg();
    assert!(config.disabled_families.is_empty());
    assert!(config.active(StrategyKind::Trend));
    assert!(config.active(StrategyKind::OrderFlow));
}

fn base_input<'a>(_symbol: &str, bars: &'a [CandleSnapshot]) -> StrategyInput<'a> {
    StrategyInput {
        candles: bars,
        candles_4h: &[],
        atr_pct: 1.0,
        vol_ratio: 1.5,
        spread_bps: 2.0,
        quote_volume: 100_000_000.0,
        oi_change_pct: 0.0,
        oi_change_4h_pct: Some(1.0),
        range_pos_24h: 0.5,
        prior_24h_trend_pct: 2.0,
        return_24h_pct: Some(1.0),
        atr_pct_24h: Some(24.0),
        btc_return_24h: Some(0.5),
        cross_section_rank: None,
        cross_section_zscore: None,
        reversal_zscore: None,
        slow_momentum_zscore: None,
        universe_size: 12,
        vol_rank: None,
        funding_rate: Some(0.0001),
        funding_percentile: None,
        interval_hours: 1.0,
        now_sec: 1_699_999_200,
        atr_percentile: None,
        bb_width_percentile: None,
        breadth_pct: None,
        market_regime: MarketRegime::Neutral,
        flow: FlowInput::default(),
        news: None,
        model_signal: None,
        context: MarketContextInput::default(),
        factor_signals: &[],
        closing: closes(bars),
        emit_market_context: true,
    }
}

#[test]
fn ensemble_can_be_disabled_as_a_whole() {
    let bars = candles(&vec![100.0; 80]);
    let input = base_input("BTCUSDT", &bars);
    let mut config = cfg();
    config.enabled = false;
    assert!(evaluate(&input, &config).is_empty());
}

#[test]
fn order_flow_requires_all_flow_components() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 - index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.flow = FlowInput {
        imbalance: Some(-0.6),
        taker_delta: Some(-30.0),
        cvd_usd: Some(-5_000_000.0),
        ..FlowInput::default()
    };
    let signals = evaluate(&input, &cfg());
    assert!(signals
        .iter()
        .any(|signal| signal.strategy == StrategyKind::OrderFlow));
    assert!(signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::OrderFlow)
        .is_some_and(|signal| signal.side == "short"));
}

#[test]
fn liquidation_reversal_needs_price_oi_and_bullish_reversal() {
    let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
    prices.push(90.0);
    prices.push(91.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.oi_change_pct = -6.0;
    input.atr_pct = 1.0;
    let signals = evaluate(&input, &cfg());
    let signal = signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
        .expect("清算代理应触发");
    assert_eq!(signal.side, "long");
    assert!(signal.features["source"] == "oi_price_proxy");
}

#[test]
fn liquidation_reversal_uses_real_force_order_flow() {
    let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
    prices.push(90.0);
    prices.push(91.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.oi_change_pct = 0.0;
    input.quote_volume = 100_000_000.0;
    input.context.liquidation_ready = true;
    input.context.liquidation = Some(LiquidationInput {
        long_usd_5m: 5_000_000.0,
        short_usd_5m: 100_000.0,
        long_usd_15m: 6_000_000.0,
        short_usd_15m: 200_000.0,
        count_15m: 12,
        last_ts_ms: 1_700_000_000_000,
    });
    let signals = evaluate(&input, &cfg());
    let signal = signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
        .expect("真实强平流应触发");
    assert_eq!(signal.side, "long");
    assert!(signal.features["source"] == "force_order");
}

#[test]
fn liquidation_reversal_stops_using_proxy_after_stream_connects() {
    let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
    prices.push(90.0);
    prices.push(91.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.oi_change_pct = -6.0;
    input.context.liquidation_ready = true;
    input.context.liquidation = None;
    assert!(!evaluate(&input, &cfg())
        .iter()
        .any(|signal| signal.strategy == StrategyKind::LiquidationReversal));
}

#[test]
fn extreme_greed_reduces_long_scores() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.flow = FlowInput {
        imbalance: Some(0.6),
        taker_delta: Some(30.0),
        cvd_usd: Some(5_000_000.0),
        ..FlowInput::default()
    };
    let baseline = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
        .expect("订单流多单应触发");
    input.context.fear_greed = Some(92.0);
    let adjusted = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
        .expect("订单流多单仍应触发");
    assert!(adjusted.score < baseline.score);
}

#[test]
fn basis_bias_steers_carry_funding_direction() {
    let bars = candles(&vec![100.0; 80]);
    let mut input = base_input("BTCUSDT", &bars);
    input.funding_percentile = Some(0.5);
    input.funding_rate = Some(0.0001);
    input.return_24h_pct = Some(0.0);
    input.oi_change_pct = 0.0;
    input.context.basis_pct = Some(-0.30);
    let long = factor_carry_funding(&input, &default_cfg()).expect("贴水应给出多单");
    assert_eq!(long.side, "long");
    input.context.basis_pct = Some(0.30);
    let short = factor_carry_funding(&input, &default_cfg()).expect("升水应给出空单");
    assert_eq!(short.side, "short");
}

#[test]
fn macro_risk_off_reduces_long_scores() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.flow = FlowInput {
        imbalance: Some(0.6),
        taker_delta: Some(30.0),
        cvd_usd: Some(5_000_000.0),
        ..FlowInput::default()
    };
    let baseline = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
        .expect("订单流多单应触发");
    input.context.macro_context = MacroInput {
        stablecoin_change_7d_pct: Some(-2.0),
        dxy_change_5d_pct: Some(2.0),
        ..MacroInput::default()
    };
    let adjusted = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::OrderFlow && signal.side == "long")
        .expect("订单流多单仍应触发");
    assert!(adjusted.score < baseline.score);
}

#[test]
fn wall_bias_rewards_support_and_penalizes_resistance() {
    let wall = WallInput {
        usd: Some(200_000.0),
        distance_pct: Some(0.3),
        ratio: Some(6.0),
    };
    let empty = WallInput::default();
    assert!(wall_bias("long", wall, empty, &default_cfg()) > 0.0);
    assert!(wall_bias("long", empty, wall, &default_cfg()) < 0.0);
    assert!(wall_bias("short", empty, wall, &default_cfg()) > 0.0);
    assert_eq!(wall_bias("long", empty, empty, &default_cfg()), 0.0);
}

#[test]
fn liquidation_cluster_bonus_uses_direction_and_distance() {
    let mut prices: Vec<f64> = (0..78).map(|index| 100.0 + index as f64 * 0.1).collect();
    prices.push(90.0);
    prices.push(91.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.oi_change_pct = 0.0;
    input.quote_volume = 100_000_000.0;
    input.context.liquidation_ready = true;
    input.context.liquidation = Some(LiquidationInput {
        long_usd_5m: 5_000_000.0,
        short_usd_5m: 100_000.0,
        long_usd_15m: 6_000_000.0,
        short_usd_15m: 200_000.0,
        count_15m: 12,
        last_ts_ms: 1_700_000_000_000,
    });
    input.context.liquidation_cluster = LiquidationClusterInput {
        above_pct: Some(0.5),
        below_pct: Some(3.0),
        above_usd: Some(500_000.0),
        below_usd: Some(500_000.0),
    };
    let boosted = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
        .expect("清算反转应触发");
    input.context.liquidation_cluster = LiquidationClusterInput {
        above_pct: Some(10.0),
        below_pct: Some(0.3),
        above_usd: Some(500_000.0),
        below_usd: Some(500_000.0),
    };
    let penalized = evaluate(&input, &cfg())
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::LiquidationReversal)
        .expect("清算反转应触发");
    assert!(boosted.score > penalized.score);
}

#[test]
fn news_event_requires_price_confirmation() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.2)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("SOLUSDT", &bars);
    input.news = Some(NewsInput {
        side: "long",
        score: 0.7,
        title: "ETF approved".into(),
        importance: 3,
        count: 2,
    });
    let signals = evaluate(&input, &cfg());
    assert!(signals
        .iter()
        .any(|signal| signal.strategy == StrategyKind::NewsEvent));

    input.news = Some(NewsInput {
        side: "short",
        score: 0.7,
        title: "Hack".into(),
        importance: 3,
        count: 2,
    });
    let signals = evaluate(&input, &cfg());
    assert!(!signals
        .iter()
        .any(|signal| signal.strategy == StrategyKind::NewsEvent));
}

#[test]
fn mean_reversion_fires_on_range_extreme() {
    let mut prices = vec![100.0; 80];
    prices.push(96.0);
    prices.push(96.5);
    let bars = candles(&prices);
    let mut input = base_input("X", &bars);
    input.atr_pct = 1.0;
    input.prior_24h_trend_pct = -3.5;
    input.range_pos_24h = 0.2;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({
            "adx_max": 100.0,
            "z_entry": 1.5,
            "rsi_low": 45.0,
            "rsi_high": 55.0,
            "trend24_min": -15.0,
            "range_pos_max": 0.5,
        }),
    };
    let signal = mean_reversion(&input, &cfg).expect("均值回归应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn breakout_fires_on_new_high_with_volume() {
    let mut prices = vec![100.0; 80];
    prices.push(102.0);
    let bars = candles(&prices);
    let mut input = base_input("X", &bars);
    input.atr_pct = 1.0;
    input.vol_ratio = 2.0;
    input.prior_24h_trend_pct = 2.0;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({
            "period": 20,
            "adx_min": 0.0,
            "volume_ratio": 1.2,
            "trend24_max": 30.0,
            "max_distance_atr": 5.0,
        }),
    };
    let signal = breakout(&input, &cfg).expect("突破应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn indicators_are_sane() {
    let constant = vec![100.0; 50];
    assert!((ema(&constant, 20).unwrap() - 100.0).abs() < 1e-9);
    let rising: Vec<f64> = (0..50).map(|index| 100.0 + index as f64).collect();
    assert!(rsi(&rising, 14).unwrap() > 90.0);
    assert!(bollinger_z(&rising, 20).unwrap() > 1.0);
}

#[test]
fn original_trend_factor_fires_on_aligned_uptrend() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 * 1.003f64.powi(index))
            .collect::<Vec<_>>(),
    );
    let closing = closes(&bars);
    let mut input = base_input("BTCUSDT", &bars);
    input.return_24h_pct =
        Some((closing[closing.len() - 1] / closing[closing.len() - 25] - 1.0) * 100.0);
    input.atr_pct_24h = Some(24.0);
    input.btc_return_24h = Some(2.0);
    let signal = factor_trend(
        &input,
        &StrategyCfg {
            enabled: true,
            params: json!({"signal_min_score": 0.0, "adx_min": 0.0}),
        },
    )
    .expect("原模型 trend 因子应触发");
    assert_eq!(signal.side, "long");
    assert!(signal.score >= 0.55);
}

#[test]
fn composite_factor_is_an_independent_candidate() {
    let bars = candles(&vec![100.0; 80]);
    let factors = [
        FactorSignal {
            name: "trend",
            score: 0.8,
        },
        FactorSignal {
            name: "mean_reversion",
            score: -0.8,
        },
        FactorSignal {
            name: "cross_section",
            score: 0.6,
        },
        FactorSignal {
            name: "breakout",
            score: 0.7,
        },
    ];
    let mut input = base_input("BTCUSDT", &bars);
    input.factor_signals = &factors;
    let zero_cfg = cfg();
    let signal = evaluate(&input, &zero_cfg)
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::CompositeFactor)
        .expect("综合因子应成为独立候选");
    assert_eq!(signal.side, "long");
    assert!(
        (signal.score - 0.36).abs() < 0.02,
        "综合分应为加权平均: {}",
        signal.score
    );
}

#[test]
fn factor_signals_do_not_modify_strategy_scores() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 * 1.003f64.powi(index))
            .collect::<Vec<_>>(),
    );
    let closing = closes(&bars);
    let return_24h = (closing[closing.len() - 1] / closing[closing.len() - 25] - 1.0) * 100.0;
    let factors = [
        FactorSignal {
            name: "trend",
            score: 0.9,
        },
        FactorSignal {
            name: "volume_vol",
            score: 0.8,
        },
    ];
    let zero_cfg = cfg();
    let mut plain = base_input("BTCUSDT", &bars);
    plain.return_24h_pct = Some(return_24h);
    plain.btc_return_24h = Some(2.0);
    plain.atr_pct_24h = Some(24.0);
    let mut with_factors = base_input("BTCUSDT", &bars);
    with_factors.return_24h_pct = Some(return_24h);
    with_factors.btc_return_24h = Some(2.0);
    with_factors.atr_pct_24h = Some(24.0);
    with_factors.factor_signals = &factors;
    let score = |input: &StrategyInput<'_>| {
        evaluate(input, &zero_cfg)
            .into_iter()
            .find(|signal| signal.strategy == StrategyKind::Trend)
            .expect("趋势策略应触发")
            .score
    };
    assert!(
        (score(&plain) - score(&with_factors)).abs() < 1e-9,
        "因子只能形成独立候选，不能再修改策略分数"
    );
}

#[test]
fn reversal_and_slow_momentum_returns_use_configured_windows() {
    let closes = [100.0, 110.0, 99.0];
    let short = short_reversal_return_pct(&closes, 1).expect("短回看应可计算");
    assert!((short - (-10.0)).abs() < 1e-9);
    assert!(short_reversal_return_pct(&closes, 3).is_none());
    let four_h = candles(&[100.0, 110.0, 121.0]);
    let slow = slow_momentum_return_pct(&four_h, 8.0).expect("慢速动量应可计算");
    assert!((slow - 21.0).abs() < 1e-9);
    assert!(slow_momentum_return_pct(&four_h, 12.0).is_none());
    assert!(slow_momentum_return_pct(&four_h, 0.0).is_none());
}

#[test]
fn cross_section_factor_blends_reversal_and_slow_momentum() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("SOLUSDT", &bars);
    input.reversal_zscore = Some(-2.5);
    input.slow_momentum_zscore = Some(2.5);
    let signal = factor_cross_section(&input, &default_cfg())
        .expect("反转做多 + 慢速动量做多应触发");
    assert_eq!(signal.side, "long");
    assert!((signal.score - 1.0).abs() < 1e-9);
    assert_eq!(signal.features["reversal_leg"], 1.0);
    assert_eq!(signal.features["momentum_leg"], 1.0);
    assert_eq!(signal.features["reversal_band"], 2.5);

    // 两腿等波动 50/50：方向相反且等强时抵消，不产生信号。
    input.reversal_zscore = Some(-2.5);
    input.slow_momentum_zscore = Some(-2.5);
    assert!(factor_cross_section(&input, &default_cfg()).is_none());

    // 短期涨多（反转做空）+ 慢速跌多（动量做空）→ 同向做空。
    input.reversal_zscore = Some(2.5);
    input.slow_momentum_zscore = Some(-2.5);
    let signal = factor_cross_section(&input, &default_cfg()).expect("两腿同向做空应触发");
    assert_eq!(signal.side, "short");
    assert!((signal.score - 1.0).abs() < 1e-9);

    // 超过 band 后饱和在 ±1；一半 band 的 z 值只给一半分。
    input.reversal_zscore = Some(-10.0);
    input.slow_momentum_zscore = Some(1.25);
    let signal = factor_cross_section(&input, &default_cfg()).expect("应触发");
    assert_eq!(signal.features["reversal_leg"], 1.0);
    assert_eq!(signal.features["momentum_leg"], 0.5);
    assert!((signal.score - 0.75).abs() < 1e-9);
}

#[test]
fn original_carry_factor_fires_on_negative_funding_extreme() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 - index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("ETHUSDT", &bars);
    input.funding_percentile = Some(0.05);
    input.funding_rate = Some(-0.001);
    input.return_24h_pct = Some(-5.0);
    input.oi_change_pct = -6.0;
    let signal =
        factor_carry_funding(&input, &default_cfg()).expect("原模型 carry_funding 因子应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn tsmom_fires_on_persistent_uptrend() {
    let bars = candles(
        &(0..120)
            .map(|index| 100.0 * 1.01f64.powi(index))
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.atr_pct = 1.0;
    input.atr_pct_24h = Some(24.0);
    let signal = tsmom(&input, &default_cfg()).expect("多周期时序动量应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn regime_switch_fires_on_low_choppiness_breakout() {
    let bars = candles(
        &(0..120)
            .map(|index| 100.0 * 1.004f64.powi(index))
            .collect::<Vec<_>>(),
    );
    let signal = regime_switch(
        &base_input("BTCUSDT", &bars),
        &StrategyCfg {
            enabled: true,
            params: json!({"trend_volume_ratio": 0.0, "trend_adx_min": 0.0}),
        },
    );
    let signal = signal.expect("低 CHOP 趋势应触发");
    assert_eq!(signal.side, "long");
    assert_eq!(signal.features["regime"], "trend");
}

#[test]
fn regime_switch_trend_rejects_low_volume() {
    let bars = candles(
        &(0..120)
            .map(|index| 100.0 * 1.004f64.powi(index))
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.vol_ratio = 0.5;
    let signal = regime_switch(
        &input,
        &StrategyCfg {
            enabled: true,
            params: json!({"trend_volume_ratio": 1.2, "trend_adx_min": 0.0}),
        },
    );
    assert!(signal.is_none(), "低量假突破不得开仓");
}

#[test]
fn breakout_rejects_overextended_entry() {
    let mut prices = vec![100.0; 80];
    prices.push(110.0);
    let bars = candles(&prices);
    let mut input = base_input("X", &bars);
    input.atr_pct = 1.0;
    input.vol_ratio = 2.0;
    input.prior_24h_trend_pct = 2.0;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({
            "period": 20,
            "adx_min": 0.0,
            "volume_ratio": 1.2,
            "trend24_max": 30.0,
            "max_distance_atr": 0.5,
        }),
    };
    assert!(
        breakout(&input, &cfg).is_none(),
        "离突破位超过 0.5 ATR 属于追高，应放弃"
    );
}

#[test]
fn volatility_breakout_rejects_overextended_entry() {
    let mut prices = vec![100.0; 80];
    prices.push(104.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.vol_ratio = 2.0;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({"max_extension_atr": 0.1, "trend24_max": 100.0}),
    };
    assert!(volatility_breakout(&input, &cfg).is_none());
}

#[test]
fn volatility_breakout_respects_volume_ratio_cfg() {
    let mut prices = vec![100.0; 80];
    prices.push(104.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.vol_ratio = 1.5;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({
            "volume_ratio": 2.0,
            "max_extension_atr": 10.0,
            "trend24_max": 100.0
        }),
    };
    assert!(
        volatility_breakout(&input, &cfg).is_none(),
        "量比未达配置门槛应放弃"
    );
}

#[test]
fn volatility_breakout_fires_after_squeeze() {
    let mut prices = vec![100.0; 80];
    prices.push(104.0);
    let bars = candles(&prices);
    let mut input = base_input("ETHUSDT", &bars);
    input.vol_ratio = 2.0;
    let signal = volatility_breakout(
        &input,
        &StrategyCfg {
            enabled: true,
            params: json!({"max_extension_atr": 10.0, "trend24_max": 100.0}),
        },
    )
    .expect("压缩后放量突破应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn quarter_hour_only_fires_near_opening_marks() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.2)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("SOLUSDT", &bars);
    input.flow = FlowInput {
        imbalance: Some(0.8),
        taker_delta: Some(100.0),
        cvd_usd: Some(5_000_000.0),
        ..FlowInput::default()
    };
    input.now_sec = 1_699_999_200; // 整点
    assert!(quarter_hour(&input, &cfg().cfg(StrategyKind::QuarterHour)).is_some());
    input.now_sec = 1_699_999_200 + 7 * 60; // 第 7 分钟
    assert!(quarter_hour(&input, &cfg().cfg(StrategyKind::QuarterHour)).is_none());
}

#[test]
fn nq_qxqy_model_signal_passes_through_as_strategy() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.model_signal = Some(ModelSignalInput {
        side: "long",
        score: 0.7,
    });
    let signals = evaluate(&input, &cfg());
    let signal = signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::NqQxqy)
        .expect("nq_qxqy 模型信号应进入策略池");
    assert_eq!(signal.side, "long");
    assert!((signal.score - 0.7).abs() < 1e-9);
}

#[test]
fn low_score_signal_is_not_filtered_out() {
    // 分数不再作为开仓门槛：低分信号仍要进入候选池，
    // 由排序（取最高分）决定谁胜出，而不是被一个没有区分度的阈值裁掉。
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.model_signal = Some(ModelSignalInput {
        side: "long",
        score: 0.05,
    });
    let signals = evaluate(&input, &cfg());
    let signal = signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::NqQxqy)
        .expect("低分信号也必须进入候选池");
    assert!((signal.score - 0.05).abs() < 1e-9);
}

#[test]
fn trend_pullback_fires_on_uptrend_pullback() {
    let mut prices: Vec<f64> = (0..200).map(|index| 100.0 * 1.001f64.powi(index)).collect();
    for _ in 0..5 {
        let last = *prices.last().unwrap();
        prices.push(last * 0.999);
    }
    for _ in 0..5 {
        let last = *prices.last().unwrap();
        prices.push(last * 1.001);
    }
    let bars = candles(&prices);
    let mut input = base_input("BTCUSDT", &bars);
    input.atr_pct = 1.0;
    input.prior_24h_trend_pct = 0.0;
    input.range_pos_24h = 0.5;
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({
            "adx_min": 0.0,
            "pullback_atr": 10.0,
            "trend24_max": 100.0,
            "trend24_min": -100.0,
            "range_pos_max": 1.0,
        }),
    };
    let signal = trend_pullback(&input, &cfg).expect("趋势回调应触发");
    assert_eq!(signal.side, "long");
}

#[test]
fn flow_absorption_fires_when_aggressive_sells_are_absorbed() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + (index as f64 * 0.05).min(0.4))
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.atr_pct = 1.0;
    input.flow = FlowInput {
        imbalance: Some(0.45),
        taker_delta: Some(-60.0),
        cvd_usd: Some(-2_000_000.0),
        ..FlowInput::default()
    };
    let cfg = StrategyCfg {
        enabled: true,
        params: json!({"taker_delta": 20.0, "price_atr": 0.1}),
    };
    let signal = flow_absorption(&input, &cfg).expect("主动卖出被吸收应触发");
    assert_eq!(signal.side, "long");
    assert_eq!(signal.features["source"], "order_flow_absorption");
}

#[test]
fn dedup_by_family_keeps_only_the_best_signal() {
    let strong = StrategySignal::new(
        StrategyKind::Tsmom,
        "long",
        0.82,
        "strong".into(),
        json!({}),
    );
    let weak = StrategySignal::new(StrategyKind::Trend, "short", 0.60, "weak".into(), json!({}));
    let event = StrategySignal::new(
        StrategyKind::NewsEvent,
        "long",
        0.70,
        "event".into(),
        json!({}),
    );
    let deduped = dedup_by_family(&[strong, weak, event]);
    assert_eq!(deduped.len(), 2, "动量族只保留一条，事件族另算");
    assert!(deduped
        .iter()
        .any(|signal| signal.strategy == StrategyKind::Tsmom && signal.score == 0.82));
    assert!(!deduped
        .iter()
        .any(|signal| signal.strategy == StrategyKind::Trend));
}

#[test]
fn dedup_by_family_owned_matches_borrowed_version() {
    let build = || {
        vec![
            StrategySignal::new(
                StrategyKind::Tsmom,
                "long",
                0.82,
                "strong".into(),
                json!({"k": 1}),
            ),
            StrategySignal::new(StrategyKind::Trend, "short", 0.60, "weak".into(), json!({})),
            StrategySignal::new(
                StrategyKind::NewsEvent,
                "long",
                0.70,
                "event".into(),
                json!({}),
            ),
            StrategySignal::new(
                StrategyKind::TrendPullback,
                "long",
                0.82,
                "tie".into(),
                json!({}),
            ),
        ]
    };
    let borrowed = dedup_by_family(&build());
    let owned = dedup_by_family_owned(build());
    assert_eq!(borrowed.len(), owned.len());
    for (left, right) in borrowed.iter().zip(&owned) {
        assert_eq!(left.strategy, right.strategy);
        assert_eq!(left.side, right.side);
        assert_eq!(left.score, right.score);
        assert_eq!(left.features, right.features);
    }
}

#[test]
fn market_regime_does_not_penalize_direction() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.model_signal = Some(ModelSignalInput {
        side: "long",
        score: 0.7,
    });
    input.market_regime = MarketRegime::RiskOff;
    let signals = evaluate(&input, &cfg());
    let model = signals
        .iter()
        .find(|signal| signal.strategy == StrategyKind::NqQxqy)
        .expect("模型信号应保留");
    assert_eq!(model.score, 0.7, "regime 不再对方向评分做顺势加减分");
    assert_eq!(model.features["market_context"]["regime"], "riskoff");
}

#[test]
fn market_context_can_be_omitted_without_changing_scores() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut with_context = base_input("BTCUSDT", &bars);
    with_context.model_signal = Some(ModelSignalInput {
        side: "long",
        score: 0.7,
    });
    let mut without_context = base_input("BTCUSDT", &bars);
    without_context.model_signal = Some(ModelSignalInput {
        side: "long",
        score: 0.7,
    });
    without_context.emit_market_context = false;
    let with_signals = evaluate(&with_context, &cfg());
    let without_signals = evaluate(&without_context, &cfg());
    assert!(!with_signals.is_empty());
    assert_eq!(with_signals.len(), without_signals.len());
    assert!(
        with_signals
            .iter()
            .all(|signal| signal.features.get("market_context").is_some()),
        "默认应写入审计用的 market_context"
    );
    assert!(
        without_signals
            .iter()
            .all(|signal| signal.features.get("market_context").is_none()),
        "关闭后不应构造 market_context"
    );
    for (left, right) in with_signals.iter().zip(&without_signals) {
        assert_eq!(left.strategy, right.strategy);
        assert_eq!(left.side, right.side);
        assert_eq!(left.score, right.score);
    }
}

#[test]
fn best_signal_prefers_score_then_priority() {
    let high = StrategySignal::new(
        StrategyKind::MeanReversion,
        "long",
        0.8,
        "a".into(),
        json!({}),
    );
    let event = StrategySignal::new(StrategyKind::NewsEvent, "short", 0.8, "b".into(), json!({}));
    let low = StrategySignal::new(StrategyKind::Breakout, "long", 0.6, "c".into(), json!({}));
    let signals = [high, event, low];
    let winner = best(&signals).unwrap();
    assert_eq!(winner.strategy, StrategyKind::NewsEvent);
}
#[test]
fn family_regime_weights_parse_only_migratable_six() {
    let config = EnsembleConfig::from_strategy(&json!({
        "ensemble": {
            "family_regime_weights": {
                "breakout": {"risk_on": 1.0, "neutral": 0.8, "risk_off": 0.5},
                "momentum": {"risk_off": 1.2},
                "flow": {"risk_off": 5.0},
                "carry": {"risk_off": -1.0},
                "news": {"risk_off": 0.1},
                "combined": {"risk_off": 0.1},
                "unknown": {"risk_off": 0.1}
            }
        }
    }));
    assert_eq!(config.family_regime_weights.len(), 6);
    assert!(
        (config.family_regime_weight(StrategyFamily::Breakout, MarketRegime::RiskOff) - 0.5).abs()
            < 1e-9
    );
    assert!(
        (config.family_regime_weight(StrategyFamily::Momentum, MarketRegime::RiskOff) - 1.2).abs()
            < 1e-9
    );
    assert!(
        (config.family_regime_weight(StrategyFamily::Flow, MarketRegime::RiskOff) - 2.0).abs()
            < 1e-9,
        "权重上限应夹取到 2.0"
    );
    assert_eq!(
        config.family_regime_weight(StrategyFamily::Carry, MarketRegime::RiskOff),
        0.0,
        "权重下限应夹取到 0.0"
    );
    assert_eq!(
        config.family_regime_weight(StrategyFamily::News, MarketRegime::RiskOff),
        1.0,
        "事件类不受族 regime 权重影响"
    );
    assert_eq!(
        config.family_regime_weight(StrategyFamily::Combined, MarketRegime::RiskOff),
        1.0,
        "Combined 不受族 regime 权重影响"
    );
}

#[test]
fn family_regime_weight_scales_cross_section_signal() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("SOLUSDT", &bars);
    input.reversal_zscore = Some(-2.5);
    input.slow_momentum_zscore = Some(2.5);
    input.vol_rank = Some(0.2);
    input.return_24h_pct = Some(6.0);
    input.btc_return_24h = Some(1.0);
    input.atr_pct_24h = Some(12.0);
    input.market_regime = MarketRegime::RiskOff;
    let raw = factor_cross_section(&input, &default_cfg())
        .expect("横截面反转+慢速动量因子应触发")
        .score;
    let config = EnsembleConfig::from_strategy(&json!({
        "ensemble": {
            "min_score": 0.0,
            "family_regime_weights": {"relative_value": {"risk_off": 0.5}}
        }
    }));
    let signal = evaluate(&input, &config)
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::CrossSection)
        .expect("cross_section 信号应存在");
    assert!(
        (signal.score - raw * 0.5).abs() < 1e-9,
        "RiskOff 下 relative_value 分数应减半：{} vs {}",
        signal.score,
        raw * 0.5
    );
    assert_eq!(signal.features["market_context"]["family_regime_weight"], 0.5);
}
#[test]
fn family_condition_weights_parse_and_match() {
    let config = EnsembleConfig::from_strategy(&json!({
        "ensemble": {
            "family_condition_weights": {
                "breakout": {
                    "btc_return_24h_max": -3.0,
                    "breadth_max": 0.25,
                    "weight": 0.5
                },
                "momentum": {"btc_return_24h_max": -3.0},
                "news": {
                    "btc_return_24h_max": -3.0,
                    "breadth_max": 0.25,
                    "weight": 0.1
                }
            }
        }
    }));
    assert_eq!(config.family_condition_weights.len(), 1, "缺失字段与事件类应被忽略");
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("BTCUSDT", &bars);
    input.btc_return_24h = Some(-4.0);
    input.breadth_pct = Some(0.2);
    assert_eq!(
        config.family_condition_weight(StrategyFamily::Breakout, &input),
        0.5
    );
    assert_eq!(
        config.family_condition_weight(StrategyFamily::MeanReversion, &input),
        1.0
    );
    assert_eq!(
        config.family_condition_weight(StrategyFamily::News, &input),
        1.0
    );
    input.btc_return_24h = Some(-2.0);
    assert_eq!(
        config.family_condition_weight(StrategyFamily::Breakout, &input),
        1.0,
        "BTC 跌幅不足时不应触发"
    );
    input.btc_return_24h = Some(-4.0);
    input.breadth_pct = Some(0.3);
    assert_eq!(
        config.family_condition_weight(StrategyFamily::Breakout, &input),
        1.0,
        "breadth 不满足时不应触发"
    );
}

#[test]
fn family_condition_weight_scales_cross_section_signal() {
    let bars = candles(
        &(0..80)
            .map(|index| 100.0 + index as f64 * 0.1)
            .collect::<Vec<_>>(),
    );
    let mut input = base_input("SOLUSDT", &bars);
    input.reversal_zscore = Some(-2.5);
    input.slow_momentum_zscore = Some(2.5);
    input.vol_rank = Some(0.2);
    input.return_24h_pct = Some(6.0);
    input.btc_return_24h = Some(-4.0);
    input.breadth_pct = Some(0.2);
    input.atr_pct_24h = Some(12.0);
    let raw = factor_cross_section(&input, &default_cfg())
        .expect("横截面反转+慢速动量因子应触发")
        .score;
    let config = EnsembleConfig::from_strategy(&json!({
        "ensemble": {
            "min_score": 0.0,
            "family_condition_weights": {
                "relative_value": {
                    "btc_return_24h_max": -3.0,
                    "breadth_max": 0.25,
                    "weight": 0.5
                }
            }
        }
    }));
    let signal = evaluate(&input, &config)
        .into_iter()
        .find(|signal| signal.strategy == StrategyKind::CrossSection)
        .expect("cross_section 信号应存在");
    assert!(
        (signal.score - raw * 0.5).abs() < 1e-9,
        "深度 RiskOff 下 relative_value 分数应减半：{} vs {}",
        signal.score,
        raw * 0.5
    );
    assert_eq!(
        signal.features["market_context"]["family_condition_weight"],
        0.5
    );
}

/// 确定性随机游走 K 线（含高低价波动），用于分位函数对照。
fn noisy_candles(count: usize, seed: u64) -> Vec<CandleSnapshot> {
    let mut state = seed;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((state >> 33) as f64) / (u32::MAX as f64)
    };
    let mut price = 100.0;
    (0..count)
        .map(|index| {
            let open = price;
            price = (price * (1.0 + (next() - 0.5) * 0.02)).max(1.0);
            let high = open.max(price) * (1.0 + next() * 0.005);
            let low = open.min(price) * (1.0 - next() * 0.005);
            CandleSnapshot {
                close_time: index as i64 * 3_600_000,
                open,
                high,
                low,
                close: price,
                volume: 100.0,
            }
        })
        .collect()
}

/// 整段历史扫描的原始实现：尾部窗口优化必须与它逐位一致。
fn reference_atr_percentile(
    candles: &[CandleSnapshot],
    period: usize,
    lookback: usize,
) -> Option<f64> {
    if period == 0 || lookback == 0 || candles.len() < period + lookback + 1 {
        return None;
    }
    let mut true_ranges = Vec::with_capacity(candles.len());
    let mut previous_close = candles[0].close;
    for candle in candles {
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        true_ranges.push(true_range);
        previous_close = candle.close;
    }
    let mut values = Vec::new();
    for end in period..=true_ranges.len() {
        let atr = true_ranges[end - period..end].iter().sum::<f64>() / period as f64;
        let close = candles[end - 1].close;
        if close > 0.0 {
            values.push(atr / close * 100.0);
        }
    }
    if values.len() < lookback {
        return None;
    }
    let window = &values[values.len() - lookback..];
    let last = *window.last()?;
    let rank = window.iter().filter(|value| **value <= last).count();
    Some(rank as f64 / window.len() as f64)
}

fn reference_bb_width_percentile(
    candles: &[CandleSnapshot],
    period: usize,
    lookback: usize,
) -> Option<f64> {
    if period == 0 || lookback == 0 || candles.len() < period + lookback {
        return None;
    }
    let closing = closes(candles);
    let mut widths = Vec::new();
    for end in period..=closing.len() {
        let window = &closing[end - period..end];
        let mean = window.iter().sum::<f64>() / period as f64;
        if mean <= 0.0 {
            continue;
        }
        let variance = window
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / period as f64;
        widths.push(variance.sqrt() / mean);
    }
    if widths.len() < lookback {
        return None;
    }
    let window = &widths[widths.len() - lookback..];
    let last = *window.last()?;
    let rank = window.iter().filter(|value| **value <= last).count();
    Some(rank as f64 / window.len() as f64)
}

#[test]
fn atr_percentile_matches_full_history_reference() {
    for count in [115usize, 200, 1_000, 5_000] {
        let bars = noisy_candles(count, 0x9e37_79b9_7f4a_7c15 ^ count as u64);
        for (period, lookback) in [(14usize, 100usize), (5, 20), (20, 50)] {
            assert_eq!(
                atr_percentile(&bars, period, lookback),
                reference_atr_percentile(&bars, period, lookback),
                "count={count} period={period} lookback={lookback}"
            );
        }
    }
}

#[test]
fn bb_width_percentile_matches_full_history_reference() {
    for count in [120usize, 200, 1_000, 5_000] {
        let bars = noisy_candles(count, 0x1234_5678_9abc_def0 ^ count as u64);
        for (period, lookback) in [(20usize, 100usize), (5, 20), (10, 50)] {
            assert_eq!(
                bb_width_percentile(&bars, period, lookback),
                reference_bb_width_percentile(&bars, period, lookback),
                "count={count} period={period} lookback={lookback}"
            );
        }
    }
}

#[test]
fn percentiles_keep_their_history_guards() {
    let bars = noisy_candles(114, 7);
    assert_eq!(atr_percentile(&bars, 14, 100), None, "历史不足必须返回 None");
    assert_eq!(bb_width_percentile(&bars, 20, 100), None, "历史不足必须返回 None");
    assert_eq!(atr_percentile(&bars, 0, 100), None);
    assert_eq!(bb_width_percentile(&bars, 20, 0), None);
}
