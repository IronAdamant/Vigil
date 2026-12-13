# Vigil

Watch the process groups agents start, measure whether they are doing
anything, and tell the main agent when one needs a decision. One std-only
Rust crate: the `vigil` CLI and the `vigil-mcp` stdio server (`vigil mcp` is
the same program). `SPEC.md` is the authority; changes to it go in its
section 17 with the date and the reason.

## Rules

- Vigil is a tool and monitor for the main agent. It measures, reports with
  evidence, and executes the kills it is asked for. It does not decide,
  except the one section 9 rule (an hour after a session ended, kill its
  leftovers unless kept), because no one is left to ask.
- Never kill silently: every kill is announced in the task's output first,
  proven afterwards, and logged with who asked. Never signal Claude Code,
  Vigil, another user's process, or an `unmarked` group without `--unowned`.
  A kept group is never touched by an automatic step.
- Check identity (pid, start time, argv hash) immediately before any signal.
- Hooks do local file work only: no network, no process start, no
  CoordinationHub start. A hook never fails Claude: on any problem it prints
  `{}` and exits 0.
- Build on Claude Code's own task notifications and the quiet-sub-agent
  heartbeat; do not replace them or route kills through hook timeouts.
- `[dependencies]`, `[dev-dependencies]` and `[build-dependencies]` stay
  empty; `tests/zero_deps.rs` checks it. Do not add a crate.
- Unsafe code and OS calls live only in `src/sys/`.
- State lives outside any repository (`$VIGIL_STATE_DIR`,
  `$XDG_STATE_HOME/vigil`, `~/.local/state/vigil`; on Windows
  `%LOCALAPPDATA%\vigil`).
- Paths are compared and joined through `src/paths.rs`, never with `/`
  written into a test: on Windows the OS reports `C:\x` and Git Bash
  commands say `/c/x`.
- Unknown arguments are errors. New MCP tools go in the `tools::TOOLS` table.
- No TODO or FIXME markers in `src/`.
- Docs use Australian spelling and plain ASCII: no em-dashes.

## Commands

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

## Layout

- `src/sys/` the OS layer: `macos.rs` (libproc, `KERN_PROCARGS2`, kqueue
  `NOTE_EXIT`, `killpg`), `linux.rs` + `procfs.rs` (`/proc`, `/proc/net/tcp*`,
  `pidfd_open` + `poll`, `killpg`), `windows.rs` (the system process table, the
  process environment block, TCP owner tables, process handles,
  `TerminateProcess`; the group is the console, see its header),
  `unsupported.rs` for other platforms.
- `src/paths.rs` paths as agents write them and as the OS reports them.
- `src/procs.rs` one process-table snapshot; Claude task output paths.
- `src/model.rs` the records (group, decision, activity, waiter, session);
  `src/store.rs` the state folder.
- `src/activity.rs` the four signals and the idle clock.
- `src/shell.rs` + `src/shell_ps.rs` reads Bash and PowerShell commands:
  waits, detaching, file waits, Claude's Bash wrapper.
- `src/detect.rs` which check-ins are due; `src/evidence.rs` the evidence
  block and narrower hints; `src/poll.rs` an agent's short waits counted
  (polling), the nudge it gets and the main agent's finding.
- `src/kill.rs` identity, announce, TERM, KILL, prove.
- `src/hook.rs` the Claude Code hooks; `src/watch.rs` `vigil watch`, the
  section 9 rule and pruning; `src/scan.rs` registration without hooks.
- `src/ops.rs` the operations the CLI and MCP share; `src/cli.rs`,
  `src/tools.rs`, `src/mcp.rs` (copied from Sigillum), `src/json.rs`
  (copied from Sigillum), `src/ready.rs`.
- `tests/polling.rs` polling, from hook input alone (every system).
- `tests/scenarios.rs` the SPEC.md section 15 scenarios against
  `tests/fixtures/*.c`; `tests/sys_macos.rs` the OS layer.
  `tests/scenarios_windows.rs` and `tests/sys_windows.rs` are their Windows
  forms, against `tests/fixtures/stall.rs` (the `stall` example).
