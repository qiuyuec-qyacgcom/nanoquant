//! 点时特征存储：把各标的的多周期行情归一成 SDK `FeatureFrame`，
//! 并把帧哈希与标量摘要落库，供审计、回放与按版本归因使用。
//!
//! 存储只保存标量特征与 bar 数量，不保存完整 K 线数组；
//! 回放时从 `market_candles` 按 `as_of` 重建，避免特征表体积失控。

use nanoquant_model_sdk::{Bar, FeatureFrame, MarketContext, SymbolFeatures};
use rusqlite::{params, Connection};

use crate::providers::CandleSnapshot;
use crate::signal_model::features::closed_bars;

/// 特征快照保留天数。
pub const RETENTION_DAYS: i64 = 30;

const HOUR_MS: i64 = 3_600_000;
const FOUR_HOURS_MS: i64 = 4 * HOUR_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// 单个标的的特征输入。缺失字段保持 `None`，不得填 0。
#[derive(Debug, Clone)]
pub struct SymbolInput {
    pub symbol: String,
    pub candles_1h: Vec<CandleSnapshot>,
    pub candles_4h: Vec<CandleSnapshot>,
    pub candles_1d: Vec<CandleSnapshot>,
    pub funding_rate: Option<f64>,
    pub funding_percentile: Option<f64>,
    pub open_interest: Option<f64>,
    pub oi_change_pct: Option<f64>,
    pub book_imbalance: Option<f64>,
    pub taker_buy_sell_delta: Option<f64>,
    pub cvd_usd: Option<f64>,
    pub spread_bps: Option<f64>,
    pub depth_usd: Option<f64>,
    pub quote_volume_24h: Option<f64>,
    pub listing_age_days: Option<i64>,
    pub cross_section_rank: Option<f64>,
    pub cross_section_zscore: Option<f64>,
}

impl SymbolInput {
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            candles_1h: Vec::new(),
            candles_4h: Vec::new(),
            candles_1d: Vec::new(),
            funding_rate: None,
            funding_percentile: None,
            open_interest: None,
            oi_change_pct: None,
            book_imbalance: None,
            taker_buy_sell_delta: None,
            cvd_usd: None,
            spread_bps: None,
            depth_usd: None,
            quote_volume_24h: None,
            listing_age_days: None,
            cross_section_rank: None,
            cross_section_zscore: None,
        }
    }
}

/// 构建结果：帧本身 + 被丢弃的未来 bar 数。
#[derive(Debug, Clone)]
pub struct FrameBuild {
    pub frame: FeatureFrame,
    pub dropped_future_bars: usize,
}

fn to_bars(candles: &[CandleSnapshot], interval_ms: i64) -> Vec<Bar> {
    candles
        .iter()
        .map(|candle| Bar {
            open_time: candle.close_time - interval_ms,
            close_time: candle.close_time,
            open: candle.open,
            high: candle.high,
            low: candle.low,
            close: candle.close,
            volume: candle.volume,
        })
        .collect()
}

/// 把单个标的的实时快照填入特征输入：K 线按 `timeframe` 落到对应周期，
/// 资金费/OI/点差/成交额直接取快照；本地盘口与主动成交缺失时保持 None。
pub fn apply_market_snapshot(
    input: &mut SymbolInput,
    market: &crate::providers::MarketSnapshot,
    timeframe: &str,
) {
    match timeframe {
        "15m" | "30m" | "1h" => input.candles_1h = market.candles.clone(),
        "4h" => input.candles_4h = market.candles.clone(),
        "1d" => input.candles_1d = market.candles.clone(),
        _ => {}
    }
    if market.funding_rate.is_finite() {
        input.funding_rate = Some(market.funding_rate);
    }
    if market.open_interest.is_finite() && market.open_interest > 0.0 {
        input.open_interest = Some(market.open_interest);
    }
    if market.open_interest_change_pct.is_finite() {
        input.oi_change_pct = Some(market.open_interest_change_pct);
    }
    if market.spread_bps.is_finite() && market.spread_bps >= 0.0 {
        input.spread_bps = Some(market.spread_bps);
    }
    if market.quote_volume.is_finite() && market.quote_volume >= 0.0 {
        input.quote_volume_24h = Some(market.quote_volume);
    }
    if input.book_imbalance.is_none() {
        input.book_imbalance = crate::book_stream::imbalance(&input.symbol);
    }
    if input.taker_buy_sell_delta.is_none() {
        input.taker_buy_sell_delta = crate::book_stream::taker_delta(&input.symbol);
    }
    if input.cvd_usd.is_none() {
        input.cvd_usd = crate::book_stream::cvd_usd(&input.symbol);
    }
}

/// 构建一帧特征。任何晚于 `as_of_ms` 的 bar 都会被丢弃并计数。
pub fn build_frame(
    as_of_ms: i64,
    mode: &str,
    inputs: Vec<SymbolInput>,
    market: MarketContext,
) -> Result<FrameBuild, String> {
    let mut dropped_future_bars = 0;
    let mut symbols = Vec::with_capacity(inputs.len());
    for input in inputs {
        let (candles_1h, dropped_1h) = closed_bars(&to_bars(&input.candles_1h, HOUR_MS), as_of_ms);
        let (candles_4h, dropped_4h) =
            closed_bars(&to_bars(&input.candles_4h, FOUR_HOURS_MS), as_of_ms);
        let (candles_1d, dropped_1d) = closed_bars(&to_bars(&input.candles_1d, DAY_MS), as_of_ms);
        dropped_future_bars += dropped_1h + dropped_4h + dropped_1d;
        symbols.push(SymbolFeatures {
            symbol: input.symbol,
            candles_1h,
            candles_4h,
            candles_1d,
            funding_rate: input.funding_rate,
            funding_percentile: input.funding_percentile,
            open_interest: input.open_interest,
            oi_change_pct: input.oi_change_pct,
            book_imbalance: input.book_imbalance,
            taker_buy_sell_delta: input.taker_buy_sell_delta,
            cvd_usd: input.cvd_usd,
            spread_bps: input.spread_bps,
            depth_usd: input.depth_usd,
            quote_volume_24h: input.quote_volume_24h,
            listing_age_days: input.listing_age_days,
            cross_section_rank: input.cross_section_rank,
            cross_section_zscore: input.cross_section_zscore,
        });
    }
    let frame = FeatureFrame {
        as_of: as_of_ms,
        mode: mode.to_string(),
        symbols,
        market,
        ..Default::default()
    };
    frame.validate().map_err(|error| error.to_string())?;
    Ok(FrameBuild {
        frame,
        dropped_future_bars,
    })
}

/// 对帧做稳定哈希：字段顺序固定、数值按 serde_json 序列化，同一 as_of 重复计算一致。
pub fn frame_hash(frame: &FeatureFrame) -> Result<String, String> {
    let bytes = serde_json::to_vec(frame).map_err(|error| format!("特征帧序列化失败: {error}"))?;
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

/// 单标的的特征摘要；带上该标的的扩展输入与市场级扩展输入，便于事后审计与将来训练取数。
fn summary(frame: &FeatureFrame, symbol: &SymbolFeatures) -> serde_json::Value {
    serde_json::json!({
        "symbol": symbol.symbol,
        "bars_1h": symbol.candles_1h.len(),
        "bars_4h": symbol.candles_4h.len(),
        "bars_1d": symbol.candles_1d.len(),
        "last_close_time_1h": symbol.candles_1h.last().map(|bar| bar.close_time),
        "funding_rate": symbol.funding_rate,
        "funding_percentile": symbol.funding_percentile,
        "open_interest": symbol.open_interest,
        "oi_change_pct": symbol.oi_change_pct,
        "book_imbalance": symbol.book_imbalance,
        "taker_buy_sell_delta": symbol.taker_buy_sell_delta,
        "cvd_usd": symbol.cvd_usd,
        "spread_bps": symbol.spread_bps,
        "depth_usd": symbol.depth_usd,
        "quote_volume_24h": symbol.quote_volume_24h,
        "listing_age_days": symbol.listing_age_days,
        "cross_section_rank": symbol.cross_section_rank,
        "cross_section_zscore": symbol.cross_section_zscore,
        "extras": frame.extras.get(&symbol.symbol),
        "market_extras": frame.extras.get(nanoquant_model_sdk::MARKET_EXTRAS_KEY),
        "footprint_levels": frame.footprints.get(&symbol.symbol).map(Vec::len),
    })
}

/// 在调用方事务内写入一帧特征摘要；同一 `(as_of, mode)` 覆盖写入。
pub fn persist(
    conn: &Connection,
    now_sec: i64,
    frame: &FeatureFrame,
    dropped_future_bars: usize,
) -> Result<String, String> {
    let hash = frame_hash(frame)?;
    let as_of_sec = frame.as_of.div_euclid(1_000);
    conn.execute(
        "DELETE FROM feature_frames WHERE as_of=?1 AND mode=?2",
        params![as_of_sec, frame.mode],
    )
    .map_err(|error| format!("清理同刻特征帧失败: {error}"))?;
    conn.execute(
        "DELETE FROM feature_snapshots WHERE as_of=?1 AND mode=?2",
        params![as_of_sec, frame.mode],
    )
    .map_err(|error| format!("清理同刻特征快照失败: {error}"))?;
    let market = serde_json::to_string(&frame.market)
        .map_err(|error| format!("序列化市场上下文失败: {error}"))?;
    conn.execute(
        "INSERT INTO feature_frames(as_of, mode, frame_hash, market, symbol_count, \
         dropped_future_bars, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            as_of_sec,
            frame.mode,
            hash,
            market,
            frame.symbols.len(),
            dropped_future_bars,
            now_sec
        ],
    )
    .map_err(|error| format!("写入特征帧失败: {error}"))?;
    let mut stmt = conn
        .prepare(
            "INSERT INTO feature_snapshots(as_of, mode, symbol, candles_1h, candles_4h, \
             candles_1d, features, frame_hash, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(|error| format!("准备特征快照写入失败: {error}"))?;
    for symbol in &frame.symbols {
        stmt.execute(params![
            as_of_sec,
            frame.mode,
            symbol.symbol,
            symbol.candles_1h.len(),
            symbol.candles_4h.len(),
            symbol.candles_1d.len(),
            summary(frame, symbol).to_string(),
            hash,
            now_sec
        ])
        .map_err(|error| format!("写入特征快照 {} 失败: {error}", symbol.symbol))?;
    }
    Ok(hash)
}

/// 清理过期特征帧与快照；返回删除行数。
pub fn prune(conn: &Connection, before_sec: i64) -> Result<usize, String> {
    let frames = conn
        .execute(
            "DELETE FROM feature_frames WHERE as_of < ?1",
            params![before_sec],
        )
        .map_err(|error| format!("清理过期特征帧失败: {error}"))?;
    let snapshots = conn
        .execute(
            "DELETE FROM feature_snapshots WHERE as_of < ?1",
            params![before_sec],
        )
        .map_err(|error| format!("清理过期特征快照失败: {error}"))?;
    Ok(frames + snapshots)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    const AS_OF_MS: i64 = 1_800_000_000_000;

    fn candle(offset_ms: i64, close: f64) -> CandleSnapshot {
        CandleSnapshot {
            close_time: AS_OF_MS + offset_ms,
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 10.0,
        }
    }

    fn market() -> MarketContext {
        MarketContext {
            regime: "range".into(),

            btc_return_24h: Some(0.1),
            universe_size: 1,
            median_spread_bps: Some(2.0),
        }
    }

    fn input() -> SymbolInput {
        let mut input = SymbolInput::new("BTCUSDT");
        input.candles_1h = vec![
            candle(-2 * HOUR_MS, 100.0),
            candle(-HOUR_MS, 101.0),
            candle(HOUR_MS, 999.0),
        ];
        input.candles_4h = vec![candle(-FOUR_HOURS_MS, 100.0)];
        input.candles_1d = vec![candle(-DAY_MS, 90.0)];
        input.spread_bps = Some(1.5);
        input
    }

    #[test]
    fn build_frame_drops_future_bars_and_keeps_missing_none() {
        let build = build_frame(AS_OF_MS, "live", vec![input()], market()).unwrap();
        assert_eq!(build.dropped_future_bars, 1);
        assert_eq!(build.frame.symbols[0].candles_1h.len(), 2);
        assert!(build.frame.symbols[0].funding_rate.is_none());
        assert!(build.frame.validate().is_ok());
    }

    #[test]
    fn frame_hash_is_stable_for_same_as_of() {
        let left = build_frame(AS_OF_MS, "live", vec![input()], market()).unwrap();
        let right = build_frame(AS_OF_MS, "live", vec![input()], market()).unwrap();
        assert_eq!(
            frame_hash(&left.frame).unwrap(),
            frame_hash(&right.frame).unwrap()
        );

        let mut changed_input = input();
        changed_input.candles_1h[1].close = 101.5;
        let changed = build_frame(AS_OF_MS, "live", vec![changed_input], market()).unwrap();
        assert_ne!(
            frame_hash(&left.frame).unwrap(),
            frame_hash(&changed.frame).unwrap()
        );
    }

    #[test]
    fn apply_market_snapshot_fills_fields_and_keeps_missing_none() {
        let snapshot = crate::providers::MarketSnapshot {
            symbol: "ETHUSDT".into(),
            mark_price: 100.0,
            timestamp: AS_OF_MS / 1_000,
            quote_volume: 500_000_000.0,
            funding_rate: 0.0001,
            next_funding_time_ms: 0,
            funding_interval_ms: 0,
            open_interest: 1_000_000.0,
            open_interest_change_pct: 2.5,
            open_interest_change_4h_pct: None,
            top_position_ratio: None,
            top_position_ratio_pct: None,
            bid: 99.9,
            ask: 100.1,
            spread_bps: 4.0,
            candles: vec![candle(-HOUR_MS, 100.0)],
        };
        let mut input = SymbolInput::new("ETHUSDT");
        apply_market_snapshot(&mut input, &snapshot, "1h");
        assert_eq!(input.candles_1h.len(), 1);
        assert_eq!(input.funding_rate, Some(0.0001));
        assert_eq!(input.open_interest, Some(1_000_000.0));
        assert_eq!(input.oi_change_pct, Some(2.5));
        assert_eq!(input.quote_volume_24h, Some(500_000_000.0));
        assert!(input.depth_usd.is_none(), "深度必须由采集层显式提供");
        assert!(input.funding_percentile.is_none(), "缺失特征不得填 0");
    }

    #[test]
    fn apply_market_snapshot_maps_intraday_primary_to_candles_1h() {
        let snapshot = crate::providers::MarketSnapshot {
            symbol: "ETHUSDT".into(),
            mark_price: 100.0,
            timestamp: AS_OF_MS / 1_000,
            quote_volume: 500_000_000.0,
            funding_rate: 0.0001,
            next_funding_time_ms: 0,
            funding_interval_ms: 0,
            open_interest: 1_000_000.0,
            open_interest_change_pct: 2.5,
            open_interest_change_4h_pct: None,
            top_position_ratio: None,
            top_position_ratio_pct: None,
            bid: 99.9,
            ask: 100.1,
            spread_bps: 4.0,
            candles: vec![candle(-HOUR_MS, 100.0)],
        };
        let mut input = SymbolInput::new("ETHUSDT");
        apply_market_snapshot(&mut input, &snapshot, "15m");
        assert_eq!(input.candles_1h.len(), 1);
        assert!(input.candles_4h.is_empty());
        assert!(input.candles_1d.is_empty());
    }

    #[test]
    fn persist_is_idempotent_and_prune_removes_old_frames() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::ensure_signal_model(&conn).unwrap();
        let build = build_frame(AS_OF_MS, "replay", vec![input()], market()).unwrap();
        let first = persist(&conn, AS_OF_MS / 1_000, &build.frame, 1).unwrap();
        let second = persist(&conn, AS_OF_MS / 1_000, &build.frame, 1).unwrap();
        assert_eq!(first, second);
        let frames: i64 = conn
            .query_row("SELECT COUNT(*) FROM feature_frames", [], |row| row.get(0))
            .unwrap();
        let snapshots: i64 = conn
            .query_row("SELECT COUNT(*) FROM feature_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(frames, 1);
        assert_eq!(snapshots, 1);
        assert_eq!(prune(&conn, AS_OF_MS / 1_000 + 1).unwrap(), 2);
    }
}
