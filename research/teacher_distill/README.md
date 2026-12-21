# 公开交易者数据源蒸馏实验

首轮试点：从 OKX 公开带单与 Hyperliquid 公开地址采集教师开平仓，对齐到现有 59 维特征，并尝试教师方向辅助头/生产权重微调。

## 数据

- OKX 公开带单：100 个交易员（50 个有 USDT 永续历史），4,067 条平仓；接口只返回近 3 个月，样本集中在 2026-09..2026-12。
- Hyperliquid：排行榜 62 个地址 + James Wynn / Machi；从 `userFills` 重建完整持仓 626 条；部分地址为高频或遇到 429。
- 对齐后：2,886 条（OKX 2,292 + Hyperliquid 594），98 个标的、48 个交易员；2025 年仅 11 条，其余在 2026 年。
- `teacher_aligned.npz` 字段：`X`（59 维标准化特征）、`side`（1=long, 0=short）、`winner`、`holding_hours`、`source`（0=OKX, 1=Hyperliquid）、`trader`、`symbol`、`open_ts`、`close_ts`、`pnl`、`pnl_ratio`、`leverage`、`price_ret_bps`。

## 结论

教师方向分类器在 2026-10/11 验证集上准确率 58.7%，多数类 55.9%，信号很弱。多任务蒸馏、从生产权重微调和教师方向过滤都没有在干净窗口 2026-10/11 上跑赢当前 59 维生产模型：

| 模型 | 2025 avg net | 2026-10/11 avg net | 2026 all avg net |
|---|---:|---:|---:|
| 生产 59 维 | +45.99 | +76.95 | +27.25 |
| 重训基线 | +45.82 | -25.60 | +0.70 |
| 蒸馏 λ=0.1 | +43.18 | +3.89 | +1.30 |
| 最优生产权重微调 | +41.56 | +8.14 | +8.44 |

生产模型仍保持原 artifact，`nq_godkiller_sor.pt` 未替换。

## 主要限制

- 教师历史太短：2025 年仅 11 条，无法做严格的 2024/2025 训练、2026 测试。
- 教师风格与 4h 模型错配：OKX 中位持仓约 14.9 小时，Hyperliquid 重建样本含大量分钟级交易。
- 教师方向只是行为标签，不等同于未来 4h 收益。

## 复现

训练侧脚本位于 `D:\nanoquant-training\`：

- `collect_okx_teachers.py`、`collect_teachers.py`：采集 OKX/Hyperliquid。
- `build_teacher_dataset.py`：59 维特征对齐。
- `distill_teacher.py`：多任务蒸馏。
- `distill_finetune.py`：生产权重微调。
- `eval_teacher_filter.py`：教师方向过滤。
- `eval_production_holdout.py`：生产模型在相同窗口的评估。

完整报告见 `docs/公开交易者数据源蒸馏实验报告.docx`。
