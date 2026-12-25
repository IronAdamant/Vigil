# Vigil -- Agent Contract (`AGENTS.md`)

Vigil (`v0.3.0`) is the single-owner **background process and wait monitor** in the IronAdamant suite. It watches the process groups coding agents start, measures whether they are doing real work, detects dead waits and sub-agent polling loops, reports evidence to the main agent, and executes announced, proven kills on request.

One std-only Rust crate: the `vigil` CLI and the `vigil-mcp` stdio server (`vigil mcp` is the same program). `SPEC.md` is the authority; changes to it go in its section 17 with the date and reason. In the suite, [Mem-Harness](https://github.com/IronAdamant/Mem-Harness) fronts `vigil-mcp` as one of its 11 backends (exposing the 8 `vigil_*` tools), while Vigil's own hooks (`vigil hook <event>`) stay installed separately because Mem-Harness does not run Vigil's hooks.

## Architecture Map

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/bin/vigil_mcp.rs`, `src/lib.rs` | CLI and `vigil-mcp` entry points |
| `src/sys/mod.rs` | Platform OS trait boundary (`ProcInfo`, `Usage`, `Fd`, `Program`) |
| `src/sys/macos.rs` | macOS backend: `libproc`, `KERN_PROCARGS2`, `kqueue` `NOTE_EXIT`, `killpg` |
| `src/sys/linux.rs` | Linux backend: `/proc` reads, `/proc/net/tcp*`, `pidfd_open` + `poll`, `killpg` + `pidfd_send_signal` (zero `libc` crate) |
| `src/sys/procfs.rs` | Pure-Rust `/proc` parsers (`stat`, `io`, `fd`, `tcp`, `cmdline`, `environ`), unit-tested on all host OSes |
| `src/sys/windows.rs` | 64-bit Windows backend: system process table, PEB, TCP owner tables, process handles, `TerminateProcess`; console = group |
| `src/sys/unsupported.rs` | Stub backend for other OSes |
| `src/paths.rs`, `src/root.rs` | Cross-platform path comparison/joining and dynamic `.git` root discovery with `$HOME`/filesystem-root/NTFS-ADS refusal |
| `src/procs.rs` | Process-table snapshot, Claude/AGY host process identification, and task output path resolution |
| `src/model.rs`, `src/model_session.rs`, `src/store.rs` | Group, decision, activity, waiter, and generalized host session records; safe elapsed-time arithmetic; state dir storage outside any repo |
| `src/activity.rs` | Four activity signals (output/file growth, CPU, disk I/O, new connections) and idle clock |
| `src/shell.rs`, `src/shell_ps.rs`, `src/shell_ps_wait.rs` | Static Bash and PowerShell command parsers: waits, detaching, `FileWait`, timers, polling loops, Claude/AGY wrappers |
| `src/detect.rs`, `src/detect_cannot.rs`, `src/detect_session.rs`, `src/evidence.rs`, `src/poll.rs` | Due check-in rules, cannot-arrive checks, session/waiter liveness, evidence block formatting, narrower rerun hints, polling detection and nudges |
| `src/kill.rs` | Identity re-check (pid, start time, argv hash), output announcement, TERM/KILL, proof of exit |
| `src/hook.rs`, `src/hook_agy.rs`, `src/hook_detach.rs`, `src/hook_subagent.rs`, `src/hook_tool.rs` | Claude Code and Antigravity (`--host agy|claude|generic`) hooks, `vigil hook watch`, detached-child tracking, AGY `agy-queue/` queueing & `PreInvocation` drain |
| `src/watch.rs`, `src/scan.rs` | `vigil watch`, section 9 session-end cleanup, pruning, hookless `vigil scan` |
| `src/ops.rs`, `src/ops_stale.rs`, `src/ops_decide.rs`, `src/compact.rs`, `src/cli.rs`, `src/tools.rs`, `src/mcp.rs`, `src/json.rs`, `src/ready.rs` | Shared CLI/MCP operations, compact-by-default output shaping (`<= 3 KB`), strict arg parsing, 8 MCP tool definitions, stdio server, 5-state `vigil ready` |
| `tests/` | `zero_deps.rs`, `npm_versions.rs`, `mcp.rs`, `polling.rs`, `round6.rs`, `phase1d_session.rs`, `standalone_conventions.rs`, `standalone_qa_regressions.rs`, `standalone_common/mod.rs`, `sys_linux.rs`, `sys_macos.rs`, `sys_windows.rs`, `scenarios.rs`, `scenarios_windows.rs`, `fixtures/stall.rs` |

## Hard Invariants

1. **Zero external crates:** `[dependencies]`, `[dev-dependencies]`, and `[build-dependencies]` stay empty, with no `[target.*]` dependencies; `Cargo.lock` holds strictly **1 package** (`vigil`). Enforced by `tests/zero_deps.rs`.
2. **Rust-only shipping code:** Do not add runtime scripts outside the existing npm launcher wrappers (`npm/`).
3. **Zero `libc` Linux backend & isolated `unsafe`:** All `unsafe` blocks and OS FFI/syscalls MUST live exclusively in `src/sys/`. On Linux, declare required C symbols (`getuid`, `kill`, `killpg`, `sysconf`, `syscall`, `poll`, `close`) and unified syscall numbers (`SYS_PIDFD_OPEN = 434`, `SYS_PIDFD_SEND_SIGNAL = 424`) directly in `src/sys/linux.rs` with safe fallbacks for older kernels.
4. **Report, do not decide:** Vigil measures, reports with evidence, and executes kills requested by the main agent. The sole automatic kill is the section 9 rule (1 hour after a session ends, kill its unkept leftovers because no one is left to ask).
5. **Never kill silently or unsafely:** Re-check identity (pid, start time, argv hash) immediately before every signal; write `[vigil] killed at ...` into the task's own output first; prove afterwards that the group is gone; log who requested it (`--by`). Never signal Claude Code, AGY, Vigil, another user's process, or an `unmarked` group without `--unowned`. A `keep` group is never touched automatically.
6. **Hooks are fast, local, and non-blocking on error:** Hooks do local file work only (no network, no CoordinationHub starts). On any unexpected problem, a hook prints `{}` and exits 0 so it never breaks the host session.
7. **State lives strictly outside repositories:** `$VIGIL_STATE_DIR`, else `$XDG_STATE_HOME/vigil`, else `~/.local/state/vigil` (`%LOCALAPPDATA%\vigil` on Windows). Never write Vigil state inside a git repo.
8. **Path normalisation:** Always compare and join paths through `src/paths.rs`, never hardcoding `/` in cross-platform tests (`C:\x` vs Git Bash `/c/x`).
9. **Strict arguments & surface:** Unknown CLI/MCP arguments are errors. New MCP tools must be registered in `tools::TOOLS` (currently 8 tools: `vigil_list`, `vigil_stale`, `vigil_show`, `vigil_expect`, `vigil_keep`, `vigil_snooze`, `vigil_release`, `vigil_kill`).
10. **Hygiene & docs style:** No `TODO` or `FIXME` markers in `src/`. Docs use Australian spelling and plain ASCII (no em-dashes). `tests/npm_versions.rs` keeps `npm/vigil*/package.json` versions aligned with `Cargo.toml`.

## Platform & Host Features (`v0.3.0` + Unreleased)

- **Linux `/proc` + `pidfd` backend (`src/sys/linux.rs`, `src/sys/procfs.rs`):**
  - Parses `/proc/<pid>/{stat,cmdline,cwd,io,fd,fdinfo,environ,exe}` and `/proc/<pid>/net/tcp*` (falling back to `/proc/net/tcp*`).
  - Handles process names (`comm`) containing spaces or parentheses by anchoring on first `(` and last `)`.
  - Exit wake-ups use `pidfd_open` + `poll` (`ENOSYS` fallback supported); kills use `killpg` and `pidfd_send_signal` (falling back to `kill`).
  - `vigil ready --json` reports ready on macOS, Linux, and 64-bit Windows.
- **PowerShell wait & file-wait parser (`src/shell_ps.rs`, `src/shell.rs`):**
  - Recognises `Wait-Process`, `Wait-Job`, `Start-Sleep` timers and loops, `Select-String` polling loops, `while (... Test-Path ...)`, `Get-Content ... -Wait`, `Set-Location`, `.ps1` script files, and `powershell`/`pwsh -Command` wrappers.
  - Extracts `FileWait` targets from `Select-String` and `Test-Path` loops for `cannot-arrive` detection.
  - `PreToolUse` handles `Bash`, `PowerShell`, and AGY `run_command`.
- **Antigravity (AGY) hook protocol (`src/hook.rs`):**
  - Auto-detects AGY camelCase protojson payloads (`conversationId`, `hookEventName`, `toolCall`) without flags or wrapper scripts.
  - Supports `SessionStart` (`injectSteps`), `PreToolUse` (`run_command` -> `{"decision":"allow"}`), `PostToolUse` (returns `{}`, queues nudges/check-ins per conversation under `<state>/agy-queue/`), `PreInvocation` (drains `agy-queue/` via `injectSteps` including mid-turn `invocationNum > 0`; runs due check-ins on `invocationNum == 0`), and `Stop` (`{"decision":"continue","reason":"..."}` once when due, else `{"decision":"allow"}`).
  - `agy-queue/` prunes alongside `polls/`.

## Build, Lint & Test Commands

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo check --locked --target x86_64-unknown-linux-gnu
cargo build --release --locked
```

Targeted suites:
- Unit tests + `/proc` parser tests + `polling`, `mcp`, `npm_versions`, `zero_deps`: `cargo test --locked --lib --test polling --test mcp --test npm_versions --test zero_deps`
- Windows OS layer tests: `cargo test --locked --test sys_windows`
- Windows Git Bash end-to-end scenarios (requires Git Bash `sh` and `--example stall`): `cargo test --locked --test scenarios_windows`
- Linux live OS layer tests (on Linux): `cargo test --locked --test sys_linux`

## Safety & Gotcha Notes

- On Windows, `tests/scenarios_windows.rs` spawns Git Bash subprocesses (`sh.exe`); in restricted environments without MSYS2/Git Bash, run all other tests (`--lib`, `mcp`, `npm_versions`, `polling`, `sys_windows`, `zero_deps`) and verify the Linux backend compiles with `cargo check --locked --target x86_64-unknown-linux-gnu`.
- Always check `vigil list` / `vigil ready` after upgrading binaries so stale long-lived watchers or MCP servers are restarted.
- Never register `vigil-mcp` directly in Claude Code or AGY while Mem-Harness already fronts `vigil`, or every `vigil_*` tool appears twice. Always keep Vigil's hooks installed alongside Mem-Harness's hooks.
