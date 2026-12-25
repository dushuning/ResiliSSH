#!/usr/bin/env bash
# 不限速的本机基准：直接连本机的测试 sshd，测传输引擎自身能跑多快。
#
# scripts/bench-weak-network.sh 模拟的是慢而不稳的链路（默认限速 8 Mbit/s），瓶颈在网络上，
# 引擎自身的开销（每块落盘、断点写入、进度上报、校验往返）在那里完全显不出来。
# 这个脚本去掉网络瓶颈，专门用来比较「改动前后引擎本身快了还是慢了」——
# 例如调整编译优化级别、合并落盘次数之后。数值只在同一台机器上前后对比才有意义。
#
#   cargo build --release -p resiliss-core --bin resiliss --manifest-path src-tauri/Cargo.toml
#   scripts/bench-local.sh                 # 结果打印成表格
#
# 环境变量：SIZE_MB（文件大小，默认 512）、REPEATS（每项重复次数，取最快的一次，默认 3）、
# BIN（要测的可执行文件，默认 release 构建的 resiliss）。
# 所有文件都在 /tmp 下，不读写 ~/.ssh，不需要管理员权限。
set -euo pipefail

SIZE_MB="${SIZE_MB:-512}"
REPEATS="${REPEATS:-3}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$ROOT/src-tauri/target/release/resiliss}"
SSHD_DIR="${RESILISS_SSHD_DIR:-/tmp/resiliss-sshd}"
KEY="$SSHD_DIR/client_ed25519"
PORT=2299
WORK="$(mktemp -d /tmp/resiliss-bench-local.XXXXXX)"
STARTED_SSHD=""

cleanup() {
  # 只结束自己启动的 sshd：脚本运行前已经开着的那个可能正被别的测试使用。
  [[ -n "$STARTED_SSHD" ]] && kill "$(cat "$SSHD_DIR/sshd.pid" 2>/dev/null)" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

[[ -x "$BIN" ]] || { echo "找不到可执行文件：${BIN}（先构建，或用 BIN= 指定）"; exit 1; }

if ! nc -z 127.0.0.1 "$PORT" 2>/dev/null; then
  RESILISS_SSHD_DIR="$SSHD_DIR" RESILISS_E2E_PORT="$PORT" "$ROOT/scripts/e2e-sshd.sh" >"$WORK/sshd.log" 2>&1 &
  STARTED_SSHD=1
  for _ in $(seq 1 20); do nc -z 127.0.0.1 "$PORT" 2>/dev/null && break; sleep 0.5; done
fi

mkdir -p "$WORK/data" "$WORK/remote" "$WORK/local"
SRC="$WORK/payload.bin"
head -c $((SIZE_MB * 1024 * 1024)) /dev/urandom >"$SRC"
export RESILISS_DATA_DIR="$WORK/data"
unset SSH_AUTH_SOCK
SSH_OPTS=(-P "$PORT" -i "$KEY" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o IdentitiesOnly=yes -o LogLevel=ERROR)

now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }

# 运行一项 REPEATS 次，取最快的一次（最能代表引擎本身的上限，受后台干扰最小）。
# 结果必须与源文件逐字节一致才算数。
run() {
  local label="$1" direction="$2"; shift 2
  local best=""
  for _ in $(seq 1 "$REPEATS"); do
    rm -rf "$WORK/data"/* "$WORK/local"/*
    if [[ "$direction" == up ]]; then rm -rf "$WORK/remote"/*; else cp "$SRC" "$WORK/remote/payload.bin"; fi
    local started; started="$(now_ms)"
    if ! "$@" >"$WORK/last.log" 2>&1; then
      printf '%-34s 失败（见下）\n' "$label"; tail -3 "$WORK/last.log"; return
    fi
    local elapsed=$(( $(now_ms) - started ))
    local result="$WORK/remote/payload.bin"; [[ "$direction" == down ]] && result="$WORK/local/payload.bin"
    cmp -s "$SRC" "$result" || { printf '%-34s 结果与源文件不一致\n' "$label"; return; }
    if [[ -z "$best" || "$elapsed" -lt "$best" ]]; then best="$elapsed"; fi
  done
  python3 - "$label" "$best" "$SIZE_MB" <<'PY'
import sys
label, ms, size = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
print(f"{label:<34} {ms / 1000:7.2f} s  {size / (ms / 1000):8.1f} MB/s")
PY
}

put() { "$BIN" put --accept-new -i "$KEY" "$@" "$SRC" "127.0.0.1:$PORT:$WORK/remote/"; }
get() { "$BIN" get --accept-new -i "$KEY" "$@" "127.0.0.1:$PORT:$WORK/remote/payload.bin" "$WORK/local/"; }

echo "文件 ${SIZE_MB} MB，每项取 ${REPEATS} 次中最快的一次；可执行文件：${BIN}（$(stat -f %z "$BIN") 字节）"
echo
echo "上传"
run "scp（参照）"              up   scp "${SSH_OPTS[@]}" "$SRC" "127.0.0.1:$WORK/remote/payload.bin"
run "resiliss 1 连接 · 可靠"   up   put -c 1
run "resiliss 1 连接 · 快速"   up   put -c 1 --fast
run "resiliss 4 连接 · 可靠"   up   put -c 4
echo
echo "下载"
run "scp（参照）"              down scp "${SSH_OPTS[@]}" "127.0.0.1:$WORK/remote/payload.bin" "$WORK/local/payload.bin"
run "resiliss 1 连接 · 可靠"   down get -c 1
run "resiliss 1 连接 · 快速"   down get -c 1 --fast
run "resiliss 4 连接 · 可靠"   down get -c 4
