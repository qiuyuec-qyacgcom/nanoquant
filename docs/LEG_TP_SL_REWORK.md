# 子腿止盈止损重算与救援后重挂方案

- 状态：已实现（2026-12-10）
- 日期：2026-12-10
- 范围：实盘（live）、模拟盘（demo）、回测引擎（backtest）
- 目标：删除对冲子腿固定的 1%/2% 止盈止损配置；子腿挂出时按自身开仓价继承主仓百分比重算；救援腿并入主仓后保持原止损价、按新均价重算止盈并重挂。

---

## 1. 已确认口径

### 1.1 对冲子腿（反向腿）

- 删除固定配置 `profit_hedge_tp_pct`、`profit_hedge_sl_pct`。
- 从主仓当前 `entry/sl/tp` 反推百分比：

```text
stop_pct = abs(parent.entry - parent.sl) / parent.entry * 100
tp_pct   = parent.tp > 0 ? abs(parent.tp - parent.entry) / parent.entry * 100 : 0
```

- 以子腿自己的实际开仓/成交价 `child_entry` 为基准，方向镜像：

```text
做空子腿：
  tp = child_entry * (1 - tp_pct / 100)
  sl = child_entry * (1 + stop_pct / 100)

做多子腿：
  tp = child_entry * (1 + tp_pct / 100)
  sl = child_entry * (1 - stop_pct / 100)
```

- `parent.tp <= 0` 时，子腿不挂止盈（`tp = 0`），只挂止损。
- 单向模式下对冲腿仍为 `reduce_only` 减仓，不创建子仓、不挂子腿 TP/SL，保持现状。

### 1.2 救援腿并入主仓后（实盘 / 回测）

- 止损价完全不动，继续守住原风险上限。
- 止盈按新均价和原止盈百分比重算：

```text
tp_pct = abs(old_tp - old_entry) / old_entry

做多：new_tp = new_entry * (1 + tp_pct)
做空：new_tp = new_entry * (1 - tp_pct)
```

- 旧止盈单撤销，新止盈单重挂；止损单不撤。交易所保护单为 `closePosition=true`，加仓后会自动覆盖新数量。
- `old_tp <= 0` 时只合并仓位，不重挂止盈。

### 1.3 模拟盘救援子腿

模拟盘救援腿是独立仓位，不并入主仓。

- 子腿 `sl` 沿用主仓当前 `sl_price`，与实盘合并后的止损价保持一致。
- 子腿 `tp` 按子腿开仓价和主仓原止盈百分比重算：

```text
做多子腿：tp = child_entry * (1 + tp_pct / 100)
做空子腿：tp = child_entry * (1 - tp_pct / 100)
```

- 主仓自身的 `sl_price/tp_price` 不改动。

---

## 2. 统一纯函数（rescue.rs）

新增以下函数，实盘、模拟盘、回测共用：

```rust
/// 从主仓 entry/sl/tp 反推价格百分比（百分数，1.0 = 1%）。
pub(crate) fn risk_percentages(entry: f64, sl: f64, tp: f64) -> (f64, f64);

/// 反向子腿 TP/SL；side 是子腿方向，entry 是子腿开仓价。
/// stop_pct/tp_pct 来自主仓。
/// 返回 (tp, sl)；tp_pct 为 0 时 tp 返回 0。
pub(crate) fn hedge_levels(
    side: &str,
    entry: f64,
    stop_pct: f64,
    tp_pct: f64,
) -> (f64, f64);

/// 救援合并后主仓新止盈：保持原 tp 百分比，按 new_entry 重算。
pub(crate) fn recalc_take_profit(
    side: &str,
    old_entry: f64,
    old_tp: f64,
    new_entry: f64,
) -> f64;
```

校验规则：

- `entry/sl/new_entry > 0`，否则返回 0 或原值。
- `stop_pct` 下限 `0.01`，上限建议 `50`。
- `tp_pct = 0` 表示不挂止盈。
- 返回值必须有限且为正；价格 tick 由下单层 `filter.format_price` 处理。
- 现有 `hedge_levels` 位于 `rust/nanoquant/src/rescue.rs` 第 146-155 行，需要替换签名和测试。

---

## 3. 删除固定配置（救援双腿 10 项 → 8 项）

以下位置删除 `profit_hedge_tp_pct` 与 `profit_hedge_sl_pct`：

| 文件 | 位置 |
| --- | --- |
| `rust/nanoquant/src/default_settings.json` | 第 124-125 行 |
| `frontend/src/views/settings/meta.ts` | 第 315-324 行 |
| `frontend/src/views/settingsCatalog.ts` | 第 110-111 行（救援双腿 fields） |
| `rust/nanoquant/src/rescue.rs` | `LegConfig` 字段、`from_strategy` 解析、相关单测 |
| `rust/nanoquant/src/backtest/mod.rs` | `RunConfig` 字段、`default_hedge_tp/sl`、`Default` 赋值 |
| `rust/nanoquant/src/backtest/api.rs` | `RunRequest` 字段、`config_from` 赋值 |
| `rust/nanoquant/src/cli.rs` | `Options.hedge_tp/hedge_sl`、`--hedge-tp-pct`/`--hedge-sl-pct` 解析、`backtest_command` 赋值 |
| `rust/nanoquant/src/runtime/tests.rs` | 第 4609-4610、4788-4789 行测试 JSON 配置键 |

说明：

- 现有 DB 中残留的旧键不需要迁移；`LegConfig::from_strategy` 不再读取，前端不再展示。
- 回测 API 客户端继续传这两个字段会被 serde 忽略。
- CLI 未知参数会被现有解析器静默忽略；如果需要提示，可在删除参数分支后对 `--hedge-tp-pct/--hedge-sl-pct` 输出一条 warn。

---

## 4. 实盘运行时代码

### 4.1 `live_leg_plans`（runtime.rs 约 2570-2670 行）

对冲腿计算改为：

```rust
let (stop_pct, tp_pct) = crate::rescue::risk_percentages(row.entry, row.sl, row.tp);
let (tp, sl) = crate::rescue::hedge_levels(hedge_side, mark, stop_pct, tp_pct);
```

删除对 `cfg.profit_hedge_tp_pct/sl_pct` 的引用。

这里的 `mark` 只是计划时估算；实盘成交后必须按真实 `avg_price` 重算，见 4.4。

### 4.2 `settle_live` 救援分支（runtime.rs 约 6697-6835 行）

父仓查询增加 `side/sl_price/tp_price`：

```sql
SELECT qty, entry_price, leverage, features, side, sl_price, tp_price
FROM positions
WHERE id=?1 AND mode='live' AND status='open'
```

成交后：

1. 计算 `new_qty`、`new_entry`（现有逻辑不变）。
2. 计算新止盈：

```rust
let new_tp = crate::rescue::recalc_take_profit(
    side,
    entry_price,
    tp_price,
    new_entry,
);
```

3. 更新父仓，增加 `tp_price`，不改 `sl_price`：

```sql
UPDATE positions
SET qty=?1, entry_price=?2, mark_price=?2, margin=?3, features=?4, tp_price=?5
WHERE id=?6
```

4. 同一事务内写入重挂标记：

```sql
INSERT OR REPLACE INTO engine_state(key, value, updated_at)
VALUES('protection_rehang.' || parent_id, '<json>', <now>)
```

JSON 示例：

```json
{
  "symbol": "BTCUSDT",
  "side": "long",
  "sl_price": 90.0,
  "tp_price": 107.7153846
}
```

5. 记录 `engine_events`，包含旧止盈、新止盈、新均价、合并后数量。
6. 提交事务。

### 4.3 新增 `process_protection_rehangs`

在每轮 `ensure_protection` 之前调用，例如 runtime.rs 7574 行附近：

```rust
self.process_protection_rehangs(creds, gateway, dual_side).await?;
let protect_failures = self.ensure_protection(creds, gateway, dual_side).await?;
```

处理步骤：

1. 读取所有 `engine_state` 中 `protection_rehang.%` 标记。
2. 查父仓是否仍 `status='open'`；已平仓则删除标记并结束。
3. 查询当前活动的止盈订单行：

```sql
SELECT id, exchange_order_id, client_order_id
FROM orders
WHERE mode='live'
  AND symbol=?1
  AND side = CASE ?2 WHEN 'long' THEN 'SELL' ELSE 'BUY' END
  AND purpose='take_profit'
  AND status IN ('SUBMITTING','ACCEPTED','NEW','UNKNOWN')
ORDER BY id DESC
LIMIT 1
```

4. 撤旧止盈，禁止使用 `cancel_all_orders`，避免误撤同标的挂单或对冲开仓单：
   - 查询 `/fapi/v1/openAlgoOrders?symbol=<symbol>`，按 `clientAlgoId` 或 `algoId` 匹配；命中则 `DELETE /fapi/v1/algoOrder?algoId=<id>`。
   - 再查询 `/fapi/v1/openOrders?symbol=<symbol>`，按 `clientOrderId` 或 `orderId` 匹配；命中则 `DELETE /fapi/v1/order?symbol=<>&orderId=<id>`。
   - 两边都查不到：视为旧单已消失，继续。
   - 网络错误或未知结果：保留标记，下一轮重试；不要把订单标记为 CANCELED，防止重复挂止盈。
5. 撤单成功后：`UPDATE orders SET status='CANCELED' WHERE id=?`。
6. 删除 `protection_rehang.<id>` 标记。
7. 不在本函数内挂新止盈；紧随其后的 `ensure_protection` 会根据更新后的 `positions.tp_price` 和已取消的旧订单记录，自动补挂新止盈。
8. `tp_price <= 0` 或无效时删除标记，不挂止盈。

### 4.4 `settle_live` 对冲成交分支（runtime.rs 约 6837-6904 行）

在 `insert_entry_position` 之前，按真实成交价重算子腿 TP/SL：

```rust
let mut entry: EntryTerms = serde_json::from_str(&raw)?;

if let Some(parent_id) = features
    .as_deref()
    .and_then(crate::rescue::parent_id)
{
    if let Some((p_entry, p_sl, p_tp)) = query_parent(parent_id) {
        let (stop_pct, tp_pct) =
            crate::rescue::risk_percentages(p_entry, p_sl, p_tp);
        let (tp, sl) = crate::rescue::hedge_levels(
            &plan.position_side,
            *avg_price,
            stop_pct,
            tp_pct,
        );
        entry.take_profit = tp;
        entry.stop = sl;
    }
}

Self::insert_entry_position(..., &entry, ...)?;
```

说明：

- 主仓查不到时，回退使用计划中的 `entry`（基于 `mark` 的估算）。
- 子仓 SL/TP 会在下一轮 `ensure_protection` 按 DB 值挂出，无需额外撤单。
- `tp_pct = 0` 时子仓 `take_profit = 0`，只挂止损。

### 4.5 模拟盘腿（runtime.rs 约 6225-6332 行）

救援子腿：

```rust
let (_, tp_pct) = crate::rescue::risk_percentages(row.entry, row.sl, row.tp);
let tp = match row.side.as_str() {
    "long" => mark * (1.0 + tp_pct / 100.0),
    "short" => mark * (1.0 - tp_pct / 100.0),
    _ => 0.0,
};
let sl = row.sl;

Self::insert_demo_leg(..., sl, tp, ...)?;
```

对冲子腿：

```rust
let (stop_pct, tp_pct) =
    crate::rescue::risk_percentages(row.entry, row.sl, row.tp);
let (tp, sl) = crate::rescue::hedge_levels(hedge_side, mark, stop_pct, tp_pct);
```

删除对 `cfg.profit_hedge_tp_pct/sl_pct` 的引用。

模拟盘以 `mark` 成交，因此计划时算出的值就是子腿开仓价对应的值，无需二次重算。

---

## 5. 回测引擎

文件：`rust/nanoquant/src/backtest/engine.rs`

### 5.1 `maybe_add_rescue`（约 603-660 行）

合并前先保存旧 entry 和旧 tp，再计算 `tp_pct`：

```rust
let old_entry = position.entry;
let old_tp = position.tp_price;
let tp_pct = if old_tp > 0.0 {
    (old_tp - old_entry).abs() / old_entry
} else {
    0.0
};
```

更新仓位：

```rust
position.qty = new_qty;
position.entry = new_entry;
position.notional += add_notional;
position.margin += add_margin;
position.entry_fee += fee;
position.rescue_adds += 1;

if tp_pct > 0.0 {
    position.tp_price = match position.side {
        Side::Long => new_entry * (1.0 + tp_pct),
        Side::Short => new_entry * (1.0 - tp_pct),
    };
}

// 止损价不变；仅更新报告里的实际止损距离百分比
position.stop_pct =
    (new_entry - position.stop_price).abs() / new_entry * 100.0;
```

### 5.2 `maybe_open_hedge`（约 516-600 行）

删除：

```rust
let stop_pct = config.profit_hedge_sl_pct.max(0.1);
let tp_pct = config.profit_hedge_tp_pct.max(0.1);
```

改为：

```rust
let stop_pct =
    (position.entry - position.stop_price).abs() / position.entry * 100.0;
let tp_pct = if position.tp_price > 0.0 {
    (position.tp_price - position.entry).abs() / position.entry * 100.0
} else {
    0.0
};
```

子腿价格：

```rust
let (stop_price, tp_price) = match side {
    Side::Short => (
        entry_price * (1.0 + stop_pct / 100.0),
        if tp_pct > 0.0 {
            entry_price * (1.0 - tp_pct / 100.0)
        } else {
            0.0
        },
    ),
    Side::Long => (
        entry_price * (1.0 - stop_pct / 100.0),
        if tp_pct > 0.0 {
            entry_price * (1.0 + tp_pct / 100.0)
        } else {
            0.0
        },
    ),
};
```

`tp_pct = 0` 时子腿 `tp_price = 0`，现有退出逻辑已支持。

### 5.3 清理 `RunConfig / API / CLI`

按第 3 节删除回测侧两个字段及 CLI 参数。

---

## 6. 实盘重挂时序

```text
救援市价单成交
  -> settle_live 救援分支
     -> 更新父仓 qty / entry / margin / tp_price（sl_price 不动）
     -> 写 protection_rehang.<parent_id> 标记
     -> commit
  -> 同一轮周期
     -> process_protection_rehangs
        -> 父仓仍 open
        -> 精准撤销旧 TP 订单
        -> orders 行标记 CANCELED
        -> 删除标记
     -> ensure_protection
        -> 发现 tp_price > 0 且无活动 TP 订单
        -> 按新 tp_price 挂新 TP
        -> SL 订单保持原价，closePosition=true 自动覆盖新数量
```

---

## 7. 边界与风控

1. 止损单不撤：交易所保护单为 `closePosition=true`，加仓后自动覆盖新数量；只处理止盈。
2. 禁止 `cancel_all_orders`：会误撤同标的的其他挂单或对冲开仓单，必须按 `client_order_id/exchange_order_id` 精准撤止盈。
3. 父仓已平：处理重挂标记前先检查 `status='open'`，已平仓直接丢弃。
4. 旧止盈已触发：撤单返回不存在/已成交时，重新检查父仓；已平仓则清标记；仍开仓则把订单行标记 CANCELED，交给 `ensure_protection` 重挂。
5. 多次救援：每次成交都重算止盈并覆盖 `protection_rehang.<parent_id>`；`rescue_max_adds > 1` 同样成立。
6. 主仓无止盈：`tp_price <= 0` 时子腿不挂止盈，救援后也不重挂。
7. 百分比合法性：`stop_pct` 下限 `0.01`；`tp_pct = 0` 表示不挂止盈；异常值跳过并记 warn。
8. 单向模式：对冲腿走 `reduce_only` 减仓，不创建子仓、不挂子腿 TP/SL，保持现有分支。
9. 价格精度：DB 存原始计算值，下单时由 `format_price` 对齐 tick；测试使用容差断言。
10. 重挂窗口：救援成交到下一轮重挂之间，旧止盈仍在交易所，窗口为一轮周期。若需要更实时，可在 `settle_live` 后立即触发一次重挂，但不要绕过 `orders` 表的 CANCELED 标记。
11. 对冲计划价差：计划时用 `mark` 估算，成交后必须用实际 `avg_price` 重算；两者可能有滑点差异。
12. 回测止损/止盈字段：`stop_pct` 改为按新均价报告；`tp_pct` 保持原百分比。

---

## 8. 验证用例

### 8.1 对冲子腿百分比

主仓 long：entry 100、sl 90、tp 120，即 stop 10%、tp 20%。

子腿 short 在 117 开仓：

- sl = 117 × 1.10 = 128.7
- tp = 117 × 0.80 = 93.6

### 8.2 实盘对冲按成交价重算

计划时 mark = 117，实际成交 avg = 118：

- sl = 118 × 1.10 = 129.8
- tp = 118 × 0.80 = 94.4

断言 DB 子仓 `sl_price/tp_price` 使用 118 的结果。

### 8.3 救援合并

主仓 long：qty 1、entry 100、sl 90、tp 110。

救援成交 0.3 @ 91：

- new_qty = 1.3
- new_entry = 97.9230769
- sl_price 仍为 90
- new_tp = 97.9230769 × 1.10 = 107.7153846
- `engine_state` 存在 `protection_rehang.<parent_id>`
- 处理后旧 TP 订单 CANCELED，新 TP 以 107.715 挂出

### 8.4 回测

- 救援：`stop_price` 不变，`tp_price` 变为 `new_entry × 原 tp_pct`。
- 对冲：子腿 TP/SL 来自主仓百分比 × 子腿开仓价，不再受固定 1%/2% 影响。
- 更新现有测试：
  - `rescue_adds_near_stop_and_merges_average_entry`
  - `profit_hedge_opens_opposite_leg_near_take_profit`
  - `live_leg_plans` 对冲用例
  - `live_rescue_fill_merges_into_parent_position`

### 8.5 配置与 UI

- 救援双腿配置从 10 项变为 8 项。
- 全局搜索 `profit_hedge_tp_pct|profit_hedge_sl_pct`，代码、默认配置、前端应为 0 处（历史文档除外）。

---

## 9. 验证命令

```bash
cd rust/nanoquant
cargo clippy --all-targets -- -D warnings
cargo test --bin nanoquant backtest::
cargo test --bin nanoquant runtime::

cd ../../frontend
npm run typecheck
npm run test
npm run build
```

---

## 10. 注意事项

- 改动后，之前基于固定 1%/2% 对冲腿的回测结果全部作废，需要重跑。新的对冲腿 TP/SL 会继承主仓 2%-8% 的止损/止盈距离，胜率和亏损结构会明显变化。
- 实盘上线前先用模拟盘验证 `protection_rehang` 的撤单/重挂链路，重点测试：
  - 旧止盈已成交；
  - 撤单网络超时；
  - 主仓已平仓。
- 本方案不改变 `rescue_max_risk_pct` 的判定基准（当前权益），也不改变救援触发距离、加仓比例和最大加仓次数。
