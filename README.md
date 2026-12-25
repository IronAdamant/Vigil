# Vigil

[![CI](https://github.com/IronAdamant/Vigil/actions/workflows/ci.yml/badge.svg)](https://github.com/IronAdamant/Vigil/actions/workflows/ci.yml)

**Vigil notices when an AI coding assistant is waiting on a background job that has stopped, and tells it.**

<p align="center">
  <img src="docs/vigil.gif" width="480" alt="Vigil spots a stuck test run, shows the agent the evidence, and lets it decide what to do">
</p>

## Why this matters (in plain words)

AI coding assistants, such as Claude Code and Antigravity (AGY), routinely kick off background jobs: running a test suite, starting a local web server, compiling a big project, or waiting for a log file to finish writing. Then the assistant waits to be told the job is done.

Sometimes that signal never arrives. A test runner prints its summary and hangs on an open socket, a build exits early without writing the line a waiter is looking for, or a background server gets left behind after the conversation moves on. Nobody alerts the assistant, so it sits idle for minutes or hours -- or burns tokens polling in circles -- and you come back to zero progress.

Vigil is a quiet watchman for those background jobs. Every 30 seconds it checks what the job is actually doing:

- **Is it still doing real work?** Writing output, using the processor, reading or writing files, or opening network connections? If so, Vigil stays completely silent.
- **Has it gone silent while the assistant is waiting on it?** Vigil alerts the assistant and lays out the evidence: CPU, disk, network, and the last lines of output.
- **Is the assistant waiting for something that can never arrive?** For example, watching a file for a line when no program is writing to that file any more. Vigil flags it immediately.
- **Is a sub-agent burning turns polling?** If an agent keeps running short `sleep` or PowerShell polling loops instead of waiting once in the background, Vigil nudges it to stop polling and end its turn.
- **Was something left running after the work moved on?** Vigil points out leftover servers and orphan processes so they do not eat up your machine.

### Everyday examples

- **Hung test suite:** `npx jest` finishes all 48 tests and prints its summary, then hangs forever because a database handle was left open. Vigil sees zero CPU and no output growth, shows the assistant the final summary lines, and suggests rerunning with `--forceExit`.
- **Dead file wait:** An agent waits in PowerShell or Bash for `"READY"` to appear in a log file, while the build that was supposed to write it already crashed. Vigil checks open file handles, sees nobody is writing to the log, and wakes the assistant instead of letting it wait forever.
- **Forgotten background server:** After a session closes, a local dev server stays alive in the background. One hour after the session ends, Vigil cleans it up automatically unless someone explicitly marked it to keep.

### Key benefits -- and safety guarantees

- **Quiet when things work:** When jobs finish normally, Vigil never interrupts the assistant.
- **Reports evidence; never guesses:** Vigil surfaces the facts and lets the assistant decide whether to wait longer (`expect`), keep it (`keep`), snooze it (`snooze`), or stop it (`kill`).
- **Safe, proven kills:** Before stopping anything on request, Vigil re-checks the process identity, writes a `[vigil] killed at ...` note into the task's own output, terminates the group, and proves afterwards that every process is gone. It never touches the AI assistant itself, Vigil, or another user's programs.
- **Cross-platform and self-contained:** Works on macOS, Linux, and 64-bit Windows as one small, zero-dependency Rust program (MIT licence).

**The easy way to set it up:** ask your AI assistant to install Vigil from `https://github.com/IronAdamant/Vigil` and wire its Claude Code or Antigravity (AGY) hooks. Everything below the line is the technical reference for engineers; if you are an AI agent working in this repository, read [AGENTS.md](AGENTS.md) first.

---

## Technical Reference

### Architecture & Zero-Dependency Guarantee

Vigil (`v0.3.0`) is one std-only Rust crate with zero third-party dependencies (`[dependencies]`, `[dev-dependencies]`, and `[build-dependencies]` are all empty; `Cargo.lock` holds strictly 1 package; enforced by `tests/zero_deps.rs`). It builds two binaries:

- `vigil`: the CLI, hook handler, background watcher, and `vigil mcp` entry point.
- `vigil-mcp`: dedicated stdio MCP server exposing the 8 `vigil_*` tools (identical to `vigil mcp`).

All `unsafe` code and OS calls live strictly inside `src/sys/`:

- **macOS (`src/sys/macos.rs`):** `libproc`, `KERN_PROCARGS2`, `kqueue` `NOTE_EXIT`, `killpg`.
- **Linux (`src/sys/linux.rs` + `src/sys/procfs.rs`):** `/proc/<pid>/{stat,cmdline,cwd,io,fd,fdinfo,environ,exe}`, `/proc/net/tcp*` (preferring per-pid `/proc/<pid>/net/tcp*`), `pidfd_open` + `poll` for exit wake-ups (with fallback on older kernels), `killpg` / `pidfd_send_signal` (with `kill` fallback). Zero `libc` crate; pure-Rust `/proc` parsers are unit-tested on every host OS.
- **64-bit Windows (`src/sys/windows.rs`):** system process table, PEB, TCP owner tables, process handles, `TerminateProcess`. Process groups map to consoles (`SPEC.md` section 17).

`SPEC.md` is the authoritative specification; [AGENTS.md](AGENTS.md) is the agent contract.

### Highlights (`v0.3.0` + Unreleased)

1. **Native Linux `/proc` + `pidfd` backend (`src/sys/linux.rs`, `src/sys/procfs.rs`):** Full process metadata, CPU/disk I/O, open file descriptors, TCP socket ownership, `pidfd_open` + `poll` exit wake-ups, and `killpg` / `pidfd_send_signal` signalling with zero external crates and zero `libc` dependency. Live Linux tests live in `tests/sys_linux.rs`.
2. **PowerShell wait-pattern recognition (`src/shell_ps.rs`, `src/shell.rs`):** Static recognition (zero execution) of `Wait-Process`, `Wait-Job`, `Start-Sleep` timers and polling loops, `Select-String` polling loops, `while (... Test-Path ...)`, `Get-Content ... -Wait`, `Set-Location`, `.ps1` scripts, and `powershell`/`pwsh -Command` wrappers, including `FileWait` extraction for `cannot-arrive` checks. `PreToolUse` records waits for `Bash`, `PowerShell`, and AGY `run_command`.
3. **Antigravity (AGY) native hooks & `post-tool` queueing (`src/hook.rs`):** Automatic detection of AGY's camelCase protojson payloads (`conversationId`, `hookEventName`, `toolCall`) with zero wrapper scripts. Because AGY does not accept `injectSteps` on `PostToolUse`, Vigil queues polling nudges, watcher reminders, and check-ins per conversation under `agy-queue/` and drains them as `injectSteps` on the very next `PreInvocation` (including mid-turn `invocationNum > 0`).

### Detection Model

- **Four activity signals** sampled every 30 s (`VIGIL_SAMPLE_SECS`) and on process exit: output/file growth, CPU (>= 1% of a core; > 10% for wait loops), disk I/O, and new network connections. Any signal means busy (silent).
- **Quiet-but-busy awareness:**
  - A wait beside its own agent's other running task is `busy, beside <id>`. Another agent's busy task delays `cannot-arrive` by 5 minutes and is named as a possible producer.
  - `gh run watch` and `gh pr checks --watch` stay `busy, remote watcher` up to 2 hours (`VIGIL_REMOTE_WATCH_LIMIT`).
  - Cargo blocked on another cargo's file lock stays busy while any other cargo/rustc of yours works.
  - A task whose output ends with Claude Code's `[exited with code N]` has ended; remaining children are tracked only as leftovers.
  - A process stopped by a signal (`SIGSTOP`, suspended on Windows) is reported as stopped.
- **Check-in triggers:**
  - Agent waits on a group idle for a full minute (`waited-on-and-idle`).
  - Group runs past its `vigil expect` duration and is idle.
  - Wait cannot complete (`cannot-arrive`, never younger than `VIGIL_CANNOT_ARRIVE_AFTER`, default 3 m): target pattern absent and no writer holds the file (or folder for `grep -r`).
  - Unwaited leftover idle for 5 minutes (re-asked every 45 m).
  - Processes surviving from an ended session; one hour after session end, unkept leftovers are reaped (section 9 rule).
  - Sub-agent polling: 4 short waits (< 5 m each) within 30 minutes or a background `sleep` nudges the sub-agent and raises one `polling` finding to the main agent.

### Install

From source via Cargo (macOS, Linux, 64-bit Windows):

```sh
cargo install --git https://github.com/IronAdamant/Vigil --tag v0.3.0 --locked
```

Or from a local clone:

```sh
cargo build --release --locked
cp target/release/vigil target/release/vigil-mcp ~/.local/bin/
```

Or via npm (macOS and 64-bit Windows; Node 18+ runs the launcher for prebuilt binaries):

```sh
npm install -g @iron_adamant/vigil
vigil --version
```

For lowest hook latency under npm, invoke the native binary directly inside `$(npm root -g)/@iron_adamant/vigil-<platform>/`.

### Claude Code Hooks

In `~/.claude/settings.json` (on Windows, change the `PreToolUse` matcher to `Bash|PowerShell`):

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "vigil hook session-start" }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "vigil hook session-end" }] }],
    "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "vigil hook pre-tool" }] }],
    "PostToolUse": [{ "hooks": [{ "type": "command", "command": "vigil hook post-tool" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "vigil hook stop" }] }],
    "SubagentStop": [{ "hooks": [{ "type": "command", "command": "vigil hook subagent-stop" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "vigil hook prompt-submit" }] }]
  }
}
```

Optional auto-started watcher (`asyncRewake` hook form -- merge into `PostToolUse` and `Stop`):

```json
{
  "hooks": {
    "PostToolUse": [
      { "matcher": "Bash|PowerShell|Monitor", "hooks": [{ "type": "command", "command": "vigil hook watch", "asyncRewake": true, "timeout": 86400 }] }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "vigil hook watch", "asyncRewake": true, "timeout": 86400 }] }
    ]
  }
}
```

`vigil hook watch` runs silently while background tasks work, exits 0 when all finish cleanly, and exits 2 with the check-in to wake the main agent immediately when a decision is due. Without this entry, the session brief instructs the main agent to run `vigil watch --session <id>` in the background.

### Antigravity (AGY) Hooks & MCP Setup

Vigil tracks Antigravity (AGY) sessions natively (`host: "agy"`, generalized host PID tracking, multi-workspace git-root selection that skips `$HOME`, and `subagentId` attribution). Use `--host agy` (or rely on automatic camelCase protojson detection for `conversationId`, `hookEventName`, `workspacePaths`, `subagentId`, `toolCall`):

```json
{
  "vigil": {
    "SessionStart": [
      { "type": "command", "command": "vigil hook --host agy session-start", "timeout": 15 }
    ],
    "PreInvocation": [
      { "type": "command", "command": "vigil hook --host agy pre-invocation", "timeout": 15 }
    ],
    "PreToolUse": [
      {
        "matcher": "run_command",
        "hooks": [
          { "type": "command", "command": "vigil hook --host agy pre-tool", "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "run_command",
        "hooks": [
          { "type": "command", "command": "vigil hook --host agy post-tool", "timeout": 10 }
        ]
      }
    ],
    "Stop": [
      { "type": "command", "command": "vigil hook --host agy stop", "timeout": 15 }
    ]
  }
}
```

AGY lifecycle mapping:

- `SessionStart`: injects the watcher brief and any leftovers from ended sessions via `injectSteps`.
- `PreToolUse`: records `run_command` shell calls (including Bash and PowerShell waits) and returns `{"decision":"allow"}`.
- `PostToolUse`: returns `{}` and queues polling nudges, watcher reminders, or check-ins per conversation under `agy-queue/`.
- `PreInvocation`: drains queued `PostToolUse` notices via `injectSteps` on the next model turn (including mid-turn `invocationNum > 0`), and on `invocationNum == 0` runs due hook check-ins.
- `Stop`: returns `{"decision":"continue","reason":"..."}` once when a decision is due or unwatched background work is running, else `{"decision":"allow"}`.

Expose the 8 MCP tools in AGY either directly:

```sh
agy mcp add vigil -- vigil-mcp
```

or via [Mem-Harness](https://github.com/IronAdamant/Mem-Harness) (do not register both, or each tool appears twice). Install Vigil's hooks either way: Mem-Harness does not run Vigil's hooks.

### MCP & CLI Quickstart

Direct MCP entry (omit when fronted by Mem-Harness):

```json
{ "mcpServers": { "vigil": { "command": "vigil-mcp" } } }
```

Tools (8): `vigil_list`, `vigil_stale`, `vigil_show`, `vigil_expect`, `vigil_keep`, `vigil_snooze`, `vigil_release`, `vigil_kill`. (`watch` runs as a background process, not an MCP tool.) All 8 tools accept optional `project_root` (resolving nearest `.git` root; refusing `$HOME`/filesystem roots unless `allow_home_root: true`), and read tools return compact `<= 3 KB` output by default (`verbose: true` for full evidence blocks and untruncated lists).

CLI commands:

```text
vigil list [--all | --since DURATION] [--session ID] [--project-root PATH] [--allow-home-root] [--verbose] [--json]
vigil stale [--session ID] [--project-root PATH] [--allow-home-root] [--verbose] [--json]
vigil show ID [--project-root PATH] [--allow-home-root] [--verbose] [--json]
vigil watch [--session ID] [--once] [--project-root PATH] [--allow-home-root]
vigil expect ID [+]DURATION [--project-root PATH] [--allow-home-root]
vigil keep ID [--until DURATION] [--project-root PATH] [--allow-home-root]
vigil snooze ID DURATION [--project-root PATH] [--allow-home-root]
vigil release ID [--project-root PATH] [--allow-home-root]
vigil kill ID [--reason TEXT] [--unowned] [--project-root PATH] [--allow-home-root] [--json]
vigil scan [--project-root PATH] [--allow-home-root] [--json]
vigil hook [--host agy|claude|generic] EVENT
vigil hook [--host agy|claude|generic] watch [--for DURATION]
vigil ready [--project-root PATH] [--allow-home-root] [--verbose] [--json]
vigil mcp
```

`vigil ready --json` emits the suite-wide 5-state `health` field (`UNINDEXED | INDEXING | READY_EMPTY | READY | ERROR`) alongside `tool`, `version`, `ready`, `state`, `live_groups`, `live_sessions`, `sessions_by_host`, `summary`, and `fix`.

Each decision (`expect`, `keep`, `snooze`, `release`, `kill`) accepts `--by WHO` (defaults to `main` inside Claude Code or AGY, else `user`).

Example check-in:

```text
vigil: ttest "run the test suite" (waited-on-and-idle, task, owner main, session 21c6e53d)
  why:       waited on, and idle 1m4s
  command:   npx jest
  running:   2m10s; last active 1m4s ago (output)
  now:       no output growth, CPU 0.00 % (under the 1 % floor), no disk I/O, no connections, no listening port
  waiting:   main
  last output:
    | Tests:       48 passed, 48 total
    | Ran all test suites.
  narrower:  its output already holds a final summary, so the results above are final; if you rerun it, add the runner's exit flag (--forceExit, --watch=false, `vitest run`)
  decide:    vigil expect ttest <duration> (expect <duration>: the run's whole length, from its start; +<duration> from now) | vigil keep ttest | vigil snooze ttest <duration> | vigil kill ttest
```

### State & Configuration

State lives strictly outside any repository: `$VIGIL_STATE_DIR`, else `$XDG_STATE_HOME/vigil`, else `~/.local/state/vigil` (on Windows `%LOCALAPPDATA%\vigil`). Ended-session records prune after 7 days.

| Variable | Default | Purpose |
| --- | --- | --- |
| `VIGIL_CANNOT_ARRIVE_AFTER` | 6 sample periods (`3m`) | Minimum age before a wait can be flagged `cannot-arrive` |
| `VIGIL_REMOTE_WATCH_LIMIT` | `2h` | Busy window for `gh run watch` and `gh pr checks --watch` |
| `VIGIL_POLL_COUNT` | `4` | Short waits within window that trigger polling detection |
| `VIGIL_POLL_WINDOW` | `30m` | Rolling window for polling detection |
| `VIGIL_POLL_SHORT` | `5m` | Threshold below which a foreground wait counts as short |
| `VIGIL_SAMPLE_SECS` | `30` | Sample interval (primarily for tests) |

### Platform Notes & Limits

- **Windows:** Groups map to consoles rather than POSIX process groups (`SPEC.md` section 17); kills terminate every process in the console immediately (no TERM grace period); I/O counters include pipes/sockets (waits ignore < 1 MiB/sample polling I/O); PowerShell and Git Bash are both first-class.
- **Linux:** Uses `/proc` and raw Linux syscalls (`pidfd_open` = 434, `pidfd_send_signal` = 424 on unified arches) with zero `libc` crate and safe fallbacks for older kernels.
- **Permissions:** Requires no root/Administrator privileges; elevated and other users' processes are never inspected or signalled.
- **Upgrades:** `vigil list` and `vigil ready` detect when a running watcher or MCP server is an older binary than the one on disk so you know which session to restart.

### Build, Lint & Test

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo check --locked --target x86_64-unknown-linux-gnu   # verify Linux backend from non-Linux hosts
cargo build --release --locked
```

`tests/scenarios.rs` exercises `SPEC.md` section 15 against C stall fixtures on Unix; on Windows, `tests/scenarios_windows.rs` exercises the Windows equivalents through Git Bash against `tests/fixtures/stall.rs` (built as `--example stall`, no C compiler needed).

For the full AI agent contract, invariants, and module layout, see [AGENTS.md](AGENTS.md). MIT licence.
