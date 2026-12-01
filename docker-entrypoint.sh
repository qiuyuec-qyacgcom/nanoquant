#!/bin/sh
set -eu

# 数据卷会覆盖镜像内 /app/data；启动时把内置 1.0.0 模型种子复制进卷内。
# 不覆盖已有版本，后台升级/回滚仍以 data/models 为准。
if [ -d /app/seed-models ] && mkdir -p /app/data/models 2>/dev/null; then
  cp -Rn /app/seed-models/. /app/data/models/ 2>/dev/null || true
fi

exec "$@"