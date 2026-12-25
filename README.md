# ProcLease

ProcLease is an open-source CLI that gives local dev servers a time limit.

![A coding agent sets a timer for its dev server and says, “Two hours. Then bedtime.” The server, wearing a nightcap and holding a pillow, replies, “But I was going to run all weekend!”](https://raw.githubusercontent.com/jaredchu/proclease/main/website/dist/assets/dev-server-timer-comic.jpg)

Run your usual command through ProcLease, check its status and logs in a later
terminal or agent session, and let ProcLease stop its process group when the
lease expires. It includes an optional skill for coding agents.

[Install](#install) · [Try your first lease](#try-your-first-lease) ·
[Set up the agent skill](#install-the-skill) ·
[Website](https://proclease.com/)

**Public beta.** Start with the v0.1.14 CLI on macOS arm64 or glibc Linux x86_64.
Freehand is the primary client for the optional agent skill. Other agent
clients receive best-effort support. ProcLease is MIT-licensed and runs
locally. [Agent compatibility](https://github.com/jaredchu/proclease/blob/main/docs/agent-compatibility.md)

## Install

You need `curl`, `tar`, and either `sha256sum` or `shasum`. The prebuilt
installer runs as your user and verifies the archive checksum. It requires
neither Rust nor sudo. Linux archives use glibc, and macOS archives require
macOS 15 or later. The macOS binaries are ad hoc signed and await Developer ID
signing and notarization.

1. Download the installer and [review the script](https://github.com/jaredchu/proclease/blob/v0.1.14/install.sh).

   ```sh
   curl -fsSLo proclease-install.sh https://github.com/jaredchu/proclease/releases/download/v0.1.14/install.sh
   ```

2. Install the CLI and check that your shell can find it.

   ```sh
   sh proclease-install.sh &&
     export PATH="$HOME/.local/bin:$PATH" &&
     proclease --version
   ```

   Expect `proclease 0.1.14`. If a new terminal can't find the command, add
   the `export PATH` line to your shell's startup file. The optional agent
   skill can be installed [after the CLI](#install-the-skill).

## Try your first lease

You can try expiry without a dev project. Start a 30-second command with a
five-second lease, then look for the same job ID with state `expired`.

```sh
proclease run --ttl 5s --task first-run -- sleep 30
sleep 8
proclease list --all
```

For your own dev server, run `proclease run --ttl 30m -- npm run dev` from
its project directory. Copy the returned job ID to check
`proclease logs JOB_ID --tail 20` or stop the server early with
`proclease stop JOB_ID`. Status and log reads preserve the deadline.

## Manual download

For manual installation, download an archive from the
[v0.1.14 public beta](https://github.com/jaredchu/proclease/releases/tag/v0.1.14),
verify it against `SHA256SUMS`, extract it and place `proclease` on PATH. Each
archive includes the skill, README and MIT license. From v0.1.11, every
archive and the installer also carry signed GitHub build provenance. With the GitHub CLI, confirm that a download was built by this
repository's release workflow:

```sh
gh attestation verify proclease-VERSION-TARGET.tar.gz --repo jaredchu/proclease \
  --signer-workflow jaredchu/proclease/.github/workflows/release.yml
```

v0.1.10 and earlier releases have checksums only. See the
[release notes](https://github.com/jaredchu/proclease/blob/v0.1.14/docs/releases/v0.1.14.md#public-beta)
for tested platforms and signing limits.

## Build

Building from source needs Rust 1.89 or newer; current stable Rust/Cargo is
recommended. The prebuilt installer above does not need Rust. To install the
v0.1.12 CLI from crates.io:

```sh
cargo install proclease --version 0.1.12 --locked
proclease --version
```

To build from a Git checkout instead:

```sh
git clone https://github.com/jaredchu/proclease.git
cd proclease
cargo install --path . --locked
proclease --version
```

Cargo installs only the `proclease` CLI. Set up the skill separately: see
[Install the skill](#install-the-skill), using a source checkout or an extracted
release archive for the skill folder.

## Use

These examples follow current `main`. See [Version notes](#version-notes) for
features in a specific release.

```sh
cd your-project
proclease run --owner freehand --task preview --ttl 2h -- npm run dev
proclease list
proclease list --json
proclease list --json --resources
proclease list --all
proclease logs JOB_ID --tail 50
proclease extend JOB_ID --by 1h
proclease stop JOB_ID
proclease stop --all --task preview --dry-run
proclease watch
proclease prune --dry-run
```

The table shows CPU/RSS usage, compact countdowns, state colors, project/task
details and preview URLs. It switches to a stacked layout in narrow terminals. Colors are automatic
for terminals; `NO_COLOR`, `TERM=dumb` or `--color never` disables them, and
`--color always` forces them. Redirected output and JSON stay uncolored by default.

![ProcLease terminal table showing example jobs](https://raw.githubusercontent.com/jaredchu/proclease/v0.1.14/docs/assets/terminal-preview.png)

A real disposable worker and synthetic history rows shown with
`proclease watch --all`; the default view briefly shows recently finished jobs
before hiding them.

All commands accept `--json`. `watch --once --json` produces one bounded snapshot.
The JSON envelope has `schema_version: 1`; command errors return a nonzero exit
code and an `error` field when `--json` was supplied. Argument-parser errors use
Clap's standard stderr output and exit code 2.

Commands are argument vectors after `--`, without implicit shell evaluation.
The service inherits the launching caller's directory, environment and execution
restrictions. Standard input is closed; interactive programs are not supported.
`--owner`, `--task`, `--name` and `--url` are declared metadata. A `running` state
means the program spawned, not that a web endpoint is ready.

<a id="readiness-unreleased-source"></a>

### Readiness wait

`run` can optionally wait after launch until the service looks ready:

```sh
proclease run --task preview --wait-for-port 5173 -- npm run dev
proclease run --task preview --wait-for-log "ready in" --wait-timeout 1m -- npm run dev
```

- `--wait-for-port PORT` succeeds once a TCP connection to `127.0.0.1:PORT` or
  `[::1]:PORT` is accepted. Only literal loopback addresses are used; no name is
  resolved and no data is sent. A connection cannot prove which process owns the
  port or that the application is healthy. `--url` remains metadata only.
- `--wait-for-log TEXT` succeeds once captured output contains TEXT as literal
  bytes (not a regular expression or shell pattern), including retained output
  from earlier in the job. TEXT must be 1 to 512 bytes without control
  characters. Output discarded after the capture cap cannot match.
- With both flags, both must be satisfied, and the port is probed again after the
  log text matches, so a listener that has since closed does not count.
  `--wait-timeout` (default 30s, at most
  5m) requires at least one criterion and starts when waiting starts, after the
  supervisor has started. Invalid values are rejected before anything launches.
  Without these flags, `run` output and behavior are unchanged.
- Waiting happens in the foreground CLI after the launch lock is released. It
  never changes, extends or renews the lease, relaunches, persists readiness or
  kills anything. The lease still dates from launch. The wait stops early when
  the job exits, fails, starts stopping, expires or its supervision becomes
  unverified; a job in any of those states is never reported ready, even if its
  retained output or a reused port matches.
- Every connection attempt and supervisor probe is bounded by the wait budget;
  captured-output reads are bounded to 1 MiB per poll and 16 MiB in total, and
  the budget is rechecked between 64 KiB chunks. The budget is checked again
  before success, so work that crosses the deadline reports `timed_out`. A
  capture path that is not a regular file (for example a FIFO) reports
  `observation_failed` instead of blocking.
- Keep `--wait-timeout` below your agent host's command timeout. JSON mode prints
  only at the end, so if the CLI is killed first, find the job with
  `proclease list --all --json` by matching owner, task, cwd and argv, or retry
  the same `--key` with the same command and context.
- Exit status is 0 only when ready. Otherwise it is 1, the job keeps running
  under its original deadline where applicable, and the output keeps the job ID
  and current record so you can inspect or stop it. Human output prints the job
  table and a readiness summary. JSON adds `readiness` (and, when not ready, an
  `error` string) to the usual `job`/`reused` envelope:

```json
{"schema_version": 1, "reused": false, "job": {"id": "0123456789ab", "state": "running", "...": "..."},
 "readiness": {"status": "timed_out", "ready": false, "timeout_ms": 30000, "waited_ms": 30001,
               "port": {"port": 5173, "satisfied": false, "address": null},
               "log": {"text": "ready in", "satisfied": true, "logs_truncated": false},
               "error": null},
 "error": "readiness not confirmed: timed_out"}
```

`status` is `ready`, `timed_out`, `lease_expired`, `job_finished`, `job_stopping`,
`supervision_unavailable` or `observation_failed`; `port` or `log` is `null` when
not requested. A keyed retry can add, change or drop readiness flags: they are
invocation-time checks, not part of launch identity, so the retry observes the
retained job again without creating or renewing it.

## Resource usage

Human `list` and `watch` show CPU percentage and resident memory (RSS) for the
service and children still in its managed process group. ProcLease's two
supervisors are excluded. CPU **100% means one core**; totals can exceed 100%.
RSS adds each process's resident bytes, so shared pages may be counted more than
once. Children that leave the group are outside these measurements.

One-shot views take two samples roughly 200ms apart. Live watch warms up on its
first frame; `…` means CPU is still sampling and `—` means unavailable. Finished
or unverified jobs do not retain live metrics. Counters are read on demand,
without saving a usage history, changing deadlines or starting a monitoring daemon.

Ordinary JSON stays unchanged and avoids the sampling delay. Request metrics with
`proclease list --json --resources` or
`proclease watch --once --json --resources`. Each job then includes `resources`
with `cpu_percent`, `memory_rss_bytes`, `processes` and `sample_interval_ms`;
unavailable values are `null`. An unavailable group has `resources: null`.

## Lease rules

- Default duration: **2h**. Maximum total lifetime: **24h from creation**.
- `extend --by 1h` adds one hour to the current deadline, atomically.
- Listing, reading logs and opening the terminal view do not renew a lease.
- On expiry, stop or command exit, the supported process group receives TERM,
  then KILL. The grace between them (default two seconds, `--grace` up to 10s)
  is an upper bound: KILL follows as soon as no other live process remains in
  the group and captured output has reached end-of-file, so a service that exits
  on TERM stops promptly. A group that ignores TERM, or one that cannot be
  observed reliably, gets the whole grace.
- Elapsed wall time includes sleep. An overdue job is stopped when execution
  resumes. No process can enforce a deadline while the machine is powered off.
  If startup is delayed past the deadline, the job finishes `expired` without
  running the command.
- Killing either supervision process triggers fail-closed group cleanup. There is
  no automatic restart or recovery that resumes a service after supervision fails.
- Each run is a separate job. Assign `--key REQUEST_ID` on the **initial run** to
  make retries idempotent for that command, directory, environment and launch
  policy. Reuse the same key unchanged. Adding a key later does not identify an
  earlier keyless job. A retained retry never renews or resurrects a job; a different
  context is rejected. A retry of a failed launch returns that `failed` record and
  exits nonzero. ProcLease publishes the launch metadata together. If interrupted
  before publication or before the keeper claims the launch, an ordinary retry
  can use the key again once collection has cleared the abandoned reservation.
  Older empty interrupted-launch reservations and those containing only private
  generated atomic-write temporary files are ignored without deleting state.
  Unreadable or ambiguous launch metadata still fails closed.
- A rejected keyed retry names the differing
  fields (`command`, `directory`, `owner`, `task`, `name`, `url`, `ttl`, `grace`,
  `log limit` or `environment`), never their values. Some agent hosts change
  per-call environment variables between tool calls, so an exact retry can differ
  only in `environment`. `run --reuse --key REQUEST_ID` is an explicit
  observation-only retry for that case. It returns the retained job with
  `reused: true` only when the command, canonical directory and every other launch
  option above match. It does not compare the new environment; the job keeps its
  original launch environment. It never reserves, launches, renews or resurrects:
  an absent, collected or incomplete key fails with nothing started, and a
  stopped, expired or failed job is returned as recorded (a failed record exits
  nonzero). Readiness flags remain observational. Ordinary keyed retries still
  reject any environment change; use `--reuse` only when keeping the original
  environment is intended. If you want the application to run with a changed
  environment, that is a new request, not a retry. `--reuse` without `--key` is
  a parser error. The
  [compatibility matrix](https://github.com/jaredchu/proclease/blob/main/docs/agent-compatibility.md#fixed-workflow-results)
  records the agent profiles in which this retry was tested.
- Single-job `stop` prints the observed record and exits 1 if the wait ends
  with state `stopping` or `unknown`. If the job is still `stopping`, it
  also prints a timeout message to stderr, including in JSON mode.
  Clients through v0.1.13 can exit 0 while still `stopping`. In either
  case, check the same ID with `proclease list --all --json` before
  reporting cleanup. Neither `stopping` nor `unknown` confirms it.
  Extending a stopping job is rejected.
  If a response is lost, inspect `list` before retrying an operation.

<a id="bulk-stop-unreleased-source"></a>

### Bulk stop

`stop` requires exactly one target:
a job ID, or `--all`. Filters and `--dry-run` are accepted only with `--all`.

```sh
proclease stop --all --task preview --dry-run --json
proclease stop --all --owner claude --task preview --json
proclease stop --all
```

- Selection covers active (`starting`, `running`, `stopping`) and unverified
  (`unknown`) jobs in the selected state directory only. It never scans or signals
  other OS processes. `--owner` and `--task` are exact matches, combined with AND.
  They are declared labels, not identity or authorization.
- The selection is fixed once, under a brief hold of the root launch lock, before
  any control. Jobs launched afterwards are not included. Finished jobs are ignored.
- A non-dry-run bulk stop also takes a shared retention lock under that brief hold.
  Until every result is captured, history collection of all job directories is
  deferred, so completion records of selected jobs cannot be collected before they
  are reported. Keepers and launches still proceed. A bulk stop that completes
  normally releases the lock, then runs one normal collection pass. If it crashes
  or is killed, the OS releases the lock and no final pass runs; ordinary
  opportunistic collection resumes on the next trigger, such as a launch, a job
  completion or `prune`. If protection cannot be acquired (for example, the
  `.retention` lock file is a symlink), the command fails before contacting any
  job. A missing record is never reported as a successful stop.
- Retention protection is cooperative. Older clients and keepers already running
  from an older build ignore `.retention` and can still collect selected records;
  upgrading the foreground CLI does not change them. Protection holds only when
  every process that prunes the same state directory, including running keepers,
  includes it.
- `--dry-run` reports the exact selection without sending Stop, changing leases,
  deleting history or deferring collection.
- Each job uses the same supervisor socket and TERM, grace, KILL lifecycle as a
  single stop. Unknown jobs are reported as `unverified` and never signalled.
  A `starting` job is polled briefly until running; already stopping jobs are
  awaited; jobs that finished since selection succeed without a request.
- A record is identified only by its job directory. A record whose embedded ID
  names another job is a scan warning and is never selected or controlled.
- Every socket operation has an absolute deadline that trickled bytes cannot
  extend: 0.5 seconds per availability probe, and 2 seconds per control exchange
  (connect, request and reply, at most 1 MiB). Up to 8 workers send Stop; each job
  gets at most about 6 seconds to leave `starting` and at most two exchanges, so
  one unresponsive job occupies a worker for at most about 12 seconds. Every
  dispatched job is then polled together until its own grace (capped at 10
  seconds, the `run` maximum, even if metadata says otherwise) plus 2 seconds; a
  polling pass can add up to 0.5 seconds per unresponsive pending job. Typical
  total time is at most the longest selected grace plus 2 seconds, and shorter
  when services exit on TERM. Many unresponsive
  supervisors lengthen dispatch in batches of 8. Local file reads are not
  separately bounded. Shutdown is not atomic or instantaneous.
- Exit status is 0 only when every selected job is confirmed finished (or, in a
  dry run, would be stopped) and the scan had no warnings. An unreadable record
  is a warning even with filters, because it could match. An empty selection with
  no warnings succeeds.

Bulk JSON (`schema_version: 1`) retains every result instead of a single `error`:

```json
{"schema_version": 1, "dry_run": false,
 "filters": {"owner": "claude", "task": "preview"}, "complete": true,
 "results": [{"id": "0123456789ab", "selected_state": "running",
              "status": "finished", "ok": true, "error": null, "job": {"...": "..."}}],
 "warnings": []}
```

`status` is `would_stop` (dry run), `finished`, `unverified` or `failed`; `job`
is the latest observed record. Single-ID `stop JOB_ID --json` output is unchanged.

Lease deadlines are based on system wall time; moving the clock backwards can delay
expiry. Forward jumps can expire jobs sooner. This is an explicit initial limit.

## State and output

State defaults to `$XDG_STATE_HOME/proclease`, or `~/.local/state/proclease` when
that variable is unset. Override it with an absolute `PROCLEASE_HOME` or
`--state-dir` path. The root and job directories must be private (0700); metadata
and logs use 0600. Long paths can exceed the Unix socket limit; ProcLease reports
that error rather than selecting a different directory silently.

Each state directory is a separate registry. Normal agent launches should use
the same configured state as your terminal, so ordinary `proclease watch` can see
them. Reserve a custom state directory for deliberately isolated jobs or tests,
and use it consistently for every command. If the default view is empty after a
custom launch, use `proclease --state-dir /same/path watch`. Do not move a live
job's state directory; its supervisors still use the original path.

Combined stdout/stderr capture defaults to **1 MiB per job**. Once full, newer
output is drained and discarded so neither disk usage nor a blocked output pipe
can grow indefinitely. Status and log output expose `logs_truncated`, including
output discarded during shutdown. Set
`--log-limit BYTES` at launch, up to 16 MiB. Terminal control characters and
Unicode bidirectional formatting characters are escaped when displaying logs. Logs and argv may contain private application data; keep the
state directory out of repositories. Full environment values are not persisted.
Confirmed finished metadata and logs are automatically removed after **24 hours**
or beyond the **100 newest finished jobs**, whichever comes first. Collection runs
on `run`, `list`, each `watch` refresh and job completion. Without CLI activity or
job completion, overdue history is collected on the next use; there is no separate
background cleanup service. Collection also clears interrupted launches whose
keeper never claimed them, releasing their keys before the finished-history limits.
It preserves active jobs and records whose supervision remains uncertain.
A job whose own keeper observed the managed process group absent before
writing its final record is collected under
these limits without checking saved PIDs, so history stays bounded after a
reboot or PID-namespace change. Filesystem errors defer deletion with a warning,
so protected or failed-cleanup data can exceed the normal history bound.
<a id="earlier-boot-reconciliation"></a>
The keeper also saves opaque digests of the machine and of its boot: on Linux
the machine ID with the host name, and the kernel boot ID; on macOS the hardware
UUID and the boot session UUID. A record proven to come from an earlier boot of
the same machine has no process left. It is shown finished (`interrupted`, or
the outcome its saved shutdown reason implies) with `finished_at_ms` still
`null`, and is collected under the normal limits, dated by its last lifecycle
write when it has no completion time. Records from another machine sharing the
state directory, and records without a complete identity, prove nothing. A
`starting` or `running` record whose keeper, managed group and command are all
observed absent from the same PID context is likewise shown `interrupted`
instead of `unknown`. That display is never written back and does not make the
record collectable; a live or uncertain saved PID keeps it `unknown`.
Records written by older builds lack some of this evidence (see
[version notes](#version-notes)). On Linux, their finished records without the
keeper marker stay, with their retry keys, while their saved PIDs come from
another or unverifiable [PID context](https://github.com/jaredchu/proclease/blob/main/docs/architecture.md#pid-context),
including after a reboot, and their jobs active at a reboot can remain
`unknown`, until you remove them.
Unreadable procfs (for example, a restrictive `hidepid` mount) also prevents
PID-derived absence checks and makes resource metrics unavailable. Protocol
controls and expiry still work when their supervisors remain reachable.
There is no forced-history deletion command. Retain unverified records until an
operator independently establishes that no supervisor or managed group can use
them. Removing a job directory discards its logs and retry key as well; agents
must not remove unverified history merely to hide a row.
While a bulk stop runs, collection of job directories is deferred and `prune --json`
reports `"deferred": true`; normal retention resumes on the next collection trigger
after it exits (including after a crash or kill).

Use `proclease prune --dry-run` to preview eligible jobs, or `proclease prune` to
collect them now. Collection deletes their metadata and logs. Retry keys only
deduplicate while their records remain: a purged key can start a new job. Reconcile
current jobs before retrying an old request. Interrupted deletions are retried
without exposing partial records as launchable jobs.
Normal `list` and `watch` show active and unverified jobs, plus up to **five newest
finished jobs for 30 seconds** after completion. Then they leave the everyday
view. If interrupted supervision leaves a saved `stopping` record, the default
view can still hide it once the keeper and managed group are verified absent:
the record file's last modification time anchors the same 30-second window and
five-job cap. This is the last lifecycle write, not an exact completion time;
`finished_at_ms` remains `null` and no lifecycle metadata is rewritten. These
records remain protected from history collection. Unverified jobs and other
records without completion timestamps remain visible. An unavailable or
future modification time also keeps the interrupted record visible. Use
`list --all` or `watch --all` for retained history;
this also applies to JSON output. Agents checking completion should use
`list --all --json`. Hiding a job does not delete its logs or retry identity.
Use a filesystem that preserves atomic file replacement for the state directory.
VM shared folders can violate that requirement; use native Linux storage when
running inside a Linux VM or container.

## Install the skill

### Install in Freehand

1. Install [Freehand](https://github.com/microsoft/FreeHand), configure a model,
   and check that `proclease --version` works in the terminal that starts it.
2. Copy the complete [v0.1.14 skill directory](https://github.com/jaredchu/proclease/tree/v0.1.14/skills/proclease)
   and its four references into your project's `.agents/skills/proclease/`.
   Use the `skills/proclease` directory from the extracted release archive.
   If you used the installer with default paths, the same files are under
   `~/.local/share/proclease/skills/proclease-v0.1.14/`. Reuse a matching
   project copy if one exists, and review any local changes before replacing it.
3. Start `freehand` at the project root and accept its prompt if you trust
   the folder. Run `freehand skills` from that root to check that it lists the
   project-local copy. In a fresh session, ask Freehand to read
   `.agents/skills/proclease/SKILL.md` and use it for your preview.

Freehand uses the ProcLease registry selected by its shell. A later session
needs access to the same registry and local control endpoint to inspect or
stop a detached job by ID. See the
[Freehand CLI check](https://github.com/jaredchu/proclease/blob/main/docs/agent-compatibility.md#freehand-cli-check).

### Other clients

The installer still offers `--skills codex`, `--skills claude` and
`--skills both`. Start a fresh session and invoke `$proclease` in Codex or
`/proclease` in Claude Code. The installer preserves unrelated skill folders.
If it reports an existing skill, check which copy your client discovers.
See the [earlier Codex beta check](https://github.com/jaredchu/proclease/blob/main/docs/verification.md#v0111-scoped-beta-validation-2026-12-02).

For a manual install in either client, link the complete skill directory for
the release you use, with `proclease` on the client's PATH.

```sh
mkdir -p ~/.agents/skills ~/.claude/skills
ln -s /absolute/path/to/proclease/skills/proclease ~/.agents/skills/proclease
ln -s /absolute/path/to/proclease/skills/proclease ~/.claude/skills/proclease
```

Inspect any existing destination before installing. The skill uses the
client's normal command tool and host permissions.
[ProcLease on skills.sh](https://www.skills.sh/jaredchu/proclease/proclease)

<a id="foreground-sessions-unreleased-source"></a>
<a id="foreground-sessions-v019"></a>

## Foreground sessions

Before relying on `run --foreground`, check that `proclease run --help` lists
`--foreground`; older installations do not have it. The default `run` returns
after startup, the job keeps running on its own, and control uses the job's
Unix-domain socket.

Some agent sandboxes end every process a tool call started when that call
returns, or deny Unix-domain sockets. A foreground session is for hosts that can
keep one command running for the life of a native session, such as a Codex
execution session or a Claude Code background Bash task:

```sh
proclease --json run --foreground --ttl 45m --owner codex --task preview \
  --wait-for-port 5173 -- npm run dev -- --host 127.0.0.1
```

- The invocation holds the session until the job finishes. With `--json` it
  writes exactly one startup object (with `readiness` when requested) and
  flushes it before waiting; nothing else is written to stdout, and application
  output goes only to the job's log. Read the final state with `list`.
- Exit status after the job finishes: `0` when the command exited 0, was
  stopped or expired; `1` when it failed, readiness was not confirmed,
  supervision was lost or the outcome is unverified; `128 + n` after an
  ordinary signal `n` (SIGINT, SIGTERM, SIGHUP).
- Ending the invocation ends the job. The same keeper/guardian pair still owns
  expiry and TERM, grace, KILL cleanup of the process group. On SIGINT, SIGTERM
  or SIGHUP the invocation asks the keeper to stop the job and waits a bounded
  time for its final record; an unread stdout/stderr pipe or a blocked startup
  report cannot delay that cleanup or the exit, and the signal notices are best
  effort. Such a signal is recorded as a requested stop (`stopped`, reason
  `requested`), like `proclease stop`. If the invocation is killed, the keeper
  sees its pipe close and stops the job, unobserved, recorded as `interrupted`
  with `supervision_lost`. If the host destroys the whole
  sandbox or client at once, the job and its supervisors can be killed before
  any final record is written; `list` then shows it as interrupted or
  `unknown`, never as verified cleanup.
- A foreground job lasts at most as long as its session and its lease. There
  is no promise that it keeps running after the client or session exits.
  Cleanup on exit is best effort: ProcLease stops the job when it can observe
  the exit, and a host that tears down the whole sandbox can end everything
  first, leaving cleanup unverified.
- `stop`, `extend`, `list`, `logs` and `stop --all` work from other
  invocations, exactly as for default jobs. Status, log and readiness reads
  never renew the lease; only an explicit `extend` changes the deadline.
  Registries may mix default and foreground jobs.
- Foreground jobs never create or probe a Unix socket. Control uses small
  request and reply files in the private job directory; a live guardian is
  proven only by the process-lifetime lock it holds, not by any timestamp.
  Only `stop` and `extend` exist. A request that was never taken is withdrawn
  and reported as not applied; one that was taken without a reply is reported
  as unknown and is never resent, so inspect `list` before retrying an
  extension. Extensions are never replayed automatically.
- Each request has a random ID and a creation time, and is valid only from
  1 second before that time until 2 seconds after it. The guardian remembers
  an applied ID until that window closes, so a copy of the same request is
  never applied twice; afterwards the copy is refused as stale. If too many
  recent requests are still inside their windows, new ones are refused with
  an error and not applied, rather than forgetting an ID early. A client also
  sends nothing when the control directory already holds 64 entries; clients
  checking at the same moment can each add one more, so that is a per-client
  check, not an exact global cap.
- This file control is private same-user state, like the rest of the state
  directory. It does not identify or authenticate an agent. Deduplication
  protects cooperating clients from applying one request twice; it is not a
  defence against a hostile process running as the same user, which can write
  an entirely new request.
- File control carries only `stop` and `extend`. It does not forward
  application ports or join another call's network namespace. Where each tool
  call gets its own private localhost, as in the strict Linux Claude Code
  sandbox, an HTTP or `--wait-for-port` check from a later call can fail while
  file control and log reads from that call still work. Foreground sessions do
  not make Vite, Next.js or any port reachable across such calls.
- The mode is part of a key's launch policy and must match. A keyed retry
  whose mode differs is rejected with `differs: mode`, even with `--reuse`. A
  matching retry or `--reuse` (for a foreground job, that means passing
  `--foreground` again) returns the retained job immediately and never
  attaches to, blocks on, launches or renews it. `--reuse` still keeps the
  original launch environment; ordinary retries still compare it exactly.
- The host must still allow the same things as before: running the binary,
  writing the state directory and starting the command. Foreground mode needs
  no extra sandbox permission, and you should not widen one for it. It does
  not make a host keep a session open, and there is no automatic fallback
  from default mode to foreground mode.

## Next.js in agent sandboxes

In the tested macOS Codex CLI and Claude Code sandbox profiles, Next.js 16.4.5
with default Turbopack failed with `unable to start FSEvent stream`. Opting the
application into polling for **both** of its watcher layers kept Turbopack and
the host sandbox unchanged, and served both the initial and the edited page.
ProcLease does not change application config, packages or bundlers itself.

1. Merge a top-level `watchOptions` entry into your existing `next.config.mjs`.
   Next.js passes it to Turbopack's watcher
   ([source](https://github.com/vercel/next.js/blob/v16.4.5/packages/next/src/server/dev/hot-reloader-turbopack.ts)):

   ```js
   const nextConfig = {
     // ...your existing options
     watchOptions: { pollIntervalMs: 250 },
   };
   export default nextConfig;
   ```

2. Set `WATCHPACK_POLLING` for Next.js's Watchpack layer
   ([source](https://github.com/webpack/watchpack/blob/v2.4.4/lib/DirectoryWatcher.js))
   with an explicit command prefix on the **first** launch. The environment is
   part of launch identity, so adding it later is a new request:

   ```sh
   env WATCHPACK_POLLING=250 proclease run --task preview --key preview-next-1 \
     --wait-for-port 3000 -- npm run dev -- --hostname 127.0.0.1 --port 3000
   ```

   Retry with the same prefix and command plus `--reuse`. Host permission rules may need to allow that exact prefix.

In one probe, Turbopack polling alone ended in a Watchpack `EMFILE` error
without serving a page. Polling does not repair native FSEvents. The tested
logs still showed nonfatal watch diagnostics for missing optional paths. Check HTTP content, not just the port.
Other Next.js versions, applications and hosts are untested; see the
[compatibility matrix](https://github.com/jaredchu/proclease/blob/main/docs/agent-compatibility.md#fixed-workflow-results).

## Boundaries

The targets are macOS and Linux foreground Node/Vite/Next-style servers. Runtime
tests have run on macOS arm64, a non-root Linux aarch64 container and native
Linux x86_64; agent-profile limits are recorded below.
Hosted macOS and Ubuntu checks run in [GitHub Actions](https://github.com/jaredchu/proclease/actions/workflows/ci.yml).
The [real-agent compatibility matrix](https://github.com/jaredchu/proclease/blob/main/docs/agent-compatibility.md)
records earlier macOS and Linux Codex/Claude profiles with their versions,
failures, passes (including `run --reuse` and the
[Next.js polling opt-in](#nextjs-in-agent-sandboxes)), retained `unknown`
state and cleanup limits.
Default mode needs a Unix-domain control socket and supervisors that outlive the
launching tool call, which requires a host-documented persistent execution
context. The tested Linux Codex workspace sandbox and strict Claude sandbox do
not provide it, so default mode is unsupported there. `run` launches nothing
when it cannot create a control socket. Saved PIDs from another or unverifiable
PID context, such as a per-call PID namespace, are never probed, used for
metrics or used to infer shutdown. See [PID context](https://github.com/jaredchu/proclease/blob/main/docs/architecture.md#pid-context).
[Foreground sessions](#foreground-sessions) use file-based control for hosts
that can keep one command running; they last only as long as that session.
There is no privileged or login-wide execution daemon. Jobs are supervised only
after being launched through ProcLease. A descendant that deliberately creates a
new session/process group can escape group cleanup. Docker, PID adoption,
automatic cross-task reuse, reverse proxying and auto-restart are out of scope.
An unavailable control endpoint is not permission to kill a PID copied from disk.

Scripted [lifecycle experiments](https://github.com/jaredchu/proclease/blob/main/docs/experiments/v0.1.9/README.md)
ran the published v0.1.9 binaries on native macOS arm64 and Linux x86_64:
expiry, supervisor and launcher failures, and keyed retries, judged by
independent process and port observation. They are host CLI tests, not
real-agent sessions or a benchmark; the report lists exact counts and limits.

Existing tools already cover much of general process management. See the
[comparison with GNU timeout, systemd-run and rentctl](https://github.com/jaredchu/proclease/blob/main/docs/comparison.md)
and [architecture](https://github.com/jaredchu/proclease/blob/main/docs/architecture.md)
for ProcLease's narrower expiry focus and the evidence needed before making
comparative claims.

## Version notes

`proclease --version` shows the installed release. Features and behavior
changes arrived in these releases; an older binary lacks the later rows. Each
release's notes are in [docs/releases](https://github.com/jaredchu/proclease/tree/main/docs/releases).

| Release | Features and changes |
| --- | --- |
| v0.1.5 | `stop --all` bulk stop with owner/task filters and `--dry-run` |
| v0.1.6 | `run --wait-for-port`, `--wait-for-log` and `--wait-timeout` readiness |
| v0.1.7 | Interrupted shutdown records leave the default view once supervision is verified absent |
| v0.1.8 | Rejected keyed retries name the differing fields; `run --reuse`; `run` launches nothing without a control socket; Linux PID context; keeper-finalized history is collected without saved-PID checks |
| v0.1.9 | `run --foreground` with file-based control |
| v0.1.11 | Records from an earlier boot of the same machine are finished and collected; absent supervision reads `interrupted`, not `unknown`; the shutdown grace ends once the group has exited; a signalled foreground session records `stopped`/`requested` instead of `interrupted`/`supervision_lost`; bidirectional formatting characters are escaped; release archives carry signed build provenance |
| v0.1.12 | Concurrent foreground stops share shutdown; a stop that ends with `unknown` exits nonzero; interrupted launch reservations can release retry keys; invalid capture markers cannot block history collection |
| v0.1.13 | Bulk stop and status readback allow bounded finalization when launch metadata is unreadable. The portable skill ships with four references for conditional workflows. |
| v0.1.14 | Single-job stop waits for finalization even with unreadable launch metadata. A timeout in `stopping` exits 1 and reports the job ID on stderr. |

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

Integration tests require `/usr/bin/python3` and launch disposable
loopback services. Set `PROCLEASE_TEST_ROOT` to place fixtures on a chosen volume
and `CARGO_TARGET_DIR` to keep build outputs outside the checkout. Tests stop their
own jobs. Never point a test at your normal ProcLease state directory.
Readiness and expiry tests use separate budgets: a fixture may take time to start,
while the lease still runs from creation. Failure output includes the relevant
fixture metadata and bounded supervisor/output logs.

Start contributor work with [project context](https://github.com/jaredchu/proclease/blob/main/docs/project-context.md).
See [verification](https://github.com/jaredchu/proclease/blob/main/docs/verification.md)
for completed checks and current limits.
Bug reports and pull requests are welcome. Include your OS, ProcLease version,
reproduction commands and observed lifecycle state when reporting a process issue.
See the [contributor guide](https://github.com/jaredchu/proclease/blob/main/CONTRIBUTING.md).

## Credits and license

Created and maintained by [Jared Chu](https://github.com/jaredchu), with
[OpenAI Codex](https://github.com/codex) and Claude contributing to the project.
Codex led the initial implementation and documentation. Claude, through Claude
Code, contributed independent review and validation.

Released under the [MIT license](https://github.com/jaredchu/proclease/blob/v0.1.14/LICENSE).
