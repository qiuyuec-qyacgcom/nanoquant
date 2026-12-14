# Momentum regime 权重预注册（P4b）

- 日期：2026-12-13
- 状态：预注册，运行前冻结
- 范围：研究轨道；复用 `ensemble.family_regime_weights` 与 `backtest` 路径，不改线上引擎、不注册权重、不改 `model_active`
- 关联文档：
  - `docs/superpowers/specs/2026-12-10-signal-model-e-c-d-design.md` §12.5（研究治理）
  - `docs/superpowers/specs/2026-12-13-family-attribution.md`（P4a 归因）

## 1. 背景与假设

P4a 归因（baseline，窗口 A/B）：

| 族 | 窗口 A PnL | 窗口 B PnL |
| --- | --- | --- |
| `momentum` | **-10.22**（5 笔，胜率 0%） | **+33.84**（4 笔，胜率 50%） |
| `breakout` | +0.63（11 笔） | +12.27（2 笔） |
| `mean_reversion` | +3.89（1 笔） | +24.93（1 笔） |

`momentum` 是唯一跨窗口符号翻转的族：下跌窗口全亏、上涨窗口大赚。P3/P3b 降 `breakout` 的方向与归因相反，因此失败。

**H1**：只对 `momentum` 做 regime 条件化——RiskOff 降权 0.5、Neutral 0.9、RiskOn 1.0；其他五族全部 1.0——可以在不伤窗口 B 的前提下降低窗口 A 的 momentum 亏损。

## 2. 判据（P4b）

为避开样本内，**判定窗口改为窗口 C**（P4a/P3 未使用）：

- 窗口 C：`1786778399999 → 1794554399999`（2026-08-25 → 2026-10-23，90 天）
- 窗口 A/B 仅作观察，不参与判定。
- 标的：`universe_gate.json` 前 100 个；1h；`entry_mode=ensemble`；默认成本与执行参数。

| 编号 | 判据 | 阈值 |
| --- | --- | --- |
| V1 | 窗口 C 总收益 − baseline | ≥ +5pp |
| V2 | 窗口 C 最大回撤 − baseline | ≤ +10pp |
| V3 | 窗口 C Sharpe − baseline | ≥ -0.5 |

判定规则：

- 三条全过 → 记为「P4b 候选」，进入独立窗口 D 复核；不自动上线；
- 任一不过 → 冻结为「P4b 未通过」，不调参重试。

## 3. 参数清单（逐项）

| 参数 | 本批取值 | 范围 | 说明 |
| --- | --- | --- | --- |
| `family_regime_weights_file` | `data/backtest/family_regime/weights_momentum_regime.json` | JSON 文件 | 只写 momentum 条目 |
| `momentum.risk_on` | `1.0` | `[0, 2]` | 上涨窗口保留 |
| `momentum.neutral` | `0.9` | `[0, 2]` | 中性轻微降权 |
| `momentum.risk_off` | `0.5` | `[0, 2]` | 下跌窗口降权 |
| 其他五族 | 缺省 `1.0` | — | 不调整 |
| `entry_mode` | `ensemble` | `model` / `ensemble` | 与线上默认一致 |
| `interval` | `1h` | 1h | 固定 |

## 4. 实现

无需新增 Rust 代码：复用 P3 的 `family_regime_weights` 配置与 `--family-regime-weights-file`。

## 5. 复现命令

```text
nanoquant ops backtest --db <db> --symbols <100 标的> --interval 1h \
  --entry-mode ensemble --start-ts 1786778399999 --end-ts 1794554399999 \
  --family-regime-weights-file data/backtest/family_regime/weights_momentum_regime.json \
  --format json
```

## 6. 产物

- 权重文件：`data/backtest/family_regime/weights_momentum_regime.json`
- 回测报告：`data/backtest/family_regime/p4b_c.json`（判定）、`p4b_a_observe.json`、`p4b_b_observe.json`（观察）
- 对比摘要：`data/backtest/family_regime/p4b_summary.json`

## 7. 运行结果（2026-12-13，P4b）

**数据**：`F:\nanoquant-training\backtest_nq.db`；`universe_gate.json` 前 100 标的；1h；窗口 C（2026-08-25 → 2026-10-23，90 天）；`entry_mode=ensemble`。

| 配置 | 交易数 | 总收益 | Sharpe | 最大回撤 | 胜率 |
| --- | --- | --- | --- | --- | --- |
| baseline_c | 26 | **-69.54%** | -0.64 | 80.56% | 7.69% |
| P4b | 32 | **-72.58%** | -1.67 | 74.28% | 6.25% |

| 编号 | 判据 | 实测 | 判定 |
| --- | --- | --- | --- |
| V1 | 窗口 C 收益 − baseline ≥ +5pp | **-3.04pp** | FAIL |
| V2 | 窗口 C 回撤 − baseline ≤ +10pp | -6.28pp | PASS |
| V3 | 窗口 C Sharpe − baseline ≥ -0.5 | **-1.03** | FAIL |

**判定**：V1/V3 不通过，**P4b 未通过（观察）**。按预注册规则不调参重试、不上线；A/B 观察因判定失败未执行。

**备注**：窗口 C 的 baseline 本身极端亏损（-69.54%、回撤 80.56%），该窗口不适合作为收益型判据的验证窗口；P4b 降 momentum 后交易结构改变（breakout 13→23 笔），没有达到改善目标。该结果同时说明：单族 regime 权重在小样本/极端窗口上不稳定，继续在策略族层面调权收益有限。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/family_regime/baseline_c.json` | 窗口 C baseline 完整报告 |
| `data/backtest/family_regime/p4b_c.json` | 窗口 C P4b 完整报告 |
| `data/backtest/family_regime/p4b_summary.json` | 两配置指标与差值 |