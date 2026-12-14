# Breakout 极端 regime 条件化预注册（P3b）

- 日期：2026-12-13
- 状态：预注册，运行前冻结
- 范围：研究轨道；复用 `ensemble.family_condition_weights` 配置与 `backtest` 路径，不改线上引擎、不注册权重、不改 `model_active`
- 关联文档：
  - `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5（研究治理）
  - `docs/superpowers/specs/2026-12-13-family-regime-weights.md` §9–§10（P3 与单族诊断）

## 1. 背景与假设

P3 的「一次改六族」先验表失败；单族诊断显示：

- `breakout` 在 `risk_off` 统一降到 0.5 时，窗口 B 收益 -45.44pp、窗口 A -5.93pp；
- `mean_reversion` 的降权也拖累两窗口；
- `relative_value` / `carry` / `flow` 的 0.5 权重完全无影响。

P3b 只保留一个假设：

- **H1：breakout 只在「深度 RiskOff」时降权才能避免窗口 B 的误伤。** 普通 RiskOff（BTC 24h 在 -2% ~ -3% 之间或 breadth 在 25%~40% 之间）仍保持 1.0；只有 BTC 24h ≤ -3.0% 且 breadth ≤ 25% 时才把 breakout 权重降到 0.5。

其他五族全部保持 1.0；不降 `mean_reversion`；不改事件类与 Combined。

## 2. 条件定义

| 字段 | 阈值 | 说明 |
| --- | --- | --- |
| `btc_return_24h` | ≤ -3.0% | 深度下跌 |
| `breadth_pct` | ≤ 0.25 | 上涨标的占比 ≤ 25% |
| `weight` | 0.5 | 同时满足上述两条时 breakout 族的分数乘数；否则 1.0 |

## 3. 判据（P3b）

固定窗口与 P3 一致：

- 窗口 A（下跌）：`1795327199999 → 1796083199999`
- 窗口 B（上涨）：`1794554399999 → 1795327199999`
- 标的：`universe_gate.json` 前 100 个；1h；`entry_mode=ensemble`；默认成本与执行参数。

四条全部满足才算通过：

| 编号 | 判据 | 阈值 |
| --- | --- | --- |
| V1 | 窗口 A 总收益 − baseline | ≥ +5pp |
| V2 | 窗口 A 最大回撤 − baseline | ≤ +10pp |
| V3 | 窗口 B 总收益 − baseline | ≥ −10pp |
| V4 | 窗口 B 最大回撤 − baseline | ≤ +10pp |

判定规则：

- 四条全过 → 记为「P3b 候选」，进入人工审核；不自动上线；
- 任一不过 → 冻结为「P3b 未通过」，不调参重试。

## 4. 参数清单（逐项）

| 参数 | 本批取值 | 范围 | 说明 |
| --- | --- | --- | --- |
| `family_condition_weights_file` | `data/backtest/family_regime/weights_breakout_extreme.json` | JSON 文件 | 条件权重 |
| `breakout.btc_return_24h_max` | `-3.0` | 任意 | BTC 24h 收益上限（百分数） |
| `breakout.breadth_max` | `0.25` | `[0,1]` | 上涨标的占比上限 |
| `breakout.weight` | `0.5` | `[0,2]` | 命中时的分数乘数 |
| 其他五族 | `1.0` | — | 不调整 |
| `entry_mode` | `ensemble` | `model` / `ensemble` | 与线上默认一致 |
| `interval` | `1h` | 1h | 固定 |

## 5. 实现清单

| 文件 | 变更 |
| --- | --- |
| `rust/nanoquant/src/entry_strategies.rs` | `EnsembleConfig` 新增 `family_condition_weights`；解析 `ensemble.family_condition_weights`（只接受六族）；`evaluate` 在族 regime 乘数之外再乘条件权重，并写入 `market_context.family_condition_weight` |
| `rust/nanoquant/src/backtest/mod.rs` | `RunConfig` 新增 `family_condition_weights`（serde default 空） |
| `rust/nanoquant/src/backtest/runtime_replay.rs` | 注入条件权重到策略配置 |
| `rust/nanoquant/src/backtest/api.rs` | `RunConfig` 构造补空默认值 |
| `rust/nanoquant/src/cli.rs` | 新增 `--family-condition-weights-file`，`backtest` 命令读取并传入 |
| `rust/nanoquant/src/default_settings.json` | `ensemble.family_condition_weights` 默认空对象 |
| `rust/nanoquant/src/entry_strategies/tests.rs` | 条件命中/不命中、边界、事件类不受影响测试 |

非破坏性约束：

- 空配置 = 所有条件乘数 1.0，与现有行为逐位一致；
- P3 的 `family_regime_weights` 与 T8 的 `disabled_families` 保留；
- 事件类与 Combined 永不参与条件权重。

## 6. 复现命令

```text
nanoquant ops backtest --db <db> --symbols <100 标的> --interval 1h \
  --entry-mode ensemble --start-ts 1795327199999 --end-ts 1796083199999 \
  --family-condition-weights-file data/backtest/family_regime/weights_breakout_extreme.json \
  --format json
```

## 7. 产物

- 权重文件：`data/backtest/family_regime/weights_breakout_extreme.json`
- 回测报告：`data/backtest/family_regime/p3b_a.json`、`p3b_b.json`
- 对比摘要：`data/backtest/family_regime/p3b_summary.json`

## 8. 运行结果（2026-12-13，P3b）

**数据**：`F:\nanoquant-training\backtest_nq.db`；`universe_gate.json` 前 100 标的；1h；固定窗口 A/B；`entry_mode=ensemble`；`family_condition_weights` 为 `breakout` 在 `btc_return_24h <= -3.0` 且 `breadth <= 0.25` 时权重 0.5。

| 窗口 | 配置 | 交易数 | 总收益 | Sharpe | 最大回撤 |
| --- | --- | --- | --- | --- | --- |
| A（下跌） | baseline | 18 | **-17.24%** | -1.44 | 42.32% |
| A（下跌） | P3b | 18 | **-17.24%** | -1.44 | 42.32% |
| B（上涨） | baseline | 7 | **+163.13%** | 12.66 | 31.35% |
| B（上涨） | P3b | 7 | **+117.70%** | 10.71 | 32.67% |

| 编号 | 判据 | 实测 | 判定 |
| --- | --- | --- | --- |
| V1 | 窗口 A 收益 − baseline ≥ +5pp | **0.00pp** | FAIL |
| V2 | 窗口 A 回撤 − baseline ≤ +10pp | 0.00pp | PASS |
| V3 | 窗口 B 收益 − baseline ≥ −10pp | **-45.44pp** | FAIL |
| V4 | 窗口 B 回撤 − baseline ≤ +10pp | +1.32pp | PASS |

**判定**：V1/V3 不通过，**P3b 未通过（观察）**。按预注册规则不调参重试、不上线。

**备注**：

- `p3b_a` 与 `baseline_a` 逐位一致，说明「深度 RiskOff」条件在窗口 A 没有触发或没有任何交易影响；窗口 A 未获得 T8 预期的 breakout 降权收益。
- `p3b_b` 与单族诊断的 `sens_breakout_b` 逐位一致（117.70% / -45.44pp），说明该条件在窗口 B 的触发结果和「所有 RiskOff 都降权」相同，**没有区分出窗口 B 的误伤**。
- P3b 的 H1 被否证。继续调整 `btc_return_24h` / `breadth` 阈值没有意义；若要继续，只能换条件维度（波动率、趋势强度、信号时序）并新开预注册。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/family_regime/p3b_a.json` | 窗口 A P3b 完整报告 |
| `data/backtest/family_regime/p3b_b.json` | 窗口 B P3b 完整报告 |
| `data/backtest/family_regime/p3b_summary.json` | 两窗口 baseline/P3b 指标与差值 |