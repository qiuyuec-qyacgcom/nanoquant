# 任务清单：GBDT 元标签融合（供执行 AI 使用）

- 预注册（判据，不得修改）：`docs/superpowers/specs/2026-12-13-meta-gbdt-fusion-prereg.md`
- 目标：在 16 策略信号上训练 LightGBM 元标签模型，按 `p_meta` 过滤入场，跑独立 OOS 窗口并按 M1–M5 判定
- 状态：**已执行（2026-12-13；2026-12-14 修正空头标签后重跑）；结果与判定见预注册文档 §8**

## 0. 硬约束（先读）

1. 不改 `data/models/nq-qxqy/RETIRED.json`；不写 `model_active`；不改线上配置。
2. 不注册权重、不激活模型；本任务只产出研究报告与回测产物。
3. 判据（M1–M5）、阈值（0.55/0.60/0.65）、特征表、标签参数在运行前冻结；看到结果后不得调参、加阈值、换窗口。
4. 所有时间窗用固定 `--start-ts/--end-ts`，禁止 `--days`（会随 now 漂移）。
5. 回测 CLI 现在会拒绝未知参数；参数名必须与本文一致。

## 1. 环境与输入

| 项 | 值 |
| --- | --- |
| 仓库 | `f:\nanoquant` |
| 回测库 | `F:\nanoquant-training\backtest_nq.db` |
| Python | `F:\nanoquant-training\miniconda\python.exe`（torch 2.14.1+cu130、lightgbm 4.7.0、pandas/sklearn 可用） |
| 训练快照 | `data/backtest/stacking/snapshot_p6b_all.jsonl`（约 457k 行） |
| 标的池（训练同源） | `data/backtest/stacking/symbols_p6b_all.json` |
| OOS 窗口 | `2026-09-15 00:00 +08` → `2026-11-15 00:00 +08`（start `1789401600000`，end `1794671999999`） |
| 产物目录 | `data/backtest/meta_gbdt/` |

先确认：`cargo build --release` 成功；上面两个文件存在；Python 能 `import lightgbm`。

## 2. T1：生成 OOS 信号快照

```powershell
$exe='F:\nanoquant\rust\nanoquant\target\release\nanoquant.exe'
$syms=(Get-Content 'f:\nanoquant\data\backtest\stacking\symbols_p6b_all.json' -Raw | ConvertFrom-Json) -join ','
New-Item -ItemType Directory -Force -Path 'f:\nanoquant\data\backtest\meta_gbdt' | Out-Null
& $exe ops backtest --db 'F:\nanoquant-training\backtest_nq.db' --symbols $syms --interval 1h `
  --entry-mode ensemble --start-ts 1789401600000 --end-ts 1794671999999 `
  --signal-snapshot 'f:\nanoquant\data\backtest\meta_gbdt\snapshot_oos.jsonl' `
  --format json 1> 'f:\nanoquant\data\backtest\meta_gbdt\snapshot_oos_run.json'
```

- 若报 `X 在所选区间没有 1h K 线`：从 `$syms` 中删除该标的并重试（最多 30 次），
  把删除名单写入 `data/backtest/meta_gbdt/oos_dropped_symbols.txt`；训练快照不受影响。
- 验收：`snapshot_oos.jsonl` 行数 > 0；每行含 `ts/symbol/regime/scores/sides/context/top/top_score`；
  `ts` 均在 OOS 窗口内；没有 `NaN` 字符串。

## 3. T2：训练脚本

新建 `f:\nanoquant-training\meta_label_gbdt.py`（研究工具，不进仓库）。

### 3.1 参数（冻结）

```text
entry        = 信号后下一根 1h 开盘价
horizon      = 8 根 1h
TP / SL      = 1.5×ATR / 1.0×ATR（ATR 用 snapshot.context.atr_pct，单位 %）
fee          = 6 bps/边（往返 12 bps）
label        = 扣费后净收益 > 0 → 1，否则 0
样本          = top != "none" 且 sides[top] ∈ {long, short}
```

### 3.2 特征（冻结）

- 16 个策略分数（`scores` 的 16 个键）；
- `top` 对应 side 的 one-hot（long/short）；
- `top_score`；16 个分数中 top1-top2 差；
- `regime` one-hot（neutral/risk_on/risk_off 等，按快照实际取值）；
- `context`：`atr_pct`、`funding_rate`、`oi_change_pct`、`quote_volume`（取 log1p）、`btc_return_24h`；
- 交互：`regime × top_score`（对每个 regime 一列）；
- 可选：`p_flat`（若快照有，作特征；没有就跳过）。

### 3.3 切分与训练

- 5 折 purged walk-forward：按时间排序，折间 embargo ≥ 8 根 1h（按 ts 差值，不是行数）；
- LightGBM 二分类固定超参：`num_leaves=31, learning_rate=0.05, n_estimators=300,
  min_data_in_leaf=200, feature_fraction=0.8, bagging_fraction=0.8, is_unbalance=True`；
- 早停 50 轮，用验证折；记录每折 `best_iteration`；
- OOS 预测：用**所有 ts < OOS start 的样本**训练最终模型，`n_estimators = 各折 best_iteration 的中位数`；
- 输出：
  - `data/backtest/meta_gbdt/meta_report.json`：每折 AUC/precision/覆盖率、OOS AUC/precision、
    feature importance、best_iteration、样本数；
  - `data/backtest/meta_gbdt/meta_probs.jsonl`：`{"symbol":"...","ts":...,"p_meta":0.42}`，
    只包含 OOS 窗口样本，UTF-8 无 BOM。

### 3.4 验收

- 脚本可重复运行，两次 `meta_probs.jsonl` 的样本数一致；
- `meta_report.json` 含 `folds`（5 个）、`oos`（AUC/precision/coverage）、`features`；
- OOS 概率行数与 OOS 快照中可标注样本数一致（±0）。

## 4. T3：Rust 融合入口

照抄现有 `flat_prob_path` / `model_flat_veto` 的实现模式（`backtest/mod.rs`、`cli.rs`、
`backtest/runtime_replay.rs`、`backtest/api.rs`）：

1. `RunConfig` 新增：
   ```rust
   #[serde(default)] pub meta_prob_path: Option<String>,
   #[serde(default)] pub meta_min_prob: f64, // 0 = 关闭
   ```
2. CLI 新增 `--meta-prob-file <path>`、`--meta-min-prob <p>`，解析后写入 `RunConfig`。
3. `runtime_replay::signals_at` 的入场否决链（flat veto 之后）加：
   - 从 `meta_prob_path` 加载 `(symbol, ts) → p_meta`（可复用 `load_flat_probs`，或抽成通用 loader）；
   - `meta_min_prob > 0` 且查到概率且 `p < meta_min_prob` → `continue`；
   - 查不到 → 不过滤（不 fail-closed）。
4. 单测：`meta_gate_filters_below_threshold`（低于拒、达到放行、缺失放行、0 关闭）。
5. 验收：`cargo test backtest::` 通过；全量测试只允许已知环境失败
   `interpreter_refs::archive::committed_archive_passes`。

## 5. T4：融合回测

同一 OOS 窗口、同一标的池、同参数，只改 `--meta-*`：

```text
baseline：不传 --meta-prob-file / --meta-min-prob
0.55 / 0.60 / 0.65：--meta-prob-file data\backtest\meta_gbdt\meta_probs.jsonl --meta-min-prob <t>
```

输出到 `data/backtest/meta_gbdt/oos/{base,v055,v060,v065}.json`，汇总
`data/backtest/meta_gbdt/oos/summary.json`（trade/ret/dd/sharpe/win_rate）。

验收：4 份报告齐全；0.55/0.60/0.65 的交易数单调不增（若路径依赖打破单调，如实记录）。

## 6. T5：判定（严格按预注册）

- M1 精确率：过滤后盈利交易占比相对 baseline 提升 ≥ 5pp；
- M2 净收益：不低于 baseline − 3pp；
- M3 回撤：不高于 baseline + 2pp；
- M4 交易保留率 ≥ 40%；
- M5 5 折 walk-forward 中 ≥ 3 折净收益为正且不低于 baseline。

全部满足 → 记录「候选（未上线）」；任一不满足 → 记录「否证，关闭」。
不得因结果改阈值/特征/窗口重跑。

## 7. T6：回填文档

- 把 T4/T5 结果写进预注册文档第 8 节（表格 + 判定 + 产物清单）；
- 在 `2026-12-13-p6b-independent-window.md` 或 `2026-12-13-flat-gate-prereg.md` 末尾加一行指向本任务；
- 不改预注册判据。

## 8. 常见坑

- PowerShell 重定向可能写入 BOM/UTF-16；Python 读 JSONL 时用 `utf-8-sig`，写 JSONL 用 `utf-8` 无 BOM。
- 快照文件在每次回测开始会被删除；不要把输入快照放在 `--signal-snapshot` 同一路径。
- `ts` 对齐：快照 `ts` 是 bar close；回测 `signal_as_of` 也是 close；`meta_probs` 必须用同一 `ts`。
- 标的池差异会改变 `breadth_pct` 等上下文；OOS 快照尽量复用 `symbols_p6b_all.json`。
- 训练快照含 2025-12→2026-05 数据；OOS 必须严格晚于训练窗口，且不得用于选特征/超参。
- 内存：457k 行 × 特征可放进内存；若不够，按标的分块读取。

## 9. 交付物清单

| 路径 | 内容 |
| --- | --- |
| `data/backtest/meta_gbdt/snapshot_oos.jsonl` | OOS 信号快照 |
| `data/backtest/meta_gbdt/meta_report.json` | 折内 + OOS 指标、特征重要性 |
| `data/backtest/meta_gbdt/meta_probs.jsonl` | OOS `p_meta` |
| `data/backtest/meta_gbdt/oos/*.json` | baseline + 3 阈值回测 |
| 预注册文档 §8 | 结果与判定 |
| `f:\nanoquant-training\meta_label_gbdt.py` | 训练脚本（研究工具） |

## 10. 停止条件

- OOS 快照无法生成（数据缺失且无法在 30 次剔除内解决）；
- LightGBM 训练报错且无法在固定参数下跑通；
- 任一判据不满足 → 直接判否证并回填文档，不进入下一轮调参。
