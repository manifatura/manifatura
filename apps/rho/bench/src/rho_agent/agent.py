"""Run rho inside a Harbor task container as an installed agent.

rho runs headless with `--no-sandbox`, because the task container is the isolation
boundary. Guards suspend headless turns with exit code 2; this adapter approves
them and resumes, since the container is disposable.
"""

from __future__ import annotations

import json
import re
import shlex
from dataclasses import dataclass
from pathlib import Path
from typing import Annotated, Any, Literal, override

from pydantic import Field

from harbor.agents.agent_auth_resolution import (
    ModelConnectionSpec,
    ProviderAccess,
    require_model_api_key,
)
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import (
    BaseInstalledAgent,
    NonZeroAgentExitCodeError,
    with_prompt_template,
)
from harbor.agents.options import Cli, InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext, ModelUsage
from harbor.models.model_api_format import ModelApiFormat

_CONTAINER_BINARY = "/installed-agent/rho"
_CONTAINER_STATE = "/tmp/rho-bench"
_EXIT_SUSPENDED = 2
_MAX_GUARD_APPROVALS = 50
_PICODOLLARS_PER_USD = 1_000_000_000_000

_ARCHES = {
    "aarch64": "aarch64",
    "arm64": "aarch64",
    "x86_64": "x86_64",
    "amd64": "x86_64",
}


class RhoOptions(InstalledAgentOptions):
    """rho options accepted through Harbor `--ak` and `--effort`."""

    reasoning_effort: Annotated[
        Literal["off", "low", "medium", "high", "xhigh", "max"] | None,
        Cli("--effort"),
    ] = Field(default=None, description="Reasoning effort passed to rho.")
    binary_dir: Path | None = Field(
        default=None,
        description=(
            "Host directory with rho-linux-<arch> binaries. Defaults to apps/rho/bench/bin."
        ),
    )


@dataclass
class _UsageTotals:
    """Aggregated token and cost totals for one model."""

    input: int = 0
    output: int = 0
    cache_read: int = 0
    cache_write: int = 0
    cost_picodollars: int = 0
    cost_reported: bool = False

    def add(self, usage: dict[str, Any]) -> None:
        self.input += int(usage.get("input") or 0)
        self.output += int(usage.get("output") or 0)
        self.cache_read += int(usage.get("cache_read") or 0)
        self.cache_write += int(usage.get("cache_write") or 0)
        cost = usage.get("cost")
        if isinstance(cost, int):
            self.cost_picodollars += cost
            self.cost_reported = True


class RhoAgent(BaseInstalledAgent):
    """Harbor installed agent that runs the rho CLI in the task container."""

    capabilities = AgentCapabilities(reasoning_effort=True)
    options_model = RhoOptions

    MODEL_CONNECTION = ModelConnectionSpec(
        default_provider="openrouter",
        agent_provider_access=ProviderAccess(
            api_key_candidate_names=["OPENROUTER_API_KEY"],
        ),
        api_key_destination_names={"default": "OPENROUTER_API_KEY"},
        supported_api_formats=[ModelApiFormat.OPENAI_CHAT_COMPLETIONS],
        default_api_format_by_provider={
            "default": ModelApiFormat.OPENAI_CHAT_COMPLETIONS,
        },
    )

    @staticmethod
    @override
    def name() -> str:
        return "rho"

    @classmethod
    @override
    def check_model_credentials(cls, connection, *, kwargs, env, explicit_env=None):
        require_model_api_key(connection, cls.name())

    @override
    def get_version_command(self) -> str | None:
        return f"{_CONTAINER_BINARY} --version"

    @override
    def parse_version(self, stdout: str) -> str:
        match = re.search(r"\d+\.\d+\.\d+", stdout)
        return match.group(0) if match else stdout.strip()

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        # rho is a static binary uploaded in configure(), which runs even when
        # Harbor is told to skip install.
        return

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        certs = await environment.exec(
            command=(
                "test -s /etc/ssl/certs/ca-certificates.crt "
                "|| test -s /etc/pki/tls/certs/ca-bundle.crt"
            ),
            user="root",
        )
        if certs.return_code != 0:
            await self.ensure_system_dependencies(environment, ("ca_certificates",))
            certs = await environment.exec(
                command=(
                    "test -s /etc/ssl/certs/ca-certificates.crt "
                    "|| test -s /etc/pki/tls/certs/ca-bundle.crt"
                ),
                user="root",
            )
            if certs.return_code != 0:
                raise RuntimeError(
                    "rho needs system CA certificates, and none are installed in the container"
                )

        result = await environment.exec(command="uname -m", user="root")
        if result.return_code != 0:
            raise RuntimeError(
                f"could not read container architecture: {result.stderr or result.stdout}"
            )
        machine = (result.stdout or "").strip()
        arch = _ARCHES.get(machine)
        if arch is None:
            raise RuntimeError(f"unsupported container architecture: {machine!r}")

        binary = self._binary_dir() / f"rho-linux-{arch}"
        if not binary.is_file():
            raise RuntimeError(
                f"rho binary not found at {binary}; "
                "run apps/rho/bench/build-rho-linux.sh first"
            )
        await environment.upload_file(binary, _CONTAINER_BINARY)
        await self.exec_as_root(
            environment,
            command=f"chmod 755 {shlex.quote(_CONTAINER_BINARY)}",
        )

    @override
    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        env = self._rho_env()
        logs_dir = self.environment_logs_dir.as_posix()
        events_path = f"{logs_dir}/rho-events.jsonl"
        stderr_path = f"{logs_dir}/rho-stderr.log"
        control_path = f"{logs_dir}/rho-control.log"
        instruction_path = f"{logs_dir}/instruction.md"

        await environment.exec(
            command=f"mkdir -p {shlex.quote(logs_dir)} && chmod 777 {shlex.quote(logs_dir)}",
            user="root",
        )
        local_instruction = self.logs_dir / "instruction.md"
        local_instruction.parent.mkdir(parents=True, exist_ok=True)
        local_instruction.write_text(instruction, encoding="utf-8", newline="")
        await environment.upload_file(local_instruction, instruction_path)
        await environment.exec(
            command=(
                f"rm -f {shlex.quote(events_path)} {shlex.quote(stderr_path)} "
                f"{shlex.quote(control_path)}"
            ),
            user="root",
        )

        try:
            result = await environment.exec(
                command=(
                    f"{self._mkdir_state()} && "
                    f"{self._rho_command()} < {shlex.quote(instruction_path)} "
                    f">> {shlex.quote(events_path)} 2>> {shlex.quote(stderr_path)}"
                ),
                env=env,
            )
            result = await self._approve_guards(
                environment,
                result,
                env=env,
                events_path=events_path,
                stderr_path=stderr_path,
                control_path=control_path,
            )
            if result.return_code != 0:
                stderr = await self._tail(environment, stderr_path)
                events = await self._tail(environment, events_path, lines=10)
                raise NonZeroAgentExitCodeError(
                    f"rho exited with code {result.return_code}.\n"
                    f"stderr:\n{stderr}\nevents tail:\n{events}"
                )
        finally:
            await self._copy_sessions(environment, logs_dir)

    async def _approve_guards(
        self,
        environment: BaseEnvironment,
        result: Any,
        *,
        env: dict[str, str],
        events_path: str,
        stderr_path: str,
        control_path: str,
    ) -> Any:
        approvals = 0
        while result.return_code == _EXIT_SUSPENDED:
            if approvals >= _MAX_GUARD_APPROVALS:
                raise RuntimeError(
                    f"rho suspended more than {_MAX_GUARD_APPROVALS} times for guard approval"
                )
            outcome = await self._last_outcome(environment, events_path)
            if outcome is None or outcome.get("status") != "suspended":
                stderr = await self._tail(environment, stderr_path)
                raise NonZeroAgentExitCodeError(
                    "rho exited with code 2 without a suspended outcome.\n"
                    f"stderr:\n{stderr}"
                )
            token = (outcome.get("data") or {}).get("token")
            session = outcome.get("session")
            if not isinstance(token, str) or not isinstance(session, str):
                raise NonZeroAgentExitCodeError(
                    f"rho suspended without a token or session: {outcome}"
                )
            approvals += 1
            approve_result = await environment.exec(
                command=(
                    f"{self._mkdir_state()} && "
                    f"{shlex.join([_CONTAINER_BINARY, 'approve', token])} "
                    f">> {shlex.quote(control_path)} 2>&1"
                ),
                env=env,
            )
            if approve_result.return_code != 0:
                control = await self._tail(environment, control_path)
                raise NonZeroAgentExitCodeError(
                    f"rho approve failed with code {approve_result.return_code}:\n{control}"
                )
            result = await environment.exec(
                command=(
                    f"{self._mkdir_state()} && "
                    f"{self._rho_command(resume_session=session)} "
                    f">> {shlex.quote(events_path)} 2>> {shlex.quote(stderr_path)}"
                ),
                env=env,
            )
        return result

    def _binary_dir(self) -> Path:
        if isinstance(self.options, RhoOptions) and self.options.binary_dir is not None:
            return self.options.binary_dir.expanduser()
        return Path(__file__).resolve().parents[2] / "bin"

    def _rho_model_slug(self) -> str:
        if not self.model_name:
            raise ValueError("RhoAgent requires --model")
        if self.skip_model_parsing:
            return self.model_name
        connection = self.model_connection
        if connection.provider and connection.model_id:
            return f"{connection.provider}/{connection.model_id}"
        return self.model_name

    def _rho_env(self) -> dict[str, str]:
        env = dict(self.model_connection.env)
        if not env.get("OPENROUTER_API_KEY"):
            raise RuntimeError(
                "no OPENROUTER_API_KEY selected; set it in the environment or pass "
                "--agent-env OPENROUTER_API_KEY=..."
            )
        env.update(
            {
                "XDG_CONFIG_HOME": f"{_CONTAINER_STATE}/config",
                "XDG_DATA_HOME": f"{_CONTAINER_STATE}/data",
                "XDG_CACHE_HOME": f"{_CONTAINER_STATE}/cache",
            }
        )
        return env

    @staticmethod
    def _mkdir_state() -> str:
        return (
            f"mkdir -p {shlex.quote(_CONTAINER_STATE + '/config')} "
            f"{shlex.quote(_CONTAINER_STATE + '/data')} "
            f"{shlex.quote(_CONTAINER_STATE + '/cache')}"
        )

    def _rho_command(self, *, resume_session: str | None = None) -> str:
        args = [_CONTAINER_BINARY]
        if resume_session is None:
            args.extend(["-p", "-"])
        else:
            args.extend(["--resume", resume_session, "-p", ""])
        args.extend(["--model", self._rho_model_slug(), "--auto", "--no-sandbox", "--json"])
        effort = (
            self.options.reasoning_effort
            if isinstance(self.options, RhoOptions)
            else None
        )
        if effort:
            args.extend(["--effort", effort])
        return shlex.join(args)

    async def _last_outcome(
        self, environment: BaseEnvironment, events_path: str
    ) -> dict[str, Any] | None:
        pattern = shlex.quote('"type":"outcome"')
        result = await environment.exec(
            command=f"grep -F {pattern} {shlex.quote(events_path)} | tail -n 1"
        )
        line = (result.stdout or "").strip()
        if not line:
            return None
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            return None
        return value if isinstance(value, dict) else None

    async def _tail(
        self, environment: BaseEnvironment, path: str, *, lines: int = 60
    ) -> str:
        result = await environment.exec(
            command=f"tail -n {lines} {shlex.quote(path)} 2>/dev/null || true"
        )
        return (result.stdout or "").strip()

    async def _copy_sessions(
        self, environment: BaseEnvironment, logs_dir: str
    ) -> None:
        source = f"{_CONTAINER_STATE}/data/rho/sessions"
        target = f"{logs_dir}/rho-sessions"
        exists = await environment.exec(
            command=f"test -d {shlex.quote(source)}", user="root"
        )
        if exists.return_code != 0:
            return
        await environment.exec(
            command=(
                f"rm -rf {shlex.quote(target)} && "
                f"mkdir -p {shlex.quote(target)} && "
                f"cp -R {shlex.quote(source)}/. {shlex.quote(target)}/ && "
                f"chmod -R a+rX {shlex.quote(target)}"
            ),
            user="root",
        )

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        totals = self._usage_from_sessions()
        if not totals:
            totals = self._usage_from_events()
        if not totals:
            return

        input_tokens = 0
        cache_tokens = 0
        output_tokens = 0
        cost_picodollars = 0
        cost_reported = False
        model_usage: dict[str, ModelUsage] = {}
        for model, total in sorted(totals.items()):
            model_input = total.input + total.cache_read + total.cache_write
            input_tokens += model_input
            cache_tokens += total.cache_read
            output_tokens += total.output
            cost_usd = (
                total.cost_picodollars / _PICODOLLARS_PER_USD
                if total.cost_reported
                else None
            )
            if total.cost_reported:
                cost_picodollars += total.cost_picodollars
                cost_reported = True
            model_usage[model] = ModelUsage(
                n_input_tokens=model_input,
                n_cache_tokens=total.cache_read,
                n_output_tokens=total.output,
                cost_usd=cost_usd,
            )

        context.n_input_tokens = input_tokens
        context.n_cache_tokens = cache_tokens
        context.n_output_tokens = output_tokens
        context.cost_usd = (
            cost_picodollars / _PICODOLLARS_PER_USD if cost_reported else None
        )
        context.model_usage = model_usage

    def _usage_from_sessions(self) -> dict[str, _UsageTotals]:
        sessions_dir = self.logs_dir / "rho-sessions"
        if not sessions_dir.is_dir():
            return {}
        totals: dict[str, _UsageTotals] = {}
        for path in sorted(sessions_dir.rglob("*.jsonl")):
            for entry in self._read_jsonl(path):
                if entry.get("type") != "model_call":
                    continue
                usage = entry.get("usage")
                if not isinstance(usage, dict):
                    continue
                model = str(entry.get("model") or self.model_name or "rho")
                totals.setdefault(model, _UsageTotals()).add(usage)
        return totals

    def _usage_from_events(self) -> dict[str, _UsageTotals]:
        totals: dict[str, _UsageTotals] = {}
        pending: dict[str, _UsageTotals] = {}
        default_model = self.model_name or "rho"
        for event in self._read_jsonl(self.logs_dir / "rho-events.jsonl"):
            kind = event.get("type")
            if kind == "turn.completed":
                usage = event.get("usage")
                if isinstance(usage, dict):
                    totals.setdefault(default_model, _UsageTotals()).add(usage)
                pending = {}
            elif kind == "message.appended":
                call = event.get("call")
                if isinstance(call, dict) and isinstance(call.get("usage"), dict):
                    model = str(call.get("model") or default_model)
                    pending.setdefault(model, _UsageTotals()).add(call["usage"])
        for model, total in pending.items():
            totals.setdefault(model, _UsageTotals())
            target = totals[model]
            target.input += total.input
            target.output += total.output
            target.cache_read += total.cache_read
            target.cache_write += total.cache_write
            target.cost_picodollars += total.cost_picodollars
            target.cost_reported = target.cost_reported or total.cost_reported
        return totals

    @staticmethod
    def _read_jsonl(path: Path) -> list[dict[str, Any]]:
        try:
            lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            return []
        entries: list[dict[str, Any]] = []
        for line in lines:
            line = line.strip()
            if not line:
                continue
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(value, dict):
                entries.append(value)
        return entries
