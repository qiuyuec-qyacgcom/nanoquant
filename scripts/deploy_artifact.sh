#!/usr/bin/env bash
set -Eeuo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/rust/nanoquant/target/release/nanoquant"
FRONTEND_DIST="$ROOT/frontend/dist"

usage() {
  cat <<'EOF'
用法: bash scripts/deploy_artifact.sh <发布制品.tar.gz> [install.sh 选项]

解压 CI 发布的 nanoquant-*.tar.gz（含二进制、frontend-dist、BUILD_INFO.txt），
替换本地二进制与前端 dist，再调用 scripts/install.sh --skip-build 重启服务。

示例:
  bash scripts/deploy_artifact.sh nanoquant-main-abc123.tar.gz
  bash scripts/deploy_artifact.sh nanoquant-main-abc123.tar.gz
EOF
}

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ] || [ -z "${1:-}" ]; then
  usage
  exit 0
fi

ARTIFACT="$1"
shift
[ -f "$ARTIFACT" ] || { echo "[ERROR] 制品不存在: $ARTIFACT" >&2; exit 1; }
[ -x "$ROOT/scripts/install.sh" ] || { echo "[ERROR] 缺少 scripts/install.sh" >&2; exit 1; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
tar -xzf "$ARTIFACT" -C "$TMP"
STAGE="$(find "$TMP" -mindepth 1 -maxdepth 1 -type d | head -1)"
[ -n "$STAGE" ] || { echo "[ERROR] 制品内未找到发布目录" >&2; exit 1; }
[ -f "$STAGE/nanoquant" ] || { echo "[ERROR] 制品缺少 nanoquant 二进制" >&2; exit 1; }
[ -d "$STAGE/frontend-dist" ] || { echo "[ERROR] 制品缺少 frontend-dist" >&2; exit 1; }

if [ -f "$STAGE/BUILD_INFO.txt" ]; then
  echo "[INFO] 制品构建信息"
  sed 's/^/  /' "$STAGE/BUILD_INFO.txt"
fi

mkdir -p "$ROOT/data/backups" "$ROOT/frontend"
if [ -x "$BIN" ]; then
  backup="$ROOT/data/backups/nanoquant-pre-artifact-$(date +%Y%m%d%H%M%S)"
  cp -a "$BIN" "$backup"
  echo "[INFO] 已备份当前二进制: $backup"
fi

install -m 755 "$STAGE/nanoquant" "$BIN"
rm -rf "$FRONTEND_DIST"
cp -a "$STAGE/frontend-dist" "$FRONTEND_DIST"
echo "[INFO] 已替换二进制与前端 dist"

if [ -d "$STAGE/models" ]; then
  mkdir -p "$ROOT/data/models"
  cp -a "$STAGE/models/." "$ROOT/data/models/"
  echo "[INFO] 已安装制品内信号模型"
else
  [ -x "$ROOT/data/models/nq-qxqy/1.0.0/nq-signal-model" ] \
    || echo "[WARN] 制品未包含信号模型，且本地未安装；交易引擎会 fail-closed" >&2
fi

bash "$ROOT/scripts/install.sh" --skip-build --no-frontend --skip-deps --profile release "$@"