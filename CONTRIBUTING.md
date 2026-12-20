# Contributing to iRoute

Contributions should improve verified task completion without adding
unjustified model calls, context, latency, cost, permissions, or dependencies.
By participating, you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).
Report vulnerabilities privately through [SECURITY.md](SECURITY.md).

## Before changing code

- Search issues and pull requests.
- Open an issue first for changes to the CLI contract (commands, flags,
  `--json` output, exit codes), configuration or stored state, security,
  crate boundaries, routing policy, or other externally visible behavior.
- Keep one pull request focused on one coherent outcome.
- Read the [README](README.md) for current behavior and the
  [roadmap](ROADMAP.md) for planned work and its acceptance checks.

## Development loop

Use Rust 1.89 or newer and run from the repository root.

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Changes to the opt-in `coding` build, which targets macOS and Linux, also run:

```bash
cargo clippy --locked -p iroute --all-targets --features coding -- -D warnings
cargo test --locked -p iroute --features coding
```

Changes to release packaging also run:

```bash
python3 -m unittest discover -s scripts
node --test scripts/npm/iroute.test.js
```

The tests use temporary projects and loopback HTTP fixtures. They also
validate against local specification fixtures when those files are present.
The fixtures are not part of the repository, and those checks are skipped
without them.

## Crate boundaries

Do not add a workspace crate or reverse a dependency direction without a
prior issue.

- `iroute-core`: shared configuration and report types. It depends on no
  other workspace crate.
- `iroute-storage`: the project SQLite journal, schema migrations, history,
  sessions, recovery, and the reuse index. It depends only on `iroute-core`.
- `iroute-providers`: provider protocol adapters for Ollama, OpenAI,
  Anthropic, and ChatGPT. It depends on no other workspace crate.
- `iroute-app`: configuration loading, routing, execution, credentials,
  sandboxing, and the coding engine. It depends on the three crates above.
- `iroute`, in `crates/iroute-cli`: the `iroute` binary, including the command
  grammar, terminal interaction, and output. It depends on `iroute-app` and
  `iroute-core`.

Keep provider HTTP protocols in `iroute-providers`, SQL in `iroute-storage`,
and argument parsing and terminal concerns in `crates/iroute-cli`. Organize by
cohesive feature and split large responsibilities rather than hiding them in
catch-all modules.

## Contracts and compatibility

The public contract is the command grammar, the versioned `--json` responses,
the exit codes, the configuration schema, and the project state under
`.iroute/`. Compatible additions stay optional. Removals, renames, narrowed
values, stronger requirements, or changed meaning are breaking. Call them out
as breaking in the issue, the pull request, and the changelog.

Public changes update the implementation, tests, `README.md`, and
`CHANGELOG.md` together. Stored-state changes include an in-place SQLite
migration and update the upgrade and rollback notes in
[RELEASE.md](RELEASE.md).

## Evidence by change type

| Change | Minimum evidence |
|---|---|
| CLI grammar or `--json` output | CLI tests for the versioned response and exit code |
| Routing, execution, or recovery | success, failure, interruption, resume, and budget tests |
| Storage or migration | a migration test from the previous schema plus rollback impact |
| Provider adapter | protocol tests against loopback fixtures, including errors and limits |
| Approval, path policy, sandbox, or credentials | threat explanation and adversarial negative tests |
| Coding engine | fixture tests run with the `coding` feature |
| Release packaging | release script tests and a verified local bundle |
| Routing or model-quality claims | measured evaluation evidence with its conditions recorded |

## Pull requests

Use the template and list exact commands and results. Call out CLI contract,
stored-state, security, privacy, cost, latency, provider, and platform impact.
Conventional Commit subjects are preferred, for example `feat(cli): ...`,
`fix(storage): ...`, or `docs(release): ...`.

Maintainers merge after the secret scan, any other required checks, and
review pass. They may request a written design decision, split an oversized
change, or reject a change that weakens approvals, path policy, sandbox
isolation, compatibility, or crate boundaries.

## Contribution terms

Contributions are accepted under Apache-2.0 section 5. Do not submit customer
data, credentials, proprietary evaluation data, private advisories, or code with
an incompatible license. Governance and escalation are described in
[GOVERNANCE.md](GOVERNANCE.md).
