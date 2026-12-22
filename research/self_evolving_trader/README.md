# Self-Evolving_Trader 对比与胜率实验

对比对象：`Neillllll/self-evolving-trader`（原 `rosemarycox5334-debug/Self-Evolving_Trader` 的镜像）。

## 结论

两个项目不是同一类系统：

- Self-Evolving_Trader：单品种 LLM 决策 + 经验卡记忆；plan/decide 两阶段；AI 给 entry/SL/TP1/TP2；TP1 平半仓，余仓扛到 TP2；三重障碍标签；默认 XAUUSD M15/H1，接 Binance/MT5。
- NanoQuant：904 标的、59 维特征、SOR 过滤的短信号神经模型；固定 4h close-to-close 方向；Rust 推理。

直接迁移它的出场规则没有提高 NanoQuant 的胜率：

| 年份 | 方案 | 交易数 | 平均净收益 % | 净胜率 | PF |
|---|---|---:|---:|---:|---:|
| 2025 | 固定 4h | 3,573 | 0.4613 | 65.8% | 1.64 |
| 2025 | B 规则 4h | 3,573 | 0.4129 | 59.9% | 1.61 |
| 2025 | B 规则 20h | 3,573 | 0.5138 | 52.9% | 1.53 |
| 2026 | 固定 4h | 1,748 | 0.2723 | 59.0% | 1.28 |
| 2026 | B 规则 4h | 1,748 | -0.0406 | 49.8% | 0.96 |
| 2026 | B 规则 20h | 1,748 | 0.1121 | 44.9% | 1.09 |

三重障碍元标签过滤可以把 2026 胜率抬到 60.6%，但交易数从 1,748 降到 355，总净收益从 475.95% 降至约 127.84%；是覆盖率换胜率，不是可部署提升。

## 实验口径

- 生产模型高置信 short 信号：5,325 条（2025: 3,574；2026: 1,751），覆盖 678 个标的。
- 入场：1h close；风险 = 2×ATR15；TP1 = 1.5R；TP2 = 3R；TP1 平半仓，剩余仓保持原止损；最大持有 4h/20h。
- 同根 K 线同时触及止损和止盈时按止损先成交（保守）。
- 成本：0.12% 往返；不计算 B 的 LLM/经验卡成本。

## 文件

- `exit_overlay_summary.json`：结果汇总。
- `exit_overlay_signals.csv`：逐信号基准/B 规则收益。
- `meta_filter.log`：三重障碍元标签过滤结果。
- `chart_exit_overlay_2026.png`：2026 胜率/平均净收益图。
- 完整报告：`docs/Self-Evolving_Trader对比与胜率实验报告.docx`。

外部源码仅保存在本地 `D:\nanoquant-training\external\Self-Evolving_Trader`，未加入本仓库（第三方 AGPL-3.0 项目）。
