# rho on Terminal-Bench

Run rho on a small CPU-only subset of Terminal-Bench 4.1 with Harbor and a cheap
OpenRouter model.

The adapter is a Harbor `BaseInstalledAgent` that uploads a static Linux rho binary
into the task container and runs rho headless with `--no-sandbox`. Harbor's Docker
container is the isolation boundary. Guard suspensions are approved and resumed
automatically, because the container is disposable. The adapter reports rho's
OpenRouter token usage and cost back to Harbor.

## Setup

1. Build the Linux rho binaries once (static musl). On Linux it uses Docker. On
   macOS arm64, install `zig` and `cargo-zigbuild` first to cross-compile natively;
   otherwise Docker builds x86_64 under emulation:

   ```sh
   brew install zig && cargo install --locked cargo-zigbuild  # macOS only
   ./apps/rho/bench/build-rho-linux.sh
   ```

2. Set the OpenRouter key:

   ```sh
   export OPENROUTER_API_KEY=...
   ```

3. Install Harbor in a uv-managed Python 3.12 environment:

   ```sh
   uv sync --project apps/rho/bench
   ```

4. Check the resolved model and credential before spending:

   ```sh
   ./apps/rho/bench/harbor.sh run --dry-run --config apps/rho/bench/job.yaml
   ```

## Run the cheap subset

The config runs four short CPU-only tasks from
`terminal-bench/terminal-bench-cpu-only@2` with
`openrouter/deepseek/deepseek-v4.1-flash-1214` at low effort, one attempt, and a
30-minute cap per task:

```sh
./apps/rho/bench/run-tb.sh
```

Extra Harbor flags are passed through. To run only one task, name the dataset too,
since Harbor applies `--include-task-name` only to a dataset given on the command line:

```sh
./apps/rho/bench/run-tb.sh -d terminal-bench/terminal-bench-cpu-only@2 \
  --include-task-name terminal-bench/bun-sourcemap-leak
```

## Compare with a baseline

`compare.yaml` runs rho and mini-swe-agent, the leaderboard's plain baseline, on the
same model at high effort: 8 CPU-only tasks of up to 2.5 expert-hours, 2 attempts each,
32 trials, two at a time (the tasks take 2–4 CPUs and 4–8 GB each), each capped at
30 minutes. mini-swe-agent stops a trial at $0.30; rho has no cost limit, so give the
run an OpenRouter key with a credit limit if the total must stay under a budget:

```sh
./apps/rho/bench/run-tb.sh apps/rho/bench/compare.yaml
```

A job file given first runs in place of `job.yaml`.

Results go to `apps/rho/bench/jobs/`. Use
`./apps/rho/bench/harbor.sh view apps/rho/bench/jobs` to inspect them.

## Check the task environments first

Run the oracle solution to confirm the task builds and its verifier passes on this
machine, without model calls:

```sh
./apps/rho/bench/harbor.sh run \
  -d terminal-bench/terminal-bench-cpu-only@2 \
  --include-task-name terminal-bench/bun-sourcemap-leak \
  --include-task-name terminal-bench/html-js-filter \
  --include-task-name terminal-bench/interleaved-vigenere \
  --include-task-name terminal-bench/cargo-flight-dispatch \
  -a oracle --env docker -n 1 -o apps/rho/bench/jobs
```

## Notes

- rho's own sandbox cannot start inside Harbor's unprivileged Docker containers,
  and it would block task network access and writes outside the workspace. The
  adapter passes `--no-sandbox` because the task container already isolates the run.
  Never use `--no-sandbox` outside an isolated container. It also takes away
  `exec_command`'s way to ask to leave the sandbox, since there is none. It covers
  rho's own commands only: `[hooks]` and `[mcp.*]` entries keep their `sandbox`
  setting, and the bench config has none.
- `--auto` lets rho run non-guarded calls without asking. The adapter approves
  guard suspensions in a loop. Each task is capped at 200 model calls by rho.
- `openrouter.ai` is added to `extra_allowed_hosts` for tasks that restrict the
  agent network.
- Model usage comes from rho's session records under `/logs/agent/rho-sessions`.
  If a run was killed before those were copied, the adapter falls back to the JSON
  events in `/logs/agent/rho-events.jsonl`.
