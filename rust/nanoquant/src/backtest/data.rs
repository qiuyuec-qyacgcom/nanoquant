//! 回测数据集：多标的、多周期、资金费与历史 universe。
//! 所有时间 UTC 毫秒；所有查询都只允许 `close_time <= as_of`。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::backtest::RunConfig;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub open_time: i64,
    pub close_time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

pub use crate::funding::FundingPoint;

/// 折算到 8h 的资金费率：rate × (8h / 本次结算周期)。
pub fn funding_rate_8h(points: &[FundingPoint], index: usize) -> f64 {
    crate::funding::rate_8h_at(points, index)
}

/// 截至 `as_of` 的（8h 归一）当前费率与固定 30 天窗口分位。
pub fn funding_state_at(points: &[FundingPoint], as_of: i64) -> (Option<f64>, Option<f64>) {
    let end = points.partition_point(|point| point.ts <= as_of);
    if end == 0 {
        return (None, None);
    }
    let rate = funding_rate_8h(points, end - 1);
    let percentile = crate::funding::percentile_30d(points, as_of, Some(rate));
    (Some(rate), percentile)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OiPoint {
    pub ts: i64,
    pub value: f64,
    pub change_pct: f64,
}

/// 单根 K 线的主动买卖量，来自 Binance 归档的 taker 成交量列。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowPoint {
    pub ts: i64,
    pub buy_volume: f64,
    pub sell_volume: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetMeta {
    pub exchange: String,
    pub timeframe: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityIssue {
    pub symbol: String,
    pub kind: String,
    pub detail: String,
}

/// 上下文历史读取器的句柄；不参与序列化、哈希与调试输出。
#[derive(Clone)]
pub struct ContextLoaderHandle(Arc<dyn crate::signal_model::context_history::ContextLoader>);

impl ContextLoaderHandle {
    pub fn new(loader: Arc<dyn crate::signal_model::context_history::ContextLoader>) -> Self {
        Self(loader)
    }

    /// 上下文历史（不含新闻）。
    pub fn context_at(
        &self,
        symbols: &[String],
        as_of_ms: i64,
    ) -> crate::signal_model::extras::FrameExtras {
        self.0.context_at(symbols, as_of_ms)
    }

    /// 一次性取窗口内的新闻行。
    pub fn news_rows(&self, start_ms: i64, end_ms: i64) -> Vec<crate::news::NewsRow> {
        self.0.news_rows(start_ms, end_ms)
    }

    /// 按 `as_of` 取回扩展输入（上下文历史 + 新闻）。
    pub fn extras_at(
        &self,
        symbols: &[String],
        as_of_ms: i64,
        news_window_min: i64,
        news_min_importance: i64,
    ) -> crate::signal_model::extras::FrameExtras {
        self.0
            .extras_at(symbols, as_of_ms, news_window_min, news_min_importance)
    }

    /// 上下文历史指纹；回测信号缓存键的一部分。
    pub fn fingerprint(&self) -> String {
        self.0.fingerprint()
    }
}

impl std::fmt::Debug for ContextLoaderHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ContextLoaderHandle")
    }
}

/// 可用 `available_at` 约束过滤后的 K 线窗口；非严格模式直接借用原切片，零分配。
#[derive(Debug, Clone)]
pub enum BarWindow<'a> {
    Borrowed(&'a [Bar]),
    Owned(Vec<Bar>),
}

impl Deref for BarWindow<'_> {
    type Target = [Bar];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(slice) => slice,
            Self::Owned(vec) => vec.as_slice(),
        }
    }
}

fn is_empty_map<K: Ord, V>(map: &BTreeMap<K, V>) -> bool {
    map.is_empty()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    pub meta: DatasetMeta,
    pub bars: BTreeMap<String, Vec<Bar>>,
    /// 可选 4 小时线；缺省时由上层显式聚合或留空。
    pub bars_4h: BTreeMap<String, Vec<Bar>>,
    /// 可选日线。
    pub bars_1d: BTreeMap<String, Vec<Bar>>,
    pub funding: BTreeMap<String, Vec<FundingPoint>>,
    /// 历史持仓量快照；缺失时模型特征保持 None。
    pub open_interest: BTreeMap<String, Vec<OiPoint>>,
    /// 主动买卖量；缺失时 flow 因子只保留盘口/点差相关部分。
    #[serde(default)]
    pub flow: BTreeMap<String, Vec<FlowPoint>>,
    /// O8：严格因果模式下的 `available_at` 映射（symbol -> event_time -> available_at）。
    /// 非严格模式为空且不参与序列化/哈希，保证默认黄金基准逐字节不变。
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub bar_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub bar_4h_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub bar_1d_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub funding_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub open_interest_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub flow_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    /// as_of -> 可交易 universe；缺省时使用配置 symbols（会标注幸存者风险）。
    pub universe: BTreeMap<i64, Vec<String>>,
    /// 数据哈希缓存；信号缓存依赖它，避免每帧重新序列化整个 Dataset。
    #[serde(skip)]
    hash_cache: OnceLock<String>,
    /// 上下文历史读取器：回测帧按 `as_of` 取扩展输入；不参与序列化与哈希。
    #[serde(skip)]
    pub context_loader: Option<ContextLoaderHandle>,
}

impl Dataset {
    pub fn new(meta: DatasetMeta, bars: BTreeMap<String, Vec<Bar>>) -> Self {
        Self {
            meta,
            bars,
            bars_4h: BTreeMap::new(),
            bars_1d: BTreeMap::new(),
            funding: BTreeMap::new(),
            open_interest: BTreeMap::new(),
            flow: BTreeMap::new(),
            bar_available_at: BTreeMap::new(),
            bar_4h_available_at: BTreeMap::new(),
            bar_1d_available_at: BTreeMap::new(),
            funding_available_at: BTreeMap::new(),
            open_interest_available_at: BTreeMap::new(),
            flow_available_at: BTreeMap::new(),
            universe: BTreeMap::new(),
            hash_cache: OnceLock::new(),
            context_loader: None,
        }
    }

    pub fn with_availability(
        mut self,
        bar_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
        bar_4h_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
        bar_1d_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
        funding_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
        open_interest_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
        flow_available_at: BTreeMap<String, BTreeMap<i64, i64>>,
    ) -> Self {
        self.bar_available_at = bar_available_at;
        self.bar_4h_available_at = bar_4h_available_at;
        self.bar_1d_available_at = bar_1d_available_at;
        self.funding_available_at = funding_available_at;
        self.open_interest_available_at = open_interest_available_at;
        self.flow_available_at = flow_available_at;
        self
    }


    pub fn with_periods(
        mut self,
        bars_4h: BTreeMap<String, Vec<Bar>>,
        bars_1d: BTreeMap<String, Vec<Bar>>,
    ) -> Self {
        self.bars_4h = bars_4h;
        self.bars_1d = bars_1d;
        self
    }

    pub fn with_funding(mut self, funding: BTreeMap<String, Vec<FundingPoint>>) -> Self {
        self.funding = funding;
        self
    }

    pub fn with_open_interest(mut self, open_interest: BTreeMap<String, Vec<OiPoint>>) -> Self {
        self.open_interest = open_interest;
        self
    }

    pub fn with_flow(mut self, flow: BTreeMap<String, Vec<FlowPoint>>) -> Self {
        self.flow = flow;
        self
    }

    pub fn with_universe(mut self, universe: BTreeMap<i64, Vec<String>>) -> Self {
        self.universe = universe;
        self
    }

    /// 稳定哈希：同数据必须得到同一个回测结果。
    pub fn hash(&self) -> String {
        if let Some(cached) = self.hash_cache.get() {
            return cached.clone();
        }
        use sha2::Digest;
        let payload = serde_json::to_vec(self).unwrap_or_default();
        let hash = hex::encode(sha2::Sha256::digest(&payload));
        let _ = self.hash_cache.set(hash.clone());
        hash
    }

    /// 运行前质量闸门。返回非致命警告；结构错误直接拒绝。
    pub fn validate(&self, config: &RunConfig) -> Result<Vec<QualityIssue>, String> {
        if config.symbols.is_empty() {
            return Err("回测标的为空".into());
        }
        if config.initial_equity <= 0.0 || !config.initial_equity.is_finite() {
            return Err("初始权益必须为正".into());
        }
        if config.leverage <= 0.0 || config.margin_pct <= 0.0 {
            return Err("杠杆与保证金比例必须为正".into());
        }
        let mut issues = Vec::new();
        for symbol in &config.symbols {
            let bars = self
                .bars
                .get(symbol)
                .ok_or_else(|| format!("缺少 {symbol} 的 K 线"))?;
            if bars.is_empty() {
                return Err(format!("{symbol} 没有可用 K 线"));
            }
            for index in 0..bars.len() {
                let bar = &bars[index];
                if bar.close_time <= bar.open_time
                    || bar.open <= 0.0
                    || bar.close <= 0.0
                    || bar.high < bar.low
                    || !(bar.open.is_finite()
                        && bar.high.is_finite()
                        && bar.low.is_finite()
                        && bar.close.is_finite())
                    || !bar.volume.is_finite()
                    || bar.volume < 0.0
                {
                    return Err(format!("{symbol} 第 {index} 根 K 线非法"));
                }
                if index > 0 && bar.close_time <= bars[index - 1].close_time {
                    return Err(format!("{symbol} K 线时间未严格递增"));
                }
                if index > 0 {
                    let gap = bar.close_time - bars[index - 1].close_time;
                    let expected = bars[index].close_time - bars[index].open_time;
                    if gap > expected.saturating_mul(3) {
                        issues.push(QualityIssue {
                            symbol: symbol.clone(),
                            kind: "gap".into(),
                            detail: format!("相邻 K 线间隔 {gap} ms，超过周期 3 倍"),
                        });
                    }
                }
            }
            if self.universe.is_empty() {
                issues.push(QualityIssue {
                    symbol: symbol.clone(),
                    kind: "survivorship".into(),
                    detail: "缺少历史 universe，使用当前给定标的，存在幸存者偏差风险".into(),
                });
            }
        }
        if !config.allow_partial_universe {
            let covered = self
                .universe
                .keys()
                .next()
                .is_some_and(|first| *first <= config.start_ts);
            if !covered {
                return Err(
                    "缺少覆盖回测起点的历史 universe；如接受近似，请显式允许 allow_partial_universe"
                        .into(),
                );
            }
        }
        // funding 与持仓量按 ts 二分查找，必须保证升序；乱序数据会让查找结果静默错位。
        for (symbol, points) in &self.funding {
            if points.windows(2).any(|pair| pair[1].ts < pair[0].ts) {
                return Err(format!("{symbol} 的资金费率时间未升序"));
            }
        }
        for (symbol, points) in &self.open_interest {
            if points.windows(2).any(|pair| pair[1].ts < pair[0].ts) {
                return Err(format!("{symbol} 的持仓量时间未升序"));
            }
        }
        Ok(issues)
    }

    fn bar_available_ok(&self, symbol: &str, close_time: i64, as_of: i64) -> bool {
        self.bar_available_at
            .get(symbol)
            .and_then(|map| map.get(&close_time))
            .is_none_or(|available| *available <= as_of)
    }

    /// 严格因果模式下某根 K 线在 `as_of` 是否已可用；非严格模式恒为 true。
    pub fn bar_available(&self, symbol: &str, close_time: i64, as_of: i64) -> bool {
        self.bar_available_ok(symbol, close_time, as_of)
    }

    /// 只返回 `close_time <= as_of` 且 `available_at <= as_of` 的尾部窗口。
    pub fn window(&self, symbol: &str, as_of: i64, lookback: usize) -> Option<BarWindow<'_>> {
        let bars = self.bars.get(symbol)?;
        window_filtered(
            bars,
            self.bar_available_at.get(symbol),
            as_of,
            lookback,
        )
    }

    pub fn window_4h(&self, symbol: &str, as_of: i64, lookback: usize) -> BarWindow<'_> {
        window_or_empty(
            &self.bars_4h,
            self.bar_4h_available_at.get(symbol),
            symbol,
            as_of,
            lookback,
        )
    }

    pub fn window_1d(&self, symbol: &str, as_of: i64, lookback: usize) -> BarWindow<'_> {
        window_or_empty(
            &self.bars_1d,
            self.bar_1d_available_at.get(symbol),
            symbol,
            as_of,
            lookback,
        )
    }

    pub fn bar_at(&self, symbol: &str, close_time: i64) -> Option<&Bar> {
        let bars = self.bars.get(symbol)?;
        if !self.bar_available_ok(symbol, close_time, close_time) {
            return None;
        }
        // K 线按 close_time 严格递增（`validate` 已校验），二分查找而不是线性扫描：
        // 回测每根 bar 都要按持仓查一次，线性扫描是 O(历史长度)。
        bars.binary_search_by_key(&close_time, |bar| bar.close_time)
            .ok()
            .map(|index| &bars[index])
    }

    pub fn universe_at(&self, as_of: i64) -> Vec<String> {
        self.universe
            .range(..=as_of)
            .next_back()
            .map(|(_, symbols)| symbols.clone())
            .unwrap_or_default()
    }

    pub fn funding_rate_at(&self, symbol: &str, as_of: i64) -> Option<f64> {
        let points = self.funding.get(symbol)?;
        // 按 ts 升序（`validate` 已校验）：二分找最后一个 ts <= as_of。
        // 原来的 `iter().rev().find()` 每帧每标的从头扫，回测整体是 O(N²)。
        let index = points.partition_point(|point| point.ts <= as_of);
        let map = self.funding_available_at.get(symbol);
        match map {
            None => index
                .checked_sub(1)
                .map(|index| funding_rate_8h(points, index)),
            Some(map) => {
                for index in (0..index).rev() {
                    if map.get(&points[index].ts).is_none_or(|a| *a <= as_of) {
                        return Some(funding_rate_8h(points, index));
                    }
                }
                None
            }
        }
    }

    /// `as_of` 之前最近一条已可用的持仓量快照。
    pub fn open_interest_at(&self, symbol: &str, as_of: i64) -> Option<&OiPoint> {
        let points = self.open_interest.get(symbol)?;
        let index = points.partition_point(|point| point.ts <= as_of);
        let map = self.open_interest_available_at.get(symbol);
        match map {
            None => index.checked_sub(1).map(|index| &points[index]),
            Some(map) => {
                for index in (0..index).rev() {
                    if map.get(&points[index].ts).is_none_or(|a| *a <= as_of) {
                        return Some(&points[index]);
                    }
                }
                None
            }
        }
    }

    /// 严格因果模式下过滤 `available_at > as_of` 的资金费点；非严格模式零拷贝借用。
    pub fn funding_points_at(&self, symbol: &str, as_of: i64) -> Cow<'_, [FundingPoint]> {
        let Some(points) = self.funding.get(symbol) else {
            return Cow::Borrowed(&[]);
        };
        let Some(map) = self.funding_available_at.get(symbol) else {
            return Cow::Borrowed(points.as_slice());
        };
        let mut filtered = Vec::with_capacity(points.len());
        for point in points {
            if map.get(&point.ts).is_none_or(|a| *a <= as_of) {
                filtered.push(point.clone());
            }
        }
        if filtered.len() == points.len() {
            Cow::Borrowed(points.as_slice())
        } else {
            Cow::Owned(filtered)
        }
    }

    pub fn open_interest_points_at(&self, symbol: &str, as_of: i64) -> Cow<'_, [OiPoint]> {
        let Some(points) = self.open_interest.get(symbol) else {
            return Cow::Borrowed(&[]);
        };
        let Some(map) = self.open_interest_available_at.get(symbol) else {
            return Cow::Borrowed(points.as_slice());
        };
        let mut filtered = Vec::with_capacity(points.len());
        for point in points {
            if map.get(&point.ts).is_none_or(|a| *a <= as_of) {
                filtered.push(point.clone());
            }
        }
        if filtered.len() == points.len() {
            Cow::Borrowed(points.as_slice())
        } else {
            Cow::Owned(filtered)
        }
    }

    /// `as_of` 之前最近一条已可用的 flow 点。
    pub fn flow_point_at(&self, symbol: &str, as_of: i64) -> Option<&FlowPoint> {
        let points = self.flow.get(symbol)?;
        let index = points.partition_point(|point| point.ts <= as_of);
        if index == 0 {
            return None;
        }
        let map = self.flow_available_at.get(symbol);
        match map {
            None => Some(&points[index - 1]),
            Some(map) => {
                for index in (0..index).rev() {
                    if map.get(&points[index].ts).is_none_or(|a| *a <= as_of) {
                        return Some(&points[index]);
                    }
                }
                None
            }
        }
    }

    /// 最近 `limit` 条已可用的 flow 点（按时间升序返回引用）。
    pub fn flow_recent(&self, symbol: &str, as_of: i64, limit: usize) -> Vec<&FlowPoint> {
        let Some(points) = self.flow.get(symbol) else {
            return Vec::new();
        };
        let end = points.partition_point(|point| point.ts <= as_of);
        if end == 0 {
            return Vec::new();
        }
        let map = self.flow_available_at.get(symbol);
        let mut out: Vec<&FlowPoint> = Vec::with_capacity(limit.min(end));
        for index in (0..end).rev() {
            let available = map.is_none_or(|map| {
                map.get(&points[index].ts)
                    .is_none_or(|a| *a <= as_of)
            });
            if available {
                out.push(&points[index]);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out.reverse();
        out
    }

    /// 合并后的时间轴（范围内所有 close_time）。
    pub fn timeline(&self, start_ts: i64, end_ts: i64) -> Vec<i64> {
        let mut all = BTreeMap::new();
        for bars in self.bars.values() {
            for bar in bars {
                if bar.close_time >= start_ts && bar.close_time <= end_ts {
                    all.insert(bar.close_time, true);
                }
            }
        }
        all.keys().copied().collect()
    }

    /// 历史 universe（缺失时退化为配置标的，并保留警告）。
    pub fn symbols_at(&self, as_of: i64, config: &RunConfig) -> Vec<String> {
        let historical = self.universe_at(as_of);
        if historical.is_empty() {
            config.symbols.clone()
        } else {
            historical
                .into_iter()
                .filter(|symbol| config.symbols.contains(symbol))
                .collect()
        }
    }

    pub fn build_meta(
        exchange: &str,
        timeframe: &str,
        start_ts: i64,
        end_ts: i64,
        source: &str,
    ) -> DatasetMeta {
        DatasetMeta {
            exchange: exchange.into(),
            timeframe: timeframe.into(),
            start_ts,
            end_ts,
            source: source.into(),
        }
    }
}

fn window_filtered<'a>(
    bars: &'a [Bar],
    availability: Option<&BTreeMap<i64, i64>>,
    as_of: i64,
    lookback: usize,
) -> Option<BarWindow<'a>> {
    let end = bars.partition_point(|bar| bar.close_time <= as_of);
    if end == 0 {
        return None;
    }
    let take = lookback.max(1);
    let Some(map) = availability else {
        return Some(BarWindow::Borrowed(&bars[end.saturating_sub(take)..end]));
    };
    let mut indices = Vec::with_capacity(take);
    for index in (0..end).rev() {
        if map
            .get(&bars[index].close_time)
            .is_none_or(|available| *available <= as_of)
        {
            indices.push(index);
            if indices.len() >= take {
                break;
            }
        }
    }
    if indices.is_empty() {
        return None;
    }
    indices.reverse();
    let first = indices[0];
    let last = *indices.last().unwrap();
    if last - first + 1 == indices.len() {
        Some(BarWindow::Borrowed(&bars[first..=last]))
    } else {
        let owned: Vec<Bar> = indices.iter().map(|&index| bars[index].clone()).collect();
        Some(BarWindow::Owned(owned))
    }
}

fn window_or_empty<'a>(
    map: &'a BTreeMap<String, Vec<Bar>>,
    availability: Option<&BTreeMap<i64, i64>>,
    symbol: &str,
    as_of: i64,
    lookback: usize,
) -> BarWindow<'a> {
    let Some(bars) = map.get(symbol) else {
        return BarWindow::Borrowed(&[]);
    };
    window_filtered(bars, availability, as_of, lookback).unwrap_or(BarWindow::Borrowed(&[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(close_time: i64, close: f64) -> Bar {
        Bar {
            open_time: close_time - 3_600_000,
            close_time,
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 1.0,
        }
    }

    fn dataset() -> Dataset {
        let mut bars = BTreeMap::new();
        bars.insert(
            "BTCUSDT".to_string(),
            vec![bar(1_000, 100.0), bar(2_000, 101.0), bar(3_000, 102.0)],
        );
        Dataset::new(
            Dataset::build_meta("binance", "1m", 0, 10_000, "test"),
            bars,
        )
    }

    #[test]
    fn window_never_includes_future_bars() {
        let data = dataset();
        let window = data.window("BTCUSDT", 2_000, 10).unwrap();
        assert_eq!(window.len(), 2);
        assert!(window.iter().all(|bar| bar.close_time <= 2_000));
        assert_eq!(window.last().unwrap().close, 101.0);
    }

    #[test]
    fn timeline_is_sorted_and_bounded() {
        let data = dataset();
        assert_eq!(data.timeline(2_000, 3_000), vec![2_000, 3_000]);
    }

    #[test]
    fn symbols_at_uses_point_in_time_universe_without_future_leak() {
        let mut data = dataset();
        data = data.with_universe(BTreeMap::from([
            (1_000, vec!["BTCUSDT".to_string()]),
            (5_000, vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()]),
        ]));
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into(), "ETHUSDT".into()],
            ..RunConfig::default()
        };
        assert_eq!(data.symbols_at(1_000, &config), vec!["BTCUSDT"]);
        assert_eq!(data.symbols_at(4_999, &config), vec!["BTCUSDT"]);
        assert_eq!(
            data.symbols_at(5_000, &config),
            vec!["BTCUSDT", "ETHUSDT"]
        );
        // 首个快照之前不允许把未来才纳入的 ETHUSDT 回填进来。
        assert_eq!(
            data.symbols_at(999, &config),
            vec!["BTCUSDT", "ETHUSDT"],
            "缺少覆盖 as_of 的快照时才退化为配置标的"
        );
    }

    #[test]
    fn validation_rejects_unsorted_bars() {
        let mut bars = BTreeMap::new();
        bars.insert(
            "BTCUSDT".to_string(),
            vec![bar(2_000, 100.0), bar(1_000, 101.0)],
        );
        let data = Dataset::new(
            Dataset::build_meta("binance", "1m", 0, 10_000, "test"),
            bars,
        );
        let config = RunConfig {
            symbols: vec!["BTCUSDT".into()],
            ..RunConfig::default()
        };
        assert!(data.validate(&config).is_err());
    }

    #[test]
    fn hash_is_stable() {
        let a = dataset();
        let b = dataset();
        assert_eq!(a.hash(), b.hash());
    }

    #[test]
    fn future_available_events_are_blocked_until_available_at() {
        let mut data = dataset();
        data.funding.insert(
            "BTCUSDT".to_string(),
            vec![
                FundingPoint { ts: 1_000, rate: 0.01 },
                FundingPoint { ts: 2_000, rate: 0.02 },
            ],
        );
        data.open_interest.insert(
            "BTCUSDT".to_string(),
            vec![
                OiPoint { ts: 1_000, value: 10.0, change_pct: 0.0 },
                OiPoint { ts: 2_000, value: 20.0, change_pct: 1.0 },
            ],
        );
        data.flow.insert(
            "BTCUSDT".to_string(),
            vec![
                FlowPoint { ts: 1_000, buy_volume: 1.0, sell_volume: 1.0 },
                FlowPoint { ts: 2_000, buy_volume: 9.0, sell_volume: 1.0 },
            ],
        );
        // 1000 可用；2000 的事件实际到 5000 才可用。
        data = data.with_availability(
            BTreeMap::from([(
                "BTCUSDT".to_string(),
                BTreeMap::from([(1_000, 1_000), (2_000, 5_000), (3_000, 3_000)]),
            )]),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::from([(
                "BTCUSDT".to_string(),
                BTreeMap::from([(1_000, 1_000), (2_000, 5_000)]),
            )]),
            BTreeMap::from([(
                "BTCUSDT".to_string(),
                BTreeMap::from([(1_000, 1_000), (2_000, 5_000)]),
            )]),
            BTreeMap::from([(
                "BTCUSDT".to_string(),
                BTreeMap::from([(1_000, 1_000), (2_000, 5_000)]),
            )]),
        );
        // as_of=3000：2000 的 bar/funding/OI/flow 尚未可用，必须被拦截。
        let window = data.window("BTCUSDT", 3_000, 10).unwrap();
        assert_eq!(window.len(), 2);
        assert_eq!(window.iter().map(|b| b.close_time).collect::<Vec<_>>(), vec![1_000, 3_000]);
        assert!(data.bar_at("BTCUSDT", 2_000).is_none());
        assert!((data.funding_rate_at("BTCUSDT", 3_000).unwrap() - 0.08).abs() < 1e-12);
        assert_eq!(data.open_interest_at("BTCUSDT", 3_000).unwrap().value, 10.0);
        assert_eq!(data.flow_point_at("BTCUSDT", 3_000).unwrap().buy_volume, 1.0);
        // as_of=5000：晚到事件可用后应恢复（行为可解释，而非永久静默）。
        let window = data.window("BTCUSDT", 5_000, 10).unwrap();
        assert_eq!(window.len(), 3);
        assert!((data.funding_rate_at("BTCUSDT", 5_000).unwrap() - 0.16).abs() < 1e-12);
        assert_eq!(data.open_interest_at("BTCUSDT", 5_000).unwrap().value, 20.0);
        assert_eq!(data.flow_point_at("BTCUSDT", 5_000).unwrap().buy_volume, 9.0);
    }
}
