# Working on AICX

AICX indexes local coding sessions and retrieves evidence from them. The
workspace contains the CLI, MCP server and libraries under `crates/`.

1. Read the relevant implementation, callers and tests. Keep unrelated work
   intact. Use invented data in tests, examples and reports.
2. Build from the repository root with `cargo build --locked`. Run
   `cargo run --locked --bin aicx -- --help` to check the local CLI.
3. Add a regression test for behavior changes. Run the affected tests first,
   then `cargo test --locked --workspace`. Exercise the changed command with
   synthetic inputs. Avoid reading or changing a contributor's session store.
4. Run `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`
   and `git diff --check`. Report any checks you skipped and why.

For installation changes, keep the [prebuilt packages](docs/install-paths.md)
usable without a Rust toolchain. See [Contributing](CONTRIBUTING.md) for the
Git hooks and pull request process.
