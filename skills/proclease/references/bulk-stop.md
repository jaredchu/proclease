# Bulk stop

Check `proclease stop --help` for `--all` and its filters. Bulk stop is
available from v0.1.5. Run it in the registry whose jobs the user authorized.

```sh
proclease stop --all --owner OWNER --task TASK --dry-run --json
```

Use the dry run to find candidates. For cleanup of specific jobs, confirm the
intended ID, directory, command and authority for each, then use
`proclease stop JOB_ID --json` and check the terminal state by ID.

When applying a bulk stop, the CLI selects the matching set anew. Jobs can
appear between dry run and apply. Apply only if authority covers every match at
execution time. Owner and task are declared labels and both filters must match
when supplied together. Apply unfiltered `stop --all` only when the user
explicitly authorizes stopping every job in the selected registry.

Inspect every `results[]` entry. `finished` confirms the job reached a terminal
state. `would_stop` in a dry run identifies a candidate and sends no stop
request. Report `unverified` or `failed` entries, their errors and any warnings.
A nonzero exit or `complete: false` means the operation needs follow-up.
Never signal saved PIDs.

A CLI upgrade leaves existing jobs with their original supervisors. Versions
without retention locking can collect history while a newer client is applying
a bulk stop. The retention guarantee requires all clients and keepers sharing
the registry to honor it. Preserve existing jobs through upgrades.
