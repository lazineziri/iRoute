# Changelog

All notable user-visible changes are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and release versions
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- iRoute is now a local Rust command-line tool. The `iroute` binary replaces
  the .NET server runtime. See the [README](README.md) for the commands and
  the [release guide](RELEASE.md) for packages, installation, and upgrades.

### Added

- One-command installs: `npm install -g @iroute-dev/cli`, `pip install iroute`,
  and `cargo install iroute`. The npm and pip packages carry a prebuilt binary
  for macOS (Apple silicon and Intel) and Linux (x86-64 and ARM64, glibc 2.28
  or newer).
- Verified reports, project-scoped report reuse, crash recovery, four-slot
  model routing, Git-backed review, approval-gated patches, sandboxed Cargo
  tests, and an interactive terminal session.
- Provider adapters for local Ollama, strictly isolated Ollama, the OpenAI
  API, and the Anthropic API, plus a ChatGPT subscription preview on macOS.
- An opt-in `coding` build with a repository index, dependency impact,
  scoped coding plans, verified Rust patches, parallel worktrees, and patch
  evaluation. See the [roadmap](ROADMAP.md).
- A release script that builds native bundles with checksums, an optional
  publisher signature, and a reproducibility check.

### Removed

- The .NET runtime (`src/`), its deployment assets (`deploy/`), contract
  specification (`spec/`), and documentation (`docs/`). They remain in Git
  history at `2509a89`, tagged `v0.1.0-alpha.4`. State from a .NET workspace
  is not migrated; see the [release guide](RELEASE.md).

## Earlier releases

`0.1.0-alpha.1` through `0.1.0-alpha.4` were prereleases of the .NET runtime.
Their changes are recorded in the
[changelog at `v0.1.0-alpha.4`](https://github.com/lazineziri/iRoute/blob/v0.1.0-alpha.4/CHANGELOG.md).
