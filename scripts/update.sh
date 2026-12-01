#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/rust/nanoquant/target/release/nanoquant"
CHECK=0
NO_BACKUP=0
NO_FRONTEND=0
WITH_EXEC_CORE=0
NO_EXEC_CORE=0
FORCE=0
PROFILE="release"

usage() {
  cat <<'EOF'
用法: bash scripts/update.sh [选项]

选项:
  --check          只预览远端版本与工作树状态，不修改文件
  --no-backup      跳过更新前备份
  --no-frontend    只更新后端；要求已有 frontend/dist
  --with-exec-core 强制重编并重装执行内核（默认已安装则自动重建）
  --no-exec-core   跳过执行内核；仅更新 Web 主服务
  --force          已是最新也强制重建前端并重启
  --profile <release|dist> Rust 构建 profile；默认 release，dist 使用 fat LTO 用于发布
  -h, --help       显示帮助

更新前要求工作树干净；data/、.master_key 与数据库不会被覆盖。
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check) CHECK=1; shift ;;
    --no-backup) NO_BACKUP=1; shift ;;
    --no-frontend) NO_FRONTEND=1; shift ;;
    --with-exec-core) WITH_EXEC_CORE=1; shift ;;
    --no-exec-core) NO_EXEC_CORE=1; shift ;;
    --force) FORCE=1; shift ;;
    --profile) [ -n "${2:-}" ] || { usage >&2; echo "--profile 需要 release 或 dist" >&2; exit 1; }; PROFILE="$2"; shift 2 ;;
    --profile=*) [ -n "${1#*=}" ] || { usage >&2; echo "--profile 需要 release 或 dist" >&2; exit 1; }; PROFILE="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; echo "未知参数: $1" >&2; exit 1 ;;
  esac
done

case "$PROFILE" in
  release|dist) ;;
  *) usage >&2; echo "未知 profile: $PROFILE" >&2; exit 1 ;;
esac

if [ "$WITH_EXEC_CORE" -eq 1 ] && [ "$NO_EXEC_CORE" -eq 1 ]; then
  usage >&2
  echo "--with-exec-core 与 --no-exec-core 不能同时使用" >&2
  exit 1
fi

cd "$ROOT"
command -v git >/dev/null 2>&1 || { echo "缺少 git" >&2; exit 1; }

if [ "$CHECK" -eq 1 ]; then
  echo "工作树:"
  git status --short || true
  local_head="$(git rev-parse HEAD)"
  remote_head="$(git ls-remote origin HEAD 2>/dev/null | awk 'NR==1 {print $1}' || true)"
  echo "本地 HEAD: $local_head"
  if [ -n "$remote_head" ]; then
    echo "远端 HEAD: $remote_head"
    if [ "$local_head" = "$remote_head" ]; then
      echo "状态: 已是最新"
    else
      echo "状态: 有新提交（实际更新请运行 sudo bash scripts/update.sh）"
    fi
  else
    echo "状态: 无法读取远端（网络/凭据问题）"
  fi
  exit 0
fi

if ! git diff --quiet || ! git diff --cached --quiet || [ -n "$(git status --porcelain)" ]; then
  echo "工作树存在未提交改动，已中止；请先提交或 stash" >&2
  exit 1
fi

echo "[INFO] 拉取代码"
git pull --ff-only

if [ "$NO_BACKUP" -eq 0 ] && [ -x "$BIN" ]; then
  echo "[INFO] 更新前备份"
  "$BIN" ops backup-create --name "pre-update-$(date +%Y%m%d%H%M%S)" 2>/dev/null \
    || echo "[WARN] 备份失败，继续更新" >&2
fi

[ -f "$ROOT/scripts/install.sh" ] || { echo "缺少 scripts/install.sh" >&2; exit 1; }
# NQ-QXQY 内置兜底模型：构建 1.0.0 到 data/models，服务重启时由 builtin bootstrap 自动注册并激活。
# 新版模型（如 1.1.0）通过后台「信号模型」上传源码包构建并激活，不在此构建。
MODEL_SRC="$ROOT/rust/models/nq-qxqy/1.0.0"
DATA_DIR="${NANOQUANT_DATA_DIR:-$ROOT/data}"
MODEL_DIR="$DATA_DIR/models/nq-qxqy/1.0.0"
if [ -f "$MODEL_SRC/Cargo.toml" ]; then
  echo "[INFO] 构建 NQ-QXQY 内置兜底模型 1.0.0"
  export PATH="$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
  mkdir -p "$MODEL_DIR"
  cargo build --release --manifest-path "$MODEL_SRC/Cargo.toml" --target-dir "$MODEL_SRC/target"
  cp "$MODEL_SRC/target/release/nq-signal-model" "$MODEL_DIR/nq-signal-model"
  cp "$MODEL_SRC/manifest.json" "$MODEL_DIR/manifest.json"
  tar -czf "$MODEL_DIR/source.tar.gz" -C "$MODEL_SRC" Cargo.toml manifest.json src
  chmod +x "$MODEL_DIR/nq-signal-model"
fi
# 1.1.0 模型源码在仓库内以压缩包保存；主服务回测依赖解压后的路径，构建前先展开。
MODEL11_ARCHIVE="$ROOT/rust/models/nq-qxqy/1.1.0.tar.gz"
MODEL11_SRC="$ROOT/rust/models/nq-qxqy/1.1.0"
if [ -f "$MODEL11_ARCHIVE" ] && { [ ! -f "$MODEL11_SRC/Cargo.toml" ] || [ "$MODEL11_ARCHIVE" -nt "$MODEL11_SRC/Cargo.toml" ]; }; then
  echo "[INFO] 解压内置 1.1.0 模型源码包"
  rm -rf "$MODEL11_SRC"
  mkdir -p "$MODEL11_SRC"
  tar -xzf "$MODEL11_ARCHIVE" -C "$MODEL11_SRC"
fi
args=(--force-frontend)
if [ "$NO_FRONTEND" -eq 1 ]; then
  args=(--no-frontend)
fi
if [ "$NO_EXEC_CORE" -eq 1 ]; then
  args+=(--no-exec-core)
elif [ "$WITH_EXEC_CORE" -eq 1 ]; then
  args+=(--with-exec-core)
fi
args+=(--profile "$PROFILE")
echo "[INFO] 构建并重启（install.sh ${args[*]}）"
bash "$ROOT/scripts/install.sh" "${args[@]}"

echo "[OK] 更新完成"