//! RL 执行层：只用轻量表格 Q-learning 决定「怎么下单」。
//!
//! 边界：只影响下单时机、限价偏移与拆单，绝不参与方向、杠杆、止损止盈
//! 与仓位大小。默认关闭；关闭时不读 Q 表，完全走原执行路径。
//!
//! 离线回放用历史 orders/trades 的盘口特征构造状态-动作-奖励样本，
//! 训练出的 Q 表持久化在 `engine_state` 的 `rl_exec.q_table`。

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

/// Q 表在 `engine_state` 表里的键。
pub(crate) const Q_TABLE_KEY: &str = "rl_exec.q_table";

/// 执行状态分桶。桶位越少越容易在历史数据上收敛，且便于人工解释。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RlState {
    /// 买一量/卖一量比：-2..2。
    pub imbalance_bucket: i8,
    /// 买卖价差（%）：0..3。
    pub spread_bucket: i8,
    /// 波动率（ATR%）：0..3。
    pub vol_bucket: i8,
    /// 订单名义额相对权益：0..3。
    pub size_bucket: i8,
}

impl RlState {
    pub(crate) fn new(
        imbalance_bucket: i8,
        spread_bucket: i8,
        vol_bucket: i8,
        size_bucket: i8,
    ) -> Self {
        Self {
            imbalance_bucket: imbalance_bucket.clamp(-2, 2),
            spread_bucket: spread_bucket.clamp(0, 3),
            vol_bucket: vol_bucket.clamp(0, 3),
            size_bucket: size_bucket.clamp(0, 3),
        }
    }

    /// 状态键：桶位固定顺序，改动顺序会让旧 Q 表失配。
    pub(crate) fn key(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.imbalance_bucket, self.spread_bucket, self.vol_bucket, self.size_bucket
        )
    }
}

/// 执行动作。价格偏移单位 0.01%；等待单位毫秒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RlAction {
    Market,
    Limit(i8),
    Wait(u32),
    Split(u8),
}

impl RlAction {
    pub(crate) fn key(self) -> String {
        match self {
            Self::Market => "market".to_string(),
            Self::Limit(offset) => format!("limit:{}", offset.clamp(0, 2)),
            Self::Wait(ms) => format!("wait:{}", ms),
            Self::Split(parts) => format!("split:{}", parts.clamp(2, 3)),
        }
    }
}

/// 候选动作集。表里没有的动作视为 Q=0，平局时保留 `Market`，
/// 所以空 Q 表的默认行为就是「不干预」。
pub(crate) const ACTIONS: [RlAction; 9] = [
    RlAction::Market,
    RlAction::Limit(0),
    RlAction::Limit(1),
    RlAction::Limit(2),
    RlAction::Wait(500),
    RlAction::Wait(1000),
    RlAction::Wait(2000),
    RlAction::Split(2),
    RlAction::Split(3),
];

/// 表格 Q-learning。键固定为 `(state_key, action_key)`，便于 JSON 持久化。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct QTable {
    q: HashMap<(String, String), f64>,
}

impl QTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, state: &RlState, action: RlAction) -> f64 {
        self.q
            .get(&(state.key(), action.key()))
            .copied()
            .unwrap_or(0.0)
    }

    /// 贪心动作。空表或全平局时返回 `Market`，保证默认零干预。
    pub(crate) fn best_action(&self, state: &RlState) -> RlAction {
        let mut best = ACTIONS[0];
        let mut best_q = f64::NEG_INFINITY;
        for action in ACTIONS {
            let q = self.get(state, action);
            if q > best_q {
                best = action;
                best_q = q;
            }
        }
        best
    }

    /// epsilon-greedy 决策。epsilon 上限 0.5，避免实盘执行长期随机化。
    pub(crate) fn decide(&self, state: &RlState, epsilon: f64) -> RlAction {
        use rand::Rng;
        let roll: f64 = rand::rng().random();
        self.decide_with_roll(state, epsilon, roll)
    }

    /// 纯函数版本：roll 落在 [0,1)，便于测试探索分支。
    pub(crate) fn decide_with_roll(&self, state: &RlState, epsilon: f64, roll: f64) -> RlAction {
        let eps = sanitize(epsilon, 0.0, 0.5);
        let roll = sanitize(roll, 0.0, 1.0 - f64::EPSILON);
        if eps > 0.0 && roll < eps {
            let span = roll / eps;
            let index = (span * ACTIONS.len() as f64) as usize;
            return ACTIONS[index.min(ACTIONS.len() - 1)];
        }
        self.best_action(state)
    }

    fn from_value(value: &Value) -> Self {
        let root = value.get("q").unwrap_or(value);
        let Some(states) = root.as_object() else {
            return Self::new();
        };
        let mut table = Self::new();
        for (state, actions) in states {
            let Some(actions) = actions.as_object() else {
                continue;
            };
            for (action, value) in actions {
                let Some(q) = value.as_f64().filter(|q| q.is_finite()) else {
                    continue;
                };
                table.q.insert((state.clone(), action.clone()), q);
            }
        }
        table
    }
}

fn sanitize(value: f64, min: f64, max: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        min
    }
}

/// 盘口不平衡：买一量/卖一量比。
pub(crate) fn imbalance_bucket(bid_qty: f64, ask_qty: f64) -> i8 {
    if !bid_qty.is_finite() || !ask_qty.is_finite() || bid_qty <= 0.0 || ask_qty <= 0.0 {
        return 0;
    }
    let ratio = bid_qty / ask_qty;
    if ratio >= 3.0 {
        2
    } else if ratio >= 1.5 {
        1
    } else if ratio > 1.0 / 1.5 {
        0
    } else if ratio > 1.0 / 3.0 {
        -1
    } else {
        -2
    }
}

/// 价差分桶：0=<0.02%、1=0.02–0.05%、2=0.05–0.10%、3=>=0.10%。
pub(crate) fn spread_bucket(spread_pct: f64) -> i8 {
    if !spread_pct.is_finite() || spread_pct < 0.0 {
        return 0;
    }
    if spread_pct < 0.02 {
        0
    } else if spread_pct < 0.05 {
        1
    } else if spread_pct < 0.10 {
        2
    } else {
        3
    }
}

/// 波动率分桶：0=<0.5%、1=0.5–1、2=1–2、3=>=2（ATR%）。
pub(crate) fn vol_bucket(atr_pct: f64) -> i8 {
    if !atr_pct.is_finite() || atr_pct < 0.0 {
        return 0;
    }
    if atr_pct < 0.5 {
        0
    } else if atr_pct < 1.0 {
        1
    } else if atr_pct < 2.0 {
        2
    } else {
        3
    }
}

/// 订单大小分桶：名义额/权益，0=<10%、1=10–25%、2=25–50%、3=>=50%。
pub(crate) fn size_bucket(notional: f64, equity: f64) -> i8 {
    if !notional.is_finite() || !equity.is_finite() || notional <= 0.0 || equity <= 0.0 {
        return 0;
    }
    let ratio = notional / equity;
    if ratio < 0.1 {
        0
    } else if ratio < 0.25 {
        1
    } else if ratio < 0.5 {
        2
    } else {
        3
    }
}

pub(crate) fn state_from_market(
    bid_qty: f64,
    ask_qty: f64,
    spread_pct: f64,
    atr_pct: f64,
    notional: f64,
    equity: f64,
) -> RlState {
    RlState::new(
        imbalance_bucket(bid_qty, ask_qty),
        spread_bucket(spread_pct),
        vol_bucket(atr_pct),
        size_bucket(notional, equity),
    )
}

/// `rl_exec` 配置组。缺键或越界一律回落到默认值，配置坏了不能阻断交易。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RlExecConfig {
    pub enabled: bool,
    pub epsilon: f64,
    pub max_wait_ms: u32,
    pub alpha: f64,
    pub gamma: f64,
}

impl Default for RlExecConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            epsilon: 0.05,
            max_wait_ms: 3000,
            alpha: 0.1,
            gamma: 0.9,
        }
    }
}

impl RlExecConfig {
    fn from_value(value: &Value) -> Self {
        let defaults = Self::default();
        let get_number = |key: &str, fallback: f64| {
            value
                .get(key)
                .and_then(Value::as_f64)
                .filter(|item| item.is_finite())
                .unwrap_or(fallback)
        };
        Self {
            enabled: value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.enabled),
            epsilon: sanitize(get_number("epsilon", defaults.epsilon), 0.0, 0.5),
            max_wait_ms: sanitize(
                get_number("max_wait_ms", defaults.max_wait_ms as f64),
                0.0,
                10_000.0,
            ) as u32,
            alpha: sanitize(get_number("alpha", defaults.alpha), 0.01, 1.0),
            gamma: sanitize(get_number("gamma", defaults.gamma), 0.5, 0.99),
        }
    }
}

pub(crate) fn config_from_conn(conn: &Connection) -> RlExecConfig {
    conn.query_row(
        "SELECT value FROM app_settings WHERE key='rl_exec'",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .map(|value| RlExecConfig::from_value(&value))
    .unwrap_or_default()
}

/// 启动/每轮读取 Q 表。缺失或损坏时返回空表，等价于不干预。
pub(crate) fn load_q_table(conn: &Connection) -> QTable {
    let raw = conn
        .query_row(
            "SELECT value FROM engine_state WHERE key=?1",
            [Q_TABLE_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(raw) = raw else {
        return QTable::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(value) => QTable::from_value(&value),
        Err(error) => {
            tracing::warn!(%error, "rl_exec Q 表解析失败，按空表执行");
            QTable::new()
        }
    }
}

/// 下单方式，与 runtime 的 `LiveOrderType` 对应；`Wait` 表示本轮不生成订单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderKind {
    Market,
    Limit,
    Wait,
}

/// 执行器真正能落地的下单方式。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedExecution {
    pub kind: OrderKind,
    pub price: Option<f64>,
    pub action_key: String,
    /// 动作在当前执行器不可实现，已退化。
    pub degraded: bool,
    pub note: Option<String>,
    /// 拆单笔数；非拆单为 1。
    pub parts: u8,
}

/// 把 RL 动作落成真实下单参数。
///
/// - 关闭时原样返回默认执行方式（市场/限价与价格都不动）。
/// - `Market` 保持默认。
/// - `Limit(offset)` 在默认限价上按 0.01% 偏移：买单下移、卖单上移。
/// - `Wait(ms)` 在 `max_wait_ms` 内本轮不下单，候选留待下一轮；超上限才退化为 `Limit(0)`。
/// - `Split(n)` 返回拆单笔数，由调用方按 `n` 笔真实下单。
pub(crate) fn resolve_execution(
    enabled: bool,
    default_kind: OrderKind,
    base_limit_price: Option<f64>,
    action: RlAction,
    side: &str,
    max_wait_ms: u32,
) -> ResolvedExecution {
    let default_price = base_limit_price.filter(|price| price.is_finite() && *price > 0.0);
    let untouched = ResolvedExecution {
        kind: default_kind,
        price: match default_kind {
            OrderKind::Market | OrderKind::Wait => None,
            OrderKind::Limit => default_price,
        },
        action_key: "market".to_string(),
        degraded: false,
        note: None,
        parts: 1,
    };
    if !enabled {
        return untouched;
    }
    match action {
        RlAction::Market => ResolvedExecution {
            action_key: action.key(),
            ..untouched
        },
        RlAction::Limit(offset) => {
            let offset = offset.clamp(0, 2);
            let Some(base) = default_price else {
                return ResolvedExecution {
                    action_key: action.key(),
                    degraded: true,
                    note: Some("缺少可信限价，回退默认执行".to_string()),
                    ..untouched
                };
            };
            let ratio = offset as f64 / 10_000.0;
            let price = if side == "BUY" {
                base * (1.0 - ratio)
            } else {
                base * (1.0 + ratio)
            };
            ResolvedExecution {
                kind: OrderKind::Limit,
                price: Some(price),
                action_key: action.key(),
                degraded: false,
                note: None,
                parts: 1,
            }
        }
        RlAction::Wait(ms) => {
            if ms > 0 && ms <= max_wait_ms {
                return ResolvedExecution {
                    kind: OrderKind::Wait,
                    price: None,
                    action_key: "wait".to_string(),
                    degraded: false,
                    note: Some(format!("本轮等待 {ms}ms，候选留待下一轮重新评估")),
                    parts: 1,
                };
            }
            let Some(base) = default_price else {
                return ResolvedExecution {
                    action_key: action.key(),
                    degraded: true,
                    note: Some("缺少可信限价，回退默认执行".to_string()),
                    ..untouched
                };
            };
            ResolvedExecution {
                kind: OrderKind::Limit,
                price: Some(base),
                action_key: action.key(),
                degraded: true,
                note: Some(format!(
                    "等待 {ms}ms 超过上限 {max_wait_ms}ms，退化为限价挂单"
                )),
                parts: 1,
            }
        }
        RlAction::Split(parts) => {
            let parts = parts.clamp(2, 3);
            ResolvedExecution {
                action_key: action.key(),
                degraded: false,
                note: Some(format!("拆 {parts} 笔下单")),
                parts,
                ..untouched
            }
        }
    }
}

/// 拆单数量：每笔按 `floor` 归整，余量并入最后一笔。
///
/// `floor` 由调用方传入 `SymbolFilter::floor_qty`；单笔归整后为 0
/// 或余量非正时退化为单笔，避免生成无法下单的子单。
pub(crate) fn split_qtys<F>(qty: f64, parts: u8, floor: F) -> Vec<f64>
where
    F: Fn(f64) -> f64,
{
    let parts = parts.clamp(2, 3);
    if !qty.is_finite() || qty <= 0.0 {
        return Vec::new();
    }
    let per = floor(qty / parts as f64);
    if !per.is_finite() || per <= 0.0 {
        return vec![qty];
    }
    let last = qty - per * (parts - 1) as f64;
    if !last.is_finite() || last <= 0.0 {
        return vec![qty];
    }
    let mut qtys = vec![per; parts as usize];
    if let Some(slot) = qtys.last_mut() {
        *slot = last;
    }
    qtys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buckets(imbalance: i8, spread: i8, vol: i8, size: i8) -> RlState {
        RlState::new(imbalance, spread, vol, size)
    }

    #[test]
    fn rl_state_buckets_are_stable() {
        assert_eq!(imbalance_bucket(3.0, 1.0), 2);
        assert_eq!(imbalance_bucket(1.5, 1.0), 1);
        assert_eq!(imbalance_bucket(1.0, 1.0), 0);
        assert_eq!(imbalance_bucket(0.5, 1.0), -1);
        assert_eq!(imbalance_bucket(0.1, 1.0), -2);
        assert_eq!(imbalance_bucket(0.0, 1.0), 0);
        assert_eq!(imbalance_bucket(f64::NAN, 1.0), 0);

        assert_eq!(spread_bucket(0.019), 0);
        assert_eq!(spread_bucket(0.02), 1);
        assert_eq!(spread_bucket(0.049), 1);
        assert_eq!(spread_bucket(0.05), 2);
        assert_eq!(spread_bucket(0.10), 3);
        assert_eq!(spread_bucket(-1.0), 0);

        assert_eq!(vol_bucket(0.4), 0);
        assert_eq!(vol_bucket(0.5), 1);
        assert_eq!(vol_bucket(1.5), 2);
        assert_eq!(vol_bucket(2.0), 3);
        assert_eq!(vol_bucket(f64::NAN), 0);

        assert_eq!(size_bucket(50.0, 1000.0), 0);
        assert_eq!(size_bucket(100.0, 1000.0), 1);
        assert_eq!(size_bucket(300.0, 1000.0), 2);
        assert_eq!(size_bucket(600.0, 1000.0), 3);
        assert_eq!(size_bucket(600.0, 0.0), 0);

        assert_eq!(buckets(9, -5, 7, 9).key(), "2:0:3:3");
    }

    #[test]
    fn split_action_creates_n_orders() {
        let floor = |value: f64| (value * 100.0).floor() / 100.0;
        let qtys = split_qtys(1.0, 3, floor);
        assert_eq!(qtys.len(), 3, "必须拆成 3 笔订单");
        assert!((qtys[0] - 0.33).abs() < 1e-9);
        assert!((qtys[1] - 0.33).abs() < 1e-9);
        assert!((qtys[2] - 0.34).abs() < 1e-9, "余量并入最后一笔");
        assert!(
            (qtys.iter().sum::<f64>() - 1.0).abs() < 1e-9,
            "总量必须等于原 qty"
        );

        let qtys = split_qtys(0.05, 2, floor);
        assert_eq!(qtys.len(), 2);
        assert!((qtys.iter().sum::<f64>() - 0.05).abs() < 1e-9);

        let qtys = split_qtys(0.005, 2, floor);
        assert_eq!(qtys.len(), 1, "单笔归整为 0 时退化为单笔");
        assert!((qtys[0] - 0.005).abs() < 1e-9);

        let qtys = split_qtys(0.0, 3, floor);
        assert!(qtys.is_empty(), "零数量不拆单");
    }

    #[test]
    fn wait_action_skips_order_and_audits() {
        let wait = resolve_execution(
            true,
            OrderKind::Market,
            Some(100.0),
            RlAction::Wait(500),
            "BUY",
            3000,
        );
        assert_eq!(wait.kind, OrderKind::Wait, "上限内必须真实等待，不生成订单");
        assert_eq!(wait.price, None);
        assert!(!wait.degraded);
        assert!(wait.note.unwrap().contains("下一轮"));

        let over = resolve_execution(
            true,
            OrderKind::Market,
            Some(100.0),
            RlAction::Wait(5000),
            "BUY",
            3000,
        );
        assert_eq!(over.kind, OrderKind::Limit, "超出等待上限退化为限价挂单");
        assert!(over.degraded);
    }
}
