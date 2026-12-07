# Next.js polling in restricted agent hosts

In the tested macOS agent profiles, Next.js 16.4.5 with Turbopack could fail
with `unable to start FSEvent stream`. Both watcher layers needed polling.
With the user's agreement to edit application config, use the following setup
and retain the host sandbox and the existing bundler.

1. Merge a top-level `watchOptions: { pollIntervalMs: 250 }` into the
   existing `next.config`.
2. Use the owner, task and unique request key chosen before the first launch
   in the [launch guidance](../SKILL.md#launch-verify-and-hand-off). Substitute
   those values in the example and prefix the ProcLease invocation to set
   Watchpack's polling interval.

   ```sh
   env WATCHPACK_POLLING=250 proclease run --owner OWNER --task TASK --key REQUEST_KEY --ttl 45m --json -- npm run dev
   ```

   Keep the key, labels, directory, exact prefix and arguments on a retry.
   Use a different key for each independent request in the same registry.
   Adding the variable to an existing launch changes its environment and
   requires a deliberate new request. ProcLease does not change the
   application config itself.
3. Check the initial page and an edited page over HTTP. Report relevant watcher
   diagnostics even if the pages work. This recipe was tested with Next.js
   16.4.5. Verify the outcome for the current application and host.

**Retirement check.** After a Next.js, client, or sandbox update, retest a
disposable Next.js fixture on each affected macOS agent profile. Keep that
profile's sandbox and the existing bundler. Omit both polling overrides and
launch with a new request key. Require the initial marker and the updated
marker after an edit over HTTP, with clean watcher diagnostics and the same
job ID. Stop the fixture by exact ID and confirm it stopped. Record the
passing client and Next.js versions, and retire the recipe only for the
profiles that pass.
