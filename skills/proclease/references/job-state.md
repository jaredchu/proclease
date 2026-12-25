# Job state and diagnostics

Use the client version from `proclease --version` and consider the version that
started a retained job. Upgrading the CLI leaves the old supervisor attached.
Check subcommand help before relying on feature flags.

## Readiness waits

From v0.1.6, `run` supports `--wait-for-port PORT`, `--wait-for-log TEXT`
and `--wait-timeout DURATION`. Keep the wait safely inside the host command's
timeout. Port waits observe loopback TCP and cannot identify the listening
process. Log waits match literal captured output. Both criteria must pass when
both are specified. A wait does not change the lease. Use a bounded application
check to establish readiness, even if a port or log wait succeeds.

If readiness is unconfirmed, inspect the returned state and keep the ID.
The job can still be running. Use the [same-request recovery path](../SKILL.md#recover-an-ambiguous-launch)
when the ID or reply is lost.

## Explicit reuse

Some hosts change per-call environment variables, so a retry can fail with
`differs: environment`. If `proclease run --help` lists `--reuse` (v0.1.8+),
repeat the original launch with the same key and `--reuse` added. Keep the
original directory, arguments, options and any explicit environment prefix.
This lookup keeps the job's original environment and cannot create or renew a
job. If the key is missing or collected, reconcile via `list --all --json`.
Other differing fields identify a different request. Intentional application
environment changes also require a new request.

## Interpret a job record

Use `proclease list --all --json` in the same registry to check the exact ID.
Missing from the default list means only that a job can be outside its display
window. Pending or unverified outcomes need a bounded recheck or an operator
handoff.

- `stopping` means shutdown is pending. When a supervisor is unavailable and
  group absence is unverified, current builds allow up to the grace period
  (capped at 10 seconds) plus two seconds after the last state write before
  observing `unknown`. A lost endpoint or unreadable record is not confirmation
  of termination. From v0.1.14, a single-job stop uses the 12-second fallback
  when launch metadata is unreadable. If the wait ends in `stopping`, it
  exits 1 and writes a timeout diagnostic to stderr. In JSON mode the job
  record stays on stdout. An `unknown` result exits nonzero from v0.1.12.
  Older clients can exit zero for these states.
- `interrupted` with reason `supervision_lost` can indicate either lost
  supervision or confirmed absence without the usual final record. A known
  earlier boot or verified absence can establish termination without an exact
  finish time. From v0.1.11, a verified earlier boot of the same machine
  allows records to finish without interpreting saved PIDs. Linux records from
  v0.1.10 and earlier can remain `unknown` after reboot. Restricted PID context
  or procfs access can prevent absence checks. Report the uncertainty and
  preserve the record. Never signal a saved PID.
- From v0.1.8, a detached startup error creating or binding the Unix control
  socket leaves no service launched. For an older or unknown version, retain
  any returned ID and [reconcile the original request](../SKILL.md#recover-an-ambiguous-launch)
  in the same registry before relaunching. Report the host limitation.
  [Foreground mode](foreground.md) uses file control and requires a retained
  session and existing permission.

## History and resources

The default `list` and `watch` show active and unverified jobs and up to five
finished jobs for 30 seconds. From v0.1.7, an interrupted shutdown can leave
the default view once the keeper and group are verified absent. Its last
lifecycle-write time controls that display window, and its record remains
protected from collection. Current builds can collect records that are proven
to be from an earlier boot of the same machine.

Eligible finished metadata and logs can be collected after 24 hours or beyond
the newest 100 eligible finished jobs, whichever comes first. Active and
unverified state is preserved. An older finished record and its retry key can
outlast those limits if process absence is unverified and there is no proof
of an earlier boot on the same machine. Collection removes the retained key
along with the history. Reconcile existing jobs before retrying an old key.
`proclease prune --dry-run --json` previews deletion of saved data and
`proclease prune` applies normal retention immediately.

`proclease watch` is a human terminal view. Closing it does not stop jobs.
Use `list --json` for polling or `watch --once` for a bounded view. For
resource diagnosis on v0.1.2 or later, use `list --all --json --resources`
or `watch --once --json --resources` when supported. Human tables include
metrics automatically. CPU 100% is one core. RSS sums group members, excluding
the supervisors, and can count shared pages repeatedly. One-shot metrics sample
for about 200ms. Live watch needs a baseline. Unavailable readings are
`null` in JSON or a placeholder in tables. Sampling never renews a lease and
finished jobs have no live readings.
