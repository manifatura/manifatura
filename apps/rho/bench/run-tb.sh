#!/usr/bin/env bash
set -euo pipefail
bench_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$bench_dir/../../.." && pwd)"

if [ -z "${OPENROUTER_API_KEY:-}" ]; then
  echo "OPENROUTER_API_KEY is not set" >&2
  exit 1
fi
found=0
for arch in aarch64 x86_64; do
  if [ -x "$bench_dir/bin/rho-linux-$arch" ]; then
    found=1
  fi
done
if [ "$found" -eq 0 ]; then
  echo "no rho binary in $bench_dir/bin; run apps/rho/bench/build-rho-linux.sh" >&2
  exit 1
fi

# A job file as the first argument runs in place of job.yaml: Harbor merges, not replaces, a
# second --config.
config="$bench_dir/job.yaml"
if [[ "${1:-}" == *.yaml ]]; then
  config="$1"
  shift
fi

cd "$root"
exec "$bench_dir/harbor.sh" run --config "$config" "$@"
