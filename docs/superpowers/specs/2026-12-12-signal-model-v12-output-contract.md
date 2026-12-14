# 信号模型 v1.2 输出契约：方向命中概率 + 方向收益 + 每标的校准 + 弃权

## 0. 结论摘要

v1.1（`nq-qxqy-1.0.0`）只用三分类概率挑方向，`expected_edge_bps` 是 `(2p-1)×ATR` 的伪边际。
离线与生产几何复检（`docs/EDGE_VALIDATION_FINAL.md`）证明该输出无法表达“这个方向有多大概率对、能赚多少”，
也无法在没把握时闭嘴。

v1.2 把三件事变成模型的**真实输出**，而不是评测脚本的临时计算：

1. **回归头** `return_head: 80 → 1`，直接预测持有 `h` 根的前向收益（ATR 单位）；
2. **校准** `calibration`，把分类 margin 映射成方向命中概率 `p_dir`，并按标的收缩历史命中率；
3. **弃权**：三个量任一不达标就不产出信号，而不是产出低质量信号让下游兜底。

所有新字段均为可选反序列化（`#[serde(default)]`）。**没有新字段的旧权重逐位行为不变**。

## 1. 意图与非目标

### 意图

- 模型回答两个问题：方向对的概率是多少（`p_dir`）、这个方向能赚多少 bps（`expected_return_bps`）；
- 每标的给出收缩后的命中率估计（`hit_rate_est`），让小池子里的稳定标的能被单独识别；
- 没把握就弃权，弃权率作为一等指标与覆盖率一起报。

### 非目标

- 不改三分类标签定义、不改序列通道与上下文定义（`CHANNEL_VERSION`/`CONTEXT_VERSION` 保持 1）；
- 不改线上运行参数、不解除 `RETIRED.json` 退役；
- 不在本次改动里做多头族/门控（仍留给第二期）。

### 反目标

- 用 `expected_edge_bps` 的事后公式冒充收益预测；
- 用全样本拟合校准（泄漏）；
- 用弃权掩盖覆盖率塌缩而不报告。

## 2. 术语与定义

设决策时刻 `t`（bar 收盘）、持有 `h` 根、`A_t` 为 `t` 收盘的 ATR14（百分比）。

| 符号 | 定义 |
|------|------|
| `r_{t,h}` | `close_{t+h} / close_t − 1`（与设计文档 §15 一致） |
| `y_ret` | `r_{t,h} / (A_t / 100)`，单位 ATR，带符号；回归头标签 |
| `d` | 模型选的方向，`+1` 做多 / `−1` 做空 |
| `margin` | `|p_up − p_down|`，分类头的方向把握 |
| `p_dir` | `sigmoid(a · margin + c · |ret_hat_atr| + b)`，`a,b,c` 在验证集上拟合（v1.3 起含幅度项） |
| `ret_bps` | `ret_hat_atr × A_t × 100`，回归头折算成 bps |
| `dir_ret_bps` | `d × ret_bps`，与方向对齐的预期收益 |
| 死区 | `|y_ret| < k`，`k = 0.25`；只用于评测，不改标签 |

## 3. 输出契约

每条 `Signal` 的 `factor_scores` 在原有 8 因子与 `seq.p_up/p_down/p_flat/channel_version` 之后追加：

| 字段 | 类型 | 语义 | 缺失时 |
|------|------|------|--------|
| `seq.p_dir` | `[0,1]` | 校准后的方向命中概率 | 不追加（旧权重） |
| `seq.expected_return_bps` | bps | 与方向对齐的预期收益 `dir_ret_bps` | 不追加 |
| `seq.hit_rate_est` | `[0,1]` | 该标的收缩后的方向命中率 | 不追加 |
| `seq.return_head_version` | int | 回归头标签版本（当前 2） | 不追加 |

`Signal.score`：有 `calibration` 时取 `p_dir`，否则沿用原始方向概率（逐位不变）。
`Signal.expected_edge_bps`：有 `return_head` 时取 `dir_ret_bps.max(1.0)`，否则沿用 `((2p−1)·A_t·100·0.6).max(1.0)`。

### 3.1 弃权（abstain）

弃权是**决策**，不是字段：满足任一条即不产出该标的信号（等价于当前“低于阈值不产信号”）：

1. `p_dir < calibration.min_p_dir`；
2. `dir_ret_bps <= calibration.min_expected_return_bps`；
3. `hit_rate_est < calibration.min_hit_rate`。

第 1 条用校准后的概率，而不是原始 `p_up`；因此生产路由阈值 `weights.threshold`（0.60）只负责
先筛出“分类头有方向”的候选，弃权由校准层收口。弃权率由验收脚本按同一公式复算并报告，不在 `Signal` 里携带 0/1，
避免下游把弃权信号误当交易决策。

### 3.2 数值边界

- `ret_hat_atr` 截断到 `[−10, 10]`；
- `p_dir`、`hit_rate_est` 截断到 `[0.5−ε, 1−ε]` 之外仍保持有限（`ε = 1e-6`）；
- 任一输出非有限 → 该标的跳过（与现有一致）。

## 4. 权重文件变更

`weights.json` 新增两个可选块：

```json
{
  "return_head": { "in_dim": 80, "out_dim": 1, "w": [...], "b": [...] },
  "members": [ { "return_head": { "...": "同上" }, "...": "原有字段" } ],
  "calibration": {
    "margin_slope": 1.82,
    "margin_intercept": -0.41,
    "abs_return_slope": 0.035,
    "global_hit_rate": 0.51,
    "global_return_bps": 1.7,
    "shrink_k": 200.0,
    "min_p_dir": 0.5,
    "min_expected_return_bps": 10.0,
    "min_hit_rate": 0.5,
    "per_symbol": {
      "BTCUSDT": { "n": 1820, "hit_rate": 0.53, "return_bps": 2.4 }
    }
  },
  "label": { "version": 2, "...": "原有字段" }
}
```

校验规则（`Weights::validate`）：

- `return_head.out_dim == 1`，`in_dim == encoder.pooled_dim + context_mlp.out_dim`，权重有限；
- `members` 非空时，`return_head` 要么全有要么全无；
- `calibration` 存在时必须至少有一个 `return_head`；
- `margin_slope > 0`、`abs_return_slope` 有限（缺省 0，兼容 v1.2）、`shrink_k > 0`、
  `0 < min_p_dir < 1`、`min_hit_rate ∈ [0,1)`；
- `label.version ∈ [1, LABEL_VERSION]`，旧权重缺省 1。

### 4.1 版本化决定

- **`LABEL_VERSION = 2`**：新增连续收益目标 `y_ret`；triple-barrier 定义不变；
- `CHANNEL_VERSION` / `CONTEXT_VERSION` 保持 1：输入特征一个字节都没改，升版本会让
  `RETIRED.json` allowlist 里的旧权重（rollback 目标）直接校验失败；
- 数据集 `dataset.json` 的 `version` 升到 2，新增 `has_returns`、`label_version`、`label_horizon`。

## 5. 数据集变更

`dataset.bin` 每个标的的块顺序变为：`channels(f32,N×7)` → `contexts(f32,N×12)` → `labels(i8,N)` →
`returns(f32,N)` → 样本索引 `(u32 symbol, u32 end, i64 ts)`。

- `returns` 为 ATR 单位的 `y_ret`；缺失写 `NaN`（f32）；
- 只有同时存在完整标签与完整持有窗口的样本才进索引，因此索引内样本的 `returns` 必然非 `NaN`；
- Python `load_dataset` 按 `header["has_returns"]` 决定是否读该块，旧数据集仍可加载。

## 6. 训练目标

单个成员损失：

```
L = CE_weighted(logits, label) + λ · Huber(ret_hat, y_ret, δ=1.0)
```

- `λ = 0.5`（`--return-weight`，默认 0.5；置 0 退化为 v1.1）；
- `y_ret` 非有限或缺失的样本只算 CE；
- 验证集同时报告 CE、方向 AUC、回归 MAE（ATR）与方向命中率。

### 6.1 校准拟合（只用验证集，v1.3 修订）

1. 集成前向得到 `p_up/p_down`，`margin = |p_up − p_down|`，方向 `d = sign(p_up − p_down)`；
2. 剔除死区样本（`|y_ret| < 0.25`）与 `margin == 0`；
3. 双变量 logistic：`P(sign(y_ret) == d) = sigmoid(a·margin + c·|ret_hat_atr| + b)`，
   牛顿法 25 轮，`a ≥ 0`，`c` 不约束符号；`|ret_hat_atr|` 内部按标准差缩放后换算回原单位；
4. 操作点：取 `|ret_hat_atr| × A_t × 100` 的 80% 分位为阈值，阈值以上为“操作点子集”；
5. `global_hit_rate` / `global_return_bps` = 操作点子集上的命中率与 `mean(dir_ret_bps)`；
6. `per_symbol`：同一操作点子集按标的切分，`n ≥ 10` 才记录；
7. `hit_rate_est = (n·hit_rate + k·global_hit_rate) / (n + k)`，`k = 200`。

v1.2 只用了 margin（`c = 0`），实测斜率退化到 0.001、`p_dir` 变成常数；
v1.3 引入幅度项后，`p_dir` 才会随“这笔交易预期赚多少”变化。

## 7. 验收（按设计文档 §15）

新脚本 `f:\nanoquant-training\edge_v12_eval.py`：

- 覆盖率档位 5% / 10% / 20% / 50% + 生产阈值档（0.60）；
- 死区 `k = 0.25 ATR`，报告剔除率；
- 命中率、分方向命中率、balanced hit、gross bps、中位数、IR、净 bps（单列一行）；
- 四基线（随机、始终做多、24h 动量、1h 反转）在同一覆盖率与同一子集上对比；
- 按入场日分块 bootstrap（1000 次，95% CI）；
- 阈值/覆盖率格子做 BH-FDR q = 0.10，报告检验格子总数；
- 每标的表：`n`、命中率、gross bps、`hit_rate_est`、弃权率；
- 产物写入 `f:\nanoquant\data\backtest\edge_v12\{metrics.json,report.md}`。

判定：任一覆盖率档位下，模型命中率与 gross bps 必须**同时**优于全部四基线且 bootstrap CI 下界 > 0，
才算该档位通过；生产阈值档还必须 `n ≥ 100`。

## 8. 任务分解

| 任务 | 文件 | 验收 |
|------|------|------|
| T1 权重结构 | `weights.rs` | 旧 JSON 反序列化逐位不变；新字段维度错误被拒 |
| T2 前向 | `lib.rs` | 有 `return_head` 时四字段出现且 `score=p_dir`；无则 golden 不变 |
| T3 数据集 | `seq_dataset.rs`、`seq_train.rs` | 收益块与索引对齐；header 版本正确 |
| T4 训练 | `train_ensemble_gpu.py` | 回归头导出、校准块导出；`λ=0` 可复现 v1.1 |
| T5 验收 | `edge_v12_eval.py` | 覆盖率/基线/FDR/CI 齐全 |
| T6 流水线 | — | 导出 → 训练 → 两窗口验收，报告落到 `data/backtest/edge_v12/` |

## 9. 风险

| 风险 | 缓解 |
|------|------|
| 回归头被少数极端收益主导 | Huber δ=1.0 + 截断 ±10 ATR |
| 校准过拟合 | 只在验证集拟合；`margin_slope` 非负约束 |
| 每标的命中率小样本噪声 | 收缩 `k=200`，`n` 一并导出 |
| 弃权导致零触发 | 验收强制报每档覆盖率与 n，零触发判失败 |
| 旧权重回归 | `serde(default)` + golden 测试；`CHANNEL_VERSION` 不动 |
