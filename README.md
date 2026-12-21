# iRoute

This Rust workspace implements verified reports, project-scoped report reuse, crash recovery, four-slot model routing, Git-backed review, approval-gated patches, sandboxed Cargo tests, and an interactive terminal session. The previous .NET baseline is available in Git history at `2509a89`.

The [v0.2 roadmap](ROADMAP.md) orders the future Coding Intelligence work and records the acceptance checks for each ticket.

## Install

```console
npm install -g @iroute-dev/cli
pip install iroute
cargo install iroute
```

The npm and pip packages contain a prebuilt binary for macOS (Apple silicon and Intel) and Linux (x86-64 and ARM64, glibc 2.28 or newer). `cargo install` builds from source with Rust 1.89 or newer; add `--locked` to build with the dependency versions the release was tested with. Then run `iroute` in a project folder.

These packages are published with each tagged release, starting with 0.1.0. Until that release exists, build from source as described below.

## Build and run

Use Rust 1.89 or newer. Build the `iroute` binary from the repository root.

```console
cargo build --locked
cargo run --locked -- help
cargo run --locked -- --project /path/to/existing/workspace init
cargo run --locked -- --project /path/to/existing/workspace setup --check --json
```

Install the binary with `cargo install --locked --path crates/iroute-cli` from this workspace.

See the [release guide](RELEASE.md) for native packages, checksum verification, installation, and project-state upgrades.

### Available commands

| Command | Result |
| --- | --- |
| `iroute` | Open an interactive session for the current project folder. |
| `iroute version`, `iroute --version` | Build version, operating system and architecture |
| `iroute help [command]`, `iroute [command] --help` | Command grammar and flags |
| `iroute init [--force]` | Create a minimal project config and append local state ignore rules to `.gitignore`. Existing config is preserved unless `--force` explicitly requests replacement. |
| `iroute config path` | Resolved user, project and project-local paths and whether each exists |
| `iroute config show [--effective]` | Effective configuration with credential references redacted |
| `iroute config get <key> [--effective]` | Effective value for a dotted key |
| `iroute config explain <key>` | Setting history with its source and any applied policy adjustment |
| `iroute config validate` | Validate each loaded configuration layer and the effective result |
| `iroute setup`, `iroute setup --check` | Guide project and provider setup, or run read-only diagnostics that include the setup checklist. |
| `iroute sessions list`, `show`, `resume`, `delete` | Manage this project's saved terminal sessions and run references. |
| `iroute tasks list`, `show`, `graph` | Inspect journaled task states and dependencies for a project run. |
| `iroute permissions show`, `set`, `explain` | Inspect the effective policy, set scoped preferences, and see tool requirements. |
| `iroute plan "goal" [--patch proposal.diff] [--output plan.json]` | Save a report or patch plan in the project journal and optionally export its JSON. |
| `iroute apply [plan-id] --preview` | Check a saved patch plan against the workspace and display the diff and file hashes. |
| `iroute apply [plan-id]` | Show a single-file patch and request approval before applying it on macOS or Linux. |
| `iroute run "goal" [--slot worker] [--verify-with architect]` | Run a bounded model task. iRoute picks the slot and effort from the goal unless you name them, and a second slot reviews the verified draft when the goal is high risk or you ask for it. |
| `iroute run "goal" --input notes.txt --reuse` | Reuse an eligible verified local JSON report or run normal local inference. |
| `iroute run "goal" --tool source-summary --input notes.txt` | Count lines and bytes and verify a source excerpt without involving a model. |
| `iroute run "goal" --tool cargo-test --image sha256:…` | Approve a fixed offline Cargo build and test command in a local Docker sandbox. |
| `iroute review [path] [--preview] [--batched]` | Inspect Git-tracked context or produce a verified repository report. Use `--batched` to checkpoint a larger review. |
| `iroute status` | Show active and interrupted runs, recent history, and the latest report for this folder. |
| `iroute reports show [--latest \| --run <run-id>]` | Read the latest verified report or select a completed run in this folder. |
| `iroute resume [run-id]` | Continue an interrupted run in the current project. Use an ID to select a specific run or retrieve its committed result. |
| `iroute providers list`, `add`, `show`, `test`, `remove` | Manage Ollama, isolated Ollama, OpenAI API, and Anthropic API registrations. |
| `iroute models list`, `show`, `test` | Discover model IDs and capabilities or run the built-in smoke fixture. |
| `iroute slots list`, `set`, `reset`, `test` | Bind and inspect the four named positions and their ordered fallbacks. |
| `iroute profiles list`, `show`, `use`, `iroute effort show`, `set` | Inspect and persist routing and execution controls. |
| `iroute auth list`, `set-key`, `status`, `remove-key`, `logout` | Manage API key references and OS-stored credentials. |
| `iroute auth login chatgpt`, `auth status chatgpt`, `auth test chatgpt` | Connect and verify ChatGPT subscription access on macOS. |
| `iroute run "goal" --chatgpt-preview --allow-remote` | Run one verified report on your ChatGPT subscription using local limits. |
| `iroute cache stats`, `inspect <key>`, `prune [--dry-run]` | Inspect or prune reuse references in the current project. |
| `iroute benchmark run --suite smoke` | Evaluate direct Ollama, cold iRoute, and warm reuse on the same source-backed cases. |
| `iroute benchmark compare [first-id second-id]` | Compare two compatible reports, defaulting to the latest pair in the project. |
| `iroute code evaluate --suite suite.json --image sha256:…` | Compare supplied Rust patches against public and hidden Cargo tests in the opt-in coding build. |

Generic configuration editing, in-place multi-file patch application, support for test toolchains beyond Cargo, and workspace extensions remain planned.

### Run a report with Ollama

Start a trusted Ollama server on loopback and pull a local text model. The example uses `qwen2.5:0.5b`. Ollama offers `OLLAMA_NO_CLOUD=1` when starting the server to disable its cloud features. [Ollama local FAQ](https://docs.ollama.com/faq)

Run `iroute init` in the project and add the following settings to `.iroute/config.local.toml`. Use the ID of your installed model.

```toml
schema_version = 1

[providers.ollama]
type = "ollama"
endpoint = "http://127.0.0.1:11434"

[slots.worker]
model = "ollama/qwen2.5:0.5b"
```

```console
iroute plan "Summarize the project notes" --output plan.json
iroute run "Summarize the notes and cite the source" --input notes.txt --output report.md --json
```

`plan` works offline. `run` creates its own snapshot. It reads only the optional file explicitly named with `--input` and accepts up to 8 KiB of UTF-8 text and a 4 KiB goal. Input and export paths resolve within the project and are subject to the configured path policy. Exports require an existing directory and a new filename. Set `reporting.output_format` to `json` for a JSON report.

The Ollama adapter accepts numeric loopback HTTP endpoints and checks the configured model before sending goal or input text. It accepts `auto` reasoning and rejects remote models reported by Ollama. The adapter reads Ollama's streamed chat response and passes it to the independent verifier. [Ollama Chat API](https://docs.ollama.com/api/chat)

The verifier checks the report structure and confirms that every quotation matches its cited line in the input snapshot. Review the report for factual accuracy and coverage. iRoute reserves room for generation using a conservative prompt-token estimate, caps generation and checks observed usage. A request also has a wall-time deadline. Missing token counts are reported as unknown. `--budget-usd` limits estimated API spend under the configured rates. Local inference uses no billed API allocation.

### Run inference with strict local-only isolation

With a local Docker Engine on macOS or Linux, register a trusted Linux image by its full local SHA-256 ID. The image must contain `/usr/bin/timeout`, `/usr/local/bin/python3`, `/usr/local/bin/ollama`, and preloaded model blobs and manifests under `/models` readable by an unprivileged user. Use a native CPU image without declared volumes.

```console
iroute providers add ollama-isolated --id offline --image sha256:IMAGE_ID
iroute --profile local-only models list --provider offline
iroute slots set worker --model offline/MODEL_ID
iroute --profile local-only run "Write a short report"
```

iRoute starts the pinned image with Docker networking disabled, a read-only filesystem, and no host directory mounts. The bridge sends the bounded request on stdin and uses loopback only inside the container. Image and model provisioning happen separately. Strict routing rejects plain host endpoints and remote providers, including fallbacks. [Ollama local configuration](https://docs.ollama.com/faq)

### Route work across model positions

`architect`, `executor`, `worker` and `scout` are available independently. Bind an installed model with `iroute slots set worker --model ollama/<model-id>`. A binding can include ordered `--fallback` flags or select `auto` to discover and rank eligible models. The `manual` profile requires an explicit binding and disables automatic fallback. Effort sets generation limits independently of provider reasoning.

#### How a goal picks its slot and effort

iRoute makes one routing decision for each goal. Fixed rules read the goal's wording, in this order, and the first rule that matches decides:

| Rule | Goal contains | Slot | Effort | Complexity |
| --- | --- | --- | --- | --- |
| change | fix, implement, refactor, debug, patch, migrate, rewrite | executor | high | 3 |
| review | review, audit, assess, evaluate, design, architecture, compare, "root cause", security, vulnerability | architect | high | 3 |
| explain | explain, describe, document, "how does", "write tests" | worker | medium | 2 |
| summary | summarize, summarise, extract, list, count, "what is" | worker | low | 1 |
| general | anything else | worker | medium | 2 |

The rules match English words. A goal in another language gets the general route.

- **Risk** is high when the goal names security, a vulnerability, a credential, a secret, a password, auth or authentication, production, or a delete, and for `iroute review --focus security`. Otherwise it is low, or medium for a change or a review.
- **Complexity** goes up by one when the input fills more than half of the input limit and by one when the risk is high. At 4 or more the effort goes up one level. For `iroute review` the size of the repository context does not count.
- **The slot** follows the task unless you pass `--slot` or use the `manual` profile. If the task's slot cannot be used in this run, the goal stays on the slot it would have used otherwise, which is `worker` unless you named one. That happens when the slot is bound to an API model and the run does not allow remote providers, and when `--verify-with` names that slot.
- **The effort** follows the task while the effort setting is `auto`, which is the default. A level you set with `iroute effort set`, `--effort` or `/effort` is used as it is.

Before a run starts, iRoute shows what it decided:

```text
Task   review · complexity 4 · risk high
Route  architect → ollama/<model-id> · effort max
```

With `--json`, the same decision is in `data.task_route`. `iroute review` is routed the same way. Batched review, the `code` commands and the ChatGPT preview keep their own slot, and no rule routes to `scout`.

#### How `auto` slots choose a model

A slot set to `auto` ranks the available models by the slot's role. API models come first, by price and then context size, and local models follow, by size on disk. API models take part only in a run that allows remote providers.

| Slot | Default | `performance` | `economy` |
| --- | --- | --- | --- |
| architect, executor | first in the order | first | strongest local model, or the middle of the order when there is none |
| worker | middle of the local models, or of the whole order when there is no local model | first | weakest local model, or the last in the order |
| scout | weakest local model, or the last in the order | same | same |

With one model available, every slot resolves to it and only the effort varies. The setup checklist says so.

#### The check on high-risk goals

A goal with high risk is reviewed by a second slot, as if you had passed `--verify-with`. The reviewing slot is `architect`, or `executor` when the goal itself went to `architect`. If that slot cannot be used in this run, the other of the two reviews, and failing that the slot that wrote the draft. With `auto` slots it takes a different model from the one that wrote the draft when one is available. When it is the same model, the output says so. The rules of `--verify-with` apply: the run needs a budget for two model calls, each call gets half of the limits, and a rejected draft is not published.

The automatic check does not run under the `manual` profile, with `--reuse`, or when you pass `--verify-with` yourself. With `--reuse` the route line says `not checked (--reuse)`. The check applies to goals, not to `iroute review`.

Explicitly request a second pass with `--verify-with architect` or another position. The draft passes the deterministic verifier before review. The review receives the goal, input and verified draft, and publication requires its acceptance. Each phase reserves half of the token and spending ceilings, shares the wall-time deadline, and records its own provider, model, slot and usage. Fallback happens during preflight, before a model receives the task.

`providers add` uses user scope by default and accepts `--scope project` for Ollama. Slot edits use project scope by default. `providers test` checks the catalog, and `providers test <provider-id> --model <model-id>` runs the smoke fixture in an initialized project. `slots test` checks eligibility without inference.

### Connect a ChatGPT subscription

The macOS build supports browser sign-in for this locally hosted app.
OpenAI determines plan access for the account and workspace you choose.

Run this once for the account you want to connect.

```console
iroute auth login chatgpt
```

Choose the account in your system browser and approve plan access for
iRoute. Reports reuse the saved session and renew it when needed. Run
`auth login` again if iRoute asks you to reconnect or you want to
switch accounts. Each label uses a separate Keychain entry. Add
`--account work` to connect a second account, and use the same
label for its status, test, and logout commands. If the browser
grants identity access only, use `auth login chatgpt --consent`
to review the plan permission.

Check or test the saved session any time.

```console
iroute auth status chatgpt
iroute auth test chatgpt
```

If macOS asks for Keychain access, choose **Always Allow** for your
trusted iRoute build to reuse that permission. macOS can ask again
after you install a different ad hoc-signed build.
[Apple Keychain guide](https://support.apple.com/guide/mac-help/allow-apps-to-access-your-keychain-kychn002/mac)

The test sends one fixed prompt to a model in the signed-in account's
catalog. It checks for a completed streamed response with local time and
response-size limits. The test's JSON includes `refreshed` to show whether
iRoute renewed the session before the request.

```console
iroute run "Summarize the project notes and cite the source" --input notes.txt --chatgpt-preview --allow-remote
```

This opt-in mode sends the goal and any explicitly selected input to
OpenAI. It uses your default ChatGPT connection, or the connection
selected with `--chatgpt-preview=work`. Use `--chatgpt-model` to pick a
model from that account's catalog. Each invocation uses one model call
with no provider fallback. The saved report records subscription billing
and observed usage. If a run stops before inference, use
`iroute resume --allow-remote` to authorize the saved preview again.

OpenAI's preview omits a server-side output cap. iRoute limits wall time
and response bytes locally and checks observed tokens before accepting
the result. Plan usage or credits can accrue before a response is
rejected. The API spending flag applies to API-key routes. Manage plan
usage in [ChatGPT Settings](https://chatgpt.com/settings/usage).
`iroute auth logout chatgpt` clears the selected session and attempts
to revoke its refresh token.

### OpenAI API setup

Register OpenAI in user scope with `iroute providers add openai --auth api-key`. Run `iroute auth set-key openai` in a terminal to enter the key without echo. Keys go to the OS credential store. `iroute models list --provider openai` reads the account's available model IDs. [OpenAI Models API](https://developers.openai.com/api/reference/resources/models/methods/list)

For each model you want to route tasks to, add a `[[providers.openai.models]]` entry in the user TOML. Set `id` to the discovered ID, `structured_output = true` for a model that supports it, and `context_tokens` to its context limit. Set `input_usd_per_million` and `output_usd_per_million` to positive current rates. The optional `reasoning` array declares supported explicit values. iRoute uses these declared limits and rates for eligibility and labels calculated costs as estimates. [OpenAI model and pricing reference](https://developers.openai.com/api/docs/models)

Bind an OpenAI model to a slot and run with `--allow-remote` to authorize sending that run's goal and optional input. For example, a local worker can draft and an OpenAI architect can review via `iroute run "Draft a project summary" --verify-with architect --allow-remote`. iRoute pins the official HTTPS endpoint, screens task content for common credential markers, and requests `store = false` on Responses API calls. [OpenAI Responses API](https://developers.openai.com/api/reference/resources/responses/methods/create)

### Anthropic API setup

```console
iroute providers add anthropic --auth api-key
iroute auth set-key anthropic
iroute models list --provider anthropic
```

Use a workspace-scoped Anthropic API key. In user settings, add `[[providers.anthropic.models]]` to declare the model ID, context limit, structured-output support, and current input and output rates, using the fields described for the OpenAI adapter. Bind `anthropic/MODEL_ID` to a slot and pass `--allow-remote` for inference. iRoute uses the official Messages API with a server-enforced output token limit and checks usage against the run budget. [Anthropic authentication](https://platform.claude.com/docs/en/manage-claude/authentication) · [Messages API](https://platform.claude.com/docs/en/api/http/messages)

### Check project history

From your project folder or one of its subdirectories, run `iroute status`
to see active and interrupted runs and up to ten recent completed or failed
runs. Once a run has been finished for more than 30 days, status rolls it
into the older completed or failed totals. Active and interrupted runs stay
visible regardless of age. The journal and verified reports remain available
for recovery and inspection.

Run `iroute reports show` to read the most recently completed report.
`--latest` selects the same report and `--run <run-id>` selects a specific
completed run from this project, including older runs. iRoute verifies the
saved report's checksum before showing its contents. The report can still be
read after the original source or an exported copy changes. Both commands
support `--json`. Inside the terminal session, use `/status` or `/report`.

### Resume an interrupted run

Run `iroute resume` from the project folder or any of its subdirectories. If one run was interrupted, iRoute resumes it. If several were interrupted, the terminal shows a numbered list of their goals and start times. With `--json` or `--non-interactive`, iRoute returns `resume_selection_required` with the candidate IDs so a script can select a run explicitly. Active runs are excluded from this selection. Keep the original execution settings when resuming a run that still needs inference.

- Before an inference intent, iRoute can continue within the original run's remaining budget and current policy. If an intent exists without a verified checkpoint, resume stops with `inference_uncertain`. The provider may already have processed that call, so another inference requires a new run. If an authorized remote run still needs inference, repeat `--allow-remote` when resuming.
- After the required checks are complete, iRoute can regenerate the report from its checkpoint without contacting a provider. It reconciles any published copies by SHA-256. An export with an uncertain outcome or mismatched contents stops with `effect_uncertain` or `effect_conflict`, preserving the destination.
- A completed run returns its verified artifact after checking the recorded hashes. A changed or missing input returns `stale_source` and requires a new run with the current input. A per-run file lock prevents overlapping execution and lets a replacement process recover after the first process exits.

### Review a repository

From a Git project, use `iroute review src --preview` to see which files the review would use and their fingerprints. Preview skips inference and leaves the project journal untouched. Omit the path to consider the project root. Paths are relative to the detected project, including when you launch the command from a subdirectory.

After configuring a model, run `iroute review src --focus quality`. The available focuses are `quality`, `security`, and `architecture`. iRoute reads the current working copies of Git-tracked text files and skips protected paths, symlinks, and files with common credential markers. A review selects up to 12 files, with at most 48 lines or 2 KiB from each and a 12 KiB total text budget. The report lists coverage and gives each finding a verified quotation, original line number, and full-file SHA-256. Use `--output review.md` to export to a new file. `--allow-remote` authorizes sending the selected excerpts for that run to OpenAI.

For a larger review, preview the file, range, and batch counts before starting.

```console
iroute review src --batched --preview
iroute review src --batched --output review.md
iroute resume
iroute reports show
```

The batched mode splits eligible files up to 256 KiB into ranges of at most 48 lines and 2 KiB. It clips longer lines and records omitted files and clipped coverage. Each batch sends up to 19 ranges and 12 KiB of source text to the configured worker. The run supports up to 64 batches and checks `context.max_input_files` and the run’s model-call and token budgets before inference. Narrow the scope or adjust the project’s limits if the preview shows more work than the current budget allows.

After each model call, iRoute verifies citations against the source snapshot and commits the batch checkpoint. `iroute resume` rechecks the snapshot and continues with the first unstarted batch. If an interrupted batch may already have been sent to a model, resume returns `inference_uncertain` to avoid a duplicate call. Reauthorize a remote review with `iroute resume --allow-remote` when inference remains. Once all batches are verified, iRoute assembles one report with the coverage, findings, and source ranges for each batch.

### Use the terminal session

Run `iroute` from your project folder. The session opens with the setup checklist and the four slots:

```text
iRoute  ~/work/project  ·  balanced · effort auto
Setup   ✓ project   ✓ ollama · 3 models
Slots   architect  auto        executor  auto
        worker     auto        scout     auto
```

The session asks local providers for their models to fill in the checklist, and contacts no remote service. When a goal could not run, the session says why. If guided setup can fix it, the session offers to run it there, and `/setup` runs it at any time. `iroute doctor` and `iroute setup --check` end with the same checklist, and `iroute status` shows it above the run history. They contact no provider, so they show a local provider as not checked. Guided setup shows the current worker model and effort in brackets and keeps them on an empty answer. Type `auto` to let iRoute choose.

Type a goal to run a report, `/context src` to preview repository context, `/review src` to review it, `/patch` to inspect the latest patch plan, `/apply` to review and approve it, or `/resume` to continue an interrupted run. `/help` lists available commands. The arrow keys recall and edit earlier lines for the length of the session. A session goal runs on local providers. Use the standalone `review` or `run` command for explicit remote inference authorization.

While a run works, the current step is one line with the seconds it has taken. A step that took a second or more stays on screen when it completes, and `--verbose` keeps every step. On a terminal the output uses colour and symbols. `--no-color` or the `NO_COLOR` environment variable turns colour off, and a locale without UTF-8 turns the symbols into ASCII. Piped output and `--json` are plain and unchanged by any of this.

In an initialized project, iRoute saves the session's `/profile`, `/effort`, and `/reasoning` overrides and its run references. Run `iroute sessions resume` to reopen the latest session or pass an ID from `iroute sessions list`. Confirm deletion with `iroute sessions delete SESSION_ID --confirm`. Run artifacts and checkpoints stay in project history.

`iroute tasks list`, `iroute tasks show report`, and `iroute tasks graph` select the latest run in the folder by default. Use `/tasks`, `/graph`, or `/permissions` to inspect work inside a terminal session.

### Index a Git repository

The v0.2 repository index is available on macOS and Linux with the opt-in
`coding` feature. From this Rust workspace, build it with
`cargo build --locked --release -p iroute --features coding`. Run that
binary from a Git project folder or pass `--project <dir>`.

```console
iroute repo status
iroute repo index
iroute repo map --depth 2
```

`repo status` checks the index against the current working copies. It reports
whether eligible sources or manifests differ from Git, using raw file contents
and staged modes. `repo index` creates or updates `.iroute/state.db`, reusing
unchanged entries. `--refresh` rewrites the index. `repo map` shows
directories and manifests and requests a rescan when the stored index is stale.
All three commands support `--json`. They use Git and local file reads with
zero model calls.

The scan includes tracked and untracked Rust and TypeScript source files and
their manifests. It respects repository Git ignores and project read scopes and skips
generated directories, links, protected paths, and files with common
credential markers. It records hashes and selected manifest metadata and
keeps source text out of the database. The scan allows up to 4,096 indexed
files, 2 MiB per source file, and 64 MiB of source reads. Scope a larger
repository with `--project`.

### Trace dependency impact

The opt-in `coding` build can analyze a Rust or TypeScript file, a declaration
selected by line, or a unique symbol. Run it from the project folder. Paths
resolve from the project root.

```console
iroute impact src/lib.rs --direction both --depth 2
iroute impact src/lib.rs:12 --direction incoming --json
iroute impact validate
```

The command builds a bounded graph from the current files allowed by the
repository index's read policy. It reports consumers, dependencies, and related
tests with source line ranges and file hashes. It includes the snapshot
fingerprint and makes zero model calls. File analysis aggregates declarations
in that file. Use `path:line` when a symbol name is ambiguous.

Tree-sitter identifies imports, calls, contracts, and implementations.
Unresolved aliases, dynamic dispatch, macros, and runtime configuration
can appear as unknown dependencies. Syntax-based symbol links are possible
dependencies. An exact relative TypeScript file import can be verified
directly. External consumers and generated code can extend the impact.

For additional semantic evidence, select a symbol and pass
`--language-server /absolute/path/to/executable` with a trusted local
Rust or TypeScript language server. iRoute passes eligible files in a
temporary snapshot and accepts only locations that match that snapshot.
The server runs as an explicitly requested subprocess. Strict local-only
policy permits the native syntax analysis. Language servers can return
incomplete results when dependencies or toolchains are missing.

### Explain source and plan a scoped change

The opt-in `coding` build uses local dependency evidence for explanations
and plans. Both commands accept a project-relative path, `path:line`, or
unique symbol and make zero model calls.

```console
iroute code explain --target src/lib.rs:12
iroute code plan "Update the selected helper" --target src/lib.rs:12
iroute code plan "Update the selected helper" --target src/lib.rs:12 --save
iroute code plan --check
```

`code explain` shows bounded source excerpts and links. `code plan` previews
a task with source hashes, the Git baseline, read and proposed write scopes,
and required verification. It defaults the proposed write scope to the
target file. Repeat `--write-scope <file>` to choose an explicit set of
eligible files. Use `--read-only` to plan inspection with an empty write
scope. Baseline checks are recorded as pending and require separate approval
before execution.

Repeat `--read-scope <path>` to narrow discovery within the existing project
policy. `--impact-depth` limits dependency traversal. `--max-context-tokens`
counts one budget unit per UTF-8 source byte and respects the configured
context limits. The plan records the discovery roots and the smaller set of
files selected as context. Out-of-scope files remain unavailable.

`--save` records the plan metadata in the project SQLite journal. The record
contains source ranges and hashes. `--check` revalidates the latest saved
plan from the project folder. `--plan-id <id>` selects an earlier plan.
Changes to the Git snapshot within the recorded read scope or to effective
policy require a new plan. Preview and explanation leave project files
untouched. All three forms support `--json`.

### Propose a Rust patch from a goal

From an initialized Git project, use a coding-enabled build and point iRoute at an existing Git-tracked Rust file or symbol.

```console
iroute code "Update the default retry count" --target src/lib.rs --output change.diff
iroute code apply --patch change.diff --image sha256:IMAGE_ID --preview
iroute code apply --patch change.diff --image sha256:IMAGE_ID
```

The first command saves a scoped coding plan and asks the configured executor for line edits. iRoute builds the diff locally, checks every edit against the saved source ranges and write scope, and checks for source drift. The command leaves source files untouched. Use `iroute code propose --output change.diff` to generate a proposal from the latest saved plan, or pass its plan ID.

On macOS, append `--chatgpt-preview --allow-remote` to the proposal command to use your signed-in ChatGPT subscription. It sends the goal and selected excerpts to OpenAI in one request. Use `--chatgpt-preview=work` to select another saved connection. The preview checks observed token usage locally after generation.

Repeat `--write-scope` to authorize additional existing Rust files in the plan. For a multi-file diff, use `code apply --patch change.diff --image sha256:IMAGE_ID --export verified.diff`. After `test` approval, iRoute checks the baseline and the combined patch in offline Docker. The separate `export` approval saves the verified diff for review or integration. Generated diffs use exact line coordinates. Git can check them with `git apply --check --unidiff-zero verified.diff`.

### Apply a verified Rust patch

Use the opt-in `coding` build in an initialized Git project. The target
must be an existing Git-tracked Rust file. Save a focused coding plan, then
supply a unified diff and the full ID of a trusted local Rust Docker image.

```console
iroute init
iroute code plan "Update the helper" --target src/lib.rs --save
iroute code apply --patch change.diff --image sha256:IMAGE_ID --preview
iroute code apply --patch change.diff --image sha256:IMAGE_ID
```

`code apply` selects the latest saved coding plan in the project. An
optional positional plan ID selects an earlier plan. The preview shows the
exact diff, before and after hashes, fixed Cargo command, and sandbox
snapshots. Use `--preview --json` for a machine-readable, read-only preview.

Type `test` to approve the two offline Cargo checks. The first check runs
against the recorded working copies. The second runs against a private
snapshot with the proposed Rust file substituted. A passing staged check is
required. A baseline with an observed failing test can proceed to the staged
check. The sandbox requires the Git-tracked Cargo manifest, lockfile, and
required verification paths within the saved read scope.

After the staged check passes, type `apply` to approve the exact tested
replacement. iRoute revalidates the saved plan, diff, source hashes, and
policy before recording a write intent and atomically replacing the file.
A diff outside the write scope requires a new saved plan with explicit
file scope. The final receipt links the baseline and staged Cargo runs.
`iroute resume` reconciles interrupted writes using the original and
replacement hashes. The workflow makes zero model calls.

### Verify patches in parallel worktrees

Use the opt-in `coding` build in an initialized Git repository with a
commit. Save a coding plan for each existing Git-tracked Rust file. Each
batch task uses the latest saved plan for its target in the current project.

```console
iroute code plan "Update the parser" --target src/parser.rs --save
iroute code plan "Adjust formatting" --target src/format.rs --save
```

Save a project-relative manifest such as `batch.json` with two to eight
tasks. Each task supplies one unified diff and owns a different file.
Use task labels in `depends_on` when a worker needs an earlier patch.

```json
{
  "tasks": [
    {"id": "parser", "target": "src/parser.rs", "patch": "parser.diff"},
    {"id": "format", "target": "src/format.rs", "patch": "format.diff"}
  ]
}
```

```console
iroute code batch --manifest batch.json --image sha256:IMAGE_ID --preview
iroute code batch --manifest batch.json --image sha256:IMAGE_ID
iroute code batch-status
```

Use `--preview --json` to inspect every worker's source hashes, dependencies,
and combined diff. Type `test` to approve the pinned local Docker image and
offline Cargo checks. iRoute records the current Git commit and runs the
baseline against the authorized working copies, including tracked local
edits. Each worker gets a private Git worktree at that commit populated
from its approved source snapshot. The scheduler runs up to two
independent workers at once, subject to `execution.max_parallel_tasks`.
Dependent workers run after their predecessors pass and include those
patches within the dependent worker's approved scope.

Every worker must pass its own check. A separate integration worktree
applies the patches in deterministic dependency order and tests the
combined snapshot. Type `export` to publish the verified diff under
`.iroute/artifacts/<batch-id>/combined.diff`. iRoute rechecks the plans,
commit, inputs, and policy before publishing. Source and Git branch state
in the primary checkout stay intact. The workflow makes zero model calls.

Use `iroute code batch-status --cancel` from another terminal before
publication to cancel the latest active batch. Status lists the sandbox
runs and verifies the exported diff against the journal. Add `--id` to
inspect an earlier batch. After an interruption, status reconciles any
published diff by checksum and never reruns checks. Scratch worktree
locations are recorded in `batch-status --json` if the process stopped
before it could remove them. Start a fresh batch to retry an interrupted
or failed verification.

### Evaluate Rust patches on the same repository

From an initialized Git repository with a Cargo package at its root, save
a coding plan for each Rust target. An evaluation suite can name up to four
cases. Each case uses the latest saved plan for the target and accepts one
single-file patch per arm. Use `direct`, `routed`, and `coding_engine` to
identify the workflows that supplied the patches. An omitted arm appears as
**not evaluated**.

```json
{
  "schema_version": 1,
  "cases": [{
    "id": "parser-contract",
    "target": "src/parser.rs",
    "hidden_fixture": "eval/parser-contract.rs.txt",
    "hidden_tests": ["preserves_public_parser_contract"],
    "candidates": {
      "direct": {"patch": "eval/direct.diff"},
      "routed": {"patch": "eval/routed.diff"},
      "coding_engine": {"patch": "eval/coding.diff"}
    }
  }]
}
```

Write the hidden fixture as a standalone Rust integration test. Keep it
separate from candidate generation. iRoute excludes suite inputs from the
public sandbox and copies the hidden fixture into
`tests/iroute_eval_hidden.rs` only for the hidden command. Both sets of
checks run on the baseline and every accepted candidate. All checks use the
same pinned local Docker image and run offline.

```console
iroute code evaluate --suite eval/suite.json --image sha256:IMAGE_ID --preview --json
iroute code evaluate --suite eval/suite.json --image sha256:IMAGE_ID
```

Type `test` in the terminal to approve the frozen snapshots. The report
records the Git commit, source and patch fingerprints, commands, elapsed
times, exit codes, compiler codes, test results, and log hashes. It
compares executed public test names to distinguish new failures, lost
coverage, and failures already present in the baseline. Each named hidden
assertion must actually run. Full-risk plans, detected public declaration
changes, and cases with `"require_review": true` also require an independent
review. Supply that review on the candidate as `review` with `reviewer`,
`patch_sha256`, `approved`, and `findings`. Each finding has a one-based
`line`, an exact `quote` from the replacement, and a `detail`. iRoute checks
the fingerprint and citations in the supplied review.

The evaluator makes zero model calls. To compare producer metrics, attach
each run's `observation` with `base_snapshot_sha256`, `patch_sha256`,
`model_revision`, and a common `conditions` label for hardware, cache mode,
and execution limits. Optional metrics are `elapsed_ms`, `model_calls`,
`input_tokens`, `output_tokens`, and `cost_usd`. The report labels these
values as supplied observations and shows pairwise deltas only when both
patches are verified and their model revision and conditions match. Missing
measurements stay unknown. Reports are saved in
`.iroute/artifacts/coding-evaluations/`, with the primary checkout
preserved.

The recorded CI-006 run used one pinned local Ollama model and a fixture
from iRoute's terminal confirmation code. In the matched follow-up, all
three workflows verified the specified edit. Producer wall times were 1.587 s
direct, 1.155 s routed, and 4.582 s with coding context and planning. Each
used one model call and incurred zero provider charges. Across six trials
per workflow, direct and routed each verified four proposals and the
coding workflow verified one. The dataset measures selection from supplied
patches for one Rust change, with local compute costs unmeasured. [CI-006 live results](examples/ci-006-live-results.json)

### Preview a patch

Save a proposed diff against the current files, then preview it from the project folder or any subdirectory.

```console
iroute plan "Update the logging defaults" --patch proposal.diff
iroute apply --preview
```

Preview opens the latest patch plan in the current project. Add a plan ID before `--preview` to inspect a specific saved proposal. iRoute stores the diff and file fingerprints in the local journal. Each preview checks the affected files and displays the exact saved diff, the before-and-after SHA-256 for each file, and the manifest hash. Changes to any affected file invalidate the preview, including changes outside the diff's hunks. Both commands run without model calls. Preview leaves source files untouched.

The format is a Git-style unified diff with unquoted `a/` and `b/` paths to existing UTF-8 files. Supported targets are empty files and text with LF line endings and a final newline. The limits are 64 KiB per diff, up to 12 files, and 256 KiB per target before and after the proposed change. Workspace policy blocks protected paths and symlink targets. Saved and explicitly exported plans contain the diff and its affected paths.

### Approve and apply a patch

Run `iroute apply` in a terminal to review the project's latest patch plan. Type `apply` to approve the displayed diff. Press Enter to cancel. Add a plan ID to select an older proposal. Scripts can use `apply --preview --json` to inspect the plan. `--json`, `--non-interactive`, `approval = "never"`, and `sandbox = "read-only"` block application.

The edit supports one existing file on macOS and Linux with filesystem support for atomic exchange. iRoute rechecks policy and the full file fingerprint after approval, journals the intended write, and publishes a verified receipt with the before-and-after hashes. The native edit makes no model calls and runs no repository commands. Patch targets must be regular files with a single link and ordinary mode bits. On Linux, files with extended attributes require a different workflow.

If interrupted, run `iroute resume` from the project folder. When the changed file and its saved original match the journal, resume can publish the receipt. When the original is still in place, resume leaves it in place and stops the interrupted attempt. A conflict preserves the target and any `.iroute-patch-<run-id>` staging file for inspection. A completed patch receipt remains available by run ID after later source edits.

### Build and test in a sandbox

Use a trusted, already-installed Linux Docker image with Cargo, the Rust toolchain and GNU `timeout`. The image's full ID is available through `docker image inspect <image> --format '{{.Id}}'`. iRoute uses the local Docker Unix socket. Docker Desktop on macOS and Docker Engine on Linux are the adapter's supported hosts.

```console
iroute tools test cargo-test --dry-run --image sha256:IMAGE_ID --json
iroute run "Check the Rust workspace" --tool cargo-test --image sha256:IMAGE_ID
```

Dry-run checks the local image and lists the selected files and fingerprints. The execution command shows `cargo test --workspace --frozen --target-dir /tmp/target`, the image and the snapshot hash. Type `test` to approve the invocation. iRoute checks the sources and policy again before launching. The Cargo tool requires a Git-tracked root `Cargo.toml` and `Cargo.lock`. It stages working copies of eligible tracked files, respecting allowed paths and omitting symlinks, hard links and protected files. Dependencies must be available offline from the snapshot or the trusted image. The source limit is 16 MiB overall and 2 MiB per file, with an upper limit of 512 files subject to `context.max_input_files`.

The container uses an isolated network, a read-only root and source mount, a non-root user, and bounded temporary storage, CPU, memory, process count and runtime. The live workspace, provider environment and Docker socket stay outside the container. Cargo scripts and tests can execute in the container. Docker or image errors stop execution. A successful run publishes a local receipt with the image, source and captured output hashes. The journal records the exit status and output fingerprints for failures. The runner retains hashes and byte counts for the first 64 KiB of each stream.

`iroute resume` can publish a receipt from a verified checkpoint. An interrupted run without that checkpoint requires a new approval. Docker's timed container and temporary build files are removed on normal exit. A forced host-process termination may leave its private source snapshot in the OS temporary directory.

### Reuse verified reports

Set `reporting.output_format = "json"` in the project configuration to save reusable report artifacts. To opt in for a source-backed Ollama report, run the same goal and input twice.

```console
iroute run "Summarize the project notes" --input notes.txt --reuse --json
iroute cache stats --json
iroute cache prune --dry-run
```

iRoute indexes verified JSON artifacts by reference in the project SQLite database. The key covers the project, source fingerprints, exact prompt and response format, execution and path policy, and the local model revision. Ollama metadata checks establish model freshness. On a hit, iRoute verifies the original artifact's hash and source citations and records a new run with the origin run ID and zero inference calls. An expired, missing, changed or unverifiable entry leads to normal local inference. [Ollama model metadata](https://docs.ollama.com/api/tags)

Reuse currently covers a single local Ollama call with an explicit input. Requests or results with common credential markers bypass reuse. `cache.enabled = false`, `cache.ttl_seconds = 0`, or `cache.sensitive_policy = "disabled"` disables reuse. References expire after 86,400 seconds by default, and cache hits keep the original expiry. `cache.max_size_mb` bounds the total size of artifacts indexed at admission. `iroute cache inspect <key>` displays reference metadata. `iroute cache prune` selects expired references and requests terminal confirmation. Use `--older-than 30d` to select by age, or `--dry-run` to preview the count. Report artifacts and recovery checkpoints have a separate lifecycle from cache references.

### Evaluate the Rust CLI

From an initialized project, use the installed Ollama worker binding or select a registered local model with `--model`. The benchmark uses that model for every trial.

```console
iroute benchmark run --suite smoke --profiles balanced --repeat 2 --json
iroute benchmark run --suite smoke --profiles balanced --repeat 2 --json
iroute benchmark compare --json
```

The smoke suite covers summarization and superseded facts. Pass a project-relative JSON suite to evaluate your own sources. The [workspace fixture](examples/benchmark-config.json) exercises Rust source and configuration and can run from an initialized Rust workspace with `--suite examples/benchmark-config.json`. Each version 1 case has an `id`, a `goal`, a project-relative `input`, `required` phrases, and optional `forbidden` phrases. iRoute checks source citations and scores phrases in the delivered summary and points. The phrase score measures those checks only.

The direct arm uses the current report prompt, schema, source, and token limits. Its timing starts at the model call. Cold iRoute starts with a fresh temporary project and includes routing, verification, journaling and artifact publication. Warm evaluates the seeded cache in that temporary project. A missing hit is recorded as a failed warm trial with any observed usage. First-call order alternates across cases and repetitions. Provider model residency can carry across the measurements. The suite permits up to 24 paired trials with one to five repetitions per case and one local inference per direct or cold invocation.

Reports retain source fingerprints, the model revision, quality outcomes, observed usage, and nearest-rank p50 and p95 latency over passing samples. Missing usage stays unknown, and a failed rubric stays visible. Results go under `.iroute/artifacts/benchmarks/` and contain fingerprints and scores rather than source text or model output. `benchmark compare` checks compatibility before showing the two summaries. Live trials use loopback Ollama and project cache policy. The suite measures wall time and inference usage, and its fixed model binding supports comparisons of the execution paths shown in the report.

### Local state

The project SQLite database at `.iroute/state.db` stores the goal, input fingerprints, plans, task states, usage and journal events. Reports live in `.iroute/artifacts/` as files with their SHA-256 recorded in SQLite. The run and its artifact reference commit together after verification and file publication. An in-progress checkpoint contains the verified draft and is released by the completion transaction. Raw source text is read in memory. Verified drafts and reports may include selected quotations. State and reports remain on disk until explicitly removed.

SQLite migrates existing workspaces in place. Schema version 3 adds the cache index and admits references in the same transaction that completes a verified run. Completed runs from schema version 1 can recover their canonical artifact. An interrupted run from that version requires a new run because it predates durable effect intents.

The first `repo index` updates that project's database to schema 4 and
preserves its existing execution journal. Use a build that supports schema 4
to open an indexed project.

### Configuration

By default iRoute discovers the nearest ancestor with `.iroute/config.toml` or a Git marker. Use `--project <dir>` to select an existing directory explicitly. User config resolves to `~/Library/Application Support/iRoute/config.toml` on macOS, `${XDG_CONFIG_HOME:-~/.config}/iroute/config.toml` on Linux, and `%APPDATA%\iRoute\config.toml` on Windows.

Every config file declares `schema_version = 1`. Edit `.iroute/config.toml` for project settings or `.iroute/config.local.toml` for local overrides. Tables merge by key and arrays replace lower-priority arrays. Use `iroute config show --effective` to see the supported settings and their current values.

Effective settings start with compiled defaults, then load the user, project and project-local files. The default effort is `auto`, which follows the task. The `IROUTE_PROFILE`, `IROUTE_EFFORT` and `IROUTE_REASONING` environment variables override file settings. Terminal session settings override the environment, and the corresponding CLI flags take precedence over session settings. Mandatory policy applies last. In this build the policy caps the requested sandbox at `workspace-write` and disables tool network access. Use the Cargo tool's dry-run to check readiness for a specific local Docker image.

Reasoning names are retained as requests and validated by the execution adapter. A credential reference uses `credential-store:<identifier>`. Config inspection redacts its identifier. Provider URLs with embedded user information, queries or fragments are rejected.

### Machine output and exit codes

With `--json`, stdout contains one versioned response, including for help and argument errors. Diagnostics go to stderr. A run's response carries the routing decision in `data.task_route`, and `iroute status`, `iroute doctor` and `iroute setup --check` carry the setup checklist in `data.readiness`.

```json
{"schema_version":1,"status":"ok","data":{"valid":true}}
```

```json
{"schema_version":1,"status":"error","error":{"code":"unknown_config_key","message":"No configuration value found for that key."}}
```

The current CLI uses `0` for success, `2` for argument and configuration errors, `3` for provider or model errors, `4` for policy denial or stale input, `5` for incomplete or invalid reports, `6` for budget exhaustion, `7` for recovery stops, and `8` for deferred commands, I/O or internal errors. Run errors include a `run_id` once a run has been journaled.

## Verify

Run the following from the repository root. The tests use temporary projects and loopback HTTP fixtures, check versioned CLI output, and kill child processes before inference, after file publication, and after the final commit. Tests also validate against local specification fixtures when those files are present.

```console
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```
