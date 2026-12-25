# Changelog

## Unreleased (2026-12-26)

### Added & Hardened (vNext Evolution, Velum v0.3.6 & Adversarial QA)
- **Session/Hook Detection, Fencing Kill & Shared Suite Conventions:** Hardened AGY/Claude hook session tracking and fencing kills, added per-call `project_root` (refusing `$HOME`/system/drive-relative roots), compact-by-default MCP output (`verbose: true` opt-in), and 5-state `health` in `vigil ready --json`.
- **MCP Framing, Modularity & Embedded `Velum v0.3.6` (`src/velum/`, 7 files, `stamp=b8c02bd0...`):** Retains an `8 KiB` prefix on oversized `>4 MiB` MCP lines to echo top-level primitive `"id"` in `-32600` responses, splits integration tests strictly `<500` executable LOC, and passes `velum embed-check src/velum` at `Velum v0.3.6` (`179` tests).

## 0.4.0 (2026-12-18)

From a field report and code review:

- **Process-tree sensor**: CPU, I/O, and open output/writable files are now
  summed over every live descendant process under a watched group (children,
  grandchildren, and sub-groups they lead, capped at 512 processes), so a
  script that redirects each step to its own log while a grandchild compiles
  stays busy instead of firing false idle check-ins. `vigil kill` also signals
  descendant sub-groups. On Windows, `GetFileType` short-circuits pipes and
  non-disk handles before spawning an inspection thread, keeping sampling fast.
  Updated the separate-group child scenarios to assert direct busy state while
  still checking explicit `vigil scan` attribution.
- **`expect` clarity, `+<duration>`, and clock deadline**: the check-in
  `decide:` line states that `expect <duration>` is the run's whole length from
  its start and `+<duration>` is from now; `vigil expect <id> +12m` (and MCP
  `vigil_expect`) adds 12 minutes from now; the answer prints the new deadline
  as a UTC clock time (and adds `deadline`, `deadline_unix`, `expect_secs` to
  the JSON answer).
- **Fast bounded `list` and `stale`, dead findings, and `idle_secs`**:
  - Skipped already-gone `pgid == 0` groups before resolution (fixing repeated
    full-process-table handle scans that hung `vigil list` and timed out
    `vigil_stale`), resolved Windows task outputs via kernel file-holder pids,
    preloaded live activities once instead of O(N^2) disk reads, and added time
    bounds to `scan_in`, `dir_state`, `holders_under`, `file_holders`, and
    network probes.
  - Polling and monitor findings now die when their sub-agent ends
    (`SubagentStop` or completion notification), when their session ends
    (`SessionEnd` or exited host process), or when the polling window expires.
    `vigil list` and `vigil stale` run throttled pruning of old ended sessions.
  - `Activity::idle_for` returns `0` when never sampled (`last_active == 0`),
    fixing `idle_secs` returning the Unix epoch clock on polling findings.
- **Non-ASCII byte-slicing fixes**: fixed panics on non-ASCII text in
  PowerShell `$env:` variable expansion (`shell_ps.rs`) and Windows environment
  entry matching (`sys/windows.rs`), and tightened drive-letter checking in
  `paths.rs`.
- **PowerShell wait and timer fixes**: handled unambiguous `Start-Sleep`
  prefixes (`-Milli`, `-Mi`, `-Sec`), required a sleep or file-wait condition
  for `do { ... } until` loops (including Allman multiline layouts) so retry
  loops like `do { cargo test } until` are not misread as waits, skipped
  `<# ... #>` block comments, `@'...'@`/`@"..."@` here-strings (including
  `$x=@'...'@`), and backtick-escaped quotes while keeping `Bash` tools and
  Bash `\"` strings / heredocs on the POSIX parser, and recognised
  `Receive-Job -Wait` and `[Threading.Thread]::Sleep(...)`.
- **Linux identity and specification**: keyed Linux process identity on
  `/proc/sys/kernel/random/boot_id` and monotonic `/proc/<pid>/stat` field 22
  (`starttime`) so wall-clock steps (`btime` shifts) no longer mark live
  sessions ended; updated `SPEC.md` section 14 to match the Linux backend.
- **Antigravity (AGY) host fixes**: extracted background task ids and log paths
  from AGY tool responses and `IsDaemon: true` calls so background commands are
  registered, resolving log-less daemon tasks by live unclaimed process start
  time (including `PreToolUse` start timestamps and a 15 s lookback for
  `WaitMsBeforeAsync`), command line (supporting Windows quotes, backslashes,
  relative paths, and `&`), and working directory; stopped treating
  PowerShell's prefix call operator `&` as a POSIX detach; replaced Claude
  Code-specific `run_in_background` wording in nudges and check-in reminders
  with host-neutral phrasing.
- **Storage safety**: added Windows transient rename retry (`os error 5`/`32`)
  with temp-file cleanup in `write_atomic` and per-record file locking around
  decision read-modify-write updates (`expect`, `keep`, `snooze`, `release`,
  `kill`).

## 0.3.0 (2026-12-13)

Section 2 evolution (Linux backend, PowerShell wait parser, AGY hook parity):

- Linux platform backend (`src/sys/linux.rs`, `src/sys/procfs.rs`): reads
  `/proc/<pid>/{stat,cmdline,cwd,io,fd,fdinfo,environ,exe}` and
  `/proc/net/tcp*` (preferring per-pid `/proc/<pid>/net/tcp*`), waits on
  process exits via `pidfd_open` + `poll` (with safe fallback on older
  kernels), and signals processes via `killpg` and `pidfd_send_signal` (with
  `kill` fallback). Zero third-party crates, std only. Pure-Rust `/proc`
  parsers are unit-tested across all host OSes; `tests/sys_linux.rs` verifies
  live processes on Linux.
- PowerShell wait-pattern recognition (`src/shell.rs`, `src/shell_ps.rs`):
  recognises `Wait-Process`, `Wait-Job`, `Start-Sleep` timers and loops,
  `Select-String` polling loops, `while (... Test-Path ...)`,
  `Get-Content ... -Wait`, `Set-Location`, `.ps1` scripts, and
  `powershell`/`pwsh -Command` wrappers, including `FileWait` extraction for
  `cannot-arrive` detection. `PreToolUse` now records waits for `PowerShell`
  and AGY `run_command` tools as well as `Bash`.
- AGY `post-tool` queueing (`src/hook.rs`): when `post-tool` produces a
  polling nudge, watcher reminder, or check-in under AGY, Vigil queues it per
  conversation under `agy-queue/` (pruned alongside `polls/`) and delivers
  and drains it as `injectSteps` on the next `PreInvocation` (including
  mid-turn `invocationNum > 0`) instead of dropping it with `{}`.
- Documented Antigravity (AGY) `hooks.json` and `agy mcp add` setup in
  `README.md`, and updated Linux and PowerShell platform notes.

## 0.2.0 (2026-12-11)

From a two-day run of nine-agent waves (SPEC.md section 17, 10 and 11
December 2026):

- A wait is busy while the agent that started it has another task of its
  own running (a sub-agent's own tasks; for the main agent, only the tasks
  the main agent started, not its sub-agents'): no check-in of any kind
  until that task ends. A lane agent's wait for its own batch's summary
  file was called cannot-arrive at 11 s and 1m07s. `vigil list` shows
  `busy, beside <id>`. Across owners the busy-neighbour hold of 8 December
  stays: another agent's busy task delays cannot-arrive by ten samples,
  and the check-in then says it may be the producer (in a session of nine
  sub-agents one is always running, and a dead wait of the main agent must
  not be hidden for hours). That hold now applies to Monitors too (a
  Monitor's idle clock read decades, so it never applied).
- The SubagentStop hold no longer holds a sub-agent beside its own working
  background tasks: Claude Code 2.1.x resumes a sub-agent when one of them
  ends, and the hold's "Nothing will wake you ... one blocking call" cost
  every agent that waited the right way one more turn. It holds once for
  shells the agent started that will not wake it (not listed as running
  background tasks: detached leftovers) or may never end (idle, or a wait
  that cannot complete), names which, and says to kill, keep or expect
  each, and to wait with one wait in the background and end the turn, as
  the polling text does.
- A wait younger than six sample periods (3 minutes) is never called
  cannot-arrive; `VIGIL_CANNOT_ARRIVE_AFTER` sets it.
- Polling: the PostToolUse hook counts an agent's short waits (foreground
  waits, timers and remote watchers back within 5 minutes, and timers put
  in the background). From the 4th within 30 minutes the agent is told, in
  that hook's context, to start one wait in the background and end its
  turn; the main agent gets a `polling` finding once per sub-agent.
  `VIGIL_POLL_COUNT`, `VIGIL_POLL_WINDOW`, `VIGIL_POLL_SHORT`.
- `gh run watch` and `gh pr checks --watch` are busy until they exit, for up
  to 2 hours (`VIGIL_REMOTE_WATCH_LIMIT`); `vigil list` shows
  `busy, remote watcher (...)`. Past the limit the check-in says so.
- A task whose output ends with Claude Code's `[exited with code N]` line
  has ended: no waited-on, past-expected or cannot-arrive finding, only a
  leftover review of what it left running; `vigil list` adds
  `shell exited <code>`. A process older than every recorded member of a
  group is not counted as its member (on Windows an older console can take
  a finished task's group number): seen live, a task that had exited with
  code 0 was brought to the lead as idle and waited on.
- The macOS dead-producer scenario waits for a sample in which the wait
  reads idle, as its Windows form does (it failed on a loaded runner).

npm packages and a release workflow (merged after 0.1.0):


- npm packages: `@iron_adamant/vigil` (a Node launcher with the `vigil` and
  `vigil-mcp` bins) and one platform package per release target
  (`@iron_adamant/vigil-darwin-x64`, `-darwin-arm64`, `-windows-x64`)
  holding the binaries. No Linux package.
- `.github/workflows/release.yml`: on a `v*` tag, builds the three targets,
  publishes the GitHub Release with `SHA256SUMS` and notes from this file,
  then publishes the npm packages with provenance through npm trusted
  publishing. Run by hand with an existing tag (such as `v0.1.0`), it adds
  the archives to that release and publishes it to npm.
- `npm/pack-check.sh` (run in CI) packs the packages and runs both
  launchers; `tests/npm_versions.rs` keeps their versions equal to
  `Cargo.toml`. One-time setup: `docs/NPM-FIRST-PUBLISH.md`.

Upgrading: state written by 0.1.0 reads unchanged; a new folder `polls/`
holds the polling counts. New output: the state texts `busy, beside <id>`,
`busy, remote watcher (gh run watch)` and `..., shell exited <code>` in
`vigil list`, the finding kind `polling` in check-ins and `vigil stale`
(its `id` is the sub-agent's id, its `class` is `agent`), and a
PostToolUse `additionalContext` for a sub-agent that polls (sub-agents'
hook calls printed only `{}` before). A wait beside its own agent's
running task, and a remote watcher, no longer produce check-ins that 0.1.0
gave; a cannot-arrive comes three minutes later at the soonest. The
SubagentStop block reason has new text, and a sub-agent beside only its
own working background tasks is no longer blocked. Restart
watchers and MCP servers after installing (`vigil list` names old builds).

## 0.1.0 (2026-12-10)

From a live multi-agent project (SPEC.md section 17, 9 December 2026):

- A clean finish wakes no one. `vigil watch` started by hand no longer ends
  when everything it watched has ended; it stays for the session and ends
  only with a check-in. Rule kills that succeeded go with the next check-in.
- `vigil hook watch [--for DURATION]`: the watcher as an `asyncRewake`
  hook on PostToolUse and Stop. Exit 0 in silence when all ended cleanly, 2
  with the check-in (which wakes the agent at once) when a decision is due;
  one per session; none from a sub-agent's hook call; it ends itself before
  its hook's timeout and names what still runs unkept. README has the
  settings entry.
- Where the hook form is in Claude Code's settings, the session start line,
  the PostToolUse nudge, the Stop hook and the check-ins no longer ask the
  agent to start a watcher.
- A cargo blocked waiting for another cargo's file lock is busy by proxy
  while a cargo or rustc that may hold it works; otherwise the check-in says
  the lock has no holder, or names the idle holder.
- The SubagentStop hook holds a sub-agent back once while shells it started
  still run, unless it kept them or gave them an expectation.
- A finding is claimed with an exclusive create before it is told, so two
  deliverers starting together tell it once.

Housekeeping found on the first macOS run after the Windows work (SPEC.md
section 17, 8 December 2026):

- `vigil list --all` shows groups that ended in the last 24 hours and
  counts the older ones; `--since DURATION` (also `since` on `vigil_list`)
  sets the window. Records are still kept 7 days after a session ends.
- `vigil list` and `vigil ready` name a running watcher or MCP server whose
  program file was replaced or deleted since it started: it runs the old
  build until restarted. Read from the file the process has mapped (device,
  inode, link count), not file times, which copies carry over.
- `vigil scan` registers an orphaned group whose program was deleted while
  it ran as `unmarked`, wherever it runs: reported, never killed without
  `--unowned`.
- The rules that say stale processes sooner are tested on macOS too: five
  Windows scenarios have macOS forms (a new `leave.c` fixture), and all
  passed without a change to Vigil.
- Linux is not supported and is left to forks; it still compiles, and CI
  still builds it. `vigil ready` there says so.
- Windows names an older build too: a reinstall there renames the running
  program's file away, and the file a process runs is compared with the
  one now at the name it was started under.
- Windows tests for busy by proxy (a child with no console doing the
  work) and for a file deleted while a process writes to it.
- A wait on a file named with a variable (`"$TEMP/out.log"`) is judged:
  the variable is read from the waiting shell's environment. macOS hides
  that for its own shells, so there it is read from the nearest ancestor
  that shows its environment (Claude Code); such a value judges only a
  file that exists, and the answer names where it came from.
- `vigil scan` leaves a foreground call in flight alone, and a child it
  finds through a task's output file has that task's owner.
- `vigil list` and `vigil stale` reject a malformed session id.
- A wait reported as one that cannot complete is not reported again as
  idle by a hook a moment later.
- `vigil scan` on Windows no longer registers a process caught in its
  first moment (it once took the `head` of its own pipeline for a task).
- A task whose output is also written by a child that left its group is
  recorded as its shell, not as that child (seen on Windows, where pids
  come in no order).
- The Windows scenarios end every shell they start, also when a scenario
  fails before reaping it. One left running held the test run's output
  open, so `cargo test | grep` never ended.

Stale processes are said sooner (SPEC.md section 17, 8 December 2026):

- An idle group nobody waits on is brought to the main agent after 5
  minutes (ten idle samples), not 45; it is asked again every 45 minutes.
  A group inside the time given with `vigil expect` is left alone.
- The `Stop` hook holds the main agent back once, with the check-in as its
  reason, when something is due a decision as it stops and no watcher runs.
- One idle sample taken two periods after the last activity counts as a
  minute idle: with no watcher, samples come only with hook calls.
- A group's idle clock starts at its registration, its newest member's
  start or its last output, not at Vigil's first look at it.
- Stopping with background tasks still running and no watcher is held
  back once, to ask for a kill or for `vigil watch`: after a stop no hook
  runs, so nothing else could say that a task went idle.
- Windows: under 128 bytes a second is not activity (a quiet `ping`
  read busy for good).
- The session start line lists this session's watched groups and the
  time, so a resumed session is told again.
- After every returned shell call, an orphan started during it that
  carries this session's id is registered as its leftover, whether or not
  the command reads as detaching.
- A wait that cannot complete is held back for 5 minutes while another
  task of the session is busy, then reported with that said. Before, one
  long busy task hid it for good.
- The "server that never said it was ready" hint is not given when the
  output says ready, listening or started.

Windows (SPEC.md section 17, 8 December 2026):

- Vigil reads processes on 64-bit Windows: `src/sys/windows.rs`, std only
  (kernel32, ntdll, advapi32, iphlpapi). `vigil ready` answers ready there.
- The group is the console of the tool call, numbered by the shell that
  made it; it keeps its number when that shell exits. Git Bash children,
  which Windows shows as orphans, stay in it.
- Both Claude Code shell tools are registered: `Bash` (Git Bash) and
  `PowerShell`. Task files are found under `...\claude\<project>\<session>\tasks`.
- Paths in Bash commands (`/c/x`, `/tmp/x`, `C:/x`) are read as the Windows
  paths they name. The state folder is `%LOCALAPPDATA%\vigil`.
- A kill ends every process of the group at once (no TERM on Windows),
  announced and proven as elsewhere.
- For a wait command, under 1 MiB read or written per sample is its
  polling, not work: the counter there holds all I/O, and each program Git
  Bash starts reads a few kilobytes as it loads.
- Fixed after a run in a real Windows session: console hosts are not
  listed as processes (one was registered as a second leftover), `vigil
  scan` no longer registers Vigil's own watcher or the call that runs it,
  and the orphan note does not name launchd on Windows.
- Tests: `tests/sys_windows.rs` (the OS layer) and
  `tests/scenarios_windows.rs` (20 scenarios through Git Bash), run by CI on
  `windows-latest`.

Third and fourth adversarial runs (SPEC.md section 17, 6 December 2026):

- A detached child belongs to the call that started it: a call's own
  children are registered before older pending records are settled, and
  process group numbers (pids are handed out in order) tell two calls in
  one folder apart.
- A child that carries this session's `CLAUDE_CODE_SESSION_ID` is this
  session's even after it changes folder, and a `setsid` daemon that leads
  its own group is registered.
- `grep -r X folder` waits are judged by the files inside the folder, not
  the folder entry; a write into the folder means it can still arrive.
- Relative paths in waits and scripts are read from the folder the command
  `cd`s into (`cd w && bash ./poll.sh`, `cd repo && until grep -rq X .`).
- unittest, pytest and `go test` summaries are recognised; a listening
  server's "passed" or "compiled successfully" is not a summary.
- A group that only sleeps names its `sleep` and when it ends.

Second adversarial run (SPEC.md section 17, 6 December 2026):

- A check-in needs a full idle minute, not only two idle samples: early
  samples on exits made it about 15 s.
- `cd dir && nohup server & disown`, foreground or background, registers
  the server it leaves behind.
- Homebrew and Xcode Python are no longer skipped by `scan` as desktop apps.
- A poll in a script file (`bash /path/poll.sh`) is read as a wait; a wait's
  CPU counts as work above 10 % of a core (`make & wait`); a `for` loop with
  `sleep` is a wait only if it can `break` or `exit`.
- Stopped processes (SIGSTOP, ctrl-Z) are named, with the way out.
- Runner-specific hints; a trailing `sleep` hint that is not given inside a
  pipeline; "not sampled yet" for a group never sampled; snoozed groups
  left out of `vigil stale`.

- First version, macOS: SPEC.md milestones 1 to 3.
- Watches process groups agents start: Claude Code background tasks,
  Monitors, and children a returned call detached with `&`, `nohup` or
  `disown`. Four activity signals (output growth, CPU at least 1 % of a core,
  disk I/O, new connections) sampled every 30 s and on exit wake-ups.
- Check-ins for the main agent: an idle group an agent waits on, past the
  agent's expected time and idle, a wait that cannot complete, a 45 minute
  leftover review, and processes from ended sessions. Each with an evidence
  block and a narrower rerun hint.
- Decisions: `expect`, `keep`, `snooze`, `release`, `kill`. Kill re-checks
  identity, announces in the task output, TERM then KILL, and proves the
  group gone.
- `vigil watch` (exits with the check-in), `vigil scan` (no hooks needed),
  `vigil hook <event>` for Claude Code, `vigil ready`, and the `vigil-mcp`
  stdio server with eight tools.
- The section 9 rule: an hour after a session ended, its leftovers are killed
  unless kept.
- Tested against real workloads in large open-source checkouts (linux,
  llvm-project, llama_index, rust) and in attended Claude Code sessions;
  the fixes that came out of it are listed in SPEC.md section 17. In the
  attended runs the main agent started `vigil watch` on its own and
  restarted it after each of four check-ins.
