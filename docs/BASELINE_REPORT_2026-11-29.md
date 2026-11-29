# 半 AI 优化 M0 基线报告

> 数据源：`../../data/nanoquant.db`（只读）；生成时间：1795914123 (Unix)；口径：净盈亏 = 价差盈亏 - 开仓费 - 平仓费。

> **数据完整性声明**：本地库 `trades`=0、`signals`=0。
> 本机无法重算线上 13 笔基线；请按第 10 节导出线上库后重跑同一生成器。

## 1. 数据范围

| 模式 | 成交笔数 | 净 PnL | 手续费 |
|---|---:|---:|---:|

信号审计总行数：0。

## 2. 交易基线

| 指标 | 数值 |
|---|---:|
| 已平仓 | 0 笔 |
| 胜/负 | 0 / 0 |
| 胜率 | 0.00% |
| 净 PnL | 0.0000 USDT |
| 手续费 | 0.0000 USDT |
| 平均持仓 | 0.00 小时 |

> 本报告按本地库实际行数统计；线上 13 笔的最终口径以第 8 节 SQL 复核为准。

## 3. 退出原因归因

| 退出原因 | 笔数 | 净 PnL | 平均 PnL |
|---|---:|---:|---:|

> `venue_sync` 只应作为对账回退；快速对账已先匹配交易所成交与条件单。

## 4. 逐笔交易（最近 30 笔）

| id | 标的 | 方向 | 退出 | 净 PnL | 费用 | 持仓(h) | AI | 复核 |
|---:|---|---|---|---:|---:|---:|---|---|

## 5. AI 元数据覆盖

- 当前库尚未迁移 `trades.ai_action` 等列；部署 M0 后重启自动补列。

## 6. 信号审计分布

| decision | ai_action | 条数 |
|---|---|---:|

## 7. 评分分布

| \|score\| | 信号数 | 已开仓 | AI 复核 |
|---|---:|---:|---:|

## 8. AI 否决组 vs 采纳组（反事实）

- 当前库没有可用的真实 AI 复核样本（排除 fail-open 与低分量化拒绝）。

## 9. 线上核对 SQL

```sql
-- 13 笔重新归因：逐笔看退出原因、净盈亏、两费合计与开仓 AI 结论
SELECT id, symbol, side, exit_reason, pnl, fees, hold_seconds,
       ai_action, ai_reviewed, ai_confidence, ai_scale, ai_reason
FROM trades WHERE mode='live' ORDER BY closed_at DESC LIMIT 13;

-- 手续费误差：应与交易所账单逐笔可解释
SELECT id, symbol, pnl, fees, realized_pnl
FROM trades WHERE mode='live' ORDER BY closed_at DESC LIMIT 13;

-- 连亏计数与冷静期
SELECT key, value, updated_at FROM engine_state
WHERE key IN ('consecutive_losses','loss_halt_until','entry_pause_until','entry_pause_reason');

-- AI 双向对比（接口口径）
-- curl -fsS -H "Authorization: Bearer <token>" \
--   http://127.0.0.1:8899/api/v1/engine/ai-value
```
## 10. 复现与线上补齐

本地库导出后，用同一生成器重跑即可得到线上基线：

```bash
cd rust/nanoquant
NANOQUANT_BASELINE_DB=/path/to/nanoquant.db \
  NANOQUANT_BASELINE_REPORT=../../docs/BASELINE_REPORT_2026-11-29.md \
  cargo test --test baseline_report -- --ignored --nocapture
```

生成器只读数据库，不启动服务、不写业务表；线上库建议先停写或使用只读副本。
