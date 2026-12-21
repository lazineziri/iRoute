# Changelog

All notable user-visible changes are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and release versions
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- iRoute is now a local Rust command-line tool. The `iroute` binary replaces
  the .NET server runtime. See the [README](README.md) for the commands and
  the [release guide](RELEASE.md) for packages, installation, and upgrades.
- The default effort is `auto`. It follows the task: low for a summary, medium
  for an explanation, high for a review or a change. A fixed level set with
  `iroute effort set` is used as it is.
- `iroute run` and a goal typed in the session no longer always use the
  `worker` slot. Pass `--slot`, or use the `manual` profile, to choose it
  yourself. With `--allow-remote`, a goal can now be drafted by an API model
  bound to `architect` or `executor`, not only reviewed by one.
- `iroute review` and `/review` use the `architect` slot instead of `worker`.
  Batched review keeps its slot.
- `iroute effort show` reports no output limit for `auto` and lists the limit
  of each level.
- Guided setup leaves the worker model and the effort on `auto` unless you
  choose them.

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
- A setup check. The terminal session opens with a checklist of the project,
  its providers and the four slots, says why a goal could not run, and offers
  guided setup. `/setup` runs it inside the session. `iroute status`,
  `iroute doctor` and `iroute setup --check` show the same checklist and
  report it as `readiness` with `--json`.
- Task-based routing. Each goal gets one routing decision from fixed rules:
  the slot and effort follow the task, and the decision is shown before the
  run and reported as `task_route` with `--json`. A high-risk goal is reviewed
  by a second slot under the rules of `--verify-with`.
- Role-aware `auto` slots. `architect` and `executor` take the strongest
  available model, `worker` a middle one and `scout` the smallest.
- A styled terminal session: colour and symbols on a terminal, a live progress
  line, and arrow-key history. Piped output and `--json` stay plain.
  `--no-color` and `NO_COLOR` turn colour off.

### Removed

- The .NET runtime (`src/`), its deployment assets (`deploy/`), contract
  specification (`spec/`), and documentation (`docs/`). They remain in Git
  history at `2509a89`, tagged `v0.1.0-alpha.4`. State from a .NET workspace
  is not migrated; see the [release guide](RELEASE.md).

## Earlier releases

`0.1.0-alpha.1` through `0.1.0-alpha.4` were prereleases of the .NET runtime.
Their changes are recorded in the
[changelog at `v0.1.0-alpha.4`](https://github.com/lazineziri/iRoute/blob/v0.1.0-alpha.4/CHANGELOG.md).
