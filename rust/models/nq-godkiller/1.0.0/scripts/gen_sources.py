from pathlib import Path
import json

root = Path(__file__).resolve().parents[1]
rows = []
for path in sorted((root / "strategies").glob("*.json")):
    if path.name.startswith("_"):
        continue
    strategy = json.loads(path.read_text(encoding="utf-8"))
    rows.append((
        strategy["code"],
        strategy["id"],
        strategy["name"],
        strategy["family"],
        strategy["source"]["title"],
        strategy["source"]["url"],
    ))

lines = [
    "# NQ-Godkiller 策略来源",
    "",
    f"当前启用 {len(rows)} 条合约策略。每条 JSON 的 `source` 字段保留原始公开来源；归档策略在 `strategies/archive/`。",
    "",
    "| Code | ID | 策略 | 族 | 来源 | URL |",
    "|---|---|---|---|---|---|",
]
for row in rows:
    lines.append("| `{}` | `{}` | {} | {} | {} | {} |".format(*row))
lines += [
    "",
    "说明：策略规则为本项目按公开论文/公开文档重写的 DSL 表达，不复制任何私有实现。绩效未在此宣称；上线前必须用项目数据做走样本外验证。",
    "",
]
(root / "docs" / "SOURCES.md").write_text("\n".join(lines), encoding="utf-8")
print(f"sources={len(rows)}")
