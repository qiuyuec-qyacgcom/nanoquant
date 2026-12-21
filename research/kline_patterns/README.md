# K 线形态方向分析数据

数据覆盖：904 个 Binance USDT 永续标的 × 15m/30m/1h/4h，信号区间 2024-01-01..2025-12-31（2024 训练、2025 测试）。原始 K 线保存在本地 `D:\nanoquant-training\raw`，未提交到仓库。

## 文件

- `pattern_stats_scored.csv`：197 个形态 × 4 周期 × 5 个未来窗口 × 2 个时间切分的完整统计。字段：
  - `avg_gross_bps` / `avg_net_bps`：未来 close-to-close 收益（bp），net 已扣 12bp 双边费用。
  - `win_rate_gross` / `win_rate_net`：按 gross/net > 0 计算。
  - `t_stat`：net 收益的近似 t 值；`t_stat_gross` 为 gross 近似 t 值。
  - `direction_gross` / `direction_net`：`n>=200` 且 `|t|>=1.96` 时给出 bullish/bearish，否则 neutral/insufficient。
  - `pattern_type`：classic / seq1 / seq2 / seq3。
- `classic_pattern_summary.csv`：经典形态在 1h/4h、h=1/h=5 的 train/test 对比。
- `timeframe_summary.csv`：周期级 gross/net 汇总。
- `top_patterns.json`：各周期/切分/窗口的高显著性形态列表。
- `pattern_model_report.json`：75 维（59 基础 + 16 形态）模型实验。
- `pattern_variants.json`：59 基线 / 63 / 67 维紧凑变体实验。
- `meta.json`：数据口径与字段说明。

## 组合形态编码

每根 K 线分为 5 类：

- `A` = 大阴线（实体/振幅 >= 0.7）
- `B` = 阴线
- `D` = 十字星（实体/振幅 <= 0.1）
- `U` = 阳线
- `V` = 大阳线（实体/振幅 >= 0.7）

`SEQ2_BA` 表示前一根为 B、当前为 A；`SEQ3_UBV` 表示三根依次为 U/B/V。`SEQ1_*` 为单根分类。

## 快捷查询

```python
import pandas as pd
df = pd.read_csv("pattern_stats_scored.csv")
# 2025 测试集中，4h 周期扣费后为正且显著的经典形态
x = df[(df.split == "test") & (df.tf == "4h") & (df.pattern_type == "classic")
       & (df.n >= 500) & (df.avg_net_bps > 0) & (df.t_stat >= 1.96)]
print(x[["pattern", "horizon", "n", "avg_net_bps", "t_stat"]].sort_values("avg_net_bps", ascending=False))
```

## 注意

- 重叠样本会高估 t 值；统计结果仅作描述性参考。
- 12bp 费用是保守假设；更低的费用可能改变短周期形态的可交易性。
- 形态特征实验没有跑赢当前生产模型，未部署到 Rust 推理链路。
- 完整报告见 `docs/K线形态方向分析报告.docx`。
