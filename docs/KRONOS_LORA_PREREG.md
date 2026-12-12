# Kronos-mini LoRA 双头实验预注册

- 日期：2026-12-12
- 状态：预注册，运行前冻结
- 范围：仅研究轨道，不改动 `nanoquant` 仓库架构、不改线上引擎、不接入执行链路
- 前置结论：Kronos 零样本方向 AUC 0.46–0.51，区间 AUC 0.787；ATR 区间基线 0.814。本实验只回答“LoRA 微调后是否值得进入融合设计”，不回答“能否直接上线”。

## 1. 假设

对 Kronos-mini 做 LoRA（r=8）微调，并在其上下文表征上增加方向与区间双头，可以在 1h、8 根持有期上同时满足：

1. 方向 AUC ≥ 0.55；
2. 区间 AUC > max(0.814, 同口径 ATR 基线 AUC)；
3. 净期望 > 0（G3 生产几何 + taker 成本 + 5m 路径）。

三者全过才进入融合设计；任一不过，Kronos 方向路线永久归档到 `docs/EDGE_VALIDATION_FINAL.md` 的“已排除方向”，不再重复实验。

## 2. 数据

- 数据库：`f:\nanoquant-training\backtest_nq.db`，`market_candles` 表。
- 标的池：`f:\nanoquant-training\edge_universe.json`（52 个标的）。
- 决策周期：1h；输入窗口 512 根；预测/持有 8 根。
- 采样步长：8 根（避免标签重叠）。
- 划分（UTC，冻结）：
  - 训练：2024-01-01 → 2026-05-31；
  - 验证：2026-06-01 → 2026-07-31；
  - 测试 down：2026-10-01 → 2026-11-15；
  - 测试 up：2026-08-01 → 2026-09-15。
- 标的准入：训练/验证段至少 6000 根 1h；两个测试窗口各至少 500 根 1h；5m 路径覆盖 ≥ 95%。
- 训练样本上限：30000 条，按 `seed=42` 固定随机抽样；验证最多 5000 条。
- 已知泄漏风险：Kronos-mini 的预训练语料可能覆盖 2026 年测试窗口。若命中，结果偏乐观；通过只算“必要条件满足”，仍不足以直接上线。

## 3. 标签

- 方向：triple-barrier，`LABEL_STOP_ATR=1.2`、`LABEL_HORIZON_BARS=8`，与现有 `edge_main_gpu.label_at` 同口径；0=up、1=down、2=flat。
- 区间：`actual_range = (max(high[i+1..i+8]) − min(low[i+1..i+8])) / open[i+1]`；训练目标为 `log(actual_range / ATR14%)`，用训练集均值/标准差的 z-score。
- 方向准确率口径（§15）：`r = close[i+8]/close[i] − 1`，死区 `|r| < 0.25×ATR14%` 剔除；多空分开报，另报 balanced hit。

## 4. 模型与训练

- 底座：`NeoQuasar/Kronos-mini` + `NeoQuasar/Kronos-Tokenizer-2k`，本地 HF 缓存。
- LoRA：r=8、alpha=16、dropout=0.05，目标为 4 层 Transformer 的 `q_proj/k_proj/v_proj/out_proj`；底座全部冻结。
- 双头：取 `decode_s1` 最后一根 token 的 256 维上下文，接
  - 方向头 `Linear(256, 3)`；
  - 区间头 `Linear(256, 1)`。
- 损失：方向交叉熵（类别频率倒数加权）+ 0.5 × 区间 Huber。
- 优化：AdamW，lr=1e-3（头）、1e-4（LoRA），weight_decay=1e-4，batch=8，epoch=3，验证损失早停。
- 随机性：`seed=42`，固定数据抽样顺序与初始化；只跑一次。若出现 NaN/发散，允许按同一配置与 seed 重启一次并记录；不得调参重试。
- 不引入 flow/CVD/盘口等新输入；不改底座结构；不训练第二套超参。

## 5. 评估

### 5.1 方向

- AUC：非 flat 样本上，`p_up` 对 up vs down 的 AUC，按窗口分别报。
- 准确率：全样本与 top 20% 覆盖率的 hit rate、多头/空头命中率、balanced hit。
- 门槛：两个窗口的方向 AUC 均 ≥ 0.55。

### 5.2 区间

- 分数：区间头输出（z-score 前的 log 区间）。
- 目标：`actual_range > 窗口内中位数`。
- 对照：同一样本、同一目标的 ATR14 AUC。
- 门槛：两个窗口的区间 AUC 均 > `max(0.814, ATR 基线 AUC)`。

### 5.3 净期望

- 方向：`p_up >= p_down` 做多，否则做空。
- 覆盖率：每个窗口按 `max(p_up, p_down)` 取 top 20%。
- 几何：G3，SL=2.0×ATR14、TP=1.25R（2.5×ATR）、8 根 1h 时间止损。
- 路径：5m K 线逐根模拟，跳空按开盘价、同 bar 双触按止损、成本 taker 14bps 往返。
- 统计：按入场日分块 bootstrap 2000 次，报 mean net_r、95% CI、n。
- 门槛：两个窗口合并后的 mean net_r > 0；同时分别报告 down/up，不因合并为正而隐藏单窗口为负。

## 6. 判定

| 结果 | 条件 | 动作 |
| --- | --- | --- |
| 通过 | 方向 AUC ≥ 0.55（两窗口）且区间 AUC > 阈值（两窗口）且合并净期望 > 0 | 进入融合设计，另立预注册；不直接上线 |
| 不通过 | 任一条件不满足 | 永久归档到 `docs/EDGE_VALIDATION_FINAL.md` “已排除方向”；不再做 Kronos 方向实验 |

## 7. 产物

- 训练/评估脚本：`f:\nanoquant-training\kronos_lora_dualhead.py`
- 输出目录：`f:\nanoquant-training\kronos_lora_out\`
  - `summary.json`：全部指标、门槛判定、配置快照；
  - `predictions_down.csv` / `predictions_up.csv`：逐样本 p_up/p_down/p_flat/range/标签；
  - `trades_down.csv` / `trades_up.csv`：净期望逐笔；
  - `train_log.json`：损失、早停、样本数、显存峰值。
- 失败时在 `docs/EDGE_VALIDATION_FINAL.md` 追加“已排除方向”条目，写明权重、数据窗口与指标。

## 8. 不可做

- 不看结果后改阈值、改窗口、改覆盖率、改几何、改成本；
- 不做第二次超参搜索；
- 不因为方向 AUC 差一点就放宽到 0.54；
- 不把区间 AUC 的对照换成更弱的基线；
- 不把本实验的成功解释为“可以直接接入执行链路”。
