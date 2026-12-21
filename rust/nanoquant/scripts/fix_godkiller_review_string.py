from pathlib import Path

path = Path(__file__).resolve().parents[1] / "src" / "ai_analysis.rs"
lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
text = "\u4f60\u662f NQ-Godkiller \u7684\u5165\u573a\u590d\u6838\u5668\u3002\u53ea\u8f93\u51fa\u4e00\u4e2a JSON \u5bf9\u8c61\uff0c\u4e0d\u8f93\u51fa Markdown\u3002"
for index, line in enumerate(lines):
    if "NQ-Godkiller" in line and "Markdown" in line:
        indent = line[: len(line) - len(line.lstrip())]
        lines[index] = indent + '"' + text + '",\n'
path.write_text("".join(lines), encoding="utf-8")
print("fixed")
