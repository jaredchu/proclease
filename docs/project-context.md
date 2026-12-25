# ProcLease project context

## Purpose and scope

ProcLease gives local development services explicit lifetimes. The Rust CLI
and portable skill target macOS and Linux foreground processes used by coding
agents, including Vite and Next.js. Freehand is the primary client for the
skill. Other clients receive best-effort support. [Usage and support](../README.md)

## Decisions and authority

- On 2026-12-15, the maintainer selected Freehand as the focus for agent
  workflow development, setup guidance and verification. The CLI continues to
  run from a regular terminal or a capable host command tool.
  [Agent compatibility](agent-compatibility.md)
- Per-job supervisors run in the caller's execution context. The project
  preserves host sandbox boundaries and manages processes it starts. Docker,
  arbitrary PID adoption, automatic cross-task reuse, reverse proxying,
  auto-restart and hosted dashboards remain deferred. [Architecture](architecture.md)
- Keep finished history for 24 hours or the newest 100 finished jobs, whichever
  comes first. Preserve active and unverified jobs. Collection removes logs,
  metadata and retained-key deduplication. Reading status, logs or resource
  usage never renews a lease. [State and output](../README.md#state-and-output)
- Ordinary keyed retries still check the environment. Explicit
  `run --reuse --key` verifies the command, directory and launch policy. It
  keeps the original environment and never starts a job. Next.js polling is
  an application opt-in.
  [Retry diagnosis](agent-compatibility.md#observed-failures-and-limits) ·
  [Next.js setup](../README.md#nextjs-in-agent-sandboxes)
- Detached/socket mode remains the default. The explicit foreground/file mode
  fits retained execution tasks and respects existing sandbox policies.
  [Foreground sessions](architecture.md#foreground-sessions)
- The website deploys from validated, current `main` in the canonical
  repository. Binary and registry releases, domains, DNS and global skill
  installation have separate approval. [Project rules](../AGENTS.md) ·
  [Website publication](../website/README.md#publish) ·
  [Release procedure](releasing.md)

## Current state and progress

```text
Goal: a usable CLI and shared skill with verifiable releases
|-- RELEASED  v0.1.14 on GitHub (prerelease); v0.1.12 on crates.io
|-- DEPLOYED  v0.1.14 website and installer verified against the merge commit
|-- VERIFIED  Four v0.1.14 native archives and installer with signed build provenance
|-- TESTED    Isolated upgrade using the attested v0.1.14 macOS arm64 archive
|-- TESTED    Fresh v0.1.12 crates.io install and lease expiry on macOS arm64
|-- TESTED    v0.1.11 beta smoke checks on two host CLI targets and macOS Codex
|-- ON MAIN   Lifecycle and history fixes passed Rust and Website checks
|-- RELEASED  Bulk stop awaits finalization with unreadable launch metadata in v0.1.13
|-- TESTED    Single-job stop uses the shared stop bound
|-- TESTED    Single-job stop exits 1 when the wait ends in stopping, even with a broken stderr pipe
|-- RELEASED  Portable skill leads with the ordinary managed preview workflow in v0.1.13
|-- TESTED    v0.1.13 detached preview, handoff and stop in Freehand CLI on macOS arm64
|-- LIMITED   Native Next.js 16.4.5 failed in both rechecked macOS sandboxes
|-- TESTED    v0.1.9 lifecycle on native macOS arm64 and Linux x86_64
`-- LIMITED   Restricted Linux profiles and whole-client exit
```

**v0.1.12 GitHub prerelease.** Published on 2026-12-03 from `c8dcb12`. All
four native archives passed the release workflow. The archive checksums and
build attestations for all four archives and the installer were verified.
The macOS arm64 archive and installer passed isolated smoke tests.
[GitHub prerelease](https://github.com/jaredchu/proclease/releases/tag/v0.1.12) ·
[Release workflow](https://github.com/jaredchu/proclease/actions/runs/47031762608) ·
[Release notes](releases/v0.1.12.md)

**v0.1.12 website.** Website checks deployed `c8dcb12` from `main`. The
live homepage, installer, and download selector matched the commit. All four
release archives were publicly downloadable.
[Website deployment](https://github.com/jaredchu/proclease/actions/runs/47033561296)

**Bulk-stop FAQ.** The published FAQ explains that a filtered stop selects
jobs again after a dry run and directs readers to stop by ID when only specific
jobs were approved. The disclosure passed live Chrome checks at phone and
desktop widths.
[Live FAQ](https://proclease.com/#faq) ·
[Tagged bulk-stop reference](https://github.com/jaredchu/proclease/blob/v0.1.12/README.md#bulk-stop)

**Beta support and verification.** The published FAQ gives the
v0.1.12 CLI beta modes and platforms. It and the Experiments introduction
link to the scoped v0.1.11 verification. The v0.1.9 experiment remains a
separate historical series. Both fixes deployed on 2026-12-06. All 16 live
files matched the build from `1e107c6`.
[Live experiments](https://proclease.com/experiments/) ·
[Website deployment](https://github.com/jaredchu/proclease/actions/runs/47605726449)

**Freehand CLI.** On 2026-12-15, the v0.1.13 package passed discovery and
explicit skill use in a trusted Freehand 0.1.5 project. A detached loopback
preview survived the launching session's exit. A fresh session confirmed the
original deadline, stopped the job by ID and verified port closure.
[Setup](../README.md#install-in-freehand) ·
[Recorded check and limits](agent-compatibility.md#freehand-cli-check)

**December 21 recheck.** The [Freehand 0.1.6 handoff](agent-compatibility.md#freehand-cli-check)
passed with the released v0.1.13 macOS arm64 archive, including an ordinary
keyed retry. Neither [macOS profile](agent-compatibility.md#native-nextjs-recheck)
met the Next.js polling retirement criteria. A separate local archive check packaged
all five skill files from `a79d35b` with a build from `23892a2` and passed
link and expiry checks. The [retirement check](../skills/proclease/references/nextjs-polling.md)
was absent from the v0.1.13 archive and verified in all four v0.1.14 archives.

**v0.1.12 crates.io.** The crate was published from `crates-v0.1.12` on
2026-12-03. That tag and the binary release tag both point to `c8dcb12`.
All 120 tests passed in the extracted crate on macOS arm64, and the public
download matched the verified package byte for byte. Its registry SHA-256 is
`c86e9ffdea8f4a01a4e2dbac5a14954f13dd3bd840da5a3e9602f11f4ece96ee`.
A fresh `cargo install --locked` from crates.io on macOS arm64 passed an
isolated smoke test. The running job reached `expired` with reason `deadline`
in 5.2 seconds under a five-second lease. The command and its supervisors exited.
[crates.io](https://crates.io/crates/proclease/0.1.12) ·
[Publication commit](https://github.com/jaredchu/proclease/tree/crates-v0.1.12)

**v0.1.11 beta.** [v0.1.11](https://github.com/jaredchu/proclease/releases/tag/v0.1.11)
shipped as an experimental prerelease on 2026-11-25 and entered public beta
on 2026-12-02. GitHub lists the release as a prerelease. It includes foreground
signal handling, release provenance, lifecycle fixes and terminal-output
hardening. The four native
archives and installer have signed build provenance. The
[registry record](verification.md#v0111-registry-publication-and-shutdown-test-2026-11-25)
also documents a later shutdown test correction. The preceding v0.1.10 release
updated the skill's registry handoff and exact-ID cleanup guidance.
[v0.1.11 notes](releases/v0.1.11.md) · [Publication verification](verification.md#v0111-publication-2026-11-25) ·
[crates.io](https://crates.io/crates/proclease/0.1.11) ·
[v0.1.10 publication](verification.md#v0110-publication-2026-11-22)

**v0.1.11 beta validation.** The published archives passed the scoped host CLI
checks in both launch modes on native macOS arm64 and glibc Linux x86_64. The
packaged skill also passed the detached Vite workflow in the tested macOS arm64
Codex configuration, including fresh-session handoff after client cancellation
and exit. The maintainer approved the beta for this verified scope on
2026-12-02. [Verification](verification.md#v0111-scoped-beta-validation-2026-12-02)

**Lifecycle fixes on main.** Commit `a503caa` reached `main` on 2026-12-03.
Rust checks passed on Ubuntu and macOS, including installation from packaged
source with Rust 1.89. Website checks passed, deployed the site, and verified
that the live files matched the commit.
[Commit](https://github.com/jaredchu/proclease/commit/a503caa9b384e2dcbf30672459eb4fd3455747eb) ·
[Rust checks](https://github.com/jaredchu/proclease/actions/runs/47024847319) ·
[Website checks](https://github.com/jaredchu/proclease/actions/runs/47024847208)

**Concurrent foreground stops.** The source client joins the existing shutdown
when a second stop receives an already-stopping reply. A regression test queues
two callers for one file-control batch and checks that both observe `stopped`
with the original lease deadline. The test reproduced the error before the fix
and passed on macOS arm64 afterward. In five local CLI trials, all 12 concurrent
stop calls per trial returned `stopped`. [Control behavior](architecture.md#consistency-and-retry-semantics)

**Bulk-stop teardown.** Observation checks the saved record again after a failed
endpoint probe. Bulk dispatch also recognizes a terminal record published after
an `unknown` selection. Two regression cases reproduced the false unverified
result before the fix and passed on macOS arm64 afterward.
An Ubuntu CI failure exposed a remaining case when `launch.json` is unreadable.
Observation now shares bulk stop's 12-second fallback bound, giving the keeper
time to save the terminal record after the socket closes. The new regression
reproduced the failure before the fix and passed afterward on macOS arm64 and in
a Linux arm64 container.
[Ubuntu CI failure](https://github.com/jaredchu/proclease/actions/runs/47037000384/job/144015588519) ·
[Observation and teardown](architecture.md#one-job-two-supervision-processes)

**Startup observation.** A failed probe of a `starting` job triggers a fresh
probe if the job reaches `running` during the observation and the probe budget
allows it. The regressions open the socket or file endpoint between the failed
probe and the reread. They check the reported state and the expired budget.
[Observation](architecture.md#one-job-two-supervision-processes)

**Foreground startup errors.** The launcher releases the root lock before
waiting for the foreground keeper to finish. The regression checks that a
child can acquire that lock after its liveness pipe closes during startup
cleanup. [Startup behavior](architecture.md#one-job-two-supervision-processes)

**Single-job stop exit status.** A stop that observes `unknown` while waiting
for shutdown returns the job record and exits 1. The macOS arm64 regression
reproduced exit 0 before the fix and verifies the retained diagnostic.
[Stop behavior](../README.md#lease-rules)

**Single-job stop with unreadable launch metadata.** After Stop is acknowledged,
the client now uses the shared 12-second fallback. Two detached/socket CLI
regressions reproduced the parse error before the fix and passed on macOS arm64
afterward. With a foreign PID context and a closed endpoint, a delayed final
record was returned as `stopped` with exit 0. An aged record without verified
cleanup returned `unknown` with exit 1 and kept the job ID. A separate fixture
allowed the full window to elapse and observed that same diagnostic after 12.02
seconds. [Control behavior](architecture.md#consistency-and-retry-semantics)

**Single-job stop timeout.** When the wait ends with the job still
`stopping`, the CLI prints that record and exits 1. The socket regression
keeps the endpoint reachable after acknowledging Stop, leaves the launch
metadata unreadable, and asserts at least 12 seconds elapsed. It checks
the returned state, ID, reason and exit status. On macOS arm64 it reproduced
exit 0 before the fix and passed afterward. The same regression verifies
the job-specific timeout message on stderr and the JSON record on stdout.
Additional checks cover the human-readable job table and timeout message,
empty stderr for `stopped` and `unknown`, and exit 1 with the JSON record
intact when the stderr pipe has no reader. All five tests passed on macOS
and Ubuntu for commit `0cbb3a4`.
[CI results](https://github.com/jaredchu/proclease/actions/runs/47664054994) ·
[Control behavior](architecture.md#consistency-and-retry-semantics)

The broken-pipe fixture now creates the pipe in a child process and checks
that a write fails before it starts the CLI. This avoids an inheritance
window on macOS when the parent runs tests concurrently. On macOS arm64,
the revised test observed exit 101 with the old diagnostic and passed with
exit 1 on the current implementation. The full local suite passed.

**Guardian spawn failure.** When the keeper exits during startup, the launcher
rereads the saved job record so it can report the original launch failure. A
regression publishes the error between the initial read and the exit check. It
reproduced the generic error before the fix and passed on macOS arm64 afterward.
[Startup behavior](architecture.md#one-job-two-supervision-processes)

**Keeper exit before saving its PID.** If the launcher reaps its keeper before
any PID was saved, it records a `failed` launch. The macOS arm64 regression
verifies that the key returns that record and becomes available again after
normal retention removes it. [Startup behavior](architecture.md#one-job-two-supervision-processes)

**Abandoned shutdowns.** A job whose endpoint is unavailable and whose group
absence remains unverified reads as `unknown` after the finalization window.
The macOS arm64 regression reproduced the old bulk-stop timeout and verified
that two successive calls now report `unverified`. It also checks that the saved
record stays intact and is protected from pruning.
[Shutdown observation](architecture.md#one-job-two-supervision-processes)

**Foreground force-kill.** After a successful forced group kill, the keeper
proceeds directly to reaping and finalization. A regression using a disposable
process group reproduced the extra grace sleep before the fix and passed on
macOS arm64 afterward. [Foreground sessions](architecture.md#foreground-sessions)

**Interrupted launch preparation.** Both launch files are published together
before the keeper starts, leaving the retry key available after an interruption
in staging. The regression interrupts the publication path between those writes
and checks retry lookup and cleanup. A second test covers a failed sync after
publication. Missing metadata on an already published job remains ambiguous.
[Launch publication](architecture.md#consistency-and-retry-semantics)

**Interrupted startup after publication.** Collection releases the retry key
if the launcher is gone and the keeper never claimed the startup gate. The
regressions check that a keeper holding the gate preserves the reservation and
that recovery lets an ordinary retry launch once. They also check that malformed
gate data keeps its reservation and that a delayed keeper with an open gate
cannot claim a replacement with the same short ID. Older reservations without a
gate still need independent evidence for removal.
[Retry recovery](architecture.md#consistency-and-retry-semantics)

**Capture status during collection.** A named pipe at `capture.status` now
produces a per-job warning. The CLI regression checks that collection preserves
the affected job, removes healthy overdue history, and permits an unrelated
keyed launch. [Capture metadata](architecture.md#consistency-and-retry-semantics)

**v0.1.11 onboarding.** On 2026-12-02, the README and homepage moved the
download, PATH and version checks, first lease, and optional skill setup
ahead of reference material. The live v0.1.11 installer and first expiry check
passed on both native beta CLI targets. [Website checks](../website/README.md#search-and-answer-engine-decisions) ·
[GitHub discovery](github-discovery.md)

**Earlier compatibility.** The real-agent checks covered v0.1.7 and source builds
leading up to v0.1.9. The tested macOS Codex and Claude Code profiles passed the
Vite lifecycle and the retry and Next.js workflow with explicit reuse and
polling opt-in. The recorded Claude observer deviation qualifies that result.
The native Linux default Claude profile passed. Default detached/socket mode
remains unsupported in the tested Linux Codex and strict Claude profiles.
Foreground/file mode passed cross-call controls within retained execution
tasks in both. [Compatibility matrix](agent-compatibility.md) ·
[Foreground verification](verification.md#foreground-sessions-and-file-control-unreleased-source-2026-11-12)

**Lifecycle evidence.** The published v0.1.9 binary passed all 1,020 product
trials and 120 observer controls in the primary protocol v2 series on native
macOS arm64 and Linux x86_64. The report retains the superseded v1 series and
explains the observer correction. These host CLI tests establish the scoped
lifecycle outcomes. Comparative performance and broader agent compatibility
remain unmeasured. [Experiment report](experiments/v0.1.9/README.md) ·
[Related tools](comparison.md)

### Portable skill workflow

The v0.1.13 [skill](https://github.com/jaredchu/proclease/tree/v0.1.13/skills/proclease) leads with launch, bounded
readiness, handoff and cleanup by job ID. It uses the shared registry, preserves
keyed retries and links to packaged guidance for foreground sessions, bulk stop,
job state and resource diagnostics, and the tested Next.js polling recipe.

On 2026-12-05, the source crate included all four references. The local macOS
arm64 candidate archive and an isolated installer run preserved the skill files
byte-for-byte, and the archive check resolved the relative links and anchors.
The extracted binary also passed the expiry smoke check. Formatting, Clippy and
all 121 Rust tests passed. The tests cover retained retries, finalization after
`stopping`, and a stop whose outcome remains `unknown`.

Two fresh Codex CLI 0.173.0-alpha.4.1 sessions requested gpt-6.2-astra at medium
effort and explicitly read the extracted skill in one isolated macOS arm64
fixture. The first launched a keyed local HTTP preview from its intended
directory, verified the page and handed off the job ID and expiry. The second
found the same job and confirmed it stopped. A separate CLI run forced a
readiness timeout and repeated the same key. It recovered one job with the
same expiry, then stopped it by ID. These checks cover explicit skill use on
the tested host. Changes in model effort, implicit skill selection and other
host profiles were outside this check.

The review revision qualifies socket-start guarantees and collection of older
records by version and observation evidence. It keeps the published skill link
separate from the source checkout instructions. The archive and installer
checks passed through a symlinked scratch path, and all 121 Rust tests passed
again.

Two additional fresh sessions explicitly read the revised skill. One forced a
log-readiness timeout on a real local service, repeated the same launch key,
verified the original ID and expiry, and confirmed the stop. The other used a
synthetic older-client fixture. It received exit zero with `stopping`, read
`unknown` on a later registry check, and reported cleanup as unverified. The
second case checks how the instructions handle simulated tool output.
The ordinary two-session handoff also passed on the revision. In a separate CLI
replay, `stop` returned `stopped` before the keeper saved finalization. A bounded
readback confirmed the final record for the same ID.

The Next.js polling example uses each request's chosen key and labels. A CLI
fixture used the example's environment prefix with a disposable command. Two
requests in one registry produced distinct jobs, and retrying the first key
returned its original ID and expiry. Both jobs finalized after exact-ID stops.
The rebuilt archive and clean installer checks passed with the revised reference.

### v0.1.13 release candidate

On 2026-12-06, the v0.1.13 candidate `7df9f91` passed all four
native release lanes on macOS arm64 and Intel and glibc Linux arm64 and
x86_64. The jobs checked native architecture, formatting, Clippy, lifecycle
tests, optimized builds, archive expiry and installer checksum handling.
The combined checksum check passed. All four downloaded archives matched
their checksums and packaged the five skill files.
[Release workflow](https://github.com/jaredchu/proclease/actions/runs/47613302392) ·
[Candidate release notes](https://github.com/jaredchu/proclease/blob/7df9f91eeae07555897bd7b66f21e9a6e35d473d/docs/releases/v0.1.13.md)

An isolated macOS arm64 upgrade used the published v0.1.12 installer and
archive and the CI-built v0.1.13 archive. It preserved the old versioned
skill directory, finished history and a live job's ID, process, deadline
and log. A keyed retry returned the original job and its original deadline.
Stopping that ID reached a final `stopped` record. The check covered binary
and versioned skill storage using `--skills none`.

### v0.1.13 publication

Published the GitHub prerelease on 2026-12-06 from `7df9f91`. Before
publication, all four draft archives matched their individual and combined
checksums. GitHub verified build provenance for the four archives and the
installer against the release workflow, tag and source commit. The isolated
v0.1.12 upgrade passed again with the attested macOS arm64 archive. Binary
inspection found an ad hoc signature on arm64 and an unsigned Intel
executable. The published notes state the distinction.
[GitHub prerelease](https://github.com/jaredchu/proclease/releases/tag/v0.1.13) ·
[Tagged build workflow](https://github.com/jaredchu/proclease/actions/runs/47613736741)

The website deployed the same commit. All 16 live files and all ten public
release assets matched the verified files. The GitHub links and all four
archive URLs resolved, and the live installer installed the expected CLI
and all five skill files in an isolated macOS arm64 setup.
[Live install section](https://proclease.com/#install) ·
[Website deployment](https://github.com/jaredchu/proclease/actions/runs/47614116749)

The [upgrade and shutdown note](https://proclease.com/experiments/#v0113-upgrade-and-shutdown)
summarizes the isolated macOS arm64 upgrade and the Ubuntu bulk-stop regression
as separate release checks alongside the historical v0.1.9 trials.

### v0.1.14 publication

The [release notes](releases/v0.1.14.md) describe the single-job `stop`
fixes since v0.1.13. On macOS arm64, a simulated supervisor acknowledged a
stop but kept its socket open without finalizing. With readable launch
metadata and a 100 ms grace, the verified v0.1.13 archive returned `stopping`
and exit 0 after about 2.1 seconds. The post-tag source returned the same
state with exit 1 and a timeout diagnostic. The new regression tests this
separately from the 12-second fallback for unreadable metadata.

The initial v0.1.14 [PR build](https://github.com/jaredchu/proclease/actions/runs/51731074195)
had a linker signature on Apple Silicon but no signature on Intel. The
release packages now use explicit ad hoc signatures on both macOS targets.
Both passed strict verification after extraction. These are not Developer ID
signatures or notarization.

Published the [experimental prerelease](https://github.com/jaredchu/proclease/releases/tag/v0.1.14)
from `300196e` on 2026-12-25. The [tag workflow](https://github.com/jaredchu/proclease/actions/runs/51735396060)
passed 50 unit and 77 lifecycle tests per native target. All four archives
and the installer passed provenance verification against the workflow, tag
and commit. The macOS arm64 package passed isolated upgrade, expiry and
checksum rejection checks. All ten anonymous downloads matched the draft.

[PR #17](https://github.com/jaredchu/proclease/pull/17) merged after publication
at `d2383eb` with the same tree as the tag. All 16 [deployed files](https://github.com/jaredchu/proclease/actions/runs/51738527325)
matched that commit, including the installer.

## Canonical references

- [Architecture and safety limits](architecture.md) · [Shared skill](../skills/proclease/SKILL.md)
- [Freehand setup](../README.md#install-in-freehand) · [Agent compatibility](agent-compatibility.md)
- [Verification and release history](verification.md) · [Release notes](releases/)
- [Website deployment and canonical address](../website/README.md#canonical-url-and-redirects) ·
  [GitHub discovery](github-discovery.md). Search-ranking and traffic effects
  remain unmeasured.

## Open questions

- Exercise the ordinary preview workflow in Freehand as it is used in real
  projects. Verify additional profiles and platforms before expanding the
  Freehand support claims.
- Early client exit can leave records unverified. In the tested strict Claude
  profile, private localhost also prevents cross-call HTTP access. The
  [compatibility matrix](agent-compatibility.md) retains four older unknown
  Codex records and six unverified foreground records. Test unmeasured profiles
  directly before claiming support.
- Same-user file control establishes no authenticated agent identity. Queue
  admission is per client and relies on private same-user state.
  [Operational limits](architecture.md#security-and-operational-limits)
- Stable macOS promotion requires Developer ID signing and notarization.
  [Release procedure](releasing.md)
