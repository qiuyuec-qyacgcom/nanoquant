# Flat 概率用于仓位缩放预注册（2026-12-13）

- 状态：**预注册，判据先冻结，尚未运行**
- 依据：`2026-12-13-flat-gate-prereg.md` 的 Stage 1 通过（p_flat 有预测力）、Stage 2 否证（入场否决无效）；
  本课题只改**仓位**，不改入场。
- 范围：研究；不注册权重、不改 `model_active`、不改线上配置

## 1. 研究问题与假设

**H1**：用 `seq.p_flat` 缩放单笔名义额（p_flat 越高、仓位越小），能在不改变入场信号的前提下降低回撤，
且净收益与 Sharpe 不显著恶化。

**H0**：仓位缩放不改善风险调整收益，或收益代价过大。

约束：只使用 `p_flat`，不使用 up/down 方向概率；不改入场、止损、止盈。

## 2. 模型与样本

- 权重：`f:\nanoquant-training\fam_gpu_w\weights_noret.json`（1.0.5 族模型，训练 cutoff 2026-07-13）；
- p_flat：GPU 预计算的 `flat_probs.jsonl`（逐 `symbol/ts`）；
- 标的：`data/backtest/risk_budget/universe_a.txt` 的 100 标的；1h；`entry-mode ensemble`；默认参数；
- 窗口：
  - **确认窗口 G4（主判据）**：2026-11-15 → 2026-12-01（16 天，未参与前序 flat 课题、晚于训练 cutoff）；
  - **稳健窗口 G1–G3（次要）**：2026-08-15→09-15、09-15→10-15、10-15→11-15（前序课题已用过，只作稳健性参考）。

说明：G1–G3 已被前一个 flat 课题使用，存在数据复用与多重检验风险；因此主判据放在全新的 G4，
G1–G3 只作方向一致性检查。

## 3. 仓位规则（固定，不调）

对每笔入场：

```text
p = p_flat(symbol, entry_ts)，缺失则 p = 0
m = clamp(1 - alpha * (p - 0.25) / (0.50 - 0.25), 1 - alpha, 1.0)
notional = notional_base * m
```

- 缩放区间固定为 `p_low = 0.25`、`p_high = 0.50`；
- 预注册两个 `alpha`：`0.50`（温和，最低 0.50×）、`0.75`（激进，最低 0.25×）；
- 不按结果增加 alpha 档或修改区间；
- p_flat 缺失/非法时 `m = 1`，不影响原行为。

## 4. 对照与指标

- baseline：`m = 1`（不缩放）；
- 变体：`alpha = 0.50`、`alpha = 0.75`；
- 指标：净收益、最大回撤、Sharpe、Calmar、交易数、平均仓位倍数。

## 5. 判据

**主判据（G4）**：

- S1 回撤：至少一个变体最大回撤降低 ≥ 3pp；
- S2 收益：同一变体净收益不低于 baseline − 3pp；
- S3 风险调整：同一变体 Sharpe 不低于 baseline − 0.05；
- S4 入场不变：交易数与 baseline 差异 ≤ 10%（仓位变化可经由权益路径轻微影响后续入场）；
- S5 实现自检：`alpha=0.75` 的平均仓位倍数 ≤ `alpha=0.50`，且都 ≤ 1。

**稳健性（G1–G3）**：

- 同一变体在 ≥ 2/3 窗口回撤不劣化（允许 +1pp 噪声），且收益不低于 baseline − 3pp。

判定：

- G4 满足 S1–S5 且 G1–G3 满足稳健性 → 进入「候选」，**仍不上线**；需再取一个独立窗口复核后才讨论集成；
- 任一不满足 → 否证，关闭本课题。

## 6. 不做

- 不改入场、不改止损/止盈、不调方向、不换权重；
- 不按结果增加 alpha 档、不改缩放区间、不换窗口；
- 不注册权重、不改 `model_active`、不改线上配置。

## 7. 实现（已完成）

- `RunConfig.flat_size_alpha` + CLI `--flat-size-alpha`；
- 引擎在目标名义额计算后乘以 `m`；外部 p_flat 缺失时 `m = 1`；
- 沿用 `ops backtest --flat-prob-file` 的外部 p_flat；
- 单测：`m` 公式边界（`p ≤ p_low` → 1；`p ≥ p_high` → `1 - alpha`；缺失 → 1；alpha=0 → 1）。

## 8. 复现命令

```text
nanoquant ops backtest --db F:\nanoquant-training\backtest_nq.db ^
  --symbols <100 标的> --interval 1h --entry-mode ensemble ^
  --start-ts <G4 start> --end-ts <G4 end> ^
  --flat-prob-file f:\nanoquant-training\flat_gate\g4\flat_probs.jsonl ^
  --flat-size-alpha 0.50 --format json
```

G4 的 p_flat 需先用 `ops model-export --start-ts/--end-ts` 导出数据集，再用
`F:\nanoquant-training\miniconda\python.exe flat_gate_gpu.py --prob-out ...` 生成。

## 9. 结果（2026-12-13）

### 9.1 G4（主判据）

| 配置 | 交易数 | 总收益 | 最大回撤 | Sharpe |
| --- | ---: | ---: | ---: | ---: |
| baseline | 18 | -31.49% | 69.01% | 0.573 |
| alpha 0.50 | 21 | -42.08% | 79.13% | -0.074 |
| alpha 0.75 | 23 | -46.89% | 70.78% | -0.548 |

**判定**：

- S1（回撤降 ≥3pp）：a050 +10.1pp、a075 +1.8pp，均恶化 → **FAIL**；
- S2（收益不低于 baseline −3pp）：a050 −10.6pp、a075 −15.4pp → **FAIL**；
- S3（Sharpe 不低于 −0.05）：−0.65 / −1.12 → **FAIL**；
- S4（交易数差异 ≤10%）：18 → 21（+16.7%）、23（+27.8%）→ **FAIL**；
- S5（倍数单调）：G4 入场 p_flat 均值倍数 0.9881（a050）> 0.9821（a075）→ 通过。

主判据 4/5 失败，**G4 未通过**。

### 9.2 G1–G3（稳健性）

| 窗口 | 配置 | 交易数 | 总收益 | 最大回撤 | Sharpe |
| --- | --- | ---: | ---: | ---: | ---: |
| G1 | baseline | 19 | +70.70% | 58.49% | 3.59 |
| G1 | a050 | 21 | +56.41% | 58.15% | 3.28 |
| G1 | a075 | 21 | +36.94% | 63.71% | 2.82 |
| G2 | baseline | 26 | -73.32% | 76.28% | -3.05 |
| G2 | a050 | 22 | -21.11% | 54.21% | 0.70 |
| G2 | a075 | 30 | -71.96% | 75.08% | -2.46 |
| G3 | baseline | 13 | +25.87% | 49.39% | 2.34 |
| G3 | a050 | 18 | +19.03% | 46.39% | 2.03 |
| G3 | a075 | 17 | +17.78% | 43.79% | 1.97 |

稳健性要求（≥2/3 窗口回撤不劣化且收益不低于 baseline −3pp）：a050 仅 G2 通过、a075 仅 G2 通过 → **1/3，FAIL**。

### 9.3 关键诊断

G4 全部 18 笔 baseline 入场的 p_flat 只有 0.044–0.337，按预注册规则的平均仓位倍数仅
**0.988（a050）/ 0.982（a075）**——规则几乎不改变仓位。但结果从 −31.49% 变为 −42.08%/−46.89%、
交易数 18→21/23，说明差异来自**权益路径变化后入场序列改变**，不是仓位缩放本身。
这既解释了 G2 的大幅改善，也解释了 G4/G1/G3 的反向结果。

**结论：H1 否证，本课题关闭。**

- 预注册规则在样本外几乎不触发，无法验证“高 p_flat 降仓”的经济价值；
- 观察到的收益/回撤差异由路径依赖主导，不构成可复现的 edge；
- 不进入候选，不注册、不上线；不追加 alpha、不改缩放区间、不换窗口重试。

若还要继续，只能另立新预注册，改用能在样本外实际触发的规则（例如按 p_flat 分位数动态定仓），
并在**运行前**冻结规则与判据。

**产物**：

| 文件 | 内容 |
| --- | --- |
| `data/backtest/flat_gate/sizing/*.json` | 9 份回测报告（G4 三档 + G1–G3 两档） |
| `data/backtest/flat_gate/sizing/summary.json` | 汇总 |
| `f:\nanoquant-training\flat_gate\g4\dataset.bin/json` | G4 固定窗口数据集 |
| `f:\nanoquant-training\flat_gate\g4\flat_probs.jsonl` | G4 GPU p_flat |
| `f:\nanoquant-training\flat_gate\g4\flat_metrics.json` | G4 Stage 1 指标（AUC 0.714） |
