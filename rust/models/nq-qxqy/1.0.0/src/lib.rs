//! NQ-全新全异 v1 信号模型。
//!
//! 输入 `FeatureFrame`（全市场点时特征），输出 `SignalBatch`。
//! 六个因子（趋势/均值回归/突破/资金费/截面/订单流）与 regime 闸门全部内聚在本模型内，
//! 不再存在独立factor模块或factor对象。
//!
//! 主周期不写死 1h：按输入 K 线时间戳自动识别 15m/30m/1h/4h 等周期，
//! 24h 窗口、regime 波动阈值与 horizon 随时间周期换算；1h 下行为与历史版本一致，版本号不变。
//! 指标周期本身仍按 bar 数计算（EMA12/48、ATR14 等为技术指标标准窗口）。

pub mod evidence;
pub mod json;
pub mod market_state;
pub mod indicators;
pub mod meta;
pub mod model;
pub mod seq;
pub mod tcn;
pub mod timeframe;
pub mod unified;
pub mod weights;
pub mod xs_features;
pub mod xs_rank;

use nanoquant_model_sdk::{Action, FeatureFrame, ModelError, Signal, SignalBatch, SignalModel};

/// 完整模型版本号，写入每条信号与 `SignalBatch`。
pub const MODEL_VERSION: &str = "nq-qxqy-1.0.0";

pub struct NqQxqyV1;

impl SignalModel for NqQxqyV1 {
    fn evaluate(&self, frame: &FeatureFrame) -> Result<Vec<Signal>, ModelError> {
        Ok(evaluate_frame(frame)?.signals)
    }
}

pub fn evaluate_frame(frame: &FeatureFrame) -> Result<SignalBatch, ModelError> {
    evaluate_frame_with_params(frame, &meta::MetaParams::default())
}

/// 用 manifest 参数评估；线上进程与回测门禁共用同一入口。
pub fn evaluate_frame_with_params(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
) -> Result<SignalBatch, ModelError> {
    frame.validate()?;
    evaluate_frame_with_params_prevalidated(frame, params)
}

/// 调用方已保证 `frame.validate()` 通过时的快速入口，语义与
/// `evaluate_frame_with_params` 一致，省去一次整帧校验。
pub fn evaluate_frame_with_params_prevalidated(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
) -> Result<SignalBatch, ModelError> {
    let context = model::Context::build(&frame.symbols, frame.market.btc_return_24h);
    let mut signals = Vec::new();
    for symbol in &frame.symbols {
        let interval = timeframe::infer_interval_ms(&symbol.candles_1h);
        // horizon_bars 以 1h 为基准配置；换到 15m/4h 等周期时按时间等价换算，
        // 保证 max_hold_minutes 对应的持仓时长不变。
        let horizon = timeframe::scale_horizon_bars(params.horizon_bars, interval);
        let close = symbol.candles_1h.last().map(|bar| bar.close).unwrap_or(0.0);
        if close <= 0.0 {
            continue;
        }
        let (regime, atr, factors) = model::evaluate_symbol_with_params(
            symbol,
            &context,
            params,
            &frame.market.regime,
        );
        let atr = atr.unwrap_or(0.0);
        if let Some(decision) = meta::combine_with(params, &regime, &factors, atr, close) {
            signals.push(meta::signal_with_horizon(
                params,
                horizon,
                &symbol.symbol,
                decision,
            ));
        }
    }
    Ok(SignalBatch {
        as_of: frame.as_of,
        model_version: MODEL_VERSION.to_string(),
        signals,
    })
}

/// 带权重文件的评估入口；`None` 时保持旧线性行为。
pub fn evaluate_frame_with_weights(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: Option<&weights::Weights>,
) -> Result<SignalBatch, ModelError> {
    frame.validate()?;
    evaluate_frame_with_weights_prevalidated(frame, params, weights)
}

/// 已校验帧的权重路径快速入口。
pub fn evaluate_frame_with_weights_prevalidated(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: Option<&weights::Weights>,
) -> Result<SignalBatch, ModelError> {
    match weights {
        None => evaluate_frame_with_params_prevalidated(frame, params),
        Some(weights) => evaluate_frame_seq_prevalidated(frame, params, weights),
    }
}

/// 带插件注册表的评估入口：权重含 `evidence` 分支时走统一路径（策略与因子内聚），
/// 否则与 `evaluate_frame_with_weights` 逐位一致。
pub fn evaluate_frame_with_plugins(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: Option<&weights::Weights>,
    engine: &evidence::EvidenceEngine,
) -> Result<SignalBatch, ModelError> {
    match weights {
        Some(weights) if weights.evidence.is_some() => {
            unified::evaluate_frame_unified(frame, params, weights, engine)
        }
        _ => evaluate_frame_with_weights(frame, params, weights),
    }
}

/// 与 `evaluate_frame_with_plugins` 逐位一致，但模型内部按单线程串行评估；
/// 供外层已按时间点并行的批处理（回测）使用，避免线程嵌套超订。
pub fn evaluate_frame_with_plugins_serial(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: Option<&weights::Weights>,
    engine: &evidence::EvidenceEngine,
) -> Result<SignalBatch, ModelError> {
    match weights {
        Some(weights) if weights.evidence.is_some() => {
            unified::evaluate_frame_unified_with_threads(frame, params, weights, engine, 1)
        }
        _ => evaluate_frame_with_weights(frame, params, weights),
    }
}

/// 已校验帧的串行统一入口（回测批量路径使用）。
pub fn evaluate_frame_with_plugins_serial_prevalidated(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: Option<&weights::Weights>,
    engine: &evidence::EvidenceEngine,
) -> Result<SignalBatch, ModelError> {
    match weights {
        Some(weights) if weights.evidence.is_some() => {
            unified::evaluate_frame_unified_with_threads_prevalidated(
                frame, params, weights, engine, 1,
            )
        }
        _ => evaluate_frame_with_weights_prevalidated(frame, params, weights),
    }
}

/// 族头 + 门控合成：只有 `heads` 与 `gate` 同时存在时生效（文档 §8.4/§8.5）。
///
/// 返回 `(合成概率, 门控权重, 各族概率)`；门控第 i 个输出对应 `FAMILY_ORDER[i]`。
type FamilyForward = (Vec<f32>, Vec<f32>, Vec<Vec<f32>>);

fn family_forward(
    head_input: &[f32],
    context_input: &[f32],
    weights: &weights::Weights,
) -> Option<FamilyForward> {
    let gate = weights.gate.as_ref()?;
    let mut family_probs = Vec::with_capacity(weights::FAMILY_ORDER.len());
    let mut max_probs = Vec::with_capacity(weights::FAMILY_ORDER.len());
    for name in weights::FAMILY_ORDER {
        let head = weights.heads.get(name)?;
        let logits = tcn::head_forward(head_input, head);
        let probs = tcn::softmax_with_temperature(&logits, weights.temperature);
        max_probs.push(probs.iter().copied().fold(0.0f32, f32::max));
        family_probs.push(probs);
    }
    let mut gate_input = Vec::with_capacity(context_input.len() + max_probs.len());
    gate_input.extend_from_slice(context_input);
    gate_input.extend_from_slice(&max_probs);
    let gate_weights = tcn::softmax(&tcn::gate_forward(&gate_input, gate));
    let mut mixed = vec![0.0f32; 3];
    for (weight, probs) in gate_weights.iter().zip(family_probs.iter()) {
        for (slot, value) in mixed.iter_mut().zip(probs.iter()) {
            *slot += *weight * *value;
        }
    }
    Some((mixed, gate_weights, family_probs))
}

fn evaluate_frame_seq_prevalidated(
    frame: &FeatureFrame,
    params: &meta::MetaParams,
    weights: &weights::Weights,
) -> Result<SignalBatch, ModelError> {
    let factor_context = model::Context::build(&frame.symbols, frame.market.btc_return_24h);
    let mut signals = Vec::new();
    for symbol in &frame.symbols {
        if symbol.candles_1h.len() < seq::SEQ_LEN {
            continue;
        }
        let interval = timeframe::infer_interval_ms(&symbol.candles_1h);
        if interval != weights.interval_ms {
            return Err(ModelError::invalid_output(format!(
                "{} 输入周期 {}ms 与权重 {}ms 不一致",
                symbol.symbol, interval, weights.interval_ms
            )));
        }
        let Some(raw_sequence) =
            seq::sequence_for_channel_version(&symbol.candles_1h, weights.channel_version)
        else {
            continue;
        };
        let context = seq::context_from_features(symbol, &frame.market, weights.context_version);
        let sequence_input = tcn::normalize_seq_dynamic(&raw_sequence, &weights.norm);
        let context_input = tcn::normalize_context(&context, &weights.norm);
        // 单模型走原路径；有 members 时对各 TCN 的概率取平均。
        // 收益头可选：没有 return_head 的权重不计算收益，输出与 v1.1 逐位一致。
        // 族头 + 门控可选：只有同时存在 heads 与 gate 时才合成最终概率。
        let (base_probabilities, return_atr, family) = if weights.members.is_empty() {
            let sequence = tcn::encoder_forward_dynamic(&sequence_input, &weights.encoder);
            let context = tcn::mlp_forward(&context_input, &weights.context_mlp);
            let mut head_input = Vec::with_capacity(sequence.len() + context.len());
            head_input.extend_from_slice(&sequence);
            head_input.extend_from_slice(&context);
            let logits = tcn::head_forward(&head_input, &weights.head);
            let return_atr = weights
                .return_head
                .as_ref()
                .map(|head| tcn::head_forward(&head_input, head)[0]);
            (
                tcn::softmax_with_temperature(&logits, weights.temperature),
                return_atr,
                family_forward(&head_input, &context_input, weights),
            )
        } else {
            let mut sum = vec![0.0f32; 3];
            let mut return_sum = 0.0f32;
            let mut return_count = 0usize;
            for member in &weights.members {
                let sequence = tcn::encoder_forward_dynamic(&sequence_input, &member.encoder);
                let context = tcn::mlp_forward(&context_input, &member.context_mlp);
                let mut head_input = Vec::with_capacity(sequence.len() + context.len());
                head_input.extend_from_slice(&sequence);
                head_input.extend_from_slice(&context);
                let logits = tcn::head_forward(&head_input, &member.head);
                let member_probs =
                    tcn::softmax_with_temperature(&logits, member.temperature);
                for (slot, value) in sum.iter_mut().zip(member_probs.iter()) {
                    *slot += *value;
                }
                if let Some(head) = &member.return_head {
                    return_sum += tcn::head_forward(&head_input, head)[0];
                    return_count += 1;
                }
            }
            let scale = 1.0 / weights.members.len() as f32;
            for value in sum.iter_mut() {
                *value *= scale;
            }
            let return_atr = if return_count == weights.members.len() && return_count > 0 {
                Some(return_sum / return_count as f32)
            } else {
                None
            };
            (sum, return_atr, None)
        };
        let raw_probabilities = match &family {
            Some(output) => output.0.clone(),
            None => base_probabilities,
        };
        // 逐类校准（可选）：缺省时与旧权重逐位一致。
        let probabilities = match weights.class_calibration() {
            Some((scale, bias)) => tcn::calibrate_probabilities(&raw_probabilities, &scale, &bias),
            None => raw_probabilities,
        };
        if probabilities.len() < 3 || probabilities.iter().any(|value| !value.is_finite()) {
            continue;
        }
        let p_up = probabilities[0] as f64;
        let p_down = probabilities[1] as f64;
        let p_flat = probabilities[2] as f64;
        let threshold = weights.threshold as f64;
        // 有逐类校准时绝对方向概率可能被 p_flat 压低，阈值改按非盘整方向内的相对占比判定。
        let (action, probability) = if weights.class_calibration().is_some() {
            let directional = p_up + p_down;
            if directional <= 0.0 || !directional.is_finite() {
                continue;
            }
            let rel_up = p_up / directional;
            let rel_down = p_down / directional;
            if rel_up >= threshold && rel_up > rel_down {
                (Action::Long, rel_up)
            } else if rel_down >= threshold && rel_down > rel_up {
                (Action::Short, rel_down)
            } else {
                continue;
            }
        } else if p_up >= threshold && p_up > p_down {
            (Action::Long, p_up)
        } else if p_down >= threshold && p_down > p_up {
            (Action::Short, p_down)
        } else {
            continue;
        };
        let close = symbol.candles_1h.last().map(|bar| bar.close).unwrap_or(0.0);
        let atr = indicators::atr_pct(&symbol.candles_1h, 14).unwrap_or(0.0);
        if close <= 0.0 || !atr.is_finite() || atr <= 0.0 {
            continue;
        }
        // v1.2 输出契约：校准后的方向命中概率、方向收益与每标的收缩命中率。
        // 三个量任一不达标就弃权（不产出信号），而不是输出低质量信号让下游兜底。
        let mut score = probability;
        let mut expected_edge_bps = ((2.0 * probability - 1.0).max(0.0) * atr * 100.0 * 0.6).max(1.0);
        let mut calibration_fields: Vec<(String, f64)> = Vec::new();
        if let (Some(calibration), Some(return_atr)) = (weights.calibration.as_ref(), return_atr) {
            if !return_atr.is_finite() {
                continue;
            }
            let margin = (p_up - p_down).abs() as f32;
            // v1.3：命中概率同时用分类 margin 与收益头幅度（|ret_hat|）解释。
            let p_dir = tcn::sigmoid(
                calibration.margin_slope * margin
                    + calibration.abs_return_slope * return_atr.abs()
                    + calibration.margin_intercept,
            )
            .clamp(1e-6, 1.0 - 1e-6);
            let (symbol_n, symbol_hit) = calibration
                .per_symbol
                .get(&symbol.symbol)
                .map(|item| (item.n as f32, item.hit_rate))
                .unwrap_or((0.0, calibration.global_hit_rate));
            let hit_rate_est = ((symbol_n * symbol_hit
                + calibration.shrink_k * calibration.global_hit_rate)
                / (symbol_n + calibration.shrink_k))
                .clamp(0.0, 1.0);
            // 回归头输出为 ATR 单位；折算成 bps 后再与方向对齐。
            let ret_bps = (return_atr.clamp(-10.0, 10.0) as f64) * atr * 100.0;
            let dir_ret_bps = if action == Action::Long {
                ret_bps
            } else {
                -ret_bps
            };
            if (p_dir as f64) < calibration.min_p_dir as f64
                || dir_ret_bps <= calibration.min_expected_return_bps as f64
                || hit_rate_est < calibration.min_hit_rate
            {
                continue;
            }
            score = p_dir as f64;
            expected_edge_bps = dir_ret_bps.max(1.0);
            calibration_fields.push(("seq.p_dir".into(), p_dir as f64));
            calibration_fields.push(("seq.expected_return_bps".into(), dir_ret_bps));
            calibration_fields.push(("seq.hit_rate_est".into(), hit_rate_est as f64));
            calibration_fields.push((
                "seq.return_head_version".into(),
                weights.label.version as f64,
            ));
        }
        let horizon_bars = timeframe::scale_horizon_bars(params.horizon_bars, interval);
        let mut factor_scores: Vec<(String, f64)> =
            model::evaluate_factors_with_params(symbol, &factor_context, params)
                .into_iter()
                .map(|factor| (factor.name.to_string(), factor.score))
                .collect();
        factor_scores.push(("seq.p_up".into(), p_up));
        factor_scores.push(("seq.p_down".into(), p_down));
        factor_scores.push(("seq.p_flat".into(), p_flat));
        factor_scores.push(("seq.channel_version".into(), seq::CHANNEL_VERSION as f64));
        if let Some((_, gate_weights, family_probs)) = &family {
            for (index, name) in weights::FAMILY_ORDER.iter().enumerate() {
                let probs = &family_probs[index];
                factor_scores.push((format!("family.{name}.p_up"), probs[0] as f64));
                factor_scores.push((format!("family.{name}.p_down"), probs[1] as f64));
                factor_scores.push((format!("family.{name}.p_flat"), probs[2] as f64));
                factor_scores.push((format!("gate.{name}"), gate_weights[index] as f64));
            }
        }
        factor_scores.extend(calibration_fields);
        signals.push(Signal {
            symbol: symbol.symbol.clone(),
            action,
            score,
            expected_edge_bps,
            horizon_bars,
            max_hold_minutes: params.max_hold_minutes,
            direction_probs: [p_up, p_down, p_flat],
            direction_strength: meta::direction_strength(p_up, p_down),
            // 旧序列路径没有计划头：止损距离只给配置几何，不含任何具体价格。
            stop_atr_band: [
                params.stop_atr_multiple,
                params.stop_atr_multiple,
            ],
            factor_scores,
            plan_band: None,
        });
    }
    Ok(SignalBatch {
        as_of: frame.as_of,
        model_version: MODEL_VERSION.to_string(),
        signals,
    })
}

#[cfg(test)]
mod tests {
    use nanoquant_model_sdk::{Bar, MarketContext, SymbolFeatures};

    use super::*;

    const HOUR_MS: i64 = 3_600_000;

    fn symbol_with_interval(name: &str, prices: &[f64], interval_ms: i64) -> SymbolFeatures {
        let bars = prices
            .iter()
            .enumerate()
            .map(|(index, price)| Bar {
                open_time: index as i64 * interval_ms,
                close_time: (index as i64 + 1) * interval_ms,
                open: *price,
                high: price * 1.002,
                low: price * 0.998,
                close: *price,
                volume: 10.0,
            })
            .collect();
        SymbolFeatures {
            symbol: name.to_string(),
            candles_1h: bars,
            spread_bps: Some(2.0),
            depth_usd: Some(500_000.0),
            quote_volume_24h: Some(100_000_000.0),
            listing_age_days: Some(365),
            cross_section_rank: Some(0.8),
            cross_section_zscore: Some(0.6),
            ..Default::default()
        }
    }

    fn symbol(name: &str, prices: &[f64]) -> SymbolFeatures {
        symbol_with_interval(name, prices, HOUR_MS)
    }

    fn frame_with_interval(symbols: Vec<SymbolFeatures>, interval_ms: i64) -> FeatureFrame {
        let as_of = symbols
            .first()
            .and_then(|symbol| symbol.candles_1h.last().map(|bar| bar.close_time))
            .unwrap_or(200 * interval_ms);
        FeatureFrame {
            as_of,
            mode: "replay".into(),
            market: MarketContext {
                regime: "range".into(),
                btc_return_24h: Some(2.0),
                universe_size: symbols.len() as i64,
                median_spread_bps: Some(2.0),
            },
            symbols,
            ..Default::default()
        }
    }

    fn frame(symbols: Vec<SymbolFeatures>) -> FeatureFrame {
        frame_with_interval(symbols, HOUR_MS)
    }

    #[test]
    fn uptrend_series_produces_long_signal() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let batch = evaluate_frame(&frame(vec![symbol("BTCUSDT", &prices)])).unwrap();
        assert_eq!(batch.model_version, MODEL_VERSION);
        assert!(!batch.signals.is_empty(), "趋势序列必须由内聚模型产出信号");
        let signal = &batch.signals[0];
        assert_eq!(signal.action, nanoquant_model_sdk::Action::Long);
        assert_eq!(signal.horizon_bars, 8);
        assert!(signal.score > 0.0);
        assert!(signal.stop_atr_band[0] > 0.0, "止损距离必须是正的 ATR 倍数");
        assert!(signal.validate().is_ok());
    }

    #[test]
    fn insufficient_history_is_flat() {
        let prices: Vec<f64> = (0..10).map(|index| 100.0 + index as f64).collect();
        let batch = evaluate_frame(&frame(vec![symbol("BTCUSDT", &prices)])).unwrap();
        assert!(batch.signals.is_empty());
    }

    #[test]
    fn deterministic_output_for_same_frame() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let input = frame(vec![symbol("BTCUSDT", &prices)]);
        let first = evaluate_frame(&input).unwrap();
        let second = evaluate_frame(&input).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn soft_market_and_missing_features_do_not_panic() {
        let prices: Vec<f64> = (0..120)
            .map(|index| 100.0 + ((index as f64) * 0.7).sin() * 2.0)
            .collect();
        let mut symbol = symbol("ETHUSDT", &prices);
        symbol.book_imbalance = None;
        symbol.taker_buy_sell_delta = None;
        symbol.quote_volume_24h = None;
        let batch = evaluate_frame(&frame(vec![symbol])).unwrap();
        for signal in &batch.signals {
            assert!(signal.validate().is_ok());
        }
    }

    #[test]
    fn eight_factors_are_optional_and_default_off() {
        let mut prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let peak = prices[95];
        for (offset, price) in prices[96..120].iter_mut().enumerate() {
            *price = peak * 0.995f64.powi((offset + 1) as i32);
        }
        let mut sym = symbol("BTCUSDT", &prices);
        // 放大最后 14 根波动，让 volume_vol 产生信号。
        for bar in sym.candles_1h.iter_mut().rev().take(14) {
            bar.high = bar.close * 1.05;
            bar.low = bar.close * 0.95;
        }
        let frame = frame(vec![sym]);
        let context = model::Context::build(&frame.symbols, frame.market.btc_return_24h);
        let defaults = meta::MetaParams::default();
        assert_eq!(defaults.weights[2][6], 0.0);
        assert_eq!(defaults.weights[2][7], 0.0);
        let factors = model::evaluate_factors_with_params(&frame.symbols[0], &context, &defaults);
        assert!(factors.iter().any(|factor| factor.name == "reversal"));
        assert!(factors.iter().any(|factor| factor.name == "volume_vol"));

        let mut map = std::collections::BTreeMap::new();
        for spec in meta::TRAINABLE_PARAMS {
            if spec.key.starts_with("weight.default.") {
                map.insert(spec.key.to_string(), 0.0);
            }
        }
        map.insert("weight.default.reversal".into(), 1.0);
        map.insert("weight.default.volume_vol".into(), 1.0);
        let params = meta::MetaParams::from_map(&map);
        assert!(params.weights[2][6] > 0.0);
        assert!(params.weights[2][7] > 0.0);
        let factors = model::evaluate_factors_with_params(&frame.symbols[0], &context, &params);
        let decision =
            meta::combine_with(&params, "default", &factors, 1.0, *prices.last().unwrap())
                .expect("启用新因子后应能组合出信号");
        assert!(decision.factors.iter().any(|(name, _)| name == "reversal"));
        assert!(decision
            .factors
            .iter()
            .any(|(name, _)| name == "volume_vol"));
    }

    #[test]
    fn horizon_adapts_to_non_hourly_timeframes() {
        let prices: Vec<f64> = (0..120).map(|index| 100.0 * 1.003f64.powi(index)).collect();

        let fifteen = evaluate_frame(&frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, 900_000)],
            900_000,
        ))
        .unwrap();
        assert!(!fifteen.signals.is_empty(), "15m 上升趋势应产出信号");
        assert!(fifteen
            .signals
            .iter()
            .all(|signal| signal.horizon_bars == 32));

        let four_hour = evaluate_frame(&frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, 14_400_000)],
            14_400_000,
        ))
        .unwrap();
        assert!(!four_hour.signals.is_empty(), "4h 上升趋势应产出信号");
        assert!(four_hour
            .signals
            .iter()
            .all(|signal| signal.horizon_bars == 2));
    }

    fn sequence_weights(interval_ms: i64) -> crate::weights::Weights {
        let mut weights = crate::weights::sample_weights();
        weights.interval_ms = interval_ms;
        weights.label.interval_ms = interval_ms;
        weights.threshold = 0.0;
        let in_dim = weights.head.in_dim;
        weights.head.w = vec![0.0; in_dim * 3];
        for value in weights.head.w.iter_mut().take(in_dim) {
            *value = 0.1;
        }
        weights
    }

    #[test]
    fn sequence_model_produces_valid_signal() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let weights = sequence_weights(HOUR_MS);
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        assert_eq!(batch.model_version, MODEL_VERSION);
        assert!(!batch.signals.is_empty());
        let signal = &batch.signals[0];
        assert_eq!(signal.action, Action::Long);
        assert!(signal.validate().is_ok());
        assert!(signal
            .factor_scores
            .iter()
            .any(|(name, _)| name == "seq.p_up"));
    }

    #[test]
    fn absent_weights_keep_legacy_output() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.003f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let params = meta::MetaParams::default();
        let legacy = evaluate_frame_with_params(&input, &params).unwrap();
        let with_none = evaluate_frame_with_weights(&input, &params, None).unwrap();
        assert_eq!(legacy, with_none);
    }

    #[test]
    fn interval_mismatch_is_rejected() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let weights = sequence_weights(14_400_000);
        let error =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap_err();
        assert!(error.message.contains("周期"), "{error}");
    }

    #[test]
    fn short_sequence_is_ignored() {
        let prices: Vec<f64> = (0..100).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let batch = evaluate_frame_with_weights(
            &input,
            &meta::MetaParams::default(),
            Some(&sequence_weights(HOUR_MS)),
        )
        .unwrap();
        assert!(batch.signals.is_empty());
    }

    fn return_head(bias: f32, in_dim: usize) -> crate::weights::HeadWeights {
        crate::weights::HeadWeights {
            in_dim,
            out_dim: 1,
            w: vec![0.0; in_dim],
            b: vec![bias],
        }
    }

    fn calibration(min_edge_bps: f32, per_symbol: bool) -> crate::weights::CalibrationWeights {
        let mut symbols = std::collections::BTreeMap::new();
        if per_symbol {
            symbols.insert(
                "BTCUSDT".to_string(),
                crate::weights::SymbolCalibration {
                    n: 600,
                    hit_rate: 0.7,
                    return_bps: 12.0,
                },
            );
        }
        crate::weights::CalibrationWeights {
            margin_slope: 1.0,
            margin_intercept: 0.5,
            abs_return_slope: 0.0,
            global_hit_rate: 0.55,
            global_return_bps: 2.0,
            shrink_k: 200.0,
            min_p_dir: 0.5,
            min_expected_return_bps: min_edge_bps,
            min_hit_rate: 0.5,
            per_symbol: symbols,
        }
    }

    #[test]
    fn return_head_emits_calibrated_outputs() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut weights = sequence_weights(HOUR_MS);
        let in_dim = weights.head.in_dim;
        weights.return_head = Some(return_head(1.5, in_dim));
        weights.calibration = Some(calibration(1.0, true));
        weights.label.version = crate::seq::LABEL_VERSION;
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        let signal = batch.signals.first().expect("收益头支持时应产出信号");
        assert_eq!(signal.action, Action::Long);
        let field = |name: &str| {
            signal
                .factor_scores
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| *value)
                .unwrap_or_else(|| panic!("缺少 {name}: {:?}", signal.factor_scores))
        };
        let p_dir = field("seq.p_dir");
        let expected = field("seq.expected_return_bps");
        let hit = field("seq.hit_rate_est");
        assert!((0.5..1.0).contains(&p_dir), "p_dir={p_dir}");
        assert!((signal.score - p_dir).abs() < 1e-12);
        // 1.5 ATR 的回归输出折算成 bps 后应远高于 1bp 下限。
        assert!(expected > 1.0, "expected={expected}");
        assert!((signal.expected_edge_bps - expected).abs() < 1e-9);
        // n=600、k=200 时收缩后应落在 0.55 与 0.70 之间。
        assert!((0.55..0.70).contains(&hit), "hit={hit}");
        assert_eq!(field("seq.return_head_version"), 2.0);
    }

    #[test]
    fn negative_expected_return_abstains() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut weights = sequence_weights(HOUR_MS);
        let in_dim = weights.head.in_dim;
        weights.return_head = Some(return_head(-1.5, in_dim));
        weights.calibration = Some(calibration(1.0, false));
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        assert!(
            batch.signals.is_empty(),
            "回归头与方向相反时必须弃权: {:?}",
            batch.signals
        );
    }

    #[test]
    fn high_min_edge_abstains() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut weights = sequence_weights(HOUR_MS);
        let in_dim = weights.head.in_dim;
        weights.return_head = Some(return_head(1.5, in_dim));
        weights.calibration = Some(calibration(10_000.0, false));
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        assert!(batch.signals.is_empty(), "门槛高于预期收益时应弃权");
    }

    #[test]
    fn abs_return_slope_raises_p_dir_with_magnitude() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut calibration = calibration(1.0, false);
        calibration.abs_return_slope = 0.2;
        let mut low = sequence_weights(HOUR_MS);
        let in_dim = low.head.in_dim;
        low.return_head = Some(return_head(1.0, in_dim));
        low.calibration = Some(calibration.clone());
        let mut high = sequence_weights(HOUR_MS);
        high.return_head = Some(return_head(3.0, in_dim));
        high.calibration = Some(calibration);
        let p_dir = |weights: &crate::weights::Weights| {
            let batch = evaluate_frame_with_weights(
                &input,
                &meta::MetaParams::default(),
                Some(weights),
            )
            .unwrap();
            batch
                .signals
                .first()
                .expect("应产出信号")
                .factor_scores
                .iter()
                .find(|(name, _)| name == "seq.p_dir")
                .map(|(_, value)| *value)
                .expect("缺少 seq.p_dir")
        };
        assert!(p_dir(&high) > p_dir(&low), "幅度更大时 p_dir 应更高");
    }

    #[test]
    fn family_gate_mixes_probabilities_and_reports_scores() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut weights = sequence_weights(HOUR_MS);
        let in_dim = weights.head.in_dim;
        for name in crate::weights::FAMILY_ORDER {
            weights.heads.insert(
                name.to_string(),
                crate::weights::HeadWeights {
                    in_dim,
                    out_dim: 3,
                    w: vec![0.0; in_dim * 3],
                    b: vec![1.0, 0.0, 0.0],
                },
            );
        }
        weights.gate = Some(crate::weights::GateWeights {
            in_dim: crate::seq::CONTEXT_FEATURES + 6,
            hidden_dim: 4,
            out_dim: 6,
            w1: vec![0.0; 4 * (crate::seq::CONTEXT_FEATURES + 6)],
            b1: vec![0.0; 4],
            w2: vec![0.0; 6 * 4],
            b2: vec![0.0; 6],
        });
        weights.threshold = 0.1;
        weights.validate().unwrap();
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        let signal = batch.signals.first().expect("族头应产出信号");
        // 六个族头 logits 都是 [1,0,0]，门控全 0 → 等权；合成仍是 softmax([1,0,0])。
        let expected = (1.0f32.exp() / (1.0f32.exp() + 2.0)) as f64;
        assert!((signal.score - expected).abs() < 1e-6, "{}", signal.score);
        let gate_sum: f64 = crate::weights::FAMILY_ORDER
            .iter()
            .map(|name| {
                signal
                    .factor_scores
                    .iter()
                    .find(|(key, _)| key == &format!("gate.{name}"))
                    .map(|(_, value)| *value)
                    .expect("缺少 gate 字段")
            })
            .sum();
        assert!((gate_sum - 1.0).abs() < 1e-5, "{gate_sum}");
        assert!(signal
            .factor_scores
            .iter()
            .any(|(key, _)| key == "family.momentum.p_up"));
    }

    #[test]
    fn legacy_weights_have_no_calibrated_fields() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let weights = sequence_weights(HOUR_MS);
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        let signal = &batch.signals[0];
        assert!(signal
            .factor_scores
            .iter()
            .all(|(name, _)| !name.starts_with("seq.p_dir")
                && name != "seq.expected_return_bps"
                && name != "seq.hit_rate_est"));
        assert_eq!(signal.score, signal.factor_scores.iter()
            .find(|(name, _)| name == "seq.p_up")
            .map(|(_, value)| *value)
            .unwrap());
    }

    #[test]
    fn calibrated_weights_threshold_on_directional_ratio() {
        let prices: Vec<f64> = (0..130).map(|index| 100.0 * 1.002f64.powi(index)).collect();
        let input = frame_with_interval(
            vec![symbol_with_interval("BTCUSDT", &prices, HOUR_MS)],
            HOUR_MS,
        );
        let mut weights = sequence_weights(HOUR_MS);
        weights.threshold = 0.55;
        weights.class_scale = Some([1.0, 1.0, 1.0]);
        weights.class_bias = Some([-2.0, -2.0, 2.0]);
        let batch =
            evaluate_frame_with_weights(&input, &meta::MetaParams::default(), Some(&weights))
                .unwrap();
        let signal = batch.signals.first().expect("校准权重仍应产出方向信号");
        assert_eq!(signal.action, Action::Long);
        let p_up = signal
            .factor_scores
            .iter()
            .find(|(name, _)| name == "seq.p_up")
            .map(|(_, value)| *value)
            .unwrap();
        assert!(p_up < 0.55, "绝对方向概率应被 p_flat 压低: {p_up}");
        assert!(signal.score >= 0.55);
    }
}
