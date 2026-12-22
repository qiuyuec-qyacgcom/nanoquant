# NQ-Godkiller 策略格式

版本：`nq-godkiller.strategy/v1`

每个文件只能包含一个策略。文件名建议为 `<id>.json`。加载器会：

1. 读取 JSON。
2. 校验字段、范围、代码唯一性、表达式语法。
3. 写入 `_index.json`（SHA-256、版本、权重、启用状态）。
4. 拒绝重复 `id` 覆盖，除非显式 `--overwrite`。

## 顶层字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `schema` | string | 是 | 必须是 `nq-godkiller.strategy/v1` |
| `id` | string | 是 | 小写字母/数字/下划线，3-64 位，不以 `_` 开头 |
| `name` | string | 是 | 人类可读名称 |
| `code` | string | 是 | 2-8 位大写字母/数字，用于投票、审计、紧凑符号 |
| `family` | string | 是 | `momentum` / `mean_reversion` / `breakout` / `trend` / `carry` / `flow` / `factor` / `cross_section` / `news` / `stat_arb` |
| `version` | integer | 否 | 默认 1；每次 patch 自动 +1 |
| `enabled` | bool | 否 | 默认 true |
| `weight` | number | 否 | 基础权重，默认 1.0，范围 0.05-3.0 |
| `regimes` | string[] | 否 | `trend_up` / `trend_down` / `range` / `chaos` / `unknown` / `all` |
| `timeframes` | string[] | 否 | 当前评估器固定使用 1h + 4h 数据，保留字段用于未来 |
| `direction` | string | 否 | `both` / `long_only` / `short_only` / `flat_only` |
| `long_when` | string | 至少一个 | 做多条件 DSL |
| `short_when` | string | 至少一个 | 做空条件 DSL |
| `score` | string | 否 | 0-1 分数 DSL；缺省 0.5 |
| `edge_pct` | string | 否 | 保留字段（策略文件里恒为 null）；共识线性缩放值不是期望边际，不据此设门槛 |
| `filters` | string[] | 否 | 全部为 true 才允许投票；例如点差、成交额 |
| `risk` | object | 否 | 止损/止盈/最长持仓 |
| `news` | object | 否 | 新闻敏感、逆风否决阈值、同向加成 |
| `source` | object | 否 | 来源标题、URL、类型 |
| `notes` | string | 否 | 备注；自动 patch 会追加 |
| `compact` | string | 是 | 短符号，例如 `TS24:c>e24`；用于日志与紧凑表示 |
| `tags` | string[] | 否 | 检索标签 |

## risk

```json
{"stop_atr": 2.0, "take_profit_atr": 3.0, "max_hold_hours": 24, "min_rr": 1.2}
```

- `stop_atr` 必须 > 0。
- `max_hold_hours` 默认 24。

## news

```json
{"sensitive": true, "veto_abs": 0.7, "boost": 0.2}
```

- `sensitive=true` 时读取 `news_sentiment`。
- 逆风且 `abs(news_sentiment) >= veto_abs`：该策略本轮不投票。
- 顺风：分数乘以 `1 + boost`，上限 1。

## 添加/修改流程

```bash
# 新增
cargo run --offline -- add --file my_strategy.json

# 修改（自动 version +1，重新校验，原子写）
cat > patch.json <<'JSON'
{"note":"AI: 降低震荡市权重","weight":0.7,"add_filter":"atr_pct(14) > 0.003"}
JSON
cargo run --offline -- patch --id my_strategy --file patch.json

# 手工改权
cargo run --offline -- weight --id my_strategy --value 1.2
```

自添加策略必须遵守：

1. 使用唯一 `id` 和唯一 `code`。
2. 表达式必须能通过 DSL 解析。
3. 不得写入未来函数；评估器只读传入的已收盘 K 线。
4. `source.url` 建议填写可核验来源。
5. 任何修改都必须经过 `StrategyRegistry`，不要直接手写 `_index.json`。

## 压缩

`strategies/packed/<id>.nqg` 是 `NQG1.` + zlib + base64url。生成：

```bash
cargo run --offline -- pack
```

还原：

```bash
cargo run --offline -- unpack --token "NQG1...."
```

JSON 是唯一可编辑源，`.nqg` 是派生产物。
