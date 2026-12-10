//! 策略记分牌：按 `trades.strategy_type` 汇总滚动表现，
//! 为策略级奖罚（冷却过滤与动态权重）提供统一数据源。
//!
//! 只读 `trades` 与 `cooldowns`：不改变仓位、AI 复核与审计口径；
//! 动态权重仅作用于同标的多策略竞争排序，胜出后调用方仍还原原始分。

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::Value;

/// 每个策略默认统计的最近成交笔数。
const DEFAULT_LOOKBACK: usize = 30;
/// 策略级冷却在 `cooldowns.symbol` 里的前缀，避免与标的冷却冲突。
pub const COOLDOWN_PREFIX: &str = "strategy:";

/// 单策略滚动统计；`weight` 由 [`PerformanceCfg`] 计算，1.0 表示不调整。
#[derive(Debug, Clone, serde::Serialize)]
pub struct StrategyStats {
    pub strategy: String,
    pub samples: usize,
    pub wins: usize,
    pub win_rate: f64,
    pub total_pnl: f64,
    pub avg_pnl: f64,
    pub avg_roi_pct: f64,
    pub max_consecutive_losses: usize,
    pub last_closed_at: i64,
    pub cooldown_until: i64,
    pub cooldown_reason: String,
    pub weight: f64,
}

/// 动态权重配置，读取 `strategy.ensemble` 根节点，缺省即可用。
#[derive(Debug, Clone, Copy)]
pub struct PerformanceCfg {
    pub enabled: bool,
    pub min_trades: usize,
    pub lookback: usize,
    pub blend: f64,
    pub roi_scale: f64,
    pub max_adjust: f64,
}

impl Default for PerformanceCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            min_trades: 20,
            lookback: DEFAULT_LOOKBACK,
            blend: 0.5,
            roi_scale: 2.0,
            max_adjust: 0.5,
        }
    }
}

impl PerformanceCfg {
    pub fn from_strategy(strategy: &Value) -> Self {
        let root = &strategy["ensemble"];
        let default = Self::default();
        Self {
            enabled: root["performance_weighting_enabled"]
                .as_bool()
                .unwrap_or(default.enabled),
            min_trades: root["performance_min_trades"]
                .as_u64()
                .unwrap_or(default.min_trades as u64)
                .clamp(5, 500) as usize,
            lookback: root["performance_lookback"]
                .as_u64()
                .unwrap_or(default.lookback as u64)
                .clamp(5, 500) as usize,
            blend: root["performance_blend"]
                .as_f64()
                .unwrap_or(default.blend)
                .clamp(0.0, 1.0),
            roi_scale: root["performance_roi_scale"]
                .as_f64()
                .unwrap_or(default.roi_scale)
                .clamp(0.1, 50.0),
            max_adjust: root["performance_max_adjust"]
                .as_f64()
                .unwrap_or(default.max_adjust)
                .clamp(0.0, 1.0),
        }
    }
}

impl StrategyStats {
    /// 表现权重：样本不足返回 1.0；否则按平均 ROI 线性映射到
    /// `[1 - max_adjust, 1 + max_adjust]`，`blend` 控制权重渐进生效。
    pub fn performance_weight(&self, cfg: &PerformanceCfg) -> f64 {
        if !cfg.enabled || self.samples < cfg.min_trades.max(1) {
            return 1.0;
        }
        let signal = (self.avg_roi_pct / cfg.roi_scale).clamp(-1.0, 1.0);
        let weight = 1.0 + cfg.blend * cfg.max_adjust * signal;
        weight.clamp(1.0 - cfg.max_adjust, 1.0 + cfg.max_adjust)
    }
}

/// 读取当前处于冷却期的策略：策略名 -> (到期时间, 原因)。
pub fn active_cooldowns(
    conn: &Connection,
    now: i64,
) -> Result<HashMap<String, (i64, String)>, String> {
    let mut out = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT symbol, until_ts, reason FROM cooldowns WHERE kind='strategy'")
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    for row in rows {
        let (symbol, until, reason) = row.map_err(|error| error.to_string())?;
        if until <= now {
            continue;
        }
        if let Some(name) = symbol.strip_prefix(COOLDOWN_PREFIX) {
            out.insert(name.to_string(), (until, reason));
        }
    }
    Ok(out)
}

/// 按策略汇总最近成交。`cfg.lookback` 决定每个策略取多少笔，
/// 统计只覆盖指定模式（实盘奖罚不应被模拟盘样本稀释）。
pub fn load_stats(
    conn: &Connection,
    mode: &str,
    now: i64,
    cfg: &PerformanceCfg,
) -> Result<Vec<StrategyStats>, String> {
    let lookback = cfg.lookback.clamp(1, 2000);
    // SQL 侧用窗口函数按策略截断：每轮只取各策略最近 N 笔，
    // 不再把全量历史拉进内存再截断。
    let rows: Vec<(String, f64, f64, i64)> = {
        let mut stmt = conn
            .prepare(
                "SELECT strategy_type, pnl, roi_pct, COALESCE(closed_at,0) FROM (\
                 SELECT strategy_type, pnl, roi_pct, closed_at, \
                 ROW_NUMBER() OVER (PARTITION BY strategy_type ORDER BY closed_at DESC) AS rn \
                 FROM trades WHERE mode=?1 AND strategy_type IS NOT NULL AND strategy_type != ''\
                 ) WHERE rn <= ?2 ORDER BY strategy_type, closed_at DESC",
            )
            .map_err(|error| error.to_string())?;
        let mapped = stmt
            .query_map(rusqlite::params![mode, lookback as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    let cooldowns = active_cooldowns(conn, now)?;
    let mut by_strategy: HashMap<String, Vec<(f64, f64, i64)>> = HashMap::new();
    for (strategy, pnl, roi, closed_at) in rows {
        by_strategy
            .entry(strategy)
            .or_default()
            .push((pnl, roi, closed_at));
    }
    let mut out: Vec<StrategyStats> = by_strategy
        .into_iter()
        .map(|(strategy, trades)| {
            let window = &trades[..trades.len().min(lookback)];
            let samples = window.len();
            let wins = window.iter().filter(|(pnl, ..)| *pnl > 0.0).count();
            let total_pnl: f64 = window.iter().map(|(pnl, ..)| *pnl).sum();
            let total_roi: f64 = window.iter().map(|(_, roi, _)| *roi).sum();
            let mut max_losses = 0usize;
            let mut streak = 0usize;
            for (pnl, ..) in window {
                if *pnl < 0.0 {
                    streak += 1;
                    max_losses = max_losses.max(streak);
                } else {
                    streak = 0;
                }
            }
            let (cooldown_until, cooldown_reason) = cooldowns
                .get(&strategy)
                .map(|(until, reason)| (*until, reason.clone()))
                .unwrap_or((0, String::new()));
            let mut stats = StrategyStats {
                strategy,
                samples,
                wins,
                win_rate: if samples > 0 {
                    wins as f64 / samples as f64
                } else {
                    0.0
                },
                total_pnl,
                avg_pnl: if samples > 0 {
                    total_pnl / samples as f64
                } else {
                    0.0
                },
                avg_roi_pct: if samples > 0 {
                    total_roi / samples as f64
                } else {
                    0.0
                },
                max_consecutive_losses: max_losses,
                last_closed_at: window.first().map(|(_, _, closed)| *closed).unwrap_or(0),
                cooldown_until,
                cooldown_reason,
                weight: 1.0,
            };
            stats.weight = stats.performance_weight(cfg);
            stats
        })
        .collect();
    out.sort_by(|left, right| left.strategy.cmp(&right.strategy));
    Ok(out)
}

/// 竞争排序权重表：只保留样本达标且权重确有偏离的策略。
pub fn weights(stats: &[StrategyStats], cfg: &PerformanceCfg) -> HashMap<String, f64> {
    stats
        .iter()
        .filter_map(|item| {
            let weight = item.performance_weight(cfg);
            ((weight - 1.0).abs() > 1e-9).then(|| (item.strategy.clone(), weight))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(avg_roi: f64, samples: usize) -> StrategyStats {
        StrategyStats {
            strategy: "trend".into(),
            samples,
            wins: 0,
            win_rate: 0.0,
            total_pnl: 0.0,
            avg_pnl: 0.0,
            avg_roi_pct: avg_roi,
            max_consecutive_losses: 0,
            last_closed_at: 0,
            cooldown_until: 0,
            cooldown_reason: String::new(),
            weight: 1.0,
        }
    }

    fn fixture_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE trades(strategy_type TEXT, pnl REAL, roi_pct REAL, closed_at INTEGER, \
             exit_reason TEXT, mode TEXT); \
             CREATE TABLE cooldowns(symbol TEXT PRIMARY KEY, until_ts INTEGER, reason TEXT, kind TEXT);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn performance_weight_respects_sample_floor_and_bounds() {
        let cfg = PerformanceCfg::default();
        assert_eq!(
            stats(5.0, 19).performance_weight(&cfg),
            1.0,
            "样本不足不调整"
        );
        let positive = stats(4.0, 30).performance_weight(&cfg);
        assert!(
            (positive - 1.25).abs() < 1e-9,
            "正收益应加权但不超过上限: {positive}"
        );
        let negative = stats(-4.0, 30).performance_weight(&cfg);
        assert!(
            (negative - 0.75).abs() < 1e-9,
            "负收益应降权但不低于下限: {negative}"
        );
        let disabled = PerformanceCfg {
            enabled: false,
            ..cfg
        };
        assert_eq!(stats(4.0, 30).performance_weight(&disabled), 1.0);
    }

    #[test]
    fn load_stats_aggregates_window_and_cooldown() {
        let conn = fixture_conn();
        {
            let mut stmt = conn
                .prepare("INSERT INTO trades VALUES(?1,?2,?3,?4,'stop_loss','live')")
                .unwrap();
            // 最新在前：+2、-1、-3（三笔窗口内），第四笔更早不计入 lookback=3。
            for (index, (pnl, roi)) in [(2.0, 2.0), (-1.0, -1.0), (-3.0, -3.0), (9.0, 9.0)]
                .into_iter()
                .enumerate()
            {
                stmt.execute(rusqlite::params![
                    if index == 3 { "breakout" } else { "trend" },
                    pnl,
                    roi,
                    1_000 - index as i64
                ])
                .unwrap();
            }
            conn.execute(
                "INSERT INTO cooldowns VALUES('strategy:trend',?1,'连续亏损','strategy')",
                [2_000],
            )
            .unwrap();
        }
        let cfg = PerformanceCfg {
            lookback: 3,
            ..PerformanceCfg::default()
        };
        let stats = load_stats(&conn, "live", 1_500, &cfg).unwrap();
        let trend = stats.iter().find(|item| item.strategy == "trend").unwrap();
        assert_eq!(trend.samples, 3);
        assert_eq!(trend.wins, 1);
        assert!((trend.total_pnl - (-2.0)).abs() < 1e-9);
        assert!((trend.avg_roi_pct - (-2.0 / 3.0)).abs() < 1e-9);
        assert_eq!(trend.max_consecutive_losses, 2);
        assert_eq!(trend.cooldown_until, 2_000);
        assert_eq!(trend.cooldown_reason, "连续亏损");
        let breakout = stats
            .iter()
            .find(|item| item.strategy == "breakout")
            .unwrap();
        assert_eq!(breakout.samples, 1, "每策略独立截断窗口");
    }

    #[test]
    fn active_cooldowns_ignores_expired_and_foreign_kinds() {
        let conn = fixture_conn();
        conn.execute_batch(
            "INSERT INTO cooldowns VALUES('strategy:trend',2000,'x','strategy'); \
             INSERT INTO cooldowns VALUES('strategy:breakout',900,'y','strategy'); \
             INSERT INTO cooldowns VALUES('BTCUSDT',2000,'z','symbol');",
        )
        .unwrap();
        let map = active_cooldowns(&conn, 1_000).unwrap();
        assert!(map.contains_key("trend"));
        assert!(!map.contains_key("breakout"), "已过期冷却不再生效");
        assert!(!map.contains_key("BTCUSDT"), "标的冷却不是策略冷却");
        assert_eq!(map.len(), 1);
    }
}
