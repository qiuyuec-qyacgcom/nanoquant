# 六族 regime 权重预注册（P3：替代 T8 二值停用）

- 日期：2026-12-13
- 状态：预注册，运行前冻结
- 范围：研究轨道；复用 `ensemble.family_regime_weights` 配置与 `backtest` 回测路径，不改线上引擎、不注册权重、不改 `model_active`
- 关联文档：`docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5（研究治理）
- 前置结论：T8 逐族停用验收未通过（`docs/EDGE_VALIDATION_FINAL.md` §21.3–§21.4）：breakout 在下跌窗口停用后 +12pp、但在上涨窗口停用后 −47pp；mean_reversion / momentum 停用后劣化；relative_value / carry / flow 三族零贡献。

## 1. 背景与假设

T8 的二值「停用/保留」无法处理「同一族在不同市场状态贡献相反」的问题。本线把二值开关替换为**按 regime 的连续分数乘数**：

- 假设 H1：breakout 在 RiskOff（下跌/广度差）时降权、在 RiskOn（上涨/广度好）时保持权重，可以同时避免下跌窗口的亏损和上涨窗口的收益损失；
- 假设 H2：mean_reversion / momentum 在 RiskOff 时保留权重，relative_value / carry / flow 因零贡献长期降权但不完全停用，整体组合不劣于 baseline；
- 本批只验证先验权重表在两个固定窗口上的表现，不做参数搜索。

## 2. Regime 定义（沿用代码现有口径）

`runtime_replay.rs` / `runtime.rs` 的 `MarketRegime`：

| Regime | 判定 |
| --- | --- |
| `risk_on` | BTC 24h 收益 > +2% 且上涨标的占比 > 60% |
| `risk_off` | BTC 24h 收益 < −2% 且上涨标的占比 < 40% |
| `neutral` | 其余情况 |

## 3. 权重先验（来自 T8 两窗口观察，不是优化结果）

| 族 | RiskOn | Neutral | RiskOff | 依据 |
| --- | --- | --- | --- | --- |
| `momentum` | 1.0 | 1.0 | 1.0 | T8：下跌窗口停用后略劣化，保留 |
| `breakout` | 1.0 | 0.9 | 0.5 | T8：上涨窗口停用 −47pp，下跌窗口停用 +12pp |
| `mean_reversion` | 0.8 | 0.9 | 1.0 | T8：下跌窗口停用后 −8pp、Sharpe −1.59，保留 |
| `relative_value` | 0.5 | 0.5 | 0.5 | T8：三窗口零贡献 |
| `carry` | 0.5 | 0.5 | 0.5 | T8：三窗口零贡献 |
| `flow` | 0.5 | 0.5 | 0.5 | T8：三窗口零贡献 |

事件类（news / liquidation）与 Combined（模型/综合因子）不在可配置范围内，恒为 1.0。

## 4. 判据（P3）

固定窗口（与 T8 一致，毫秒时间戳）：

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

补充观测（不参与判定）：Sharpe、交易笔数、各 regime 期的成交分布。

判定规则：

- 四条全过 → 权重表记为候选，进入人工审核；**不自动上线**；
- 任一不过 → 本批冻结为「P3 未通过」，不调参重试；如重开须新批次预注册。

## 5. 参数清单（逐项）

| 参数 | 本批取值 | 范围 | 说明 |
| --- | --- | --- | --- |
| `family_regime_weights_file` | `data/backtest/family_regime/weights_v1.json` | JSON 文件 | 六族 × 三 regime 的乘数 |
| `breakout.risk_on` | `1.0` | `[0, 2]` | 风险偏好时突破族权重 |
| `breakout.neutral` | `0.9` | `[0, 2]` | 中性时突破族权重 |
| `breakout.risk_off` | `0.5` | `[0, 2]` | 风险规避时突破族权重 |
| `momentum.risk_on` | `1.0` | `[0, 2]` | 动量族权重 |
| `momentum.neutral` | `1.0` | `[0, 2]` | 动量族权重 |
| `momentum.risk_off` | `1.0` | `[0, 2]` | 动量族权重 |
| `mean_reversion.risk_on` | `0.8` | `[0, 2]` | 均值回归族权重 |
| `mean_reversion.neutral` | `0.9` | `[0, 2]` | 均值回归族权重 |
| `mean_reversion.risk_off` | `1.0` | `[0, 2]` | 均值回归族权重 |
| `relative_value.*` | `0.5` | `[0, 2]` | 相对价值族权重 |
| `carry.*` | `0.5` | `[0, 2]` | Carry 族权重 |
| `flow.*` | `0.5` | `[0, 2]` | 订单流族权重 |
| `entry_mode` | `ensemble` | `model` / `ensemble` | 与线上默认一致 |
| `interval` | `1h` | 1h | 固定 |
| `fee_bps` / `slippage_bps` | 默认 | ≥ 0 | 默认成本 |

## 6. 实现清单

| 文件 | 变更 |
| --- | --- |
| `rust/nanoquant/src/entry_strategies.rs` | `MarketRegime` 增加 `from_name`；`EnsembleConfig` 增加 `family_regime_weights` 解析与 `family_regime_weight`；`evaluate` 末尾对六族分数应用 regime 乘数并在 `market_context` 记录 `family_regime_weight` |
| `rust/nanoquant/src/backtest/mod.rs` | `RunConfig` 增加 `family_regime_weights`（serde default 空） |
| `rust/nanoquant/src/backtest/runtime_replay.rs` | 将 `RunConfig.family_regime_weights` 注入策略配置 |
| `rust/nanoquant/src/backtest/api.rs` | `RunConfig` 构造补空默认值 |
| `rust/nanoquant/src/cli.rs` | 新增 `--family-regime-weights-file`，`backtest` 命令读取并传入 |
| `rust/nanoquant/src/default_settings.json` | `ensemble.family_regime_weights` 默认空对象（参数可发现，默认行为不变） |
| `rust/nanoquant/src/entry_strategies/tests.rs` | 新增解析边界（只接受六族、夹取 0–2）与分数缩放测试 |

非破坏性约束：

- 空配置 = 所有乘数 1.0，与现有行为逐位一致；
- `disabled_families` 保留，T8 回滚路径不变；
- 事件类与 Combined 永不被 regime 权重影响；
- 不改线上 `model_active`、不注册权重。

## 7. 产物

- 权重文件：`data/backtest/family_regime/weights_v1.json`
- 回测报告：`data/backtest/family_regime/{baseline,weighted}_{a,b}.json`
- 对比摘要：`data/backtest/family_regime/summary.json`

## 8. 复现命令

```text
nanoquant ops backtest --db <db> --symbols <100 标的> --interval 1h \
  --entry-mode ensemble --start-ts 1795327199999 --end-ts 1796083199999 \
  [--family-regime-weights-file data/backtest/family_regime/weights_v1.json] \
  --format json
```
## 9. 运行结果（2026-12-13，P3）

**数据**：`F:\nanoquant-training\backtest_nq.db`；`universe_gate.json` 前 100 标的；1h；固定窗口 A/B（与 T8 一致）；`entry_mode=ensemble`。

| 窗口 | 配置 | 交易数 | 总收益 | Sharpe | 最大回撤 |
| --- | --- | --- | --- | --- | --- |
| A（下跌） | baseline | 18 | **-17.24%** | -1.44 | 42.32% |
| A（下跌） | weighted | 19 | **-35.56%** | -5.25 | 48.56% |
| B（上涨） | baseline | 7 | **+163.13%** | 12.66 | 31.35% |
| B（上涨） | weighted | 7 | **+95.65%** | 9.34 | 27.30% |

| 编号 | 判据 | 实测 | 判定 |
| --- | --- | --- | --- |
| V1 | 窗口 A 收益 − baseline ≥ +5pp | **-18.31pp** | FAIL |
| V2 | 窗口 A 回撤 − baseline ≤ +10pp | +6.23pp | PASS |
| V3 | 窗口 B 收益 − baseline ≥ −10pp | **-67.49pp** | FAIL |
| V4 | 窗口 B 回撤 − baseline ≤ +10pp | -4.06pp | PASS |

**判定**：V1/V3 不通过，**P3 未通过（观察）**。按预注册规则不调参重试、不上线；`weights_v1` 不作为候选。

**备注**：baseline 的 18 笔 / -17.24%（A）与 7 笔 / +163.13%（B）与 `docs/EDGE_VALIDATION_FINAL.md` §21.3–§21.4 的 T8 读数逐位一致，说明本轮回测口径与 T8 对齐。加权版两窗口都比 baseline 更差，说明「一次改六族」的简单先验不成立；本批不能区分是哪一族的降权造成，后续如重开必须先做单族敏感性并新开预注册。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/family_regime/baseline_a.json` | 窗口 A baseline 完整报告 |
| `data/backtest/family_regime/weighted_a.json` | 窗口 A 加权完整报告 |
| `data/backtest/family_regime/baseline_b.json` | 窗口 B baseline 完整报告 |
| `data/backtest/family_regime/weighted_b.json` | 窗口 B 加权完整报告 |
| `data/backtest/family_regime/summary.json` | 四份报告的关键指标与差值 |

## 10. 单族敏感性（诊断，2026-12-13）

目的：定位 P3 加权版两窗口恶化来自哪一族。每次只对**单一族**应用它在 P3 中的权重，其余族全为 1.0；窗口、标的、成本与 §9 一致。本批只做诊断，不改变 §9 的 P3 判定。

| 族 | 窗口 A 收益 | A 相对 baseline | A 交易 | 窗口 B 收益 | B 相对 baseline | B 交易 | A 回撤 | B 回撤 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| baseline | -17.24% | — | 18 | +163.13% | — | 7 | 42.32% | 31.35% |
| `breakout` | -23.17% | **-5.93pp** | 19 | +117.70% | **-45.44pp** | 7 | 45.26% | 32.67% |
| `mean_reversion` | -25.14% | **-7.90pp** | 18 | +141.08% | **-22.06pp** | 7 | 44.47% | 23.28% |
| `relative_value` | -17.24% | 0.00 | 18 | +163.13% | 0.00 | 7 | 42.32% | 31.35% |
| `carry` | -17.24% | 0.00 | 18 | +163.13% | 0.00 | 7 | 42.32% | 31.35% |
| `flow` | -17.24% | 0.00 | 18 | +163.13% | 0.00 | 7 | 42.32% | 31.35% |

**诊断结论（不改变 §9 的 P3 未通过判定）**：

1. 主要拖累是 `breakout` 的 `risk_off=0.5`（窗口 B -45.44pp）与 `mean_reversion` 的 `risk_on=0.8 / neutral=0.9` 降权（A -7.90pp、B -22.06pp）；两族单独影响已覆盖 P3 加权版恶化的大部分，尤其窗口 B（-45.44 + -22.06 ≈ -67.5pp）。
2. `relative_value` / `carry` / `flow` 的 0.5 权重在两个窗口**没有任何可观测影响**（交易数、收益、回撤与 baseline 逐位一致），说明这三族在这两个窗口从未成为获胜信号；对它们降权无意义。
3. 这否证了「一次改六族」的先验表。若未来重开，只应考虑 `breakout` 的极端 regime 条件化，且不应降 `mean_reversion`；但按预注册纪律本批冻结，不在本批上调参。
4. 产物：`data/backtest/family_regime/sens_{family}_{a,b}.json`、`data/backtest/family_regime/sensitivity_summary.json`。