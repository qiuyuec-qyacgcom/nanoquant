# NanoQuant 高位 100% 反手优化方案

**版本：v1.1（取代 v1.0 的“股票代币资产类别过滤”方案）**

| 项目 | 内容 |
|---|---|
| 决策日期 | 2026-12-04 |
| 最终规则 | 只做高位 100% 反手；不做 65% 概率、不做低位反手、不做股票代币专属过滤 |
| 适用对象 | 线上 live 模式的新开仓信号 |
| 影响范围 | 仅改变“最终开仓方向”；不改止盈止损公式、不改杠杆公式、不改 AI 复核流程 |
| 依据 | `docs/SIGNAL_AUDIT_WINRATE_REPORT.md`，128 个已确定样本，10x 基准 |

---

## 1. 最终规则

### 1.1 规则定义

对每个模型方向信号：

1. 计算信号价在前 24h 区间中的位置：

       range_pos_24h = (price - range_low_24h) / (range_high_24h - range_low_24h)

2. 当 `range_pos_24h >= 高位阈值`（复用 `strategy.entry_position_guard_pct`，默认 **0.75**）时：
   - **原信号方向 100% 反转**：原 `long` → 最终 `short`；原 `short` → 最终 `long`。
   - 仓位仍为 **100% 单方向**，不是 65%/35% 分仓，也不要求双向持仓。
   - 止损、止盈按反转后的方向重新镜像，保持相同 ATR 距离。
3. 当 `range_pos_24h < 0.75` 时：
   - 保持原信号方向，不做任何反转。
4. 低位（`range_pos_24h <= 0.25`）**不反手**。低位原本是空头，是样本期最强利润来源，反手做多会显著拖累收益。

### 1.2 与现有“高位追多保护”的关系

现有 `entry_position_guard` 只对多头降杠杆到 10x，不禁单。本方案生效时：

- 高位信号被反手后，不再执行旧的“多头降杠杆”逻辑（因为方向已经反转，旧逻辑的适用对象不存在）。
- 未触发反手的信号，旧 `entry_position_guard` 行为保持不变。
- 若 `entry_high_reverse_enabled=false`，系统完全回到现有行为。

### 1.3 关键约束

- 同一根 1h K 线内重复扫描，必须保持同一反手结果；反手判定只依赖 `range_pos_24h`，是确定性的，不引入随机数。
- 反手只影响新开仓，不强制平掉已有持仓。
- 不改变 `stop_distance_atr_mult`、`take_profit_atr_mult`、`partial_tp`、`trailing` 等出场参数。

---

## 2. 量化结果（样本内）

### 2.1 核心结果

| 方案 | 10x 胜率 | 10x 平均 ROI | 10x PF | 5x 平均 ROI | 16x 平均 ROI |
|---|---:|---:|---:|---:|---:|
| 基线：100% 原方向 | 60.16% | +9.24% | 1.64 | +4.58% | +15.33% |
| **高位 100% 反手** | **74.22%** | **+15.80%** | **2.45** | **+7.86%** | **+25.98%** |
| 高位 65% 概率反手 / 35% 原方向 | 69.30% | +13.51% | 3.19 | +6.71% | +22.25% |
| 高位 + 低位各 65% 反手 | 54.06% | +2.53% | 1.36 | +1.23% | +4.68% |
| 高位 + 低位 100% 反手 | 50.78% | -1.09% | 0.94 | -0.57% | -1.06% |

### 2.2 高位组变化

| 高位组（60 笔） | 胜率 | 平均 ROI（10x） |
|---|---:|---:|
| 原始方向 | 35.00% | -7.49% |
| 100% 反手 | **65.00%** | **+6.50%** |

非高位 68 笔保持原方向，胜率 82.35%、平均 +24.00%，是整体 74.22% 的主要支撑。

### 2.3 为什么选 100% 反手，不选 65% 概率

- 100% 反手整体胜率更高（74.22% vs 69.30%），平均 ROI 更高（+15.80% vs +13.51%）。
- 65% 概率的 PF 更高（3.19 vs 2.45），回撤更平滑；但用户已明确选择 100% 反手。
- 100% 反手的主要风险是高位的 21 笔亏损单会全部反向暴露，单笔尾部亏损比 65% 概率方案更大；必须通过 shadow 验证。

> 以上为 2026-12-01 ~ 12-04 的 128 个样本，样本期只有 3 天；不构成长期收益承诺。

---

## 3. 代码改动清单

本方案不需要新增 `asset_class` 字段、不需要数据库迁移、不需要股票代币列表。

| # | 文件 | 函数/位置 | 改动 |
|---:|---|---|---|
| 1 | `rust/nanoquant/src/default_settings.json` | `strategy` 组 | 增加 `entry_high_reverse_enabled`（默认 `false`）和 `entry_high_reverse_shadow`（默认 `true`） |
| 2 | `rust/nanoquant/src/runtime.rs` | `collect_entries` 的 `range_pos` 计算之后、现有 `entry_position_guard` 之前 | 读取开关；高位触发时反转方向、镜像止损/止盈、翻转评分符号；记录 `entry_reverse` 审计 |
| 3 | `rust/nanoquant/src/runtime.rs` | 现有 `guard_capped` 判定 | 改为 `!reversed && guard_enabled && ...`，反手信号不再叠加旧降杠杆 |
| 4 | `rust/nanoquant/src/runtime.rs` | `regime_metrics` 与 `features_text` | 增加 `entry_reverse`：`{enabled, triggered, shadow, range_pos_24h, original_side, final_side}` |
| 5 | `frontend/src/views/settingsCatalog.ts` | `strategy` 的“入场过滤” | 增加 `entry_high_reverse_enabled`、`entry_high_reverse_shadow` |
| 6 | `frontend/src/views/settings/meta.ts` | 策略参数中文说明 | 增加两个字段的中文标签/hint |
| 7 | `frontend/src/views/settingsCatalog.spec.ts` | 字段清单 | 更新期望字段 |
| 8 | `docs/STRATEGY.md` | 入场过滤章节 | 增加高位反手规则说明 |

### 3.1 核心伪代码

    // range_pos 已在 3619-3647 行计算好
    let reverse_enabled = strategy["entry_high_reverse_enabled"]
        .as_bool().unwrap_or(false);
    let reverse_shadow = strategy["entry_high_reverse_shadow"]
        .as_bool().unwrap_or(true);
    let guard_pct = strategy["entry_position_guard_pct"]
        .as_f64().unwrap_or(0.75).clamp(0.5, 1.0);

    let original_side = signal.side.clone();
    let mut reversed = false;

    if reverse_enabled && range_pos >= guard_pct && signal.quant_side.is_some() {
        let (new_side, new_stop, new_take_profit) =
            reverse_entry_terms(&signal.side, price, signal.stop_price, signal.take_profit);

        if !reverse_shadow {
            signal.side = new_side;
            signal.stop_price = new_stop;
            signal.take_profit = new_take_profit;
            signal.score = -signal.score;
            if let Some(score) = signal.quant_score.as_mut() { *score = -*score; }
            if let Some(score) = signal.preview_score.as_mut() { *score = -*score; }
            signal.quant_side = Some(signal.side.clone());
            signal.preview_side = Some(signal.side.clone());
            reversed = true;
        }
        // shadow=true 时只记录，不修改 signal
    }

    // 旧 guard 只对未反手信号生效
    let guard_capped =
        !reversed && guard_enabled && signal.side == "long" && range_pos >= guard_pct;
    if guard_capped {
        signal.leverage = signal.leverage.min(guard_max_leverage);
    }

### 3.2 审计字段

写入 `signals.features` 与 `positions.regime_metrics`：

    {
      "entry_reverse": {
        "enabled": true,
        "triggered": true,
        "shadow": false,
        "range_pos_24h": 0.83,
        "original_side": "long",
        "final_side": "short"
      }
    }

- `triggered=true` 且 `shadow=false`：实际反手。
- `triggered=true` 且 `shadow=true`：影子命中，实际未反手。
- `triggered=false`：未达到高位阈值。

### 3.3 方向与评分字段处理

- `signal.side`：最终方向（反手后为相反方向）。
- `signal.stop_price` / `take_profit`：用 `reverse_entry_terms` 镜像，保证多头止损变空头止损、多头止盈变空头止盈。
- `signal.score`：翻转符号，保持“多头正分、空头负分”的既定语义。
- `signal.quant_score` / `preview_score`：同步翻转符号；原始方向保留在 `entry_reverse.original_side` 中。
- `signal.quant_side` / `preview_side`：跟随最终方向（反手后为相反方向）；原始方向保留在 `entry_reverse.original_side` 中。
- `signal.leverage`：不因反手改变。杠杆由 ATR 和评分绝对值决定，反手不改变波动属性。

---

## 4. 参数与上线配置

| 参数 | 类型 | 默认 | 线上建议 | 说明 |
|---|---|---|---|---|
| `strategy.entry_high_reverse_enabled` | bool | `false` | **`true`** | 高位 100% 反手总开关 |
| `strategy.entry_high_reverse_shadow` | bool | `true` | **先 `true`，观察后 `false`** | 影子模式：只记录，不实际反手 |
| `strategy.entry_position_guard_pct` | number | `0.75` | `0.75` | 复用为高位阈值；0.75 = 前 24h 区间最高 25% |

上线顺序：

1. 先设置 `entry_high_reverse_enabled=true`、`entry_high_reverse_shadow=true`，运行 1–2 周。
2. 统计 `entry_reverse.triggered=true` 的信号数量、占比，以及如果反手的 24h 模拟表现。
3. 确认达到验收指标后，设置 `entry_high_reverse_shadow=false`，正式反手。
4. 若出现异常，设置 `entry_high_reverse_enabled=false` 即可立即恢复旧行为。

---

## 5. 测试计划

### 5.1 单元测试

| 用例 | 输入 | 期望 |
|---|---|---|
| 高位多头反手 | original=long，range_pos=0.83 | final=short；stop > entry；take_profit < entry |
| 高位空头反手 | original=short，range_pos=0.83 | final=long；stop < entry；take_profit > entry |
| 非高位多头 | range_pos=0.70 | final=long；stop/tp 不变 |
| 非高位空头 | range_pos=0.20 | final=short；不反手 |
| 开关关闭 | enabled=false，range_pos=0.90 | 完全保持原方向 |
| 影子模式 | shadow=true，range_pos=0.90 | 方向不变，审计 `triggered=true, shadow=true` |
| 旧 guard 兼容 | 反手信号 | 不再叠加“多头降杠杆” |
| 评分符号 | 反手 | score 符号翻转，绝对值不变 |

### 5.2 集成测试

- 构造高位多头信号，`entry_high_reverse_shadow=false`，断言最终 `EntryDraft.side="short"`、`stop_price > mark_price`、`take_profit < mark_price`。
- 断言信号审计行 `features.entry_reverse.original_side="long"`、`final_side="short"`。
- 构造高位空头信号，断言反手为多头。
- 构造非高位信号，断言不变。
- 断言旧 `entry_position_guard` 对非反手多头仍然只降杠杆。

### 5.3 回归命令

    cargo test --workspace
    npm test --prefix frontend
    npm run build --prefix frontend

---

## 6. 验收指标与回滚

### 6.1 Shadow 阶段（1–2 周）

| 指标 | 目标 |
|---|---|
| 高位反手命中率 | 每周 ≥ 10 笔（与当前信号频率匹配） |
| 被命中信号的反事实表现 | 反手后 24h 模拟胜率 ≥ 55%，平均 ROI ≥ 0 |
| 对现有交易影响 | 实际交易不受影响；仅审计新增 `entry_reverse` |

### 6.2 Enforce 阶段（2–4 周）

| 指标 | 目标 | 回滚阈值 |
|---|---|---|
| 高位组胜率 | ≥ 55% | < 45% |
| 高位组 PF | ≥ 1.2 | < 1.0 |
| 整体胜率 | ≥ 65% | < 55% |
| 整体 PF | ≥ 1.8 | < 1.3 |
| 周交易数 | 不低于基线 90% | < 70% |
| 最大回撤 | 不超过基线 +5pp | 超过基线 +10pp |

### 6.3 回滚

- 立即回滚：`entry_high_reverse_enabled=false`（热更新，无需重启）。
- 保留审计数据；不涉及数据库迁移，无需回滚表结构。

---

## 7. 风险与限制

| 风险 | 说明 | 缓解 |
|---|---|---|
| 样本小 | 高位组仅 60 笔，样本期 3 天 | 必须 shadow 1–2 周；不达标不回滚到实盘 |
| 100% 反手尾部风险 | 高位 21 笔亏损单全部反向暴露，PF 2.45 低于 65% 概率方案的 3.19 | 先 shadow；若回撤超阈值，可改为 65% 概率版（参数化后续扩展） |
| 高位空头反手为多 | 高位组目前几乎全是多头，但未来可能出现高位空头；反手做多风险较高 | 审计 `original_side`，如出现连续亏损，增加“仅反手多头”限制 |
| AI 复核拒绝 | 反手后的方向可能被 AI 复核拒绝，导致实际交易数下降 | 监控 AI 通过率；若拒绝率过高，检查 AI prompt 或复核规则 |
| 行情状态变化 | 样本期偏空，高位反手做空受益；若转为强势上涨，反手做空可能连续亏损 | 设置连续亏损/回撤自动回滚；保留开关 |
| 旧 guard 叠加 | 反手信号若再触发旧“多头降杠杆”会双重改变风险 | 代码中 `!reversed` 条件已规避 |

---

## 8. 与 v1.0 方案的关系

v1.0 原计划为“股票代币资产类别 + 高位禁多 + 股票代币空头禁单”，需要 `trading_symbols.asset_class` 数据库迁移。该方案**不再执行**，仅保留作为历史参考。

v1.1 只做高位 100% 反手：

- 不需要 `asset_class` 字段；
- 不需要区分股票代币/商品/加密；
- 不需要 `stock_token_high_guard_enabled` / `stock_token_short_enabled`；
- 仅新增两个开关：`entry_high_reverse_enabled`、`entry_high_reverse_shadow`。

---

## 9. 交付物

| 文件 | 说明 |
|---|---|
| `docs/SOLUTION_SIGNAL_ENTRY_FILTER.md` | 本方案 v1.1 |
| `data/analysis/backtest.ps1` | 已包含高位/低位反手回测逻辑 |
| `data/analysis/sim_detail.csv` | 逐信号×杠杆明细 |
| `data/analysis/sim_summary.json` | 汇总结果 |

*本方案只描述设计与实施计划，未修改源码。代码改动需评审后执行。*