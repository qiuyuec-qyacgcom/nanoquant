//! 点时特征纯函数：只依赖 `nanoquant-model-sdk`，不引用主 crate 其它模块。
//!
//! `tests/feature_leakage.rs` 通过 `#[path]` 直接引入本文件，因此这里的函数
//! 必须保持无副作用、无全局状态，并且不能读取系统当前时间。

use std::collections::BTreeMap;

use nanoquant_model_sdk::Bar;

/// 只保留已收盘 bar：`close_time <= as_of_ms`。
///
/// 返回 `(保留的 bar, 被丢弃的未来 bar 数)`；丢弃数用于审计，
/// 调用方不得把未来 bar 静默混入特征帧。
pub fn closed_bars(bars: &[Bar], as_of_ms: i64) -> (Vec<Bar>, usize) {
    let mut kept = Vec::with_capacity(bars.len());
    let mut dropped = 0;
    for bar in bars {
        if bar.close_time <= as_of_ms {
            kept.push(bar.clone());
        } else {
            dropped += 1;
        }
    }
    (kept, dropped)
}

/// 全市场截面排名：输出 `[0,1]` 分位，1 表示最强。
///
/// - 非有限值视为缺失，不参与排名，也不出现在结果里；
/// - 只有一个有效标的时给中性 0.5；
/// - 相同值共享平均分位，避免按符号顺序制造虚假差异。
pub fn cross_section_rank(values: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut valid: Vec<(&String, f64)> = values
        .iter()
        .filter(|(_, value)| value.is_finite())
        .map(|(symbol, value)| (symbol, *value))
        .collect();
    valid.sort_by(|left, right| left.1.total_cmp(&right.1));
    let count = valid.len();
    let mut ranked = BTreeMap::new();
    let mut index = 0;
    while index < count {
        let mut end = index + 1;
        while end < count && valid[end].1 == valid[index].1 {
            end += 1;
        }
        let rank = if count == 1 {
            0.5
        } else {
            let midpoint = (index as f64 + (end - 1) as f64) / 2.0;
            midpoint / (count - 1) as f64
        };
        for (symbol, _) in &valid[index..end] {
            ranked.insert((*symbol).clone(), rank);
        }
        index = end;
    }
    ranked
}

/// 全市场截面 z-score。
///
/// 有效样本少于 3 个或标准差近零时返回空映射，调用方按「无法标准化」处理，
/// 不允许用 0 冒充有效值。异常值保留原值计算，由调用方决定是否裁剪。
pub fn cross_section_zscore(values: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let valid: Vec<f64> = values
        .values()
        .copied()
        .filter(|value| value.is_finite())
        .collect();
    let count = valid.len();
    if count < 3 {
        return BTreeMap::new();
    }
    let mean = valid.iter().sum::<f64>() / count as f64;
    let variance = valid
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / count as f64;
    let deviation = variance.sqrt();
    if !deviation.is_finite() || deviation <= f64::EPSILON {
        return BTreeMap::new();
    }
    values
        .iter()
        .filter(|(_, value)| value.is_finite())
        .map(|(symbol, value)| (symbol.clone(), (value - mean) / deviation))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(close_time: i64) -> Bar {
        Bar {
            open_time: close_time - 3_600_000,
            close_time,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.0,
            volume: 1.0,
        }
    }

    #[test]
    fn closed_bars_drops_every_future_bar() {
        let bars = vec![bar(1_000), bar(2_000), bar(3_000)];
        let (kept, dropped) = closed_bars(&bars, 2_000);
        assert_eq!(dropped, 1);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|bar| bar.close_time <= 2_000));
    }

    #[test]
    fn cross_section_rank_spans_zero_to_one_and_handles_ties() {
        let values = BTreeMap::from([
            ("A".to_string(), 1.0),
            ("B".to_string(), 2.0),
            ("C".to_string(), 2.0),
            ("D".to_string(), 3.0),
            ("MISSING".to_string(), f64::NAN),
        ]);
        let ranked = cross_section_rank(&values);
        assert_eq!(ranked.len(), 4);
        assert!(!ranked.contains_key("MISSING"));
        assert_eq!(ranked["A"], 0.0);
        assert!((ranked["B"] - 0.5).abs() < 1e-9);
        assert_eq!(ranked["B"], ranked["C"]);
        assert_eq!(ranked["D"], 1.0);
    }

    #[test]
    fn single_symbol_rank_is_neutral() {
        let ranked = cross_section_rank(&BTreeMap::from([("ONLY".to_string(), 9.0)]));
        assert_eq!(ranked["ONLY"], 0.5);
    }

    #[test]
    fn zscore_requires_enough_samples_and_non_zero_spread() {
        assert!(cross_section_zscore(&BTreeMap::from([
            ("A".to_string(), 1.0),
            ("B".to_string(), 2.0),
        ]))
        .is_empty());
        assert!(cross_section_zscore(&BTreeMap::from([
            ("A".to_string(), 1.0),
            ("B".to_string(), 1.0),
            ("C".to_string(), 1.0),
        ]))
        .is_empty());
        let z = cross_section_zscore(&BTreeMap::from([
            ("A".to_string(), 1.0),
            ("B".to_string(), 2.0),
            ("C".to_string(), 3.0),
        ]));
        assert!(z["A"] < 0.0);
        assert!(z["C"] > 0.0);
        assert!(z["B"].abs() < 1e-9);
    }
}
