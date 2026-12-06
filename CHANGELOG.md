# Changelog

## 0.1.0 (unreleased)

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
