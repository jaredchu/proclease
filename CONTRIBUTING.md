# Contributing

Bug reports and pull requests are welcome. Start with [project context](docs/project-context.md)
and [project instructions](AGENTS.md). Contributions are provided under the
[MIT license](LICENSE).

For process issues, include the OS, ProcLease version, reproduction commands,
expected result and observed lifecycle state. Remove credentials and private
application data from reports and logs.

## Checks

Use a current stable Rust toolchain and `/usr/bin/python3`:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

Use isolated private state for process tests and stop their services. Keep build
outputs, test state and private diagnostics out of Git. See the
[verification record](docs/verification.md) for tested behavior and limits.
