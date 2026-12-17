# Vigil — spec (milestone 2)

**Frozen 6 December 2026** (draft 1, confirmed by the maintainer). Built on `Investigation - Milestone 1.md` and the maintainer's decisions recorded there. Changes from here go through this file, with the date and the reason.

Confirmed by the maintainer on freezing:
1. "Vigil doesn't decide on its own" replaces the 11:25 automatic kill while a main agent exists: kills happen when the main agent asks.
2. The section 9 rule (kill 60 minutes after the session ended) runs without asking, because no one is left to ask. A setting, on by default.
3. A pair with no expectation is brought to the main agent after 1 minute idle, as a question only.
4. `vigil watch` is tested in milestone 3. The maintainer's framing: like a cron job that tells the main agent what is there, so Claude (and others) can check on what's up.

## 1. What Vigil is

**A tool and monitor for the main agent.** It watches processes, measures whether they are doing anything, notices who is waiting on them, and makes sure the main agent looks at each one when it matters. **It does not decide.** The main agent decides how long a task should take, whether it is stuck, and whether to keep it, kill it or respawn it narrower. Vigil carries out a kill the agent asked for, safely, and announces it.

Why: the agents can already judge this well (every agent that was woken and shown the state judged it correctly in the repros). What fails is that they don't check. Vigil is the check.

**Roles**

| | Vigil | Main agent |
|---|---|---|
| Measure activity, keep the idle clock | yes | |
| Detect the waiter-plus-watcher pair, and "cannot arrive" | yes | |
| Bring a finding with its evidence to the agent, at the right moment | yes | |
| Expected duration of a task | records it | **decides** |
| Stuck or not; keep, kill, respawn | records it | **decides** |
| Kill: identity check, announce, signal the group, prove it is gone | **executes** | asks for it |
| Respawn narrower | suggests the narrower form | **runs it** with its own Bash tool |
| A process whose session has ended | applies the user's rules (section 9) | |

Standalone (no agent at all), a human at a terminal plays the main agent's part: `vigil list`, `vigil stale`, `vigil kill`.

## 2. Terms

- **Process group**: the unit Vigil watches and kills. Claude Code runs every Bash call as its own session and process-group leader; background children stay in that group unless they call `setsid`.
- **Task**: a process group Claude Code started for a Bash call, known by its task id and output file `<tmp>/claude-<uid>/<project-slug>/<session-id>/tasks/<task-id>.output`. Also a Monitor (no process group of its own that matters; it is watched as a waiter).
- **Session**: a Claude Code session id. **Alive** while its Claude process runs.
- **Owner**: agent (main, or a sub-agent id and type) plus session, plus a purpose (the Bash `description`).
- **Classes**
  - `task`: a Claude Code task (owned).
  - `detached`: a child an agent detached with `&`, `nohup` or `disown` inside a call that has returned (owned; maintainer, 6 Dec).
  - `server`: any owned group holding a listening socket.
  - `unmarked`: found by a scan, no owner record.
  - `kept`: the agent or user said keep. Overrides the others for every automatic step.
- **Waiter**: an agent waiting on a task. Known from the hooks: it stopped with that task in `background_tasks` as running, or it is inside a Bash call whose command is a wait (until-loop, `wait`, `tail -F | grep`, `sleep` loop) that has not returned.
- **Pair**: a waiter plus the thing it waits on, when that thing is idle or cannot produce what is awaited.

## 3. Identity

Recorded at registration and checked immediately before any signal:

- pid, process-group id, uid, start time (macOS `proc_start_abstime`; Linux `/proc/<pid>/stat` field 22; Windows creation time), argv hash, and the output-file path when there is one.
- A kill goes ahead only if the group leader (or, if the leader is gone, every recorded member still alive) matches on all of these. Any mismatch: no signal, and the finding says "identity changed, not killed".
- Never signalled, whatever is asked: a group containing a Claude Code process, Vigil itself, the shell of a live foreground call in a live session, or a process of another user.

## 4. Activity and idle

Sampled **every 30 s** per watched group, and on exit wake-ups (kqueue `NOTE_EXIT` / `pidfd` / job object). No tight loops; no process start per sample.

A group is **active** in a sample window if any of the signals below moves across the group **and every live descendant process under it** (the whole process tree and any sub-groups descendants lead, including grandchildren in other consoles or process groups that redirect output to their own files; capped at 512 processes):

| Signal | Active when |
|---|---|
| Output | a regular file at fd 1 or 2 of any member or descendant (or, on Unix, any regular file held open for writing by any member or descendant) grew |
| CPU | user+system time summed over the group and its entire descendant tree, reaped children included where the OS counts them, is **>= 1 % of one core** over the window |
| Files | disk/I/O bytes read or written summed over the group and its entire descendant tree (macOS `proc_pid_rusage`, Linux `/proc/<pid>/io`, Windows `GetProcessIoCounters`) grew |
| Network | a new connection, or bytes moved on an existing one. A listening socket with no client is not activity |

The **idle clock** is the time since the last active window. Any activity resets it. While a group is active Vigil says **nothing**.

Facts recorded with the clock (shown to the agent as evidence): which signals were seen and when, the last 20 lines of output, whether the output file still exists (deleted = nobody can read it), whether the group is orphaned (parent is launchd / PID 1 / init), listening ports.

**Cannot arrive** (stronger than idle), when the agent waits on:
- a process that has exited (its task reported completion, or an exit wake-up fired), or
- a file pattern (until-loop or `tail -F | grep` on a path) where the pattern is absent and **no live process holds that file open for writing**, or
- a process that has been idle for the check-in period.

## 5. Check-ins

A check-in is Vigil putting one finding and its evidence in front of the main agent and asking for a decision. It is the core of Vigil.

**When** (and only then):

| Moment | Ask |
|---|---|
| A task starts (hook) | nothing at once. Its record is written; the agent may set an expectation now if it wants |
| A task the agent gave an expectation for has run past it and is idle | "past what you expected and idle: stuck?" |
| A task with no expectation goes idle while an agent waits on it (the pair) | "X is waiting on Y, Y has been idle for N min: stuck? how long should it take?" |
| A waiter waits on something that **cannot arrive** | "cannot arrive: the producer exited at T with code C / no one writes this file" (asked at once, no idle period needed) |
| Leftovers: owned groups with no waiter, **5 minutes** (ten idle samples) after they were last active, then every **45 minutes** (maintainer, 6 and 8 Dec) | "review: stuck or not?" all leftovers in one check-in |
| A new session starts and processes from a previous session are still running | listed once, as a review |

The idle period that turns "idle" into a check-in for the pair is **the agent's own expectation** when it gave one. When it gave none, Vigil asks at the first point where the pair is idle for **2 consecutive samples (1 minute)**, because there is nobody else to ask and the waiter cannot move. This is a question, not a kill.

**Never**: a check-in about a busy group; the same finding twice without a change or the agent's re-arm time passing; a check-in to a sub-agent instead of the main agent (sub-agents are named in it, the main agent decides).

**Evidence block** (fixed order, short):

```
vigil: <task id> "<purpose>" (<class>, owner <agent>, session <short id>)
  command:   <command, first 120 chars>
  running:   <age>; last active <N min ago> (<last signal seen>)
  now:       output +0 B, CPU 0.0 %, disk 0 B, network none, ports <none|listening :5173>
  waiting:   <agent> since <time> (<how: stopped with it running | inside "until grep 'INGEST DONE' logs/ingest.log">)
  cannot arrive: <reason, if so>
  last output: <up to 5 lines>
  decide:    vigil expect <id> <duration> (expect <duration>: the run's whole length, from its start; +<duration> from now) | vigil keep <id> | vigil snooze <id> <duration> | vigil kill <id>
```

## 6. Decisions the agent gives

Through the CLI (`vigil <verb>`) or the MCP tools (section 11); each is recorded with time and agent:

- `expect <id> [+]duration`: how long it should take in all from its start, or `+<duration>` (e.g. `+12m`) for time from now. The answer states the new deadline as a UTC clock time. Vigil asks again only if it is idle past that.
- `keep <id> [--until <time>]`: leave it; no automatic step touches it. Shown in `vigil list` as kept.
- `kill <id>`: section 7.
- `snooze <id> <duration>`: ask again later.
- `release <id>`: drop a keep mark.

Respawning is the agent's, with its own Bash tool, so Claude Code tracks the new task and notifies on it. Vigil's kill announcement carries the narrower form for the shape when it can tell (section 8).

## 7. Kill

On `vigil kill <id>` (or the session-ended rules in section 9):

1. Re-check identity (section 3). Stop if it fails.
2. Append the announcement to the task's output file if it has one, so whoever reads the output sees why: `[vigil] killed at <time> on <agent>'s request: idle <N> min (<signals>). <narrower hint>`.
3. TERM the process group; wait 2 s; KILL what is left. Linux uses a pidfd for the leader; Windows ends the job object if Vigil made one, else each recorded member.
4. Prove it: exit wake-ups or a re-scan. If anything survives, say so loudly with the pids (exit code non-zero).
5. Report to the caller, and as a finding at the next hook: what was killed, its last output, and whether any waiter was on it (its Claude Code task notification wakes that waiter).

`unmarked` groups are not killed unless the agent passes `--unowned`, and the announcement then says "not attributed to any session". Never silent.

## 8. Narrower respawn hints

Vigil recognises the shape from the command and the output; the agent decides what to do with the hint.

| Shape | Recognised by | Hint |
|---|---|---|
| Success then hang | output has a final summary (`Tests: … passed`, `Ran all test suites`, `test result: ok`, `✓ built`) and then nothing | results above are final; if rerun, add the exit flag (`--forceExit`, `--watch=false`, `vitest run`) |
| Watch mode | `--watch`, `-w`, `watch`, `nodemon`, `cargo watch` | run the one-shot form |
| Hung mid-way | progress lines, then silence | rerun once with a time limit and output to a file |
| Waiter on a dead producer | until/grep/tail waiter, producer exited | do not rerun the waiter; read the producer's exit code and last lines |
| Server never ready | no listening socket, output stopped | rerun once with a time limit |

Reverting partial edits is out of scope (investigation: no stall touched source files).

## 9. When there is no main agent (session ended)

The maintainer's rules, applied by Vigil because no one else is left to ask. Each is a setting, on by default:

- At the next session start in the same project, the main agent gets the leftovers as a review check-in (section 5). That is the normal path.
- If no session claims them: `server` and `detached` groups still running **60 minutes after their session ended** are killed (section 7), unless kept. `task` groups follow the same rule. `unmarked` groups are reported only.

## 10. Delivery to the main agent

The waiting agent receives nothing while it waits: no hook fires (except one `Notification` about 60 s in, which cannot reach the model). The one thing that wakes it is a task notification. So:

- **`vigil watch --session <id>`**, run by the main agent with `run_in_background`, is silent while everything is busy and **exits with the check-in as its output** when one is due. Claude Code's completion notification wakes the main agent with that text. The agent decides, and starts `vigil watch` again. It does not exit when the session has no watched groups left: it stays for the session and watches what comes next (section 17, 9 December). One per session; a second one exits at once saying the first is running.
- **The hook form** (section 17, 9 December): `vigil hook watch`, a command hook with `asyncRewake` on PostToolUse (shell and Monitor calls) and Stop, is the same watcher started by Claude Code. It exits 0 in silence when everything it watched ended cleanly, and 2 with the check-in on standard error when a decision is due, which wakes the main agent at once. Where it is installed the agent is not told to start a watcher.
- **Hooks** (harness layer) add the check-in as context at the main agent's next PostToolUse, UserPromptSubmit or Stop if it is active anyway, the same places the quiet heartbeat speaks. If the watcher already delivered it, the hook does not repeat it.
- The SessionStart brief tells the main agent, in one line, to run `vigil watch` in the background when it starts background work, and the PostToolUse hook repeats that once per session the first time a background task starts while no watcher runs. Where the hook form is installed the line says instead that the watcher starts by itself, and nothing is repeated.
- In headless `-p` runs Claude Code kills background commands after 10 minutes, `vigil watch` included; its kill notification also wakes the agent, which restarts it. Documented, not worked around.
- Fallback if milestone 3 shows agents don't restart `vigil watch` reliably: a session cron (Claude Code's own scheduled prompt) that runs `vigil stale` at an interval. Cheaper to trust, but it costs a turn each time it fires, even when nothing is wrong, so it is the fallback, not the default.

## 11. Interfaces

**CLI** (one binary, `vigil`):

- `vigil list [--all | --since <duration>]`: watched groups: id, class, owner, age, idle for, state (busy / idle / cannot-arrive / kept), waiter. `--all` adds groups that ended in the last 24 hours, `--since` those that ended within the duration (section 17, 8 Dec).
- `vigil stale`: only idle, cannot-arrive and leftovers, with evidence blocks.
- `vigil show <id>`: one evidence block, full.
- `vigil watch [--session <id>]`: section 10.
- `vigil expect|keep|snooze|release|kill <id> …`: section 6 and 7.
- `vigil scan`: find Claude task shells and detached children without hooks (standalone), register what can be attributed from the output path and process group.
- `vigil hook <event>`: reads Claude Code hook JSON on stdin, writes the record, prints `{}` or hook output. Used by Mem-Harness. `vigil hook watch [--for <duration>]` is the watcher's hook form (section 10).
- `vigil mcp`: stdio MCP server.
- `--json` on every read command.

**MCP tools** (same core): `vigil_list`, `vigil_stale`, `vigil_show`, `vigil_expect`, `vigil_keep`, `vigil_snooze`, `vigil_release`, `vigil_kill`. `watch` is not an MCP tool (it has to run as a background task).

**Ids**: the Claude Code task id when there is one (`b2fiz7q0l`); otherwise `g<pgid>-<start>` for detached and unmarked groups.

## 12. Registration (harness hooks)

Every hook does local file work only: no network, no CoordinationHub start, no process start except the one `ps`-free scan below.

| Hook | Vigil does |
|---|---|
| PostToolUse, Bash, response has `backgroundTaskId` | write the task record: id, output path, command, description, agent, session, time. Resolve pids lazily (the watcher does it) |
| PostToolUse, Bash, command contains `&`, `nohup` or `disown`, call returned | list survivors of the call's process group (one OS call), register them as `detached` |
| PostToolUse, Monitor | record the Monitor as a waiter of its session (its command shows what it waits for) |
| PreToolUse, Bash, command is a wait | record "agent X is inside a wait on <pattern, path>" until its PostToolUse |
| Stop, SubagentStop | record each `running` entry of `background_tasks` as waited on by that agent; ignore helper agents with empty `agent_type`. SubagentStop holds a sub-agent back once while shells it started still run that will not wake it (not listed as running background tasks) or may never end (idle or cannot complete); not for its own working background tasks, whose end wakes it (section 17, 9 and 11 December) |
| UserPromptSubmit with `<task-notification>` | mark that task finished (status, time); a waiter on a finished task with its pattern absent is "cannot arrive" |
| SessionStart | add the leftover review and the one-line `vigil watch` instruction to the brief |
| SessionEnd | mark the session ended (starts the section 9 clock) |

All of `backgroundTaskId`, `backgroundOutputPath` and `background_tasks` are undocumented Claude Code fields (seen in 2.1.337). If one is missing, Vigil falls back to the OS view (output path in the process's fd table) and says once per session that the hook fields are missing.

CoordinationHub: Vigil keeps its own table. Agent and session identity come from the hook input. A batched, session-level sync to the hub ("these groups belong to these agents") is optional and never per tool call.

## 13. Storage

Outside any repository (Mem-Harness rule): `$XDG_STATE_HOME/vigil` or `~/.local/state/vigil` (macOS and Linux), `%LOCALAPPDATA%\vigil` (Windows). One small file per task and per session, written in place, no locks needed (one writer per file). Records of ended sessions are removed 7 days after their last group is gone.

## 14. Platform layer

One small OS module, std only, no crates. macOS, Linux (`/proc` and `pidfd`) and 64-bit Windows are supported. On Linux, process identity uses `/proc/sys/kernel/random/boot_id` combined with `/proc/<pid>/stat` field 22 (`starttime`, monotonic ticks since boot) so wall-clock steps (`btime` shifts in `/proc/stat`) never invalidate a live session or group; `start_us` remains a Unix timestamp for age and timer display.

| Need | macOS | Linux | Windows |
|---|---|---|---|
| List processes, start time | `proc_listallpids`, `proc_pidinfo` | `/proc` | `CreateToolhelp32Snapshot`, `GetProcessTimes` |
| CPU, disk bytes | `proc_pid_rusage` (Mach units × timebase) | `/proc/<pid>/stat`, `/io` | `GetProcessTimes`, `GetProcessIoCounters` |
| fd 1/2 paths, sockets | `proc_pidinfo(PROC_PIDLISTFDS)`, `proc_pidfdinfo` | `/proc/<pid>/fd`, `/proc/net/tcp*` | output path from the hook; `GetExtendedTcpTable` |
| Network bytes | per-connection counters via `nettop` is unprivileged but a separate binary; v1 uses connection-set changes, bytes later | `/proc/<pid>/net` + `ss` counters | `GetPerTcpConnectionEStats` (needs admin to enable: v1 uses connection-set changes) |
| Exit wake-up | kqueue `EVFILT_PROC NOTE_EXIT` | `pidfd_open` + poll | process handle wait |
| Signal a group | `killpg` | `killpg`, pidfd for the leader | job object if Vigil made one; else `TerminateProcess` per recorded member |

macOS hides the environment of Apple binaries (`/bin/sh`, `sleep`) even from the same user, so `CLAUDE_CODE_SESSION_ID` in the environment is a hint, never required.

## 15. Tests for milestone 3

From the investigation fixtures (`tests/fixtures`), on macOS and Windows where the OS allows:

- Busy means silent: the migration fixture (output every 5 s) for 15 minutes gets zero check-ins.
- Long-running but busy is not idle: a CPU-bound group with no output stays active.
- Idle server (bound, no client) reads idle on the network signal but is classed `server`.
- The poll-loop waiter (`until grep; sleep 2`) reads under the CPU floor.
- Each stall shape (test hang after success, build hung mid-way, dead producer, server never ready) produces the right check-in and the right narrower hint.
- Cannot arrive: producer exits, waiter's file has no writer, check-in at once.
- Identity: pid reuse (kill a fixture, start another until the pid repeats, or fake the start time) refuses the kill.
- Unmarked is not killed without `--unowned`; a kept group is never touched by section 9.
- Kill proves the group is gone, and reports survivors (a fixture that ignores TERM).
- Detached children of a returned call are registered and later killed through their process group after re-parenting to launchd.
- `vigil watch` exits with the check-in and is silent while everything is busy.
- In attended sessions with a real agent: after a check-in wakes it, does the main agent decide and restart `vigil watch` on its own, across several check-ins in one session? Measure how often it forgets. If it does, switch delivery to the cron fallback (section 10).
- Real workloads before freezing the CPU floor and sample period: a cargo build, a jest run, `gh run watch`.

## 16. Out of scope

Reverting edits; processes of other users or root; managing services the user runs outside agents (they are `unmarked` at most); replacing Claude Code's own time limits or the quiet heartbeat (Vigil builds on both).

## 17. Changes made while building (milestone 3)

6 December 2026, each found by the milestone 3 tests or a live run:

- **A wait's own CPU is not activity** (section 4). Measured on macOS: an `until grep ...; do sleep 2; done` loop costs 0.85 % of a core over 20 s in process starts alone, and 2.5 % over 1 s windows; a `sleep 1` loop sits near 1.7 % and would never read idle. For a command Vigil recognises as a wait, CPU is shown but not counted; output, disk and network still count, and cannot-arrive is unchanged. Real workloads (cargo build, jest, `gh run watch`) are still to be measured before the floor and period are frozen.
- **Pid reuse of a group leader is "identity changed", not "gone"** (sections 3 and 7). When the process group holds only processes Vigil never recorded, `kill` refuses with that reason instead of reporting the group already gone. Nothing is signalled either way.
- **The argv hash is checked only when the leader's start time was not recorded** (section 3). Exec keeps the pid and start time and changes the argv (`sh -c 'exec node server.js'`), so a matching start time is the identity; a scenario test that sampled before `sh -c` exec'd its fixture was refused as "a different command".
- **The section 9 rule runs inside `vigil watch`** (any watcher, any scope). If no watcher runs, the next session start in the project lists the leftovers, the normal path.
- **`vigil stale` also lists idle groups not yet due a check-in** (kind `idle`), so the cron fallback (section 10) sees them. It marks nothing as told.
- **A task whose process group is never found** within 60 s of registration, or after its notification, is treated as gone instead of being searched for on every sample.
- **`vigil watch` stops when its session ends**, and refuses to start a second watcher for the same session (exit 1).
- **Added**: `vigil ready [--json]` (the Mem-Harness readiness line), `vigil watch --once`, `VIGIL_SAMPLE_SECS` (a shorter sample period, for tests), and `--by WHO` on every decision.
- **Scan**: task shells are found by their output file, and Claude Code's Bash wrapper (`zsh -c 'source <snapshot> ... eval '<command>' ...'`) is unwrapped to the agent's own command. Unmarked groups are orphaned groups running inside a folder an agent session worked in.

Adversarial run on the sample projects (`cloned_sample_projects`: linux, llvm-project, llama_index, rust), 6 December 2026, at the real 30 s period. Each case below was judged wrong before the change and right after it; each has a scenario test.

- **Cannot-arrive needs a still file and no busy producer** (section 4). A producer that appends with `echo ... >> log` holds the file open only for an instant, so "no process has it open for writing" was true between appends and the waiter was called cannot-arrive for 3.5 minutes while the producer was working. Now also: the file has not changed for two sample periods, and no other live group of the session is busy.
- **Any file a member writes is output** (section 4). A process that writes only its own log (fd 3, stdout untouched) read idle for 10 minutes. Regular files open for writing count; the kill announcement still goes only to stdout or stderr, never to such a file.
- **Busy by proxy** (section 4). A parent that waits silently while its child works in a new session (`start_new_session`, `setsid`) read idle. A group that shares an output file with a busy group is busy; before reporting anything idle, the watcher and `vigil stale` scan once for such children.
- **Network bytes, at decision time only** (sections 4 and 14). A rate-limited download into a pipe read idle for 10 minutes. When a group with an open connection would be reported idle, `nettop` (unprivileged, macOS) measures its bytes over a second; bytes moved count as network activity. This is the only process Vigil starts, and never per sample or from a hook. `vigil list` shows such a group as "idle, open connection".
- **Reading shell commands**: `#` comments are dropped, `<&` is one operator, and `until`, `wait`, `tail -f` and the like count only in command position. Across 1.64 million lines of shell, Makefile and YAML from the sample projects, lines read as waits fell from 787 to 197 (the rest are prose in YAML) and as detaching from 20,972 to 2,455, with no panic and no line over 20 ms.
- Checked and unchanged: CPU-bound and `xargs`-churn workloads read busy; a cargo build reads busy throughout; 216 hostile hook inputs (path traversal ids, wrong types, deep nesting, binary) all print valid output, exit 0, write nothing outside the state folder, and take at most 0.29 s; a process named `claude` is never signalled, `--unowned` or not; the OS layer refuses process group 0, 1 and negatives.

Attended runs, 6 December 2026: real interactive Claude Code sessions (2.1.337) driven through a pty, with Vigil's hooks loaded by `--settings` only, on a project whose tools are the stall fixtures.

- **The main agent follows the delivery design** (section 10). In both runs it started `vigil watch --session <id>` on its own, alongside its first background work, from the session start brief. In run 2 it got four check-ins in five minutes and after each one decided (killed the test runner whose results were final, gave the build and server `expect 2m`, killed both when they passed that, gave the time-limited rerun `expect 3m`) and restarted the watcher: 4 restarts out of 4. On the fifth exit ("nothing left to watch") it rightly did not restart. The cron fallback is not needed on this evidence.
- **One check-in, one delivery** (section 10). The watcher's exit wakes the agent; its prompt-submit hook marks the agent active, so a hook check-in in that moment saw the same stall as past-expected instead of a pair, under a different key, and delivered it again. Pair and past-expected findings now share one key per group, idle period and expectation.
- **The watcher's rescan stays in its session**: an unscoped rescan registered other sessions' tasks.
- **A `for` loop with `sleep` is a wait**, like `until` and `while` (an agent's own port-polling loop).

Second adversarial run, 6 December 2026: two rounds at the real 30 s period with Vigil's hooks installed globally, on `cloned_sample_projects`, `Sample_Probatio_Beyond` and `Sample_Probatio_Separate`. 21 workloads (pytest, mocha, `go test`, cargo, `tsc --watch`, grep over linux, `xargs` fan-out, a server, `tail -f`, a poll in a script file, a dead producer, a test run that hangs after its summary, a SIGSTOPped worker, a TERM respawner, a FIFO deadlock, a pipe nobody reads, a zombie, a 50 KB unicode command, a 45 s heartbeat, and `cd elsewhere && nohup server & disown` as a background and a foreground call). Round 1 found the problems below, round 2 ran on the fixes; every sample repository was unchanged afterwards. Each change has a test.

- **A minute is a minute** (section 6). Waited-on groups were brought to the agent after 15 s: samples also come early when any watched member exits (at most every 5 s), and the rule counted idle samples only. Now a check-in also needs as much idle time as the samples stand for (two periods, one minute). The same holds for past-expected and for idle groups in `vigil stale`.
- **A background command that detaches** (section 2). `cd dir && nohup server & disown` run in the background returns at once; its child outlives the task shell, often in another folder, and never writes the task file, so nothing registered it. The pre-tool record of a detaching command now keeps the call's details, and each later hook call and watcher round looks for orphaned groups started since it, for ten minutes. For any detaching call, the folders the command `cd`s or `pushd`es into count as well as the hook's `cwd`.
- **Interpreters in app bundles are not desktop apps** (section 11). `scan` skipped any command containing `.app/Contents/`, which is every Homebrew Python (`.../Python.app/Contents/MacOS/Python`). Now only app bundles under `/Applications` (not Xcode's toolchain under `Contents/Developer`) and anything under `/System` are skipped.
- **Scripts are read** (section 4). An agent's poll written into a script (`bash /path/poll.sh`) was not recognised as a wait, so its polling CPU (about 1 %) read as busy in some windows and not in others. A small regular file run by absolute path is now read (never run) and judged with the command; a script that runs itself ends (a stack overflow would abort a hook, found by fuzzing).
- **A wait's CPU counts above 10 % of a core** (section 4, replacing "a wait's own CPU is not activity"). Reading scripts showed 230 sample scripts that wait for their own jobs (`make & wait`); their work would have been discounted. Polling costs 1 to 3 %; under 10 % a wait's CPU is still the poll, above it the work inside the wait counts.
- **A `for` loop with `sleep` is a wait only if it can end on a condition** (`break`, `exit`, `return`). Without one it is a rate-limited batch doing work between sleeps.
- **Stopped processes are named**. A member stopped by SIGSTOP or ctrl-Z is recorded at each sample and shown in the evidence block, with the hint to send SIGCONT or kill it. Kill works on a stopped group (TERM stays pending, KILL ends it).
- **Narrower hints**: a final summary from an unknown runner no longer suggests JavaScript flags (jest `--forceExit`, `vitest run`, mocha `--exit`, karma `--single-run`, else "something it opened keeps it from exiting"); a command whose last step is `sleep` after `&&` or `;` says it is waiting out a timer, but not when the sleep reads a pipe (`grep -r . | sleep 600`: the grep is blocked, not finished).
- **Small fixes**: a group never sampled shows "not sampled yet" instead of a 499038 hour idle time; `vigil stale` leaves snoozed groups out; the scenario tests scope `vigil stale` to their own session (an unscoped stale reported a live agent's task and failed them).
- Checked and unchanged: 17,884 files and 1.66 million lines of shell, Makefile and YAML from the three sample folders through every command reader, no panic, slowest 24 ms (a pathological input); kills of a stopped worker, a TERM respawner (its new child included), a FIFO deadlock and a zombie's parent left no survivors; `tsc --watch` got the watch-mode hint; a 45 s heartbeat and a CPU batch with 20 s sleeps were never reported.

Third and fourth adversarial runs, 6 December 2026: two more passes at the real 30 s period with the hooks installed globally, aimed at the second run's fixes, on `cloned_sample_projects`, `Sample_Probatio_Beyond` and `Sample_Probatio_Separate`. 25 workloads (a 50 s heartbeat, a CPU-heavy `grep -r` poll over linux, a retry loop for a port that never opens, a poll in a script run by a relative path, a worker stopped then continued, unittest passing then hanging on a thread, a `sleep` after another step, detaches from background and foreground calls in one folder, a delayed detach, `cd "$D"` in a subshell, `pushd`, a `setsid` daemon that moves to `/`, a process carrying another session's id, `grep -r` waits on folders with and without a writer, `timeout 600 sleep 15m`, a server whose log says "passed", and a process that execs into another program). Every sample repository was unchanged afterwards; every group was killed through Vigil with no survivors. Each change has a test.

- **A detached child belongs to the call that started it** (section 2). A background call's pending record claimed a later foreground call's worker in the same folder and gave it the first call's command and purpose (and so a server hint for a sleeping worker). A call's own children are now registered before older records are settled. Start times cannot split two calls when the first one's child starts late (`sleep 8 && nohup server &`, then another call): its server started during the second call and was taken by it. Each pending record now keeps the pre-tool hook's pid as a mark: pids are handed out in order, a call's children share its shell's process group, so a group belongs to the latest call whose mark is at or before its number (around the 99999 wrap). Records without a mark fall back to start times.
- **This session's id is proof** (section 2). Every process started from a Bash call inherits `CLAUDE_CODE_SESSION_ID`; Vigil reads it from `KERN_PROCARGS2` (platform binaries such as `/bin/sleep` hide it). A child carrying this session's id is the session's even after `chdir("/")`, and a `setsid` daemon, which leads its own group and so was never "left behind", is now registered. Another id is not taken as proof against: the variable is fixed at exec and need not follow `/clear` or a resume.
- **`grep -r` waits read the folder's files** (section 4). The cannot-arrive check took the folder entry as the file: its modified time changes only when entries come and go, and no process holds a folder open for writing, so a wait on a log folder being written to was reported cannot-arrive (the old watcher delivered it; the wait completed four minutes later). Now the newest change of anything inside (up to 20,000 entries, else not judged), writers of any file under it, and the pattern in its files (up to 8 MiB) decide.
- **Relative paths follow the command's `cd`s** (section 4). `cd sample && until grep -rq X .` judged `.` against the call's own folder, and `cd w && bash ./poll.sh` was not read as a wait. Paths in waits and scripts now resolve from the folder after the command's `cd`s; a `cd "$D"` makes them unknown and not judged.
- **Narrower hints**: unittest (`Ran 3 tests in`), pytest (`2 failed in`) and `go test` (`ok <tab>pkg`, `FAIL<tab>`) summaries are recognised; a group that listens counts only a test runner's own summary lines, not "passed" or "compiled successfully" from a server's log; a group whose only work is `sleep` (with shells around it) names it and when it ends (`all it runs is sleep 15m, which ends in about 13m21s`).
- Checked and unchanged: a 50 s heartbeat never reached a minute idle; a CPU-heavy `grep -r` poll at 38 % of a core over 7,179 files was reported cannot-arrive; a retry loop for a closed port got the wait hint; the stopped note cleared after SIGCONT; a process that exec'd was killed by pid and start time; 300 pending records cost 0.14 s per hook call.

Windows, 8 December 2026 (sections 2, 4, 7, 13 and 14), from a study of how Claude Code 2.1 runs its shell tools there and from the Windows scenario tests:

- **The group is the console** (sections 2 and 14). Windows has no process groups, and the process tree does not hold: a program Git Bash starts is the child of a short-lived stub, so Windows shows it as an orphan from its first moment (seen: three `sleep` of one task, each with a different dead parent). What every process of one tool call shares is its console: Claude Code starts each shell without a window, which gives the call a console of its own, and children stay attached to it, also after `nohup` or `&`. A group's number is the pid of the console's creator (the parent recorded for its `conhost.exe`), the call's shell; when it exits the number stays, as a leaderless group's does on Unix. If the creator is not attached to the console (Windows Terminal) or its pid was taken by a later process, the host's pid stands in. A process with no console is a group of its own, except Git's `bin\bash.exe` launcher, which joins the console its child made. A parent that is gone, or younger than its child, reads as 1.
- **A task is found by its output file, as on macOS** (section 14, which had "output path from the hook"). Claude Code hands the task file to the shell as its standard output (Bash) or redirects into it (`cmd /c "... > file"`, PowerShell), so the standard output and error of each process are read from its process environment block and looked at through a duplicated handle. A query on a handle whose owner is blocked in a synchronous call on it waits as long, so each look runs on a thread of its own with 300 ms; a handle that does not answer is taken for a pipe and not asked again.
- **Who holds a file** (section 4, cannot-arrive) comes from Windows' own list of pids per file; write access is read from the holder's handle table. No process's handles are walked to find holders.
- **The byte counter is all I/O** (section 4): files, pipes and sockets, where macOS counts storage. A process that writes only its own log is busy through it, so files other than standard output are not listed. For a wait command, under 1 MiB a sample is its polling: each program Git Bash starts reads about 2.4 KiB as it loads, and a new member's whole count is its first delta.
- **A kill ends every process at once** (section 7). There is no TERM; the job-object plan of section 14 was not needed, since the group is known from the console. Members started meanwhile are looked for again, up to three times. The console host is not a member.
- **Calls are told apart by time, not by pid** (section 2): Windows does not hand pids out in order, so pending records carry no mark there.
- **Unmarked groups** are only a console's leftovers (its creator gone) inside a project folder: every windowed program is a group of its own with no parent to speak of, and must not be offered for killing.
- **PowerShell calls** are registered, watched and killed like Bash calls. PowerShell is not read as a language: only `Start-Process` without `-Wait` counts as detaching, and waits written in it are judged by CPU and bytes alone.
- **A task recorded in its first moments** can carry the launcher's own pid as its group. When nothing is left under the recorded number while a process still holds the task file, the group is found again.
- **Paths** (section 13): the state folder is `%LOCALAPPDATA%\vigil`, the same from Git Bash and PowerShell. Paths in Bash commands (`/c/x`, `/tmp/x`, `C:/x`) are turned into the form Windows reports, and compared without case.
- **Found by a run in a real session** (8 December, 22 tasks started through Claude Code's own tools in a game engine's folder, a sub-agent's among them). The console host was listed as a process, so a call whose shell had gone left two "detached" groups, one of them the host: hosts are no longer listed. `vigil scan` registered Vigil's own watcher as a task: its arguments were read as a shell line, which drops the backslashes of `C:\...\vigil.exe`; they are now compared as they are, and the scan also skips whatever started it. A file deleted while open (NTFS keeps it under `$Extend\$Deleted`) counts as deleted. The orphan note no longer names launchd on Windows.
- Not done on Windows: bytes on an open connection (`GetPerTcpConnectionEStats` needs an administrator), the environment or handles of elevated processes, and 32-bit Windows.

Stale processes said sooner, 8 December 2026 (sections 4, 8 and 12), the maintainer's decision after the Windows run: the reason for Vigil is that agents left idle shells and processes for a person to find and close, and under the rules above such a group was first mentioned after 45 minutes.

- **A leftover is first reviewed after five minutes** (section 8): ten idle samples, and as long in time. It is asked again every 45 minutes while it stays idle. A group still inside the time its owner gave with `vigil expect` is not a leftover. Servers of a live session and kept or snoozed groups are exempt as before.
- **The Stop hook holds the main agent back once** (section 12). When the main agent stops, no watcher runs, and a check-in is due, the hook answers `{"decision":"block"}` with the check-in as the reason, so the agent decides before it goes quiet. Each finding is told once, as on every other channel, so a second stop passes. Sub-agent stops are not held: what they leave is the main agent's to decide.
- **A busy neighbour delays cannot-arrive, it does not cancel it** (section 4). The 6 December rule (no report while another group of the session is busy) hid a dead wait for as long as any unrelated task kept working: seen with a wait on a file nothing wrote, silent for seven minutes beside a download. The wait is now held for ten samples of its own idleness, then reported with "another task of this session is busy and may still be its producer".
- **One idle sample is enough when it measured the whole time** (section 4). "Idle for a minute" needed two idle samples; with no watcher, samples come only with hook calls, and a session that stopped beside a task idle for 76 s (one sample) was not held back. The counters are compared with the last sample's, so a single sample taken two periods after the last activity has seen the whole stretch.
- **The idle clock starts at what is known, not at the first look** (section 4). A group first sampled late (the registering hook takes no sample) had "last active" set to that moment: a task idle for 73 s read "active 2 s ago" as the agent stopped, and was not held. The first sample now dates the last activity at the latest of the registration, the newest member's start and the last write to its output.
- **Stopping beside running work with no watcher is held back once** (section 12). After the agent stops no hook runs, so nothing can say that a task went idle: seen twice, a shell idle for 12 and for 8 minutes until the user wrote. When nothing is due yet, tasks the main agent waits on still run, none of them kept, and no watcher runs, the Stop hook blocks once for that set of tasks and asks for a kill or for `vigil watch` in the background.
- **A trickle of bytes is not work on Windows** (section 4). The counter there holds device and socket traffic too: a quiet `ping` moves 47 bytes a second and read busy for good, so it was never a leftover. Under 128 bytes a second of the sample's window does not count; output growth, CPU and new connections do, as before. A process that only appends a short line to a log of its own now and then reads idle there.
- **The session start line says what is running now, with the time** (section 12). It lists this session's watched groups, so a resumed session knows what it left. It also differs from one start to the next: Claude Code showed the line on the first start of a session and on none of three later resumes, though the hook ran each time; a second tool's line was shown only when its text had changed. That it leaves out text identical to what the conversation already holds is an inference, not documented.
- **A plain-looking call can leave a process behind** (section 2). Only calls that read as detaching (`&`, `nohup`, `Start-Process`) were searched for what they left: `node -e "spawn(..., {detached: true})"` and `cmd /c "start /b ..."` each left a ping that no hook registered (a scan found one, as unmarked). After every returned shell call, an orphan started since the call began that carries this session's `CLAUDE_CODE_SESSION_ID` and is in no group is registered as the call's leftover. The folder alone is not proof for such a call. Only since the call began, because Claude Code's own helpers (MCP servers) carry the id too and start with the session; the pre-tool hook notes each call's start under `calls/`.
- **Calls sent together on Windows** (section 2). With no pid marks a call's window ends in the second the next call began, and calls sent in one batch begin in the same second: a child carrying this session's id is taken by the first call that sees it, whatever the window's end. Its purpose may then be a sibling call's; its owner and session are right.
- **The server hint** is not given when the last output says ready, listening or started. On Windows the signal is shown as "I/O", not "disk".
- Windows: a process started after the cached process table was read is read anew (a test that asked about its own child within 250 ms of another read got nothing).
- The macOS scenarios have not been run against these rules; the three new Windows scenarios (`an_idle_task_nobody_waits_on_is_reported`, `a_busy_task_delays_cannot_arrive_but_does_not_hide_it`, `stopping_with_an_idle_task_is_held_back_once`) have no macOS form yet. (Done on 8 December, see the last entry.)

Housekeeping, 8 December 2026 (sections 11 and 14), found on the first macOS run after the Windows work: after a reinstall a watcher and an MCP server of another session kept running the old build unnoticed, `vigil list --all` listed over 100 groups that had ended up to 42 hours before, and two test servers whose worktree had been deleted had run for 12 days unseen. The maintainer asked for each to be fixed.

- **`vigil list --all` shows a day** (section 11). Groups that ended (gone, or a Monitor finished or expired) show for 24 hours; older ones are counted in a note. `--since <duration>` (`since` on `vigil_list`) sets the window and wins over `--all`. Records are still kept as section 13 says.
- **An older build is named** (section 11). `vigil list` (a note, and `notes` in JSON) and `vigil ready` (its summary) say which Vigil processes run a program file that was replaced or deleted since they started: a watcher picks up the new build at its next start, an MCP server with its session. File times cannot tell this: a copy keeps the source's modified and birth times (macOS clones them, `cargo install` included), and the status-change time moves with no new file (seen: 35 minutes after an install, no extended attributes). So the file is the one the process has mapped (section 14: macOS `PROC_PIDREGIONPATHINFO2` from address 0, cross-checked with `proc_pidpath`): its device and inode against the file at its path now, and its link count. Not read on Windows, which refuses to delete a running program's file.
- **A deleted program is reported wherever it runs** (section 11, scan). An orphaned group with a member whose program file has no names left is registered as `unmarked` even outside every project folder: nothing can start it again, so it is a leftover by any reading. Reported only, as for every unmarked group; `--unowned` to kill.

Parity, 8 December 2026 (sections 14 and 15), after the housekeeping above:

- **The stale-sooner rules are tested on macOS.** The Windows scenarios for them have macOS forms: a leftover reported after ten idle samples, a busy neighbour that delays cannot-arrive without hiding it, the Stop hook holding the agent back once for a watcher and once for the check-in, one late sample enough to hold a stop, and the leftover of a plain-looking call (a new fixture, `leave.c`: a child in a session of its own, carrying the session id; a compiled fixture, since macOS hides the environment of its own binaries). All pass unchanged: the rules needed no macOS fix.
- **Not ported, by nature**: the trickle rule is Windows' (macOS counts storage bytes only, so a trickle through a device is never activity there); PowerShell; stopped processes (Vigil reads SIGSTOP on macOS and has no form of a suspended process on Windows); old builds and deleted programs (`sys::program` reads nothing on Windows). Kill is tested in each OS's own form (TERM then KILL; all members at once).
- **Left for the next Windows run**: busy by proxy (a parent waiting while a child in another group writes the same output) has no Windows scenario, and the OS layer's "deleted while open" for a file is not checked there. The `--since` list scenario was ported; it reads records only.
- **Linux is left to forks** (section 14).

The Windows run after it, 8 December 2026 (sections 11, 14 and 15): the pulled build passed its checks and tests on Windows unchanged; three things were added.

- **An older build is named on Windows too** (section 11). This supersedes "Not read on Windows" above. Windows refuses to delete a running program's file but lets it be renamed, and that is how a reinstall replaces it there (seen: `vigil-mcp.exe`, held open by a session, renamed away so `cargo install` could write the new one). The process then reports the file's new name (`QueryFullProcessImageNameW`) while its parameters keep the name it was started under (`ImagePathName`); the file it runs is identified by volume serial number and file index and compared with the file now at the starting name. Another file there is "replaced". No file there (the file or its folder was renamed) is not claimed as deleted: nothing is said, and the scan's deleted-program rule stays macOS only.
- **Busy by proxy has a Windows scenario**: a parent waiting while a child with no console (a group of its own) does the work, found through the shared output file (a new fixture shape, `proxy`).
- **Deleted while open is checked** in the Windows OS layer: a file removed while a process writes to it is shown as unlinked.
- **A task is its shell, not the child that left it** (section 3). The new scenario failed one run in three: a task is found through whoever writes its output file, the first such process in pid order was taken, and Windows hands pids out in no order, so the task was at times recorded as the console-less child and its shell's group went unwatched. When the process found has a parent in another group that writes the same output, the parent is taken (a few steps up at most). On macOS, where pids rise, the shell already came first. A first attempt, the earliest-started writer of all, was dropped: it read the open files of nearly every process of the user at each resolve, slow enough to throw other scenarios' timing.
- **A scan does not take a process in its first moment** (section 11, scan). A process caught before it is attached to its console reads as a group of its own on Windows. `vigil scan | head -5` registered its own `head` as a task about one run in forty, because a foreground call's output is a task file too and `head` held it (first seen on 8 December and not reproduced then; the guard added that day, the scanner's own ancestors, did not cover a sibling). A lone process under one second old whose parent is in another group is left for the next scan (three seconds also hid a child that has no console by design from the busy-by-proxy scenario). After the change: none in 120 runs.
- **Scenario timing** (section 15). Four Windows scenarios depended on a machine fast enough to look before a fixture's few seconds ran out; they failed about one run in six once more scenarios ran beside them, and were given room (comments in `tests/scenarios_windows.rs`). Sample times are whole seconds, so two looks a few milliseconds apart on either side of a second count as a one-second window; that matters only with the tests' one-second period.

Four small things from an adversarial run on Windows, 8 December 2026 (sections 5, 11 and 12). Every check-in in that run was right; these were beside them.

- **A wait on a file named with a variable is judged** (section 5). `until grep -q X "$TEMP/out.log"` was reported as idle but never as cannot-arrive, because a file name holding `$` was not read. `$NAME` and `${NAME}` in a grep wait's file names are now read from the environment of the waiting group's own processes. Left unjudged as before: a name the command sets or mentions as a word (`L=...`, `for L in`), a name that environment does not have, and anything else after a `$` (`$(...)`, `$1`, `${X:-y}`). macOS does not show the environment of its own binaries, so there a variable is read only where the OS allows it.
- **A scan leaves a foreground call in flight alone** (section 11, scan). On Windows a foreground call's output is a task file too, so a call running beside a scan was registered as a task for the seconds it lived. Where the hooks work a background task is registered by its own hook as it starts, so an unknown task file whose processes started during a foreground call of its session that has not returned is that call. What started before the call is still found: a session whose hooks cannot register tasks keeps the scan as its fallback.
- **A child found by the scan has its task's owner** (section 11, scan). A group that writes a known task's output was registered with no owner (listed as "unknown"); it takes the task's agent, and its purpose names the task.
- **A malformed session id is an error** (section 12). `vigil list --session ../x` and `vigil stale` with one said "nothing watched"; they now say it is not a session id, as `vigil watch` did.
- **Told once that it cannot complete, not again that it is idle** (section 6). Found while checking the fixes above: the watcher reported a wait as cannot-arrive, and a moment later the Stop hook reported the same wait as waited-on-and-idle. A hook judges without reading other processes' open files, so it does not see a wait as one that cannot complete and gave the weaker finding under its own key. A group already told as cannot-arrive is not reported as idle. The other order is unchanged: idle first, then cannot-arrive when that becomes known, is new information.

The macOS run after it, 8 December 2026 (sections 5 and 15): the pulled build passed its checks and tests on macOS, but the scenarios for the Windows run's shared changes had no macOS forms, and one change did nothing on macOS.

- **A variable is read from Claude Code when the shell hides it** (section 5). This completes "a wait on a file named with a variable is judged" above. macOS hides the environment of its own binaries, and every shell Claude Code runs (`/bin/zsh`, `/bin/bash`, `/bin/sh`) is one, so on macOS no such wait was ever judged. When no process of the group shows its environment, the variable is now read from the nearest ancestor of the same user that does (Claude Code, for a Bash call), at most eight steps up. That value is a likely guess, not the shell's own (a call can set or change a variable on the way), so a file it names that does not exist is not judged, and the answer names the process the value came from. An ancestor that shows its environment without the variable leaves the wait unjudged.
- **The Windows run's shared changes are tested on macOS**: a scan leaving a foreground call in flight alone, a child found by the scan having its task's owner, a malformed session id, told once that a wait cannot complete and not again that it is idle, and the variable wait in three forms (judged through an ancestor, not judged when the borrowed value names no file, not judged when no environment has the variable). A new fixture, `launch.c`, stands in for Claude Code: a compiled program, so its environment is shown, that starts the shell in a group of its own and does not keep the task's output open (one that did would be taken for the task by the rule in section 3).

From a live multi-agent project, 9 December 2026 (sections 4, 5, 10, 11 and 12): the lead of a day of parallel lanes reported four costs, and the maintainer's own note: Vigil "should alert only when watched shells are done yet keep going stale", not on clean finishes. Each change has a scenario on macOS and on Windows.

- **A clean finish wakes no one** (section 10). When everything a hand-started `vigil watch` watched had ended cleanly it exited ("nothing left to watch"), and Claude Code's completion notice for it woke the lead for nothing, six or more times in one day; each task's own notice had already said it ended. Started by hand, the watcher now stays for the session, sleeping a period at a time while nothing is watched, and ends only with a check-in, a kill that left survivors, or the session's end. A `run_in_background` task has no way to end without waking the agent, so staying is as far as the host allows; the session start line tells the agent not to wait for it.
- **The hook form** (sections 10 and 11). `vigil hook watch` is the watcher run by Claude Code as a command hook with `asyncRewake` (Claude Code's docs, 9 December: such a hook runs in the background; exit code 2 wakes Claude at once, even when the session is idle, with the hook's standard error as a reminder; its `timeout` is still enforced). The entry goes on PostToolUse (matcher `Bash|PowerShell|Monitor`: background work starts there, and a foreground wait right after it would otherwise go unwatched) and on Stop (the agent goes quiet there). One watcher per session, by the existing lock: a hook call that finds one running exits 0 at once. A sub-agent's hook call starts none, as check-ins are the main agent's. It exits 0 in silence when all it watched ended cleanly (after the same two empty rounds as before), or when its session ended; 2 with the check-in when one is due, or when a rule kill left survivors. Successful rule kills (section 9) need no decision: they go with the next check-in instead of waking anyone, by hand or by hook. While the main agent has stopped waiting on a sub-agent the watcher keeps going, since the sub-agent's shells may start after it looked.
- **Its time limit**. The entry's timeout is a day (`86400`); the watcher ends itself five minutes before (`--for` sets another limit). If shells of the session still run unkept then, it exits 2 naming them, since nothing watches them while the agent is quiet; if all that runs is kept, it ends in silence. The next shell call or stop starts a new one. Claude Code documents no upper bound for `timeout`; if it caps it lower, the watcher is ended without a word, and the next hook call starts another.
- **Which form is installed** (section 12). The session start line, the PostToolUse nudge, the Stop hook's "no watcher" hold and each check-in's last line tell the agent to start `vigil watch` by hand; with the hook form they must not. Hooks run in parallel, so a lock the hook form's watcher takes at the same Stop cannot tell the Stop hook. Instead the hooks read Claude Code's settings files (read only): `$CLAUDE_CONFIG_DIR/settings.json` (else `~/.claude/settings.json`) and the project's `.claude/settings.json` and `.claude/settings.local.json` (`$CLAUDE_PROJECT_DIR`, else the hook's `cwd`). A command hook there with `asyncRewake` that runs `vigil hook watch` is the hook form. Managed settings and plugins are not read: there the agent is told to start a watcher by hand, and the second watcher is refused by the lock.
- **One finding, one teller, also at the same moment** (section 5). The hook form's watcher and the Stop hook start together, and both could tell one finding before either marked it told. Delivering now claims the finding's record with an exclusive create: only one caller tells it.
- **A cargo waiting on a lock is busy by proxy** (section 4). A cargo whose last output line was `Blocking waiting for file lock on build directory` was reported idle: it waits on another cargo. When a group's last line says so (any lock: `package cache`, `artifact directory`; colour codes ignored), the user's `cargo` and `rustc` processes outside the group, with what they started (build scripts, linkers, test binaries), are taken as the possible holders. Their CPU and bytes are compared from sample to sample, and work over the usual floors makes the waiting group busy. When the wait is first noticed there is nothing to compare with, and a holder that exists is given one sample. With no possible holder the check-in says "waits on a cargo lock nobody holds"; with holders that are idle too it names them and says so, and the narrower hint says to decide on the holder first. Which lock a cargo holds cannot be read, so any busy cargo of the user's counts as the holder. `VIGIL_CARGO_NAMES` (tests) replaces the names, since the cargo that runs the tests holds a lock of its own.
- **A sub-agent does not end while its shells run** (section 12). Twice a sub-agent ended "waiting on background work", with no report and its runs unfinished, and nothing wakes a sub-agent that has ended. When a sub-agent stops while groups it started (its own agent id) still run, the SubagentStop hook blocks once with them named, and tells it to wait for them with one blocking call or kill them, then report; or to `vigil keep` one that must outlive it and say so. Not when the stop follows a stop hook's block (`stop_hook_active`), not twice for the same set, and not for groups it kept or gave an expectation. The `background_tasks` list is the whole session's, so a group counts as the sub-agent's by its record, and as running by its processes or a `running` entry of that list.

From a two-day run of nine-agent waves, 10 and 11 December 2026 (sections 4, 5, 11 and 12): the lead reported four costs, and a fifth was seen live on Windows while they were fixed. Each change has a test that fails without it.

- **A wait beside its owner's running task is busy** (section 4). A lane agent started a batch in the background and waited for the summary file the batch writes as its last step; the wait was called cannot-arrive at 11 s and at 1m07s while the batch compiled, and each time the lead's stop was blocked to ask. The 8 December hold (ten samples while another task of the session is busy) did not hold, for two reasons found here: a Monitor is never sampled, so its idle clock read decades and the hold never applied to one; and a file that already existed from an earlier run (its pattern absent, unchanged for an hour) passed the "still for two periods" test in the wait's first seconds. Now: while the agent that started the wait has another live task of its own, the wait is busy, with no check-in of any kind, until that task ends. That is a sub-agent's own tasks for a sub-agent's wait, and only the tasks the main agent itself started for the main agent's wait: in a session of nine sub-agents one of them is always running, and holding the main agent's waits beside any of them would hide a dead one for hours, against the 8 December decision that stale processes are made noisy (ruled by the lead on 11 December). A wait whose owner is not known is held by nothing. Monitors and other waits do not count as producers unless a wait is working; a task not yet found counts for its grace minute. `vigil list` shows `busy, beside <id>`. Across owners the 8 December rule stays: a busy task of another agent delays cannot-arrive by ten samples of the wait's own quiet (five minutes), and the check-in then says another task of the session is busy and may be its producer. A Monitor's quiet time is its age.
- **Never cannot-arrive while young** (section 4). A wait younger than six sample periods (three minutes) is never reported as one that cannot complete; `VIGIL_CANNOT_ARRIVE_AFTER` sets it. This also covers a producer that has exited: its wait is reported once old enough.
- **Polling is a finding** (sections 5 and 12). A reviewer sub-agent made 35 short wait loops, one model turn every two and a half minutes for an hour and a half, and the owner saw it before the lead; each wait alone looked healthy. The PostToolUse hook counts, per agent, every foreground shell call that is a wait, a timer (a command that starts with `sleep` of 10 s or more, or PowerShell's `Start-Sleep`) or a remote watcher and returned within `VIGIL_POLL_SHORT` (5 minutes), and every timer put in the background. From the `VIGIL_POLL_COUNT`th (4) within `VIGIL_POLL_WINDOW` (30 minutes), the agent is told in that hook's context, at each such call: "this is your Nth short wait ...: start one wait in the background (run_in_background) that ends when what you wait for is done, then end your turn; you will be told when it ends." The main agent gets a `polling` finding once per sub-agent and session, through every check-in channel, waking it like any other. Its own polling is told to it at the call only. One wait in the background is the way to wait and is not counted, and no text names a token figure.
- **Remote watchers are busy** (section 4). `gh run watch` and `gh pr checks ... --watch` (in command position, `gh.exe` too) sleep between network calls and print little, so they read idle after about a minute while what they wait for runs on another machine. They are busy, without `vigil expect`, until they exit or until `VIGIL_REMOTE_WATCH_LIMIT` (2 hours) from their start; past it they are judged like any task, and the check-in says the limit has passed. `vigil list` shows `busy, remote watcher (gh run watch)`.
- **A task whose shell exited is not waited on** (sections 4 and 5). Seen live on Windows on 11 December: a sub-agent's task whose output already ended with Claude Code's `[exited with code 0]` was brought to the lead as waited on and idle, 1m27s after it exited, and its group was found gone half a minute later. Two changes. The line Claude Code adds to the end of a task's output when its shell exits now ends the task as a notification does (a sub-agent's notifications never reach the hooks): no cannot-arrive, waited-on or past-expected finding, only a leftover review if something it started still runs, saying how the shell exited; `vigil list` adds `shell exited <code>` to the state. And a process older than every recorded member of a group is not its member unless it was recorded: the record showed no CPU or bytes at all for what was still counted alive, and on Windows, once a task's shell has exited, an older console whose creator once had the same pid can take the group number (the number is a pid, and pids are reused). That second cause is an inference from the record, not reproduced.
- **A sub-agent is held only for shells that will not wake it** (section 12; replaces the reason of the 9 December hold). In Claude Code 2.1.x a sub-agent that ends its turn while a background task of its own runs is resumed by that task's notification: seen all through 10 and 11 December, agents started one `gh pr checks --watch` in the background, ended their turn and were resumed when it exited. The hold told such an agent "nothing will wake you" and to wait with one blocking call, which cost every agent that waited the right way one more turn and contradicted the polling text. Now the SubagentStop hook does not hold for a shell listed `running` in the stop's `background_tasks` (by its task id) that Vigil does not judge idle (as a waited-on group is judged) or unable to complete. It holds once, as before, for a shell the agent started that is not listed as running (a detached leftover, or what a task whose shell exited left behind: its end wakes nobody) and for a listed one that is idle or cannot complete (it may never end). The text names each with which of the two it is, and says: `vigil kill` one no longer needed, `vigil keep` one that must outlive the agent (and say so in the report), `vigil expect` one that is only slow; to have the result of one kept running, start one wait in the background that ends when it does, then end the turn; not a loop of short waits. The hook samples the shells it judges, as the Stop hook's check-in does. The input has no field that tells a listed task's owner; the task id matched against Vigil's own record of who started it is the signal, as in the Stop hook's waiting record.
- **The macOS dead-producer scenario on a loaded runner** (section 15). It failed on main once: the wait's own poll loop read as active on disk in the sample that reported it. The scenario now waits for a sample in which the wait reads idle, as its Windows form already did; what it asserts is unchanged. The floors were not changed.

From a field report and code review, 17 December 2026 (sections 3, 4, 5, 6, 11, 12, 13 and 14):

- **Process-tree sensor** (section 4). Before a task is called idle, CPU, I/O, and open output/writable files are summed over the group and its entire live descendant tree (children, grandchildren, and sub-groups they lead, capped at 512 processes). Scripts that redirect each step to its own log file while a child spawns a busy grandchild (such as `bash -> cargo -> rustc`) stay busy directly without waiting for a rescan. On Windows, `GetFileType` short-circuits pipes and non-disk handles before spawning an inspection thread, keeping per-process sampling fast without walking every handle. `vigil kill` also signals descendant sub-groups.
- **`expect` whole-length prompt, `+<duration>`, and clock deadline** (sections 5 and 6). The check-in's `decide:` line now states `expect <duration>: the run's whole length, from its start; +<duration> from now`. Passing `+<duration>` (e.g. `vigil expect <id> +12m`) sets the expectation to that long from now, and the answer prints the new deadline as a UTC clock time (and warns if a plain duration is already past).
- **Fast, bounded `list` and `stale`; dead findings; `idle_secs` duration** (sections 5, 11 and 13). `sample_scoped` skips already-gone records before attempting output resolution (previously dead `pgid == 0` groups triggered repeated full-table handle lookups on every `list`/`stale`), Windows output resolution uses `NtQueryInformationFile` holder pids directly, and `scan_in`, `dir_state`, `holders_under`, `file_holders`, and macOS `network_active` probes are time- and count-bounded. Polling findings die with their sub-agent (`SubagentStop` / completion notification), with their session (`SessionEnd` / dead host pid), and once the polling window expires; `list` and `stale` trigger throttled pruning of ended sessions. `Activity::idle_for` returns `0` when never sampled (`last_active == 0`), fixing `idle_secs` returning the Unix epoch clock on polling and unsampled monitor findings.
- **UTF-8 safety and PowerShell wait fixes** (section 12). Fixed non-ASCII byte slicing panics in PowerShell `$env:` expansion and Windows environment block matching; added `<# ... #>` block-comment and `@'...'@`/`@"..."@` here-string handling; fixed `Start-Sleep -Milli` prefix abbreviations, `do { ... } until` requiring a sleep or file-wait condition, and recognition of `Receive-Job -Wait` and `[Threading.Thread]::Sleep(...)`.
- **Linux support and wall-clock-safe identity** (sections 3 and 14). Aligned section 14 with the `/proc` + `pidfd` Linux backend and keyed Linux process identity on `boot_id` + monotonic `/proc/<pid>/stat` field 22 (`starttime`) so wall-clock steps do not mark live sessions ended.
- **Antigravity (AGY) host fixes** (sections 10 and 12). `normalize_agy` now reads background task ids and log paths from AGY tool responses (structured or text) and `IsDaemon: true` calls so background commands are registered (and when no log path is provided, `activity::resolve` matches the live process by start time, command line, and working directory); PowerShell's prefix call operator `&` is no longer read as a POSIX background detach; nudges and watcher reminders use host-neutral wording ("in the background") instead of naming `run_in_background`.
