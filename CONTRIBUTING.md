# Contributing to mcp-keepalive

Thanks for helping! Issues and pull requests are welcome.

## Ground rules

- Be kind and constructive. Assume good intent.
- For security vulnerabilities, do **not** open a public issue — see
  [SECURITY.md](SECURITY.md) for private reporting.
- Keep changes focused: one fix or feature per PR is easier to review.

## Development setup

You need a stable Rust toolchain (1.75+):

```sh
git clone https://github.com/raghavkhandal72-coder/mcp-keepalive
cd mcp-keepalive
cargo test
```

## Before you open a PR

All three must pass (CI enforces them on Linux, macOS, and Windows):

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- Bug fixes should come with a regression test.
- New behavior needs tests and a README update if it is user-visible.
- Match the existing code style; `cargo fmt` is the arbiter.

## Pull requests

1. Fork and branch from `main`.
2. Describe *what* changed and *why* in the PR body; link related issues.
3. Note any behavior change, new flag, or output-format change explicitly.

## License

By contributing, you agree your contributions are licensed under the
[MIT License](LICENSE).
