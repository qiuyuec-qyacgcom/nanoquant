# 策略族贡献归因（P4a：组合层 stacking 前置）

- 日期：2026-12-13
- 状态：研究记录（只读归因，不改变任何线上配置）
- 范围：复用 `backtest` 报告中的 `metrics.by_strategy` / `metrics.by_family`，不新增模型、不注册权重
- 关联文档：
  - `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5（研究治理）
  - `docs/superpowers/specs/2026-12-13-family-regime-weights.md`（P3/P3b 失败结论）

## 1. 目的

P3/P3b 的教训是「按族一刀切降权」没有区分力。组合层 stacking 的第一步不是直接加权，而是先回答：

1. 各策略族在窗口 A/B 的真实 PnL、胜率、期望分别是多少？
2. 是否存在「同一族在不同窗口符号翻转」的结构性差异？
3. 哪些族值得进入下一批组合权重预注册？

## 2. 实现

`rust/nanoquant/src/backtest/metrics.rs`：

- `metrics.by_strategy`：按每笔交易的 `factor_scores[0].0`（胜出策略名）聚合 `trades`、`pnl`、`win_rate`；
- `metrics.by_family`：按 `StrategyKind::family()` 映射到六族/事件类后聚合；
- 空 `factor_scores`（对冲腿等）归入 `unknown`。

这是对现有 `by_exit_reason` / `by_symbol` / `by_model_version` 的只追加扩展，不改变原有指标。

## 3. 归因结果（baseline，窗口 A/B）

### 窗口 A（下跌）

| 族 | 交易数 | PnL | 胜率 | 期望/笔 |
| --- | --- | --- | --- | --- |
| `breakout` | 11 | +0.63 | 18.2% | +0.06 |
| `momentum` | 5 | **-10.22** | 0.0% | -2.04 |
| `mean_reversion` | 1 | +3.89 | 100% | +3.89 |
| `combined`（nq_qxqy） | 1 | -1.30 | 0.0% | -1.30 |

### 窗口 B（上涨）

| 族 | 交易数 | PnL | 胜率 | 期望/笔 |
| --- | --- | --- | --- | --- |
| `breakout` | 2 | +12.27 | 50.0% | +6.13 |
| `momentum` | 4 | **+33.84** | 50.0% | +8.46 |
| `mean_reversion` | 1 | +24.93 | 100% | +24.93 |

### 按策略（窗口 A/B）

| 策略 | A 交易/PnL | B 交易/PnL |
| --- | --- | --- |
| `breakout` | 9 / +2.03 | 2 / +12.27 |
| `trend_pullback`（momentum） | 5 / **-10.22** | 4 / **+33.84** |
| `regime_switch`（mean_reversion） | 1 / +3.89 | 1 / +24.93 |
| `nq_qxqy`（combined） | 1 / -1.30 | — |
| `volatility_breakout`（breakout） | 2 / -1.40 | — |

## 4. 结论

1. **`momentum`（`trend_pullback`）是唯一跨窗口符号翻转的族**：窗口 A 5 笔全亏 -10.22，窗口 B 4 笔 +33.84。它才是 T8 中「窗口 A 停用 momentum 后略劣化」与「窗口 B 停用 breakout 后大劣化」背后的主要结构性来源。
2. **`breakout` 在两窗口均为正贡献**：A +0.63、B +12.27；P3/P3b 把 breakout 降权，方向与归因相反，因此必然在 B 损伤收益、在 A 也无法补偿 momentum 的亏损。
3. **`mean_reversion` 两窗口均为正**（A +3.89、B +24.93），不应降权。
4. 组合层下一批应优先验证 **momentum 的 regime 条件化**（RiskOff 降权、RiskOn 保留），而不是继续调 breakout。

## 5. 产物

- `data/backtest/family_regime/family_attribution.json`
- 原始报告：`data/backtest/family_regime/baseline_a.json`、`baseline_b.json`

## 6. 限制

- 样本很小（A 18 笔、B 7 笔），归因只能作为下一批预注册的先验，不能直接上线；
- 两窗口已参与 P3/P3b 观察，P4b 必须使用未参与归因的第三个固定窗口作为判定集，A/B 仅作观察。