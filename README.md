# Vigil

[![CI](https://github.com/IronAdamant/Vigil/actions/workflows/ci.yml/badge.svg)](https://github.com/IronAdamant/Vigil/actions/workflows/ci.yml)

**Vigil notices when an AI assistant is waiting on a background job that has
stopped, and tells it.**

<p align="center">
  <img src="docs/vigil.gif" width="480" alt="Vigil spots a stuck test run, shows the agent the evidence, and lets it decide what to do">
</p>

## In plain words

AI coding assistants, such as Claude Code, often start jobs that run in the
background: running the tests, starting a website to try it out, or waiting
for a file to appear. Then they wait to be told the job is finished.

Sometimes that never happens. The job got stuck, or it ended without saying
so, and the assistant keeps waiting. Nothing tells it something is wrong, so
it can sit there for minutes or hours, and you come back to find no progress.

Vigil is a watchman for those jobs. It quietly checks on each one every 30
seconds:

- **Is it still working?** Is it writing output, using the processor,
  reading or writing files, or talking over the network? If so, Vigil says
  nothing.
- **Has it stopped doing anything while the assistant waits on it?** Then
  Vigil tells the assistant, and shows what it saw.
- **Is the assistant waiting for something that can never arrive?** For
  example, a line in a file that nothing is writing any more. Vigil says so.
- **Was something left running after the work moved on?** Vigil points it
  out, so it does not sit there using up your computer.

When jobs finish normally, Vigil stays quiet: it does not interrupt the
assistant just to say that all is well.

Vigil reports; the assistant decides: wait longer, keep it, check again
later, or stop it. Vigil only stops a job when asked to. Before it does, it
double-checks it has the right one, writes a note saying so, and confirms
afterwards that it has gone. It never touches the assistant itself or anyone
else's programs.

There is one exception, for when nobody is left to ask: an hour after a
session has ended, whatever it left running is cleaned up, unless someone
marked it to keep.

- **Works on:** macOS, Linux, and 64-bit Windows.
- **Cost:** free and open source, under the MIT licence.
- **Needs:** Rust, to build it. It is one small program with nothing else
  to install.

**The easy way to set it up:** you can run this through your AI assistant.
Ask it to install Vigil from https://github.com/IronAdamant/Vigil and set up
its Claude Code hooks.

To do it yourself, it takes a few commands; see [Install](#install) and
[Claude Code hooks](#claude-code-hooks) below. Everything after this point
is the technical detail.

## Technical details

Vigil watches the background processes coding agents start, notices when one
has gone idle or when an agent waits on something that cannot arrive, and
tells the main agent, with evidence. The agent decides; Vigil carries out the
kill it asks for, announced and proven.

One std-only Rust crate, no dependencies: the `vigil` CLI and the `vigil-mcp`
stdio server (`vigil mcp` is the same program). Supports macOS (`libproc`,
`kqueue`), Linux (`/proc`, `/proc/net/tcp*`, `pidfd_open` and `poll`), and
64-bit Windows (system process table, PEB, TCP owner tables, process handles).
`SPEC.md` is the authority.

## Why

Agents start a dev server, a test run or an `until grep ...` loop in the
background, then wait for a notification that never comes: the test runner
printed its summary and hangs on an open handle, the producer exited before
writing the line the waiter greps for, the server never says it is ready. The
agent cannot see this while it waits, and nothing wakes it. Vigil can see it:
the output stopped growing, the CPU is under 1 % of a core, no disk I/O, no
new connection, and nobody holds the awaited file open for writing.

## What it does

- **Measures** every watched process group every 30 s (and when a member
  exits): growth of its output or any file it writes, CPU, disk, new
  connections. Any one means busy, and while a group is busy Vigil says
  nothing. A wait's own polling (under 10 % of a core) does not count, and a
  poll written into a script (by absolute path, or relative to the folder the
  command runs in) is read as one. A group sharing its output
  with a busy child that left its process group is busy too, and so is a
  cargo whose last line says it is blocked waiting for another cargo's file
  lock, while a cargo or rustc that may hold it works (when none does, the
  check-in says the lock has no holder, or that the holder is idle too). A
  process stopped by a signal is named as stopped.
- **Counts some quiet groups as busy.** A wait is busy while the agent that
  started it has another task of its own running, which may be what it
  waits for: `vigil list` shows `busy, beside <id>`. Another agent's busy
  task only delays a wait that cannot complete by 5 minutes, and the
  check-in then says that task may be its producer. `gh run watch` and `gh pr checks --watch` wait on
  another machine and are busy for up to 2 hours (`busy, remote watcher`).
  A task whose output ends with Claude Code's `[exited with code N]` line
  has ended: nobody waits on it, and what it left running can only be a
  leftover.
- **Asks** the main agent when a decision is due:
  - an agent waits on a group that has been idle for a full minute (the pair);
  - a group runs past the time the agent said it would take, and is idle;
  - a wait cannot complete: the pattern is absent and no process writes the file
    (for `grep -r`, any file in the folder); never for a wait under 3
    minutes old;
  - a leftover nobody waits on has been idle for 5 minutes (asked again
    every 45);
  - processes from an ended session are still running;
  - a sub-agent polls: it starts short waits again and again (4 within 30
    minutes, each back within 5, or a `sleep` put in the background). The
    agent itself is told at the call, from its 4th, to start one wait in the
    background and end its turn; the main agent is told once per agent.
- **Shows evidence** with each check-in: the signals, the last output lines,
  who waits (including a main agent waiting through a sub-agent), and a
  narrower rerun hint when it recognises the shape.
- **Kills on request**. It re-checks identity (pid, start time, argv hash),
  writes `[vigil] killed at ...` into the task's own output, sends TERM to the
  group, then KILL after 2 s, and proves the group is gone. It never kills
  Claude Code, Vigil, another user's process, or an unattributed group unless
  told `--unowned`.
- **One rule of its own** (section 9): an hour after a session ended, what it
  left running is killed unless kept. No one is left to ask.

## Install

```sh
cargo install --git https://github.com/IronAdamant/Vigil --locked

# or pinned to the release
cargo install --git https://github.com/IronAdamant/Vigil --tag v0.3.0 --locked
```

or from a clone:

```sh
cargo build --release
cp target/release/vigil target/release/vigil-mcp ~/.local/bin/
```

or from npm (macOS and 64-bit Windows; Node 18 or newer). The launcher
runs the release binaries, which come in a platform package npm picks for
you:

```sh
npm install -g @iron_adamant/vigil
vigil --version
```

The hooks below start a Node process before Vigil each time they run. For
the quickest hooks, point them at the binary itself: `npm root -g` names
the folder, and the binaries are in
`@iron_adamant/vigil-<platform>/` inside it.

## Claude Code hooks

The hooks record what agents start and wait on. Each does local file work
only. In `~/.claude/settings.json`:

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

The `Stop` hook holds the main agent back once when something is due a
decision as it stops, with the check-in as the reason, and once when
background tasks still run and no `vigil watch` does. The `SubagentStop`
hook lets a sub-agent end its turn beside its own working background tasks
(Claude Code wakes it when they end), and holds it back once for shells it
started that will not wake it (not running background tasks of its own:
detached leftovers) or may never end (idle, or a wait that cannot
complete), unless it marked them with `vigil keep` or `vigil expect`. It is
told to kill, keep or expect each, and to have a result by starting one
wait in the background and ending its turn, instead of ending with its runs
unfinished.

On Windows, give the `PreToolUse` entry the matcher `Bash|PowerShell`:
Claude Code has both shell tools there.

## Antigravity (AGY) hooks

Vigil detects Antigravity's camelCase protojson hook payloads automatically
(`conversationId`, `hookEventName`, `toolCall`) without any wrapper script or
extra flag.

Add a Vigil hook block to your AGY `hooks.json` (for example in an installed
plugin bundle alongside `plugin.json`, or in your user hooks config):

```json
{
  "vigil": {
    "SessionStart": [
      { "type": "command", "command": "vigil hook session-start", "timeout": 15 }
    ],
    "PreInvocation": [
      { "type": "command", "command": "vigil hook pre-invocation", "timeout": 15 }
    ],
    "PreToolUse": [
      {
        "matcher": "run_command",
        "hooks": [
          { "type": "command", "command": "vigil hook pre-tool", "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "run_command",
        "hooks": [
          { "type": "command", "command": "vigil hook post-tool", "timeout": 10 }
        ]
      }
    ],
    "Stop": [
      { "type": "command", "command": "vigil hook stop", "timeout": 15 }
    ]
  }
}
```

How AGY hooks interact with Vigil:

- **`SessionStart`** injects the watcher brief and any leftovers from ended
  sessions in the workspace via `injectSteps`.
- **`PreToolUse`** records `run_command` shell calls (including PowerShell
  waits) and returns `{"decision":"allow"}`.
- **`PostToolUse`** returns `{}` (AGY does not accept `injectSteps` on
  `PostToolUse`) and queues any polling nudge, watcher reminder, or check-in
  per conversation in Vigil's state directory.
- **`PreInvocation`** drains and delivers queued `PostToolUse` messages via
  `injectSteps` on the very next model turn (including mid-turn invocations
  where `invocationNum > 0`), and on `invocationNum == 0` also runs due
  hook check-ins.
- **`Stop`** returns `{"decision":"continue","reason":"..."}` once when a
  decision is due or unwatched background work is still running, and
  `{"decision":"allow"}` otherwise (or on cancelled / continuation stops).

To expose the eight `vigil_*` MCP tools in AGY, either register the server
directly:

```sh
agy mcp add vigil -- vigil-mcp
```

or let [Mem-Harness](https://github.com/IronAdamant/Mem-Harness) front
`vigil-mcp` (do not register both, or each tool appears twice). Install the
hooks above either way: Mem-Harness does not run Vigil's hooks.

### The watcher

Without the hook form below, the session start brief tells the main agent
to run `vigil watch --session <id>` with `run_in_background` when it starts
background work. The watcher is silent while things are busy and after they
end cleanly, and exits with the check-in as its output when a decision is
due, which wakes the agent. The agent decides, then starts it again. It
does not exit when everything has ended: a background task cannot end
without waking the agent, so it stays for the session and watches what comes
next. While the agent is active and no watcher runs, the hooks add due
check-ins to its context, at most once a minute.

**The hook form** starts the watcher for the agent. Add two entries beside
the ones above (merge them into the same `PostToolUse` and `Stop` lists):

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

Claude Code runs an `asyncRewake` hook in the background and wakes the
agent only when it exits with code 2. `vigil hook watch` runs while the
session's background work runs, exits 0 in silence when it has all ended
cleanly, and exits 2 with the check-in when something needs a decision. One
runs per session; a later hook call that finds it running leaves at once.
It ends itself five minutes before its one-day `timeout`, and if work it
watches still runs then, it says so (a different `timeout` needs
`vigil hook watch --for <duration>` a little under it). Where this form is
in Claude Code's settings (`~/.claude/settings.json`, or the project's
`.claude/settings.json` or `.claude/settings.local.json`), the hooks tell
the agent that the watcher starts by itself instead of asking it to run one.

Without hooks, `vigil scan` finds Claude Code task shells by their output
files, and children they left behind. It also reports, as `unmarked`, an
orphaned process whose program was deleted while it ran (a test helper whose
worktree is gone): never killed without `--unowned`.

`vigil list --all` adds what ended in the last 24 hours (`--since 7d` for
more). `vigil list` and `vigil ready` also say when a running watcher or
MCP server is an older build than the one installed, so you know which
session to restart after an upgrade.

## MCP

```json
{ "mcpServers": { "vigil": { "command": "vigil-mcp" } } }
```

Tools: `vigil_list`, `vigil_stale`, `vigil_show`, `vigil_expect`,
`vigil_keep`, `vigil_snooze`, `vigil_release`, `vigil_kill`. `watch` is not a
tool: it has to run as a background task.

With [Mem-Harness](https://github.com/IronAdamant/Mem-Harness), Vigil is one
of its backends and the harness serves these tools; leave out the entry
above, or each tool shows twice. Install the hooks above either way: the
harness does not run them.

## Commands

```
vigil list [--all | --since DURATION] [--session ID] [--json]
vigil stale [--session ID] [--json]
vigil show ID [--json]
vigil watch [--session ID] [--once]
vigil expect ID DURATION      vigil keep ID [--until DURATION]
vigil snooze ID DURATION      vigil release ID
vigil kill ID [--reason TEXT] [--unowned] [--json]
vigil scan [--json]           vigil hook EVENT       vigil ready [--json]
vigil hook watch [--for DURATION]
vigil mcp
```

Each decision (`expect`, `keep`, `snooze`, `release`, `kill`) also takes
`--by WHO`, recorded with it; the default is `main` inside Claude Code,
else `user`.

A check-in looks like this:

```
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
  decide:    vigil expect ttest <duration> | vigil keep ttest | vigil snooze ttest <duration> | vigil kill ttest
```

State lives outside any repository: `$VIGIL_STATE_DIR`, else
`$XDG_STATE_HOME/vigil`, else `~/.local/state/vigil` (on Windows
`%LOCALAPPDATA%\vigil`). Records of ended sessions are removed a week after
their last process is gone.

### Settings

Environment variables, each optional (durations as `90`, `3m`, `1h30m`):

| Variable | Default | What it sets |
|---|---|---|
| `VIGIL_CANNOT_ARRIVE_AFTER` | 6 sample periods (3m) | the youngest a wait can be and be called cannot-arrive |
| `VIGIL_REMOTE_WATCH_LIMIT` | 2h | how long `gh run watch` and `gh pr checks --watch` count as busy |
| `VIGIL_POLL_COUNT` | 4 | short waits in the window that make polling |
| `VIGIL_POLL_WINDOW` | 30m | the window they are counted in |
| `VIGIL_POLL_SHORT` | 5m | a foreground wait back sooner than this is short |
| `VIGIL_SAMPLE_SECS` | 30 | the sample period (tests) |

Hooks read them too: put them in the `env` of Claude Code's settings.

## On Windows

Windows has no process groups, and a program started from Git Bash shows as
an orphan in the process tree. What the processes of one tool call share is
their console: Claude Code starts each shell without a window, so each call
has a console of its own and its children stay attached to it, also after
`nohup` or `&`. Vigil's group there is the console, numbered by the shell
that made it (SPEC.md section 17). What differs from macOS:

- A kill ends every process of the group at once. Windows has no TERM, so
  nothing gets the two seconds to tidy up.
- The byte counter holds everything a process read and wrote (files, pipes,
  sockets), where macOS counts storage only. A process that writes only its
  own log is busy through it; a file it opens besides its output is not
  listed by name.
- A child that asks for a new console (`Start-Process` without
  `-NoNewWindow`, `start` in `cmd`) is a group of its own. Left behind by a
  call, it is registered when it runs in the call's folder or carries the
  session's id.
- PowerShell calls are registered, watched and killed like Bash calls. Vigil
  recognises common PowerShell waits (`Wait-Process`, `Wait-Job`, `Start-Sleep`
  timers and polling loops, `Select-String` loops, `while (... Test-Path ...)`
  and `Get-Content ... -Wait`), including `cannot-arrive` checks for
  `Select-String` file waits.
- A process suspended as a whole is named as stopped; there is no SIGCONT to
  send it.

## Limits

- macOS (`libproc`, `kqueue`), Linux (`/proc`, `/proc/net/tcp*`,
  `pidfd_open` + `poll`), and 64-bit Windows (the process table, the process
  environment block, process handles) in this version, no root or
  administrator needed. Elevated processes and other users' are not read.
- The hook fields `backgroundTaskId`, `backgroundOutputPath` and
  `background_tasks` are not in Claude Code's public docs (seen in 2.1.337).
  If they go away, `vigil scan` still finds task shells by their output files.
- Bytes moved on an open connection are measured with macOS `nettop`, and
  only when a group with a connection would be reported idle; per sample,
  network activity is a new connection (SPEC.md sections 14 and 17).
- In headless `claude -p` runs Claude Code kills background commands after
  10 minutes, `vigil watch` included; its notification wakes the agent,
  which restarts it. The hook form is ended when such a run ends.
- Claude Code documents no upper bound for a hook's `timeout`. If it ends
  the hook form's watcher sooner than its day, the watcher is gone without
  a word, and the agent's next shell call or stop starts another.
- Which cargo holds a lock cannot be read: any busy cargo or rustc of yours
  keeps a cargo that waits on a lock from being reported.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

`tests/scenarios.rs` runs the SPEC.md section 15 scenarios against the stall
fixtures in `tests/fixtures` (C programs that hang the way real tools do),
with a 1 s sample period. On Windows `tests/scenarios_windows.rs` runs the
same scenarios through Git Bash against `tests/fixtures/stall.rs`, built as
the `stall` example, so no C compiler is needed. MIT licence.
