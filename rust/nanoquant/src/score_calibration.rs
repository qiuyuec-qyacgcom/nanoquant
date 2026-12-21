//! 评分校准：confidence 分桶统计（只读分析）。
//!
//! `confidence` 是策略共识净占比（多票和减空票和，除以全部策略权重），
//! 不是概率。这里按固定宽度分桶统计历史平仓样本的实盘胜率，用来回答
//! 「共识分越高、实盘是否越准」，并给 AI 复核一个有语义锚的参考数字，
//! 避免 AI 把裸 confidence 当成概率解读。
//!
//! 全部函数只读，不修改任何运行时行为。

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde_json::{json, Value};

/// 单桶样本数低于该值时视为统计效力不足。
pub const MIN_BUCKET_SAMPLES: usize = 20;

/// 分桶边界：左闭右开；最后一桶右端点闭合（1.0 归入 [0.35,1.0]）。
pub const BUCKET_EDGES: [f64; 9] = [0.0, 0.05, 0.10, 0.15, 0.20, 0.25, 0.30, 0.35, 1.0];

/// 单个分桶的统计结果。
#[derive(Clone, Copy, Debug, Default)]
pub struct Bucket {
    pub low: f64,
    pub high: f64,
    pub n: u64,
    pub wins: u64,
    pub pnl_sum: f64,
}

impl Bucket {
    /// 胜率：pnl > 0 的样本占比；空桶没有定义。
    pub fn win_rate(&self) -> Option<f64> {
        (self.n > 0).then(|| self.wins as f64 / self.n as f64)
    }

    /// 平均单笔盈亏；空桶没有定义。
    pub fn avg_pnl(&self) -> Option<f64> {
        (self.n > 0).then(|| self.pnl_sum / self.n as f64)
    }

    /// 样本量是否达到统计效力门槛。
    pub fn sufficient(&self) -> bool {
        self.n as usize >= MIN_BUCKET_SAMPLES
    }

    pub fn to_json(self) -> Value {
        json!({
            "bucket_low": round4(self.low),
            "bucket_high": round4(self.high),
            "n": self.n,
            "wins": self.wins,
            "win_rate": self.win_rate().map(round4),
            "avg_pnl": self.avg_pnl().map(round4),
            "total_pnl": round4(self.pnl_sum),
            "sufficient": self.sufficient(),
        })
    }
}

/// 空分桶序列（8 个固定分桶，全部为空）。
fn empty_buckets() -> Vec<Bucket> {
    BUCKET_EDGES
        .windows(2)
        .map(|pair| Bucket {
            low: pair[0],
            high: pair[1],
            ..Bucket::default()
        })
        .collect()
}

/// 返回 score 所属分桶下标；超出 [0,1] 或非有限值返回 None（不静默夹取）。
pub fn bucket_index(score: f64) -> Option<usize> {
    if !score.is_finite() || score < 0.0 || score > 1.0 {
        return None;
    }
    // 统计 score 已经越过的内部边界个数：score 恰好落在边界上时归入其右侧分桶。
    let passed = BUCKET_EDGES[1..]
        .iter()
        .filter(|edge| score >= **edge)
        .count();
    Some(passed.min(BUCKET_EDGES.len() - 2))
}

/// 返回 score 所属分桶的 [low, high) 区间；越界返回 None。
pub fn bucket_range(score: f64) -> Option<(f64, f64)> {
    let index = bucket_index(score)?;
    Some((BUCKET_EDGES[index], BUCKET_EDGES[index + 1]))
}

/// 一次分桶统计的完整结果。
#[derive(Clone, Debug, Default)]
pub struct Calibration {
    pub mode: String,
    /// 全部样本（不分方向）的分桶统计。
    pub buckets: Vec<Bucket>,
    /// 按方向拆分的分桶统计。
    pub by_side: BTreeMap<String, Vec<Bucket>>,
    /// 参与统计的样本总数。
    pub total_samples: u64,
    /// signal_score 越界（非有限或不在 [0,1]）而被剔除的样本数。
    pub out_of_range_samples: u64,
    /// 样本的平仓时间上界（毫秒），用于标注数据截止时间。
    pub data_cutoff: i64,
}

impl Calibration {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "sample_total": self.total_samples,
            "out_of_range_samples": self.out_of_range_samples,
            "min_bucket_samples": MIN_BUCKET_SAMPLES,
            "data_cutoff_ms": self.data_cutoff,
            "buckets": self
                .buckets
                .iter()
                .map(|bucket| bucket.to_json())
                .collect::<Vec<_>>(),
            "by_side": self
                .by_side
                .iter()
                .map(|(side, buckets)| {
                    (
                        side.clone(),
                        json!(buckets.iter().map(|bucket| bucket.to_json()).collect::<Vec<_>>()),
                    )
                })
                .collect::<serde_json::Map<String, Value>>(),
        })
    }

    /// 样本足够的分桶里，胜率是否随 confidence 单调不降。
    ///
    /// 只在样本足够的相邻桶之间比较；样本不足的桶不参与判断，
    /// 避免用噪声制造出「单调」的假象。
    pub fn is_monotonic(&self) -> Option<bool> {
        let usable: Vec<&Bucket> = self.buckets.iter().filter(|b| b.sufficient()).collect();
        if usable.len() < 2 {
            return None;
        }
        Some(
            usable
                .windows(2)
                .all(|pair| pair[1].win_rate().unwrap_or(0.0) >= pair[0].win_rate().unwrap_or(0.0)),
        )
    }
}

/// 按 mode 汇总全部已平仓样本（signal_score 与 pnl 均非空），并按 side 拆分。
pub fn aggregate(conn: &Connection, mode: &str) -> Result<Calibration, String> {
    let mut stmt = conn
        .prepare(
            "SELECT signal_score, pnl, side, closed_at FROM trades \
             WHERE signal_score IS NOT NULL AND pnl IS NOT NULL AND mode = ?1",
        )
        .map_err(|error| format!("准备校准查询失败: {error}"))?;
    let rows = stmt
        .query_map([mode], |row| {
            Ok((
                row.get::<_, Option<f64>>(0)?,
                row.get::<_, Option<f64>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .map_err(|error| format!("执行校准查询失败: {error}"))?;

    let mut buckets = empty_buckets();
    let mut by_side: BTreeMap<String, Vec<Bucket>> = BTreeMap::new();
    let mut total_samples = 0u64;
    let mut out_of_range_samples = 0u64;
    let mut data_cutoff = 0i64;

    for row in rows {
        let (score, pnl, side, closed_at) =
            row.map_err(|error| format!("读取校准样本失败: {error}"))?;
        let (Some(score), Some(pnl)) = (score, pnl) else {
            continue;
        };
        let Some(index) = bucket_index(score) else {
            out_of_range_samples += 1;
            continue;
        };
        total_samples += 1;
        if let Some(closed_at) = closed_at {
            data_cutoff = data_cutoff.max(closed_at);
        }
        let win = if pnl > 0.0 { 1u64 } else { 0u64 };
        let bucket = &mut buckets[index];
        bucket.n += 1;
        bucket.wins += win;
        bucket.pnl_sum += pnl;
        let side_key = side.unwrap_or_default().to_ascii_lowercase();
        let side_bucket = by_side.entry(side_key).or_insert_with(empty_buckets);
        let slot = &mut side_bucket[index];
        slot.n += 1;
        slot.wins += win;
        slot.pnl_sum += pnl;
    }

    Ok(Calibration {
        mode: mode.to_string(),
        buckets,
        by_side,
        total_samples,
        out_of_range_samples,
        data_cutoff,
    })
}

/// 取指定方向、指定 confidence 所在分桶的历史实盘表现。
///
/// 用于 AI 复核包注入：`bucket_low`/`bucket_high` 是分桶区间，`n` 是样本量，
/// `win_rate` 是实盘胜率，`sufficient` 表示样本量是否达到统计效力门槛。
/// 分桶区间取左闭右开，与 `aggregate` 的分桶口径完全一致。
pub fn calibration_for(
    conn: &Connection,
    mode: &str,
    side: &str,
    confidence: f64,
) -> Result<Value, String> {
    let Some((low, high)) = bucket_range(confidence) else {
        return Ok(json!({
            "bucket_low": Value::Null,
            "bucket_high": Value::Null,
            "n": 0,
            "wins": 0,
            "win_rate": Value::Null,
            "avg_pnl": Value::Null,
            "sufficient": false,
            "note": "confidence 越界，无对应历史分桶",
        }));
    };
    // 最后一个分桶右端闭合（[0.35, 1.0]），与 bucket_index/aggregate 的口径一致；
    // 其余分桶保持左闭右开。
    let upper_cmp = if high >= 1.0 { "<=" } else { "<" };
    let sql = format!(
        "SELECT COUNT(*), \
                SUM(CASE WHEN pnl > 0 THEN 1 ELSE 0 END), \
                AVG(pnl) \
         FROM trades \
         WHERE mode = ?1 AND LOWER(side) = LOWER(?2) \
           AND signal_score IS NOT NULL AND pnl IS NOT NULL \
           AND signal_score >= ?3 AND signal_score {upper_cmp} ?4"
    );
    let (n, wins, avg_pnl) = conn
        .query_row(&sql, rusqlite::params![mode, side, low, high], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<f64>>(2)?,
            ))
        })
        .map_err(|error| format!("执行校准分桶查询失败: {error}"))?;
    let n = n.max(0) as u64;
    let wins = wins.unwrap_or(0).max(0) as u64;
    Ok(json!({
        "bucket_low": round4(low),
        "bucket_high": round4(high),
        "n": n,
        "wins": wins,
        "win_rate": (n > 0).then(|| round4(wins as f64 / n as f64)),
        "avg_pnl": avg_pnl.map(round4),
        "sufficient": n as usize >= MIN_BUCKET_SAMPLES,
    }))
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn_with(trades: &[(&str, &str, f64, f64)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE trades(id INTEGER PRIMARY KEY, symbol TEXT, side TEXT, qty REAL, \
             entry_price REAL, exit_price REAL, leverage REAL, notional REAL, pnl REAL, \
             pnl_pct REAL, roi_pct REAL, fees REAL, opened_at INTEGER, closed_at INTEGER, \
             hold_seconds INTEGER, exit_reason TEXT, ai_reason TEXT, signal_score REAL, \
             mode TEXT);",
        )
        .unwrap();
        for (index, (side, mode, score, pnl)) in trades.iter().enumerate() {
            conn.execute(
                "INSERT INTO trades(side, pnl, closed_at, signal_score, mode) \
                 VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![side, pnl, index as i64 + 1, score, mode],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn bucket_index_respects_half_open_edges() {
        assert_eq!(bucket_index(0.0), Some(0));
        assert_eq!(bucket_index(0.049), Some(0));
        assert_eq!(bucket_index(0.05), Some(1));
        assert_eq!(bucket_index(0.099), Some(1));
        assert_eq!(bucket_index(0.10), Some(2));
        assert_eq!(bucket_index(0.30), Some(6));
        assert_eq!(bucket_index(0.35), Some(7));
        assert_eq!(bucket_index(1.0), Some(7));
        assert_eq!(bucket_index(1.01), None);
        assert_eq!(bucket_index(-0.01), None);
        assert_eq!(bucket_index(f64::NAN), None);
    }

    #[test]
    fn bucket_range_is_stable_around_edges() {
        assert_eq!(bucket_range(0.05), Some((0.05, 0.10)));
        assert_eq!(bucket_range(0.5), Some((0.35, 1.0)));
        assert_eq!(bucket_range(2.0), None);
    }

    #[test]
    fn aggregate_counts_wins_and_splits_by_side() {
        let conn = conn_with(&[
            ("long", "live", 0.02, 5.0),
            ("long", "live", 0.07, -3.0),
            ("short", "live", 0.22, 8.0),
            ("short", "live", 0.22, -2.0),
            ("long", "demo", 0.30, 99.0),
        ]);
        let report = aggregate(&conn, "live").unwrap();
        assert_eq!(report.total_samples, 4, "只统计指定 mode");
        assert_eq!(report.out_of_range_samples, 0);
        assert_eq!(report.buckets[0].n, 1);
        assert_eq!(report.buckets[0].wins, 1);
        assert_eq!(report.buckets[1].n, 1);
        assert_eq!(report.buckets[1].wins, 0);
        assert_eq!(report.buckets[4].n, 2);
        assert_eq!(report.buckets[4].wins, 1);
        assert_eq!(report.by_side.get("long").unwrap()[0].n, 1);
        assert_eq!(report.by_side.get("short").unwrap()[4].n, 2);
        assert_eq!(report.by_side.get("short").unwrap()[4].pnl_sum, 6.0);
    }

    #[test]
    fn aggregate_excludes_out_of_range_scores() {
        let conn = conn_with(&[("long", "live", 1.5, 5.0), ("long", "live", 0.2, 5.0)]);
        let report = aggregate(&conn, "live").unwrap();
        assert_eq!(report.total_samples, 1);
        assert_eq!(report.out_of_range_samples, 1);
    }

    #[test]
    fn insufficient_buckets_are_marked() {
        let conn = conn_with(&[("long", "live", 0.02, 5.0)]);
        let report = aggregate(&conn, "live").unwrap();
        assert!(!report.buckets[0].sufficient());
        assert_eq!(report.buckets[0].n, 1);
        assert!(report.is_monotonic().is_none(), "样本不足时不给单调结论");
    }

    #[test]
    fn calibration_for_reads_the_same_bucket_window() {
        let conn = conn_with(&[
            ("long", "live", 0.10, 5.0),
            ("long", "live", 0.14, -1.0),
            ("long", "live", 0.20, 7.0),
            ("short", "live", 0.12, 3.0),
        ]);
        let value = calibration_for(&conn, "live", "long", 0.12).unwrap();
        assert_eq!(value["bucket_low"], json!(0.10));
        assert_eq!(value["bucket_high"], json!(0.15));
        assert_eq!(value["n"], json!(2));
        assert_eq!(value["wins"], json!(1));
        assert_eq!(value["win_rate"], json!(0.5));
        assert_eq!(value["avg_pnl"], json!(2.0));
        assert_eq!(value["sufficient"], json!(false));
    }

    #[test]
    fn calibration_for_handles_out_of_range_confidence() {
        let conn = conn_with(&[("long", "live", 0.10, 5.0)]);
        let value = calibration_for(&conn, "live", "long", 3.0).unwrap();
        assert_eq!(value["n"], json!(0));
        assert_eq!(value["sufficient"], json!(false));
    }

    #[test]
    fn calibration_for_includes_score_one_in_closed_last_bucket() {
        let conn = conn_with(&[
            ("long", "live", 1.0, 5.0),
            ("long", "live", 0.40, -2.0),
            ("long", "live", 0.34, 9.0),
        ]);
        // 1.0 属于最后一个闭区间 [0.35, 1.0]，与 aggregate/bucket_index 口径一致。
        let value = calibration_for(&conn, "live", "long", 1.0).unwrap();
        assert_eq!(value["bucket_low"], json!(0.35));
        assert_eq!(value["bucket_high"], json!(1.0));
        assert_eq!(value["n"], json!(2));
        assert_eq!(value["wins"], json!(1));
        assert_eq!(value["win_rate"], json!(0.5));
        assert_eq!(value["avg_pnl"], json!(1.5));
    }
}
