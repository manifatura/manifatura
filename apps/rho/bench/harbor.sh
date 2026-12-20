#!/usr/bin/env bash
set -euo pipefail
bench_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PYTHONPATH="$bench_dir/src${PYTHONPATH:+:$PYTHONPATH}"
exec uv run --project "$bench_dir" harbor "$@"
