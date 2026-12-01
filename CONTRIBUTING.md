# Contributing

Issues and pull requests are welcome.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Keep diffs small and add no explanatory comments in code; names should carry the meaning.
- Memory is the main constraint: any increase in agent RSS must be justified with a measurement (`bench/agent-k3s.sh`, `bench/cluster-net.sh`).
- Behaviour changes to the agent should keep `bench/node-checks.sh` passing.
- Security issues: please open a private advisory on GitHub instead of a public issue.
