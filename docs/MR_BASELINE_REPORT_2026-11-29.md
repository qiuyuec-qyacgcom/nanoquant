# 震荡段（Range / Mean Reversion）基线报告

> 线上：http://54.65.96.181:8899；版本 1.1.0；模式 live；采样时间 2026-11-29。
> 数据来源：线上 `/engine/stats`、`/engine/signals?limit=1000`、`/engine/trades?limit=500`、`/engine/ai-value`；本地 `data/nanoquant.db`。

## 1. 结论

- **线上 1.1.0 不具备 MR 可观测字段**：`signals.features` 里没有 `regime`/`sub_regime`/`mean_reversion`，`trades` API 不返回 `features`/`strategy_type`。
- 因此无法回答“MR 是没触发，还是触发了但亏”，T0.2 的 MR 分账验收必须等 T0.1 部署后重跑。
- 线上 14 笔平仓中 `venue_sync` 4 笔、`manual` 4 笔，共 8 笔；归因问题在 M0 T0.2 已修但尚未部署。
- 本地 `data/nanoquant.db` 的 `trades`/`signals` 均为 0，无法用本地库替代线上样本。

## 2. 线上快照

| 指标 | 数值 |
|---|---:|
| 已平仓 | 14 笔 |
| 胜率 | 42.86% |
| 净 PnL（旧口径） | 0.3200 USDT |
| 信号审计样本 | 1000 条 |
| AI 否决样本（反事实） | 248 条 |
| AI 否决 24h 平均反事实收益 | 1.2722% |
| AI 否决命中率 | 43.15% |

### 2.1 信号分布

| decision | 条数 |
|---|---:|
| rejected | 747 |
| flat | 250 |
| pending | 3 |

| regime（features 内） | 条数 |
|---|---:|
| none | 1000 |

样本中可识别为 MR 的信号：**0** 条。

### 2.2 出场原因

| exit_reason | 笔数 |
|---|---:|
| venue_sync | 4 |
| manual | 4 |
| global_take_profit | 6 |

## 3. 代码侧已落地的 MR 口径

- 区间快照：`regime::analyze` 输出 ADX、ATR%、EMA 斜率、带宽分位、效率系数、触碰次数、上下边界、突破分数；
- 子类型：`quiet_range` / `volatile_range` / `choppy_trend` / `breakout_risk` / `trend` / `chaos`；只有 `volatile_range` 进入 MR；
- 入场：边界带、反转确认、量能上限、扣双边费+滑点+资金费后的空间门槛；中轨/低质量区间不产生 MR；
- 风险预算：MR 独立杠杆 5–16x、保证金上限 20%、并发与同向上限；
- 审计：`signals/positions/trades` 落 `regime`、`sub_regime`、`strategy_type`、`regime_metrics`；
- AI：复核上下文带 MR 子类型、边界、突破风险；支持 `mr_ai_review_enabled` 人工关闭。

合成序列分类测试已覆盖：活跃宽幅震荡、安静窄幅、趋势中继、真突破；MR 测试覆盖确认/缩量/成本/独立止损。

## 4. 部署后必须重跑的核对

```bash
# 1) MR 分账汇总
curl -fsS -H "Authorization: Bearer <token>" http://54.65.96.181:8899/api/v1/engine/stats
# 2) 只看 MR 信号
curl -fsS -H "Authorization: Bearer <token>" "http://54.65.96.181:8899/api/v1/engine/signals?strategy_type=mean_reversion&limit=500"
# 3) 只看 MR 成交
curl -fsS -H "Authorization: Bearer <token>" "http://54.65.96.181:8899/api/v1/engine/trades?strategy_type=mean_reversion&limit=500"
```

通过标准：`mr.signals.mean_reversion.signals > 0` 且能同时看到 `ai_reviewed`、`ai_veto`、`opened`；`mr.trades.by_strategy.mean_reversion` 有笔数、胜率、PF、费用与出场分布。

## 5. 数据完整性声明

- 线上旧版本无 MR 字段，本报告只能给出“不可观测”的结论，不能给出 MR 胜率/PF。
- 本地库为空；不得用合成数据冒充线上基线。
- T0.2 状态：**BLOCKED（待部署 T0.1 后重跑）**。
