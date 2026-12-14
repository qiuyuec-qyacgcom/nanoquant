//! 证据插件接口：把「策略」与「因子」统一成模型可消费的证据单元。
//!
//! 设计目标：
//! 1. 信号模型内部运行全部策略与因子，产出统一证据向量；
//! 2. 新增策略/因子只需实现 [`EvidencePlugin`] 并注册，或写一条 JSON 声明（见 `declarative`）；
//! 3. 每个证据都带可用性与置信度，模型按置信度加权，缺失输入不会被当作 0 参与计算。

use std::collections::{BTreeMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};

use serde::{Deserialize, Serialize};

use crate::CandleSnapshot;

/// 插件声明格式版本；不兼容变更时递增。
pub const PLUGIN_API_VERSION: u32 = 1;

/// 证据种类：规则策略或连续因子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Strategy,
    Factor,
}

/// 插件参数：扁平 `键 → 数值`。键约定 `<插件名>.<参数名>`。
pub type PluginParams = BTreeMap<String, f64>;

static EMPTY_EXTRAS: BTreeMap<String, f64> = BTreeMap::new();

/// 单标的在某一时刻的全部可用输入。
///
/// 所有 `Option` 字段的 `None` 都表示数据缺失；插件必须按缺失降权，不得当作 0。
#[derive(Debug, Clone)]
pub struct PluginInput<'a> {
    pub symbol: &'a str,
    /// 主周期已收盘 K 线，按时间升序。
    pub candles: &'a [CandleSnapshot],
    /// 4 小时已收盘 K 线，按时间升序；可为空。
    pub candles_4h: &'a [CandleSnapshot],
    pub interval_hours: f64,
    /// 当前时间（秒）；回测时为 bar 收盘时间。
    pub now_sec: i64,
    pub atr_pct: f64,
    pub vol_ratio: f64,
    pub range_pos_24h: f64,
    pub prior_24h_trend_pct: f64,
    pub return_24h_pct: Option<f64>,
    pub atr_pct_24h: Option<f64>,
    pub btc_return_24h: Option<f64>,
    pub breadth_pct: Option<f64>,
    pub universe_size: usize,
    pub vol_rank: Option<f64>,
    pub cross_section_rank: Option<f64>,
    pub cross_section_zscore: Option<f64>,
    pub funding_rate: Option<f64>,
    pub funding_percentile: Option<f64>,
    pub oi_change_pct: Option<f64>,
    pub quote_volume_24h: Option<f64>,
    pub spread_bps: Option<f64>,
    pub book_imbalance: Option<f64>,
    /// 主动买卖差占总量比例，`[-1,1]`。
    pub taker_delta: Option<f64>,
    pub cvd_usd: Option<f64>,
    pub depth_usd: Option<f64>,
    pub listing_age_days: Option<f64>,
    pub atr_percentile: Option<f64>,
    pub bb_width_percentile: Option<f64>,
    /// 市场状态：`neutral` / `risk_on` / `risk_off`。
    pub market_regime: &'a str,
    /// 标的级扩展输入（键 → 数值），如 `vpin`、`taker_delta_usd`、`news_score`。
    pub extras: &'a BTreeMap<String, f64>,
    /// 市场级扩展输入，如 `fear_greed`、`basis_pct`、宏观指标。
    pub market_extras: &'a BTreeMap<String, f64>,
    /// 最近 5 分钟 footprint 的前几档主动买卖成交额；帧未携带时为空。
    pub footprint: &'a [crate::FootprintLevel],
}

impl<'a> PluginInput<'a> {
    /// 最小输入：只有 K 线与时间，其余全部按缺失处理。
    pub fn new(
        symbol: &'a str,
        candles: &'a [CandleSnapshot],
        candles_4h: &'a [CandleSnapshot],
        interval_hours: f64,
        now_sec: i64,
    ) -> Self {
        Self {
            symbol,
            candles,
            candles_4h,
            interval_hours,
            now_sec,
            atr_pct: 0.0,
            vol_ratio: 0.0,
            range_pos_24h: 0.5,
            prior_24h_trend_pct: 0.0,
            return_24h_pct: None,
            atr_pct_24h: None,
            btc_return_24h: None,
            breadth_pct: None,
            universe_size: 1,
            vol_rank: None,
            cross_section_rank: None,
            cross_section_zscore: None,
            funding_rate: None,
            funding_percentile: None,
            oi_change_pct: None,
            quote_volume_24h: None,
            spread_bps: None,
            book_imbalance: None,
            taker_delta: None,
            cvd_usd: None,
            depth_usd: None,
            listing_age_days: None,
            atr_percentile: None,
            bb_width_percentile: None,
            market_regime: "neutral",
            extras: &EMPTY_EXTRAS,
            market_extras: &EMPTY_EXTRAS,
            footprint: &[],
        }
    }
}

/// 单个证据的输出。
///
/// - `score`：有符号观点，`[-1,1]`，正为看多；
/// - `confidence`：置信度，`[0,1]`；0 表示「无观点」（规则未触发或强度不足）；
/// - `available`：`false` 表示所需输入缺失，模型必须屏蔽该证据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginOutput {
    pub available: bool,
    pub score: f64,
    pub confidence: f64,
    pub reason: String,
    pub features: Vec<(String, f64)>,
}

impl PluginOutput {
    pub fn new(score: f64, confidence: f64, reason: impl Into<String>) -> Self {
        let score = if score.is_finite() {
            score.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let confidence = if confidence.is_finite() {
            confidence.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            available: true,
            score,
            confidence,
            reason: reason.into(),
            features: Vec::new(),
        }
    }

    /// 可用但无观点：规则未触发或强度不足。
    pub fn neutral(reason: impl Into<String>) -> Self {
        Self {
            available: true,
            score: 0.0,
            confidence: 0.0,
            reason: reason.into(),
            features: Vec::new(),
        }
    }

    /// 输入缺失：模型必须屏蔽。
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            score: 0.0,
            confidence: 0.0,
            reason: reason.into(),
            features: Vec::new(),
        }
    }

    pub fn with_features(mut self, features: Vec<(String, f64)>) -> Self {
        self.features = features;
        self
    }

    /// 是否带有效观点：可用且置信度为正。
    pub fn has_opinion(&self) -> bool {
        self.available && self.confidence > 0.0
    }
}

/// 证据插件。一个插件可以产出多个具名证据。
///
/// 插件必须是确定性的：同一输入与参数必须给出同一输出，训练与推理共用同一实现。
pub trait EvidencePlugin: Send + Sync {
    /// 插件名；同时是参数键前缀。
    fn name(&self) -> String;
    fn kind(&self) -> PluginKind;
    fn family(&self) -> String;
    /// 产出的证据名列表；注册时用于查重。
    fn outputs(&self) -> Vec<String>;
    /// 对单标的求值。
    fn evaluate_many(
        &self,
        input: &PluginInput<'_>,
        params: &PluginParams,
    ) -> Vec<(String, PluginOutput)>;
}

/// 插件注册表：按注册顺序保存插件，并保证证据名全局唯一。
#[derive(Default)]
pub struct PluginRegistry {
    plugins: Vec<Box<dyn EvidencePlugin>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
        }
    }

    /// 注册插件；证据名与已有插件重复时返回错误。
    pub fn register(&mut self, plugin: Box<dyn EvidencePlugin>) -> Result<(), String> {
        let mut seen: HashSet<String> = self.outputs().into_iter().collect();
        for name in plugin.outputs() {
            if name.trim().is_empty() {
                return Err("插件产出了空证据名".to_string());
            }
            if !seen.insert(name.clone()) {
                return Err(format!("证据名重复: {name}"));
            }
        }
        self.plugins.push(plugin);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn plugin_names(&self) -> Vec<String> {
        self.plugins.iter().map(|plugin| plugin.name()).collect()
    }

    /// 全部证据名，按注册顺序。
    pub fn outputs(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|plugin| plugin.outputs())
            .collect()
    }

    /// 对单标的求全部证据；插件异常被隔离为「不可用」，不会中断模型进程。
    pub fn evaluate(
        &self,
        input: &PluginInput<'_>,
        params: &PluginParams,
    ) -> Vec<(String, PluginOutput)> {
        let mut out = Vec::new();
        for plugin in &self.plugins {
            out.extend(run_plugin(plugin.as_ref(), input, params));
        }
        out
    }

    /// 按给定顺序取证据；未注册的证据按「不可用」处理。
    pub fn evaluate_named(
        &self,
        input: &PluginInput<'_>,
        params: &PluginParams,
        names: &[String],
    ) -> Vec<PluginOutput> {
        let mut map: BTreeMap<String, PluginOutput> = BTreeMap::new();
        for (name, output) in self.evaluate(input, params) {
            map.insert(name, output);
        }
        names
            .iter()
            .map(|name| {
                map.remove(name)
                    .unwrap_or_else(|| PluginOutput::unavailable("插件未注册"))
            })
            .collect()
    }
}

fn run_plugin(
    plugin: &dyn EvidencePlugin,
    input: &PluginInput<'_>,
    params: &PluginParams,
) -> Vec<(String, PluginOutput)> {
    match catch_unwind(AssertUnwindSafe(|| plugin.evaluate_many(input, params))) {
        Ok(outputs) => outputs,
        Err(_) => plugin
            .outputs()
            .into_iter()
            .map(|name| (name, PluginOutput::unavailable("插件执行异常")))
            .collect(),
    }
}

/// 把 JSON 对象的顶层数值字段摊平成 `(名, 值)`，供诊断输出使用。
pub fn flatten_features(value: &serde_json::Value) -> Vec<(String, f64)> {
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter_map(|(key, item)| {
                    item.as_f64()
                        .filter(|value| value.is_finite())
                        .map(|value| (key.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed {
        name: &'static str,
        output_name: &'static str,
        score: f64,
        panic: bool,
    }

    impl EvidencePlugin for Fixed {
        fn name(&self) -> String {
            self.name.to_string()
        }
        fn kind(&self) -> PluginKind {
            PluginKind::Factor
        }
        fn family(&self) -> String {
            "test".to_string()
        }
        fn outputs(&self) -> Vec<String> {
            vec![self.output_name.to_string()]
        }
        fn evaluate_many(
            &self,
            _input: &PluginInput<'_>,
            _params: &PluginParams,
        ) -> Vec<(String, PluginOutput)> {
            if self.panic {
                panic!("boom");
            }
            vec![(
                self.output_name.to_string(),
                PluginOutput::new(self.score, 0.8, "fixed"),
            )]
        }
    }

    fn input() -> PluginInput<'static> {
        PluginInput::new("BTCUSDT", &[], &[], 1.0, 0)
    }

    #[test]
    fn output_clamps_and_marks_missing() {
        let output = PluginOutput::new(3.0, f64::NAN, "x");
        assert_eq!(output.score, 1.0);
        assert_eq!(output.confidence, 0.0);
        assert!(output.available);
        assert!(!output.has_opinion());
        assert!(!PluginOutput::unavailable("x").available);
        assert!(!PluginOutput::neutral("x").has_opinion());
    }

    #[test]
    fn registry_rejects_duplicate_evidence_names() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Box::new(Fixed {
                name: "a",
                output_name: "x.a",
                score: 0.5,
                panic: false,
            }))
            .unwrap();
        let error = registry
            .register(Box::new(Fixed {
                name: "b",
                output_name: "x.a",
                score: -0.5,
                panic: false,
            }))
            .unwrap_err();
        assert!(error.contains("重复"), "{error}");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn evaluate_named_follows_requested_order_and_marks_unknown() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Box::new(Fixed {
                name: "a",
                output_name: "x.a",
                score: 0.5,
                panic: false,
            }))
            .unwrap();
        let names = vec!["x.missing".to_string(), "x.a".to_string()];
        let outputs = registry.evaluate_named(&input(), &PluginParams::new(), &names);
        assert!(!outputs[0].available);
        assert_eq!(outputs[1].score, 0.5);
    }

    #[test]
    fn plugin_panic_is_isolated_as_unavailable() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Box::new(Fixed {
                name: "a",
                output_name: "x.a",
                score: 0.5,
                panic: true,
            }))
            .unwrap();
        let outputs = registry.evaluate(&input(), &PluginParams::new());
        assert_eq!(outputs.len(), 1);
        assert!(!outputs[0].1.available);
    }

    #[test]
    fn flatten_features_keeps_finite_numbers_only() {
        let value = serde_json::json!({"a": 1.5, "b": "text", "c": null, "d": 2.0});
        let flat = flatten_features(&value);
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0], ("a".to_string(), 1.5));
    }
}
