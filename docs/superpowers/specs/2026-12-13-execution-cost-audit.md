# 执行成本归因（2026-12-13）

- 状态：研究记录；不改线上执行配置
- 目的：模型线冻结后，先量化「毛利 → 净利」被手续费、资金费吃掉了多少，再决定执行优化优先级
- 关联：
  - `docs/superpowers/specs/2026-12-13-p6b-whole-market.md`（P6b-R）
  - `docs/superpowers/specs/2026-12-13-p6b-independent-window.md`（P6b）
  - `rust/nanoquant/src/backtest/costs.rs`（费率与滑点默认值）
  - `rust/nanoquant/src/backtest/metrics.rs`（新增成本归因字段）

## 1. 代码改动

`backtest/metrics.rs` 新增只追加字段，后续每份回测报告都能直接看到成本：

- `gross_pnl = net_pnl + fees + funding`
- `net_pnl`、`total_cost`
- `cost_drag_pct = total_cost / |gross_pnl| × 100`
- `avg_cost_bps = total_cost / total_notional × 10_000`

单元测试 `cost_attribution_is_reported` 覆盖了 `gross/net/total_cost/avg_cost_bps`，与 `backtest::metrics` 共 4 个测试通过。

## 2. 归因结果

数据：`baseline_a`（18 笔）、`baseline_b`（7 笔）、P6b-R 全市场采集运行（16 笔）。单位：USDT。

| 报告 | 交易数 | 毛利 | 净利 | 手续费 | 资金费 | 总成本 | 成本/毛利 | 综合成本 bps | 费率 bps（按两边名义额） | 资金费 bps（按两边名义额） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| baseline_a | 18 | -6.27 | -6.99 | 1.22 | -0.50 | 0.72 | 11.5% | 5.94 | 5.04 | -2.07 |
| baseline_b | 7 | +73.81 | +71.03 | 0.56 | +2.22 | 2.77 | 3.76% | 46.28 | 4.65 | 18.49 |
| P6b-R 全市场 | 16 | +5.08 | +4.39 | 0.92 | -0.24 | 0.68 | 13.48% | 7.26 | 4.90 | -1.27 |

说明：手续费/资金费按交易名义额摊销；`baseline_b` 的综合成本 bps 被低名义额放大，不代表费率异常。

## 3. 关键发现

1. **手续费约 4.6–5.0 bps（两边合计）**，来自当前 taker 5bps 的默认成本假设；换用更便宜的费率结构有直接空间。
2. **资金费在窗口 B 是最大单项成本**：+2.22 USDT，约 18.49 bps（两边名义额），比手续费 0.56 USDT 高近 4 倍；超短线跨 8h 结算点的成本不可忽略。
3. **低毛利/低名义额交易的成本拖累很高**：baseline_a 成本/毛利 11.5%、P6b-R 13.48%；策略本身 edge 很薄时，费率优化和执行改善比继续找信号更直接。
4. 当前 `costs.rs` 默认仍按 `taker_bps=5`、`maker_bps=2`、`spread_bps=2`、`slippage_bps=1`、`funding_default_bps_8h=1` 估算；真实账户是否启用 BNB 抵扣、USDC 合约活动费率，需要以账户与官网当日为准。

## 4. 费率情景估算（P6b-R 采集运行，仅作方向）

以当前实际手续费 `0.92 USDT` 为基准：

| 情景 | 估算手续费 | 相对当前节省 |
| --- | ---: | ---: |
| USDC taker 4bps | 0.75 | +0.17 |
| Maker 2bps | 0.38 | +0.55 |
| USDC maker 0%（深度好的对） | 0.00 | +0.92 |

绝对金额很小，因为该采集运行只有 16 笔、名义额约 944 USDT；但按费率比例放大到实盘规模后，节省会线性放大。

## 5. 降费优先级（与现有成本模型一致）

1. **开启 BNB 抵扣**：账户级手动开关，U 本位合约约再降 10%，近乎零风险；
2. **深度好的 BTC/ETH/SOL 优先迁 USDC 合约**：maker 0% / taker 0.04% 的活动档位，接入前核实截止日期、适用对、是否可与 BNB 叠加；
3. **入场改 post-only maker**：单边 0.05%→0.02%，但要先统计未成交/追价的机会成本；
4. **避开 8h 资金费结算点**（UTC 00/08/16）；窗口 B 的资金费已经是手续费 4 倍；
5. **常规止损用 STOP_LIMIT，极端行情保留 STOP_MARKET 兜底**：风控优先于费率；
6. 不建议刷量冲 VIP、自邀返佣或第三方免手续费代理。

## 6. 产物

| 文件 | 内容 |
| --- | --- |
| `data/backtest/execution/cost_audit.json` | 三份报告的毛利/净利/费用/资金费/情景估算 |
| `docs/superpowers/specs/2026-12-13-execution-cost-audit.md` | 本报告 |
| `rust/nanoquant/src/backtest/metrics.rs` | 新增成本归因字段与单测 |

## 7. 下一步

执行层的优先级是 **BNB 抵扣 + USDC maker 迁移 + 避开资金费结算点**，而不是继续调模型。若要做工程改动，先做两件可验证的小事：

1. 在参数配置/策略页新增「BNB 抵扣已开启」「USDC 合约适用对」两个可见状态，避免费率假设与实际账户脱节；
2. 在回测/实盘报表中固定输出 `cost_drag_pct` 与 `avg_cost_bps`，让每次参数调整都能看到成本变化。