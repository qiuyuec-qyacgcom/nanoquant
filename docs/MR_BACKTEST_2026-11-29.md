# 震荡段 MR 回测与上线评估（T6）

> 对应任务：`RANGE_MEAN_REVERSION_TASKS.md` 的 T6.1–T6.5
> 状态：**BLOCKED（缺样本外历史数据集）**；方法与工具已就位，未产出虚构 OOS 结果。

## 1. 已完成的基础设施

- `regime::analyze`：逐 bar 输出 ADX、ATR%、EMA 斜率、带宽分位、效率系数、触碰次数、区间边界、突破分数与子类型。
- `mean_reversion::mean_reversion_signal_with`：边界带、反转确认、量能上限、扣费后空间门槛。
- `backtest_engine`：已复用实盘 MR 信号与独立止损止盈；合成 range 用例通过（`mean_reversion_trades_in_range_with_independent_stops`）。
- 审计口径：`signals/positions/trades` 均落 `regime/sub_regime/strategy_type/regime_metrics`，回测与实盘可按子类型分桶。

## 2. 数据集要求（T6.1）

- 4h（与实盘 `strategy.timeframe` 对齐），只用已收盘 bar。
- 按历史时点构建动态标的池，禁止用当前池回溯，避免幸存者偏差。
- 每根 bar 记录：`regime`、`sub_regime`、ADX、ATR%、带宽分位、效率系数、触碰次数、上下边界、突破分数、量能比、点差。
- 数据源优先级：线上 `market_candles` 导出 → Binance 公开 K 线补齐；本地空库不得冒充。

## 3. 标签与样本（T6.2）

- 三重障碍：止盈、止损、时间到期；距离按 ATR/波动缩放。
- 与实盘出场规则一致：MR 独立保证金止损止盈、全局止损止盈、时间退出、手动/对账。
- 扣除双边手续费、滑点、资金费；超时样本单独标记，不混入成功/失败。
- 时间切分：purged walk-forward + embargo，禁止随机打乱。

## 4. 变体对比（T6.3）

至少比较以下组合，每次只改一类：

| 变体 | 目的 |
|---|---|
| MR 关闭 vs 开启 | MR 是否有独立正期望 |
| 有确认 vs 无确认 | 反转确认是否减少接飞刀 |
| 缩量 vs 边界放量后回落 | 量能规则是否贡献 edge |
| quiet/volatile/choppy/breakout 分桶 | 哪类区间真正可做 |
| MR 风险预算 5x/10% vs 趋势预算 | 风险占用是否拖累组合 |

出场规则保持当前实盘口径，不在回测里另造规则。

## 5. 组合与上线（T6.4–T6.5）

- 趋势与 MR 分开记账，比较组合 PF、最大回撤、资金占用与相关性。
- 通过条件：扣费后 MR 期望为正；组合 PF/回撤不劣于纯趋势；样本量足够。
- 上线顺序：模拟盘 → 小仓 → 全量；`strategy.mr_enabled` 可独立关闭，趋势链路不受影响。
- 任何退化立即关闭 MR，保留旧参数集与回滚开关。

## 6. 当前阻塞

- 本地 `data/nanoquant.db` 的 `trades`/`signals` 为 0，无历史 `market_candles`。
- 线上 1.1.0 的 signals/trades API 不含 regime/strategy_type，且未提供历史 K 线导出接口。
- 因此 T6.1–T6.5 不能在本轮产出可信 OOS 数字；不得用合成样本替代。

## 7. 解锁步骤

1. 部署包含 T0.1 的版本，至少积累 2 周 MR/趋势分账样本。
2. 导出线上 `market_candles`（或按同一标的池从 Binance 拉 4h 历史）。
3. 用 `regime::analyze` 重建逐 bar 区间快照，跑 T6.2 标签与 T6.3 变体。
4. 按 G2/G3 决策门评审；不达标不启用 MR 扩权。