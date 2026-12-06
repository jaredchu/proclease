# Foreground sessions

Use `proclease run --foreground` only when the user or host profile calls for
this mode and the host can retain one command for the job's lifetime.
It requires v0.1.9 or later. Confirm `--foreground` appears in
`proclease run --help`. Keep the same sandbox grants as in default mode.

- Start once with `--json` in a native retained command session, such as a Codex
  execution session or a Claude Code background Bash task. Read the single
  startup object and any `readiness` result from that session. The invocation
  stays open until the job finishes. Application output is available through
  `proclease logs`.
- Use later commands in the same registry for `list`, `logs`, `extend` and
  `stop`. If an extension reply is lost, check `list` before resending.
  An error about too many recent requests means nothing was applied.
- File-based control does not forward ports. If tool calls have separate
  loopback networks, the controls may work while a later HTTP or port check
  fails. Report the host's reachability limit.
- The lease and the retained invocation both bound lifetime. Ending the
  session, interrupting the command or closing the client stops the job on
  a best-effort basis. From v0.1.11, an ordinary caught foreground signal is
  recorded as `stopped` with reason `requested`. A forced teardown may leave
  `interrupted` or `unknown` without a final record. Follow
  [job state guidance](job-state.md#interpret-a-job-record) before claiming
  termination.
- Mode is part of launch identity. Repeat `--foreground` on a matching keyed
  retry. A retained replay, including `--reuse`, returns the record without
  attaching to its session. `differs: mode` denotes a different request.
