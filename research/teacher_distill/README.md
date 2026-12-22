# 公开交易者数据源蒸馏实验

v0.2：扩展 2025 年 Hyperliquid 教师历史后复验。首轮结论不变：暂不部署，生产 59 维模型保持不变。

## 数据

- OKX 公开带单：100 个交易员（50 个有 USDT 永续历史），4,067 条平仓；接口仅返回近 3 个月，样本集中在 2026-09..2026-12。
- Hyperliquid 近期：62 个地址 + James Wynn / Machi，重建 626 条完整持仓。
- Hyperliquid 2025 扩展：扫描 202 个地址，29 个产生完整周期，422 条持仓；4h-7d swing 187 条。
- 对齐后：3,208 条（2025: 333；2026: 2,875），116 个标的、71 个交易员。
- `teacher_aligned.npz` 字段：`X`（59 维标准化特征）、`side`（1=long, 0=short）、`winner`、`holding_hours`、`source`（0=OKX, 1=Hyperliquid）、`trader`、`symbol`、`open_ts`、`close_ts`、`pnl`、`pnl_ratio`、`leverage`、`price_ret_bps`。

## 结果

教师方向分类器（2025 训练、2026 验证）：

- 全体：准确率 57.6%，多数类 54.8%。
- swing 4h-7d：准确率 52.9%，多数类 58.1%（低于多数类）。
- 2025 训练样本只有 333 条；swing 187 条。

2026 holdout 对比：

| 模型 | 2025 avg net | 2026 all avg net | 2026-10/11 avg net |
|---|---:|---:|---:|
| 生产 59 维 | +45.99 | +27.25 | +76.95 |
| 重训基线 | +48.35 | -8.75 | +11.17 |
| 教师 2025 全量 λ=0.1 | +40.76 | -8.36 | -68.46 |
| 教师 2025 swing λ=0.1 | +48.84 | -10.71 | -42.68 |
| 生产权重微调（2025 全量） | +39.21 | +1.42 | -11.43 |
| 生产权重微调（2025 swing） | +36.70 | +2.50 | -6.87 |
| 教师过滤阈值 0.6 | +47.06 | +11.86 | +51.24 |

生产模型仍保持原 artifact，`nq_godkiller_sor.pt` 未替换。

## 主要限制

- 2025 教师样本只有 333 条（来自 29 个地址），无法支撑稳定的方向蒸馏。
- 教师方向信号接近多数类；swing 子集甚至低于多数类。
- 教师风格与 4h 模型错配：OKX 中位持仓约 14.9 小时，Hyperliquid 2025 中位约 15.8 小时，但仍有大量分钟级交易。
- 教师方向只是行为标签，不等同于未来 4h 收益。

## 复现

训练侧脚本位于 `D:\nanoquant-training\`：

- `collect_okx_teachers.py`、`collect_teachers.py`、`collect_hl_2025.py`、`collect_hl_2025_more.py`：采集。
- `build_teacher_dataset.py`：59 维特征对齐。
- `distill_teacher_2025.py`：2025 教师多任务蒸馏。
- `distill_finetune_2025.py`：生产权重微调。
- `eval_teacher_filter_2025.py`：教师方向过滤。
- `eval_production_holdout.py`：生产模型同窗口评估。

完整报告见 `docs/公开交易者数据源蒸馏实验报告.docx`。
