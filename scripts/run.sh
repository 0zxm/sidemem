#!/usr/bin/env bash
# 启动 sidemem web 控制台。
#
# 用法：
#   scripts/run.sh                        # 用默认配置（可执行文件同级 config.toml）
#   scripts/run.sh --config ./my.toml     # 指定配置文件
#   scripts/run.sh --host 0.0.0.0 --port 9000
#
# 其余参数会原样透传给 sidemem，例如：
#   scripts/run.sh add ~/notes

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# 二进制位置：优先用已构建好的 release/debug 版本，其次现场 cargo build。
if [[ -x "${SIDEMEM_BIN:-}" ]]; then
  BIN="${SIDEMEM_BIN}"
elif [[ -x "${REPO_ROOT}/target/release/sidemem" ]]; then
  BIN="${REPO_ROOT}/target/release/sidemem"
elif [[ -x "${REPO_ROOT}/target/debug/sidemem" ]]; then
  BIN="${REPO_ROOT}/target/debug/sidemem"
else
  echo "[run.sh] 未找到可执行文件，正在构建 debug 版本……" >&2
  (cd "${REPO_ROOT}" && cargo build)
  BIN="${REPO_ROOT}/target/debug/sidemem"
fi

# 静态资源：仓库内 statics/ 优先，避免分发时漏带。
if [[ -z "${SIDEMEM_STATICS:-}" && -d "${REPO_ROOT}/statics" ]]; then
  export SIDEMEM_STATICS="${REPO_ROOT}/statics"
fi

# 默认动作：没有子命令时启动 web 控制台。
if [[ $# -eq 0 ]]; then
  set -- web
fi

echo "[run.sh] 使用二进制: ${BIN}" >&2
exec "${BIN}" "$@"
