#!/bin/sh
# NanoQuant Alpine Linux 专用安装脚本
#
# 设计说明：
#   - 本脚本只负责 Alpine 特有的系统准备：bash 自举、apk 依赖、swap、OpenRC 服务、
#     可选非 root 运行用户、端口检查、升级备份与前端回滚。
#   - Rust/前端构建与安装复用 scripts/install.sh --no-systemd，避免复制 1300 行构建逻辑。
#   - 脚本本身使用 POSIX sh 语法，Alpine 默认 BusyBox ash 可以直接执行，不需要先装 bash。
#
# 在线使用：
#   wget -O /tmp/install-alpine.sh https://raw.githubusercontent.com/qiuyuec-qyacgcom/nanoquant/main/install-alpine.sh
#   sh /tmp/install-alpine.sh
#
# 常用示例：
#   sh install-alpine.sh
#   sh install-alpine.sh --user nanoquant --port 8899
#   sh install-alpine.sh --check
#   NANOQUANT_ADMIN_PASSWORD='***' sh install-alpine.sh
#   sh install-alpine.sh --password-stdin < /root/nq-password
set -eu

REPO="https://github.com/qiuyuec-qyacgcom/nanoquant"
BRANCH="main"
REF=""
INSTALL_DIR="/opt/nanoquant"
INSTALL_DIR_ABS=""
PORT="8899"
PORT_SET=0
RUN_USER="root"
RUN_GROUP="root"
SWAP_MB=2048
AUTO_SWAP=1
OPENRC=1
NO_START=0
NO_EXEC_CORE=0
SKIP_DEPS=0
SKIP_DISK_CHECK=0
OFFLINE=0
NO_AUTO_DEPS=0
PROFILE=""
NO_FRONTEND=0
FORCE_FRONTEND=0
CHECK_ONLY=0
ADMIN_PASSWORD="${NANOQUANT_ADMIN_PASSWORD:-}"
ALPINE_VERSION=""
LOCK_DIR="/var/run/nanoquant-alpine-install.lock"
LOCK_HELD=0
FRONTEND_BACKUP=""

C_RESET=""
C_OK=""
C_WARN=""
C_ERR=""
C_INFO=""
if [ -t 2 ]; then
  C_RESET="$(printf '\033[0m')"
  C_OK="$(printf '\033[32m')"
  C_WARN="$(printf '\033[33m')"
  C_ERR="$(printf '\033[31m')"
  C_INFO="$(printf '\033[36m')"
fi

info() { printf '%s[INFO]%s %s\n' "$C_INFO" "$C_RESET" "$*" >&2; }
ok()   { printf '%s[OK]%s %s\n' "$C_OK" "$C_RESET" "$*" >&2; }
warn() { printf '%s[WARN]%s %s\n' "$C_WARN" "$C_RESET" "$*" >&2; }
die()  { printf '%s[ERROR]%s %s\n' "$C_ERR" "$C_RESET" "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
用法: sh install-alpine.sh [选项]

Alpine Linux 专用安装入口（POSIX sh，无需预先安装 bash）。
默认安装目录 /opt/nanoquant，默认生成 OpenRC 服务并开机自启。

Alpine 与安装选项:
  --dir <目录>           安装目录（默认 /opt/nanoquant）
  --repo <url>           代码仓库（默认官方 GitHub）
  --branch <分支>        代码分支（默认 main）
  --ref <commit/tag>     固定到指定提交或标签
  --port <端口>          监听端口（默认 8899；已有 data/.port 时沿用）
  --user <用户>          OpenRC 服务运行用户（默认 root；建议 nanoquant）
  --swap-size <MB>       内存低于 2GB 时创建的 swap 大小（默认 2048）
  --no-swap              不自动创建 swap
  --no-openrc            不生成 OpenRC 服务（保持 nohup 进程）
  --no-start             安装后不启动（需提供初始密码）
  --no-exec-core         仅安装 Web 主服务，不构建执行内核
  --skip-deps            跳过工具链检查
  --skip-disk-check      跳过磁盘空间检查
  --offline              cargo/npm 使用离线模式（基础工具需已预装）
  --no-auto-deps         不自动安装系统依赖
  --profile <release|dist> Rust 构建 profile（默认 release）
  --no-frontend          只处理后端（要求已有 frontend/dist）
  --force-frontend       强制重新构建前端

密码选项（推荐前两种）:
  --password-stdin       从标准输入读取管理员初始密码
  --password-file <文件> 从文件首行读取管理员初始密码
  --password <密码>      直接传入（会进入 shell 历史，不推荐）
  NANOQUANT_ADMIN_PASSWORD 环境变量同样有效

检查:
  --check                只检查 Alpine 环境，不修改任何文件
  -h, --help             显示帮助

示例:
  sh install-alpine.sh
  sh install-alpine.sh --user nanoquant
  sh install-alpine.sh --check
  NANOQUANT_ADMIN_PASSWORD='你的密码' sh install-alpine.sh
EOF
}

parse_args() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --dir)
        [ -n "${2:-}" ] || die "--dir 需要非空值"
        INSTALL_DIR="$2"
        shift 2
        ;;
      --dir=*) INSTALL_DIR="${1#*=}"; shift ;;
      --repo)
        [ -n "${2:-}" ] || die "--repo 需要非空值"
        REPO="$2"
        shift 2
        ;;
      --repo=*) REPO="${1#*=}"; shift ;;
      --branch)
        [ -n "${2:-}" ] || die "--branch 需要非空值"
        BRANCH="$2"
        shift 2
        ;;
      --branch=*) BRANCH="${1#*=}"; shift ;;
      --ref)
        [ -n "${2:-}" ] || die "--ref 需要非空值"
        REF="$2"
        shift 2
        ;;
      --ref=*) REF="${1#*=}"; shift ;;
      --port)
        [ -n "${2:-}" ] || die "--port 需要非空值"
        PORT="$2"
        PORT_SET=1
        shift 2
        ;;
      --port=*) PORT="${1#*=}"; PORT_SET=1; shift ;;
      --user)
        [ -n "${2:-}" ] || die "--user 需要非空值"
        RUN_USER="$2"
        shift 2
        ;;
      --user=*) RUN_USER="${1#*=}"; shift ;;
      --swap-size)
        [ -n "${2:-}" ] || die "--swap-size 需要非空值"
        SWAP_MB="$2"
        shift 2
        ;;
      --swap-size=*) SWAP_MB="${1#*=}"; shift ;;
      --no-swap) AUTO_SWAP=0; shift ;;
      --no-openrc) OPENRC=0; shift ;;
      --no-start) NO_START=1; shift ;;
      --no-exec-core) NO_EXEC_CORE=1; shift ;;
      --skip-deps) SKIP_DEPS=1; shift ;;
      --skip-disk-check) SKIP_DISK_CHECK=1; shift ;;
      --offline) OFFLINE=1; shift ;;
      --no-auto-deps) NO_AUTO_DEPS=1; shift ;;
      --profile)
        [ -n "${2:-}" ] || die "--profile 需要 release 或 dist"
        PROFILE="$2"
        shift 2
        ;;
      --profile=*) PROFILE="${1#*=}"; shift ;;
      --no-frontend) NO_FRONTEND=1; shift ;;
      --force-frontend) FORCE_FRONTEND=1; shift ;;
      --password)
        [ -n "${2:-}" ] || die "--password 需要非空值"
        ADMIN_PASSWORD="$2"
        shift 2
        ;;
      --password=*) ADMIN_PASSWORD="${1#*=}"; shift ;;
      --password-stdin)
        IFS= read -r ADMIN_PASSWORD || true
        [ -n "$ADMIN_PASSWORD" ] || die "--password-stdin 未读到内容"
        shift
        ;;
      --password-file)
        [ -n "${2:-}" ] || die "--password-file 需要可读文件"
        [ -f "$2" ] || die "--password-file 文件不存在: $2"
        ADMIN_PASSWORD="$(head -n 1 "$2")"
        [ -n "$ADMIN_PASSWORD" ] || die "--password-file 首行为空"
        chmod 600 "$2" 2>/dev/null || warn "无法将密码文件权限收紧为 0600: $2"
        shift 2
        ;;
      --check) CHECK_ONLY=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) usage >&2; die "未知参数: $1" ;;
    esac
  done

  case "$PROFILE" in
    ""|release|dist) ;;
    *) die "--profile 仅支持 release 或 dist: $PROFILE" ;;
  esac
  case "$PORT" in
    ''|*[!0-9]*) die "端口必须是数字: $PORT" ;;
  esac
  if [ "$PORT" -lt 1 ] || [ "$PORT" -gt 65535 ]; then
    die "端口超出范围: $PORT"
  fi
  case "$SWAP_MB" in
    ''|*[!0-9]*) die "--swap-size 必须是数字: $SWAP_MB" ;;
  esac
  if [ "$SWAP_MB" -lt 256 ]; then
    die "--swap-size 至少为 256MB"
  fi
  if [ -n "$ADMIN_PASSWORD" ]; then
    if [ "$(printf '%s' "$ADMIN_PASSWORD" | wc -l)" -gt 0 ]; then
      die "管理员密码不能包含换行"
    fi
    export NANOQUANT_ADMIN_PASSWORD="$ADMIN_PASSWORD"
  fi

  case "$RUN_USER" in
    ''|*[!A-Za-z0-9_-]*) die "非法的运行用户名: $RUN_USER" ;;
  esac

  case "$INSTALL_DIR" in
    /*) INSTALL_DIR_ABS="$INSTALL_DIR" ;;
    *) INSTALL_DIR_ABS="$(pwd)/$INSTALL_DIR" ;;
  esac
}

check_alpine() {
  [ -f /etc/alpine-release ] || die "本脚本仅适用于 Alpine Linux（未找到 /etc/alpine-release）"
  ALPINE_VERSION="$(cat /etc/alpine-release 2>/dev/null || echo unknown)"
}

warn_alpine_version() {
  major="$(printf '%s' "$ALPINE_VERSION" | cut -d. -f1)"
  minor="$(printf '%s' "$ALPINE_VERSION" | cut -d. -f2)"
  case "$major" in ''|*[!0-9]*) major=0 ;; esac
  case "$minor" in ''|*[!0-9]*) minor=0 ;; esac
  if [ "$major" -lt 3 ] || { [ "$major" -eq 3 ] && [ "$minor" -lt 20 ]; }; then
    warn "Alpine $ALPINE_VERSION 低于 3.20，仓库 Node.js 可能低于 20；建议先升级到 3.20+"
  fi
}

mem_total_mb() {
  value="$(awk '/^MemTotal:/ {print int($2/1024); exit}' /proc/meminfo 2>/dev/null || true)"
  case "$value" in
    ''|*[!0-9]*) printf '0\n' ;;
    *) printf '%s\n' "$value" ;;
  esac
}

swap_total_mb() {
  value="$(awk 'NR > 1 {sum += $3} END {print int(sum/1024)}' /proc/swaps 2>/dev/null || true)"
  case "$value" in
    ''|*[!0-9]*) printf '0\n' ;;
    *) printf '%s\n' "$value" ;;
  esac
}

df_avail_mb() {
  value="$(df -Pk "$1" 2>/dev/null | awk 'NR==2 {print int($4/1024)}' || true)"
  case "$value" in
    ''|*[!0-9]*) printf '0\n' ;;
    *) printf '%s\n' "$value" ;;
  esac
}

check_env() {
  echo "== NanoQuant Alpine 环境检查 =="
  printf 'Alpine: %s\n' "$ALPINE_VERSION"
  printf '架构: %s\n' "$(uname -m)"
  printf '安装目录: %s\n' "$INSTALL_DIR_ABS"
  printf '内存: %s MB（swap: %s MB）\n' "$(mem_total_mb)" "$(swap_total_mb)"

  check_dir="$(dirname "$INSTALL_DIR_ABS")"
  while [ ! -d "$check_dir" ] && [ "$check_dir" != "/" ]; do
    check_dir="$(dirname "$check_dir")"
  done
  printf '磁盘可用（%s）: %s MB\n' "$check_dir" "$(df_avail_mb "$check_dir")"

  echo "工具:"
  for c in bash curl git tar gzip xz node npm cargo rustc; do
    if command -v "$c" >/dev/null 2>&1; then
      printf '  %-8s %s\n' "$c" "$("$c" --version 2>&1 | head -n 1)"
    else
      printf '  %-8s 缺失\n' "$c"
    fi
  done
  if command -v rc-service >/dev/null 2>&1; then
    echo "OpenRC: 可用"
  else
    echo "OpenRC: 不可用"
  fi
  if command -v supervise-daemon >/dev/null 2>&1; then
    echo "supervise-daemon: 可用（崩溃自动拉起）"
  else
    echo "supervise-daemon: 不可用（将退化为普通 start/stop 服务）"
  fi
  echo
  echo "安装时将自动补齐基础工具、Rust 与 Node.js；--check 未修改任何文件。"
}

release_lock() {
  if [ "${LOCK_HELD:-0}" -eq 1 ]; then
    rm -f "$LOCK_DIR/pid" 2>/dev/null || true
    rmdir "$LOCK_DIR" 2>/dev/null || true
    LOCK_HELD=0
  fi
}

acquire_lock() {
  if mkdir "$LOCK_DIR" 2>/dev/null; then
    printf '%s\n' "$$" >"$LOCK_DIR/pid"
    LOCK_HELD=1
    trap 'release_lock' EXIT
    trap 'exit 130' INT TERM
    return 0
  fi

  oldpid=""
  if [ -f "$LOCK_DIR/pid" ]; then
    oldpid="$(cat "$LOCK_DIR/pid" 2>/dev/null || true)"
  fi
  if [ -n "$oldpid" ] && kill -0 "$oldpid" 2>/dev/null; then
    die "已有安装进程正在运行（PID $oldpid），请等待其结束"
  fi

  warn "清理残留安装锁: $LOCK_DIR"
  rm -rf "$LOCK_DIR"
  mkdir "$LOCK_DIR" || die "无法创建安装锁: $LOCK_DIR"
  printf '%s\n' "$$" >"$LOCK_DIR/pid"
  LOCK_HELD=1
  trap 'release_lock' EXIT
  trap 'exit 130' INT TERM
}

ensure_bootstrap() {
  missing=""
  for c in bash curl git tar gzip xz; do
    if ! command -v "$c" >/dev/null 2>&1; then
      missing="$missing $c"
    fi
  done
  if [ ! -f /etc/ssl/certs/ca-certificates.crt ]; then
    missing="$missing ca-certificates"
  fi
  if [ -z "$missing" ]; then
    return 0
  fi
  if [ "$OFFLINE" -eq 1 ]; then
    die "离线模式缺少基础工具:$missing；请先手动安装"
  fi
  info "安装 Alpine 基础工具:$missing"
  apk add --no-cache bash curl ca-certificates git tar gzip xz >/dev/null || die "apk add 基础工具失败"
  command -v bash >/dev/null 2>&1 || die "bash 安装失败"
}

ensure_swap() {
  mem="$(mem_total_mb)"
  if [ "$mem" -le 0 ]; then
    warn "无法读取 MemTotal，跳过 swap 检查"
    return 0
  fi
  if [ "$mem" -ge 2048 ]; then
    return 0
  fi
  if [ "$AUTO_SWAP" -eq 0 ]; then
    warn "内存 ${mem}MB 低于 2GB，且已禁用自动 swap；Rust release 构建可能 OOM"
    return 0
  fi

  swap="$(swap_total_mb)"
  if [ "$swap" -ge "$SWAP_MB" ]; then
    info "已有 swap ${swap}MB，跳过创建"
    return 0
  fi
  if grep -q '^/swapfile[[:space:]]' /proc/swaps 2>/dev/null; then
    warn "现有 /swapfile 小于 ${SWAP_MB}MB，为避免破坏运行中的 swap，跳过重建"
    return 0
  fi

  avail="$(df_avail_mb /)"
  need=$((SWAP_MB + 4096))
  if [ "$avail" -lt "$need" ]; then
    warn "磁盘可用 ${avail}MB，不足以创建 ${SWAP_MB}MB swap（建议至少 ${need}MB）；跳过"
    return 0
  fi

  info "内存 ${mem}MB 低于 2GB，创建 ${SWAP_MB}MB swap: /swapfile"
  if ! dd if=/dev/zero of=/swapfile bs=1048576 count="$SWAP_MB" 2>/dev/null; then
    warn "创建 swap 文件失败（OpenVZ/LXC 可能禁止 swap），继续无 swap 构建"
    rm -f /swapfile 2>/dev/null || true
    return 0
  fi
  chmod 600 /swapfile
  if ! mkswap /swapfile >/dev/null 2>&1; then
    warn "mkswap 失败，继续无 swap 构建"
    rm -f /swapfile 2>/dev/null || true
    return 0
  fi
  if ! swapon /swapfile; then
    warn "swapon 失败（宿主可能禁止 swap），继续无 swap 构建"
    rm -f /swapfile 2>/dev/null || true
    return 0
  fi
  if ! grep -q '^/swapfile[[:space:]]' /etc/fstab 2>/dev/null; then
    printf '/swapfile none swap sw 0 0\n' >>/etc/fstab
  fi
  ok "swap 已启用: /swapfile ${SWAP_MB}MB"
}

ensure_dir() {
  mkdir -p "$(dirname "$INSTALL_DIR_ABS")" || die "无法创建安装父目录: $(dirname "$INSTALL_DIR_ABS")"
}

check_disk() {
  if [ "$SKIP_DISK_CHECK" -eq 1 ]; then
    return 0
  fi
  check_dir="$(dirname "$INSTALL_DIR_ABS")"
  while [ ! -d "$check_dir" ] && [ "$check_dir" != "/" ]; do
    check_dir="$(dirname "$check_dir")"
  done
  avail="$(df_avail_mb "$check_dir")"
  if [ "$avail" -lt 4096 ]; then
    warn "安装盘剩余 ${avail}MB，Rust release 构建建议至少 5GB；可用 --skip-disk-check 跳过本提示"
  fi
}

fetch_code() {
  if [ -d "$INSTALL_DIR_ABS/.git" ]; then
    info "更新现有仓库: $INSTALL_DIR_ABS"
    if [ -n "$(git -C "$INSTALL_DIR_ABS" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
      die "工作树存在未提交的已跟踪文件改动，已中止；请先提交或 stash"
    fi
    if [ -n "$REF" ]; then
      git -C "$INSTALL_DIR_ABS" fetch --depth 1 origin "$REF" || die "git fetch $REF 失败"
      git -C "$INSTALL_DIR_ABS" checkout --detach FETCH_HEAD || die "git checkout $REF 失败"
    else
      current_branch="$(git -C "$INSTALL_DIR_ABS" symbolic-ref --short -q HEAD 2>/dev/null || true)"
      [ -n "$current_branch" ] || die "当前仓库处于 detached HEAD，请使用 --ref 或重新克隆"
      [ "$current_branch" = "$BRANCH" ] || die "当前分支 $current_branch 与 --branch $BRANCH 不一致"
      git -C "$INSTALL_DIR_ABS" fetch --depth 1 origin "$BRANCH" || die "git fetch $BRANCH 失败"
      git -C "$INSTALL_DIR_ABS" merge --ff-only FETCH_HEAD || die "git merge --ff-only 失败"
    fi
  elif [ -e "$INSTALL_DIR_ABS" ] && [ -n "$(ls -A "$INSTALL_DIR_ABS" 2>/dev/null)" ]; then
    die "目录已存在且不是 git 仓库: $INSTALL_DIR_ABS；请换 --dir 或清空后重试"
  else
    info "克隆仓库: $REPO（分支 $BRANCH）"
    git clone --depth 1 --branch "$BRANCH" "$REPO" "$INSTALL_DIR_ABS" || die "git clone 失败"
    if [ -n "$REF" ]; then
      git -C "$INSTALL_DIR_ABS" fetch --depth 1 origin "$REF" || die "git fetch $REF 失败"
      git -C "$INSTALL_DIR_ABS" checkout --detach FETCH_HEAD || die "git checkout $REF 失败"
    fi
  fi
  [ -f "$INSTALL_DIR_ABS/scripts/install.sh" ] || die "仓库缺少 scripts/install.sh"
}

resolve_port() {
  if [ "$PORT_SET" -eq 0 ] && [ -f "$INSTALL_DIR_ABS/data/.port" ]; then
    saved="$(tr -dc '0-9' <"$INSTALL_DIR_ABS/data/.port" 2>/dev/null || true)"
    if [ -n "$saved" ]; then
      PORT="$saved"
    fi
  fi
}

port_in_use() {
  p="$1"
  if command -v ss >/dev/null 2>&1; then
    ss -ltn 2>/dev/null | awk 'NR > 1 {print $4}' | grep -qE "[:.]$p$"
    return $?
  fi
  if command -v netstat >/dev/null 2>&1; then
    netstat -ltn 2>/dev/null | awk 'NR > 1 {print $4}' | grep -qE "[:.]$p$"
    return $?
  fi
  return 1
}

check_port() {
  if port_in_use "$PORT"; then
    die "端口 $PORT 已被占用；请用 --port 指定其他端口"
  fi
}

stop_existing() {
  if [ -x /etc/init.d/nanoquant ] && command -v rc-service >/dev/null 2>&1; then
    info "停止已有 OpenRC 服务"
    rc-service nanoquant stop >/dev/null 2>&1 || true
  fi
  if [ -f "$INSTALL_DIR_ABS/scripts/stop.sh" ]; then
    bash "$INSTALL_DIR_ABS/scripts/stop.sh" --no-systemd >/dev/null 2>&1 || true
  fi
}

backup_db() {
  old_bin="$INSTALL_DIR_ABS/rust/nanoquant/target/${PROFILE:-release}/nanoquant"
  if [ -f "$INSTALL_DIR_ABS/data/nanoquant.db" ] && [ -x "$old_bin" ]; then
    info "升级前备份数据库"
    if ! NANOQUANT_HOME="$INSTALL_DIR_ABS" "$old_bin" ops backup-create \
      --name "pre-alpine-install-$(date +%Y%m%d%H%M%S)" >/dev/null 2>&1; then
      warn "数据库备份失败，继续安装；升级后如异常请在 data/backups/ 检查旧备份"
    fi
  fi
}

backup_frontend() {
  if [ -d "$INSTALL_DIR_ABS/frontend/dist" ]; then
    mkdir -p "$INSTALL_DIR_ABS/data/backups"
    FRONTEND_BACKUP="$INSTALL_DIR_ABS/data/backups/frontend-pre-alpine-$(date +%Y%m%d%H%M%S).tar.gz"
    if ! tar -czf "$FRONTEND_BACKUP" -C "$INSTALL_DIR_ABS/frontend" dist 2>/dev/null; then
      warn "前端备份失败，继续安装"
      FRONTEND_BACKUP=""
    fi
  fi
}

restore_frontend() {
  if [ -n "${FRONTEND_BACKUP:-}" ] && [ -f "$FRONTEND_BACKUP" ]; then
    warn "恢复旧前端 dist: $FRONTEND_BACKUP"
    rm -rf "$INSTALL_DIR_ABS/frontend/dist"
    tar -xzf "$FRONTEND_BACKUP" -C "$INSTALL_DIR_ABS/frontend" || warn "前端恢复失败，请手动处理"
  fi
}

install_nanoquant() {
  info "调用 NanoQuant 安装器（--no-systemd，Alpine/musl）"
  args="--no-systemd"
  if [ "$PORT_SET" -eq 1 ]; then
    args="$args --port $PORT"
  fi
  if [ -n "$PROFILE" ]; then
    args="$args --profile $PROFILE"
  fi
  if [ "$NO_EXEC_CORE" -eq 1 ]; then
    args="$args --no-exec-core"
  fi
  if [ "$SKIP_DEPS" -eq 1 ]; then
    args="$args --skip-deps"
  fi
  if [ "$SKIP_DISK_CHECK" -eq 1 ]; then
    args="$args --skip-disk-check"
  fi
  if [ "$OFFLINE" -eq 1 ]; then
    args="$args --offline"
  fi
  if [ "$NO_AUTO_DEPS" -eq 1 ]; then
    args="$args --no-auto-deps"
  fi
  if [ "$NO_FRONTEND" -eq 1 ]; then
    args="$args --no-frontend"
  fi
  if [ "$FORCE_FRONTEND" -eq 1 ]; then
    args="$args --force-frontend"
  fi
  if [ "$NO_START" -eq 1 ]; then
    args="$args --no-start"
  fi

  # shellcheck disable=SC2086
  if ! bash "$INSTALL_DIR_ABS/scripts/install.sh" $args; then
    restore_frontend
    die "NanoQuant 安装器执行失败"
  fi
  unset NANOQUANT_ADMIN_PASSWORD 2>/dev/null || true
}

prepare_run_user() {
  if [ "$RUN_USER" = "root" ]; then
    RUN_GROUP="root"
    return 0
  fi
  if ! id -u "$RUN_USER" >/dev/null 2>&1; then
    info "创建系统用户: $RUN_USER"
    addgroup -S "$RUN_USER" 2>/dev/null || true
    adduser -S -D -H -h /nonexistent -s /sbin/nologin -G "$RUN_USER" "$RUN_USER" \
      || die "创建系统用户 $RUN_USER 失败"
  fi
  RUN_GROUP="$(id -gn "$RUN_USER")"
  [ -d "$INSTALL_DIR_ABS/data" ] || die "数据目录不存在: $INSTALL_DIR_ABS/data"
  mkdir -p "$INSTALL_DIR_ABS/logs"
  chown -R "$RUN_USER:$RUN_GROUP" "$INSTALL_DIR_ABS/data" "$INSTALL_DIR_ABS/logs" \
    || die "无法将 data/logs 交给 $RUN_USER:$RUN_GROUP"
  if [ -f "$INSTALL_DIR_ABS/exec-core" ]; then
    chmod 755 "$INSTALL_DIR_ABS/exec-core"
  fi
  ok "服务运行用户: $RUN_USER:$RUN_GROUP"
}

write_openrc() {
  service="/etc/init.d/nanoquant"
  if [ -f "$service" ]; then
    cp -a "$service" "$service.bak.$(date +%Y%m%d%H%M%S)" 2>/dev/null || true
  fi

  if command -v supervise-daemon >/dev/null 2>&1; then
    cat >"$service" <<EOF
#!/sbin/openrc-run
description="NanoQuant trading terminal"
directory="$INSTALL_DIR_ABS"
command="/bin/bash"
command_args="$INSTALL_DIR_ABS/scripts/start.sh --no-systemd"
command_user="$RUN_USER:$RUN_GROUP"
supervisor="supervise-daemon"
respawn_delay=5
respawn_max=0

depend() {
    need net
}

stop_post() {
    /bin/bash "$INSTALL_DIR_ABS/scripts/stop.sh" --no-systemd >/dev/null 2>&1 || true
}
EOF
    info "OpenRC 服务使用 supervise-daemon（崩溃自动拉起）"
  else
    cat >"$service" <<EOF
#!/sbin/openrc-run
description="NanoQuant trading terminal"
directory="$INSTALL_DIR_ABS"

depend() {
    need net
}

start() {
    ebegin "Starting NanoQuant"
    /bin/bash "$INSTALL_DIR_ABS/scripts/start.sh" --daemon --no-systemd
    eend \$?
}

stop() {
    ebegin "Stopping NanoQuant"
    /bin/bash "$INSTALL_DIR_ABS/scripts/stop.sh" --no-systemd
    eend \$?
}
EOF
    warn "未找到 supervise-daemon，OpenRC 服务不包含崩溃自动拉起"
  fi

  chmod 755 "$service"
  command -v rc-update >/dev/null 2>&1 || die "缺少 rc-update，无法注册 OpenRC 服务"
  rc-update add nanoquant default >/dev/null 2>&1 || warn "rc-update add nanoquant 失败（可能已注册）"
}

wait_health() {
  i=0
  while [ "$i" -lt 30 ]; do
    if command -v curl >/dev/null 2>&1 \
      && curl -fsS --max-time 2 "http://127.0.0.1:$PORT/api/v1/health" >/dev/null 2>&1; then
      return 0
    fi
    if command -v wget >/dev/null 2>&1 \
      && wget -qO- --timeout=2 "http://127.0.0.1:$PORT/api/v1/health" >/dev/null 2>&1; then
      return 0
    fi
    i=$((i + 1))
    sleep 1
  done
  return 1
}

start_openrc() {
  if [ "$NO_START" -eq 1 ]; then
    info "OpenRC 服务已注册；按 --no-start 未启动"
    return 0
  fi
  info "通过 OpenRC 启动 NanoQuant"
  if ! rc-service nanoquant start; then
    rc-service nanoquant status 2>&1 || true
    tail -n 40 "$INSTALL_DIR_ABS/logs/stdout.log" 2>/dev/null || true
    tail -n 40 "$INSTALL_DIR_ABS/logs/nanoquant.log" 2>/dev/null || true
    die "OpenRC 服务启动失败"
  fi
  if ! wait_health; then
    rc-service nanoquant status 2>&1 || true
    tail -n 40 "$INSTALL_DIR_ABS/logs/stdout.log" 2>/dev/null || true
    tail -n 40 "$INSTALL_DIR_ABS/logs/nanoquant.log" 2>/dev/null || true
    die "服务已启动但健康检查失败"
  fi
  ok "OpenRC 服务已启动并通过健康检查"
}

print_summary() {
  resolve_port
  echo
  echo "========================================"
  echo " NanoQuant 安装完成（Alpine）"
  echo " 目录: $INSTALL_DIR_ABS"
  echo " 端口: $PORT"
  if [ "$OPENRC" -eq 1 ]; then
    echo " 服务: rc-service nanoquant {start|stop|status}"
    echo " 自启: 已加入 default runlevel"
    if [ "$NO_START" -eq 1 ]; then
      echo " 首次启动: NANOQUANT_ADMIN_PASSWORD='你设置的密码' rc-service nanoquant start"
    fi
  else
    echo " 状态: bash $INSTALL_DIR_ABS/scripts/status.sh"
    echo " 停止: bash $INSTALL_DIR_ABS/scripts/stop.sh --no-systemd"
    if [ "$NO_START" -eq 1 ]; then
      echo " 启动: NANOQUANT_ADMIN_PASSWORD='你设置的密码' bash $INSTALL_DIR_ABS/scripts/start.sh --daemon --no-systemd"
    else
      echo " 启动: bash $INSTALL_DIR_ABS/scripts/start.sh --daemon --no-systemd"
    fi
  fi
  echo " 日志: $INSTALL_DIR_ABS/logs/"
  if [ "$PROFILE" = "dist" ]; then
    echo " 更新: bash $INSTALL_DIR_ABS/scripts/update.sh --profile dist"
  else
    echo " 更新: bash $INSTALL_DIR_ABS/scripts/update.sh"
  fi
  echo "========================================"
  if [ "$NO_EXEC_CORE" -eq 1 ]; then
    echo "注意: --no-exec-core，交易引擎不会启动。"
  elif [ ! -f "$INSTALL_DIR_ABS/data/exec.env" ] && [ ! -f /etc/nanoquant/exec.env ]; then
    echo "注意: exec-core Secret 未配置，Web 可访问但交易引擎不会启动。"
    echo "      在后台保存交易所 API 凭证后执行:"
    echo "      bash $INSTALL_DIR_ABS/scripts/setup_core.sh --no-systemd --from-settings"
  fi
  echo "首次登录账号 admin；初始密码见安装器输出（或你通过环境变量/标准输入提供的密码）。"
  echo "请确保防火墙放行 $PORT/tcp。"
}

main() {
  parse_args "$@"
  check_alpine
  warn_alpine_version

  if [ "$CHECK_ONLY" -eq 1 ]; then
    check_env
    exit 0
  fi

  if [ "$(id -u)" -ne 0 ]; then
    die "请使用 root 运行（Alpine 通常直接以 root 登录）"
  fi
  if [ "$NO_START" -eq 1 ] && [ -z "$ADMIN_PASSWORD" ]; then
    die "使用 --no-start 时请通过 NANOQUANT_ADMIN_PASSWORD、--password-stdin 或 --password-file 提供初始密码"
  fi
  if [ "$RUN_USER" != "root" ] && [ "$OPENRC" -eq 0 ]; then
    die "--user 需要 OpenRC 服务；请去掉 --no-openrc 或使用 --user root"
  fi
  if [ "$OPENRC" -eq 1 ]; then
    command -v rc-service >/dev/null 2>&1 \
      || die "缺少 rc-service（OpenRC）；请先 apk add openrc，或使用 --no-openrc"
    command -v rc-update >/dev/null 2>&1 \
      || die "缺少 rc-update（OpenRC）；请先 apk add openrc，或使用 --no-openrc"
    case "$INSTALL_DIR_ABS" in
      *" "*) die "OpenRC 模式不支持安装路径包含空格: $INSTALL_DIR_ABS" ;;
    esac
  fi
  case "$INSTALL_DIR_ABS" in
    /root/*)
      if [ "$RUN_USER" != "root" ]; then
        die "非 root 运行用户不能使用 /root 下的安装目录，请改用 --dir /opt/nanoquant"
      fi
      ;;
  esac

  acquire_lock
  ensure_bootstrap
  ensure_swap
  ensure_dir
  check_disk
  fetch_code
  resolve_port
  stop_existing
  check_port
  backup_db
  backup_frontend
  install_nanoquant
  resolve_port

  if [ "$OPENRC" -eq 1 ]; then
    # 先停掉安装器刚启动的 nohup 进程，再交给 OpenRC 托管；管理员密码已在第一次启动时落库。
    bash "$INSTALL_DIR_ABS/scripts/stop.sh" --no-systemd >/dev/null 2>&1 || true
    prepare_run_user
    write_openrc
    start_openrc
  else
    if [ "$NO_START" -eq 0 ]; then
      wait_health || die "健康检查失败"
      ok "nohup 服务已启动并通过健康检查"
    fi
  fi

  print_summary
}

main "$@"