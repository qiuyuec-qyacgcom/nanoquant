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
if [ -d "$STAGE/godkiller-model/strategies" ] && [ -f "$STAGE/godkiller-model/manifest.json" ]; then
  MODEL_DIR="$ROOT/data/models/nq-godkiller/1.0.0"
  mkdir -p "$MODEL_DIR"
  rm -rf "$MODEL_DIR/strategies" "$MODEL_DIR/model"
  cp -a "$STAGE/godkiller-model/strategies" "$MODEL_DIR/strategies"
  if [ -d "$STAGE/godkiller-model/model" ]; then
    cp -a "$STAGE/godkiller-model/model" "$MODEL_DIR/model"
  fi
  cp -a "$STAGE/godkiller-model/manifest.json" "$MODEL_DIR/manifest.json"
  echo "[INFO] 已更新 NQ-Godkiller 模型资产: $MODEL_DIR"
else
  echo "[WARN] 制品不含 godkiller-model，保留现有 data/models/nq-godkiller" >&2
fi
echo "[INFO] 已替换二进制与前端 dist"

bash "$ROOT/scripts/install.sh" --skip-build --no-frontend --skip-deps --profile release "$@"