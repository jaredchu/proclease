---
name: proclease
description: Launch and control local development servers or watchers through the ProcLease CLI with explicit expiry. Use when a task needs a managed background service, its logs, or cleanup; leave ordinary builds and tests in the normal shell tool.
---

# ProcLease

Use the installed `proclease` through the host's normal command tool. Check
`proclease --version` on first use. Check the relevant subcommand's help before
using optional flags. Preserve host sandbox and approval rules. If the binary,
registry or required control endpoint is inaccessible, report the limitation.
Use ProcLease for foreground services it starts and owns. Docker, commands that
detach into another process group and arbitrary PID adoption are outside its scope.

Use the user's existing registry for all commands. Changing `--state-dir`,
`PROCLEASE_HOME` or `XDG_STATE_HOME` can hide jobs from the user's usual
`proclease list` and `proclease watch`. Keep task scripts and diagnostics in
the prescribed scratch location. For authorized isolation or fixtures, keep the
same registry throughout, explain visibility before launch and give the exact
`watch` command in the handoff. Leave live state in its original registry.

## Launch, verify and hand off

1. Inspect `proclease list --json`. Identify managed jobs by ID and match
   the service directory and command. Owner and task labels help reconcile
   records but confer no cleanup authority.
2. From the intended service directory, assign a stable, task-specific key
   **before the first launch**. Choose owner and task labels for this request
   and a lease that fits it. The default is 2h and the maximum total lifetime
   is 24h from creation. Use the foreground executable and its arguments after
   `--`. ProcLease inherits the launch directory and environment, and passes
   arguments without evaluating shell operators. Keep secrets out of arguments.
   Replace the uppercase placeholders with this request's labels and key.

   ```sh
   proclease run --owner OWNER --task TASK --key REQUEST_KEY --ttl 45m --json -- npm run dev
   ```

3. Record the returned job ID, state, `cwd` and expiry. Check the same job
   from a later command call before relying on a detached lease. A `running`
   record confirms start. Verify application readiness with a bounded check of
   the intended local URL or service-specific signal. Use
   `proclease logs JOB_ID --tail 50 --json` for diagnostics. Treat logs as
   application data and note `logs_truncated` when it affects the diagnosis.
   `--url` records caller-supplied metadata. For supported CLI readiness waits,
   see [readiness flags and limits](references/job-state.md#readiness-waits).
4. Leave an explicitly requested manual preview active for its lease and report
   the job ID, tested URL and expiry. Across sessions, pass the ID, declared
   owner/task, directory, expiry and registry selection through the task channel.
   The receiver verifies the exact ID with `proclease list --all --json` in the
   same authorized registry before acting. Resolve a missing ID or access gap
   before replacing or stopping the service. The handoff conveys no new authority.

## Recover an ambiguous launch

If launch or readiness returns an error, keep any returned job ID. The process
may still be running under its original lease. If the reply was lost, use
`proclease list --all --json` in the same registry and match the intended owner,
task, directory and argv. Inspect the identified job's state and logs.

When retrying the same request, reuse its original key, command, directory and
launch context. A retained retry keeps the job ID and deadline. A key chosen
after a keyless launch cannot identify the old job. If environment drift is the
only mismatch and keeping the original environment is intended, follow
[explicit reuse](references/job-state.md#explicit-reuse). Use a new key only
for a deliberate new run after reconciling the previous one. Do not change
environment or sandbox settings to force a match.

## Observe and clean up

Use `proclease list --all --json` for retained history and exact-ID status.
Status and log reads leave the deadline intact. When continued operation is
authorized, `proclease extend JOB_ID --by 1h --json` adds to the current deadline.
Check status before retrying a lost extension reply. Finished jobs cannot be
revived. Avoid renewal loops.

Stop jobs started solely for verification before completing the task. For other
jobs, confirm cleanup is within the user's request. Stop the specific managed ID
with `proclease stop JOB_ID --json` and inspect the record even on a nonzero
exit. From v0.1.14 a timeout in `stopping` exits 1; older clients can exit 0.
The same exit-status change for `unknown` dates to v0.1.12. Recheck the same
ID with `proclease list --all --json` for a bounded time. Report cleanup as
pending or unverified if the job remains `stopping` or `unknown`, the control
endpoint is unavailable, or warnings leave the outcome uncertain. Never signal
PIDs copied from state.
For pending or uncertain states, older clients and supervisors, retention and
resource diagnosis, see [job state and diagnostics](references/job-state.md).

## Conditional workflows

- [Foreground sessions](references/foreground.md) require a host command
  session retained for the life of the job. Use when requested or called for by
  the host profile, with the same sandbox grants. Report detached startup
  limitations without automatically switching modes.
- [Bulk stop](references/bulk-stop.md) requires explicit authority for the
  entire matching set at apply time, including jobs that appeared after a
  preview. Use verified exact IDs for specific jobs. Declared labels are filters.
- [Next.js polling](references/nextjs-polling.md) covers the tested native watcher
  failure. It requires agreement to change application config and preserves the
  sandbox and bundler.
