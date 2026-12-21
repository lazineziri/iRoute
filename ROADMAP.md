# iRoute v0.2 roadmap

The Coding Intelligence Engine turns a request about a specific file or symbol into a scoped change with verified evidence. The coding feature reuses project discovery, the SQLite journal, model routing, approval, and sandbox services.

**CI-001 through CI-006 are complete** for the opt-in coding roadmap. CI-006 recorded 18 live local model calls on an iRoute Rust fixture. In one matched trial, all three workflows passed the same public and hidden checks. The report includes the unsuccessful attempts and the measured wall time, token usage, and provider cost. [Repository index commands](README.md#index-a-git-repository) [Dependency impact commands](README.md#trace-dependency-impact) [Scoped coding commands](README.md#explain-source-and-plan-a-scoped-change) [Verified Rust patches](README.md#apply-a-verified-rust-patch) [Parallel worktrees](README.md#verify-patches-in-parallel-worktrees) [Coding evaluation](README.md#evaluate-rust-patches-on-the-same-repository) [Live results](examples/ci-006-live-results.json)

Users start from their project folder. Commands such as `iroute repo status` and `iroute repo map` resolve the project automatically. When multiple plans or runs need attention, the terminal should list them by goal and time. Scripted invocations can select an explicit ID.

**Project history is implemented.** `iroute status` shows active and interrupted runs, rolls terminal runs older than 30 days into totals, and locates the latest verified report. `iroute reports show` opens that report from the project folder. [Project history guide](README.md#check-project-history)

## Build order

| Ticket | Deliverable | Acceptance check |
| --- | --- | --- |
| **CI-001 Repository index** | `repo index`, `repo map`, and `repo status`. Record project manifests, eligible files, Git state, and file hashes in a versioned SQLite index. | A repeat scan reuses unchanged entries. Edits, renames, and deletions update the affected entries. Test project isolation, dirty trees, ignored paths, symlinks, and secret exclusion. Indexing uses zero model calls. |
| **CI-002 Dependency impact** | Add Rust and TypeScript symbol and import extraction with Tree-sitter. Use language servers for references where supported. Expose incoming and outgoing dependencies through `impact`. | Labeled fixtures cover imports, callers, implementations, and signature changes. Each edge carries source evidence. Dynamic or unsupported relationships stay uncertain. |
| **CI-003 Scoped coding plans** | Add `code explain` and `code plan`. Resolve a path or symbol, bound source context, and record the proposed read, write, and verification scopes. | Plans cite the exact source ranges and hashes, reject stale inputs, and handle ambiguous targets. Explanation and planning leave source files untouched. |
| **CI-004 Verified single-worker edits** | Add `code apply`. Preview the patch and request approval to run baseline and staged Cargo checks in the sandbox. Ask again before applying the verified replacement. | A targeted fix produces a verified report or an exportable patch. Test out-of-scope writes, a changed base, crash recovery, and preservation of existing edits. Scope expansion requires fresh approval. |
| **CI-005 Parallel worktrees** | Add `code batch` and `code batch-status`. Schedule scoped Rust patches in private Git worktrees, and test and export the integrated diff. | Independent workers can run in parallel. Overlapping writes stop at preview. Cancellation and process crashes preserve user changes. The integrated result must pass its own Cargo check before export. |
| **CI-006 Real-repository evaluation** | `code evaluate` grades supplied direct-model, routed, and coding-engine Rust patches against the same frozen inputs. It records public diagnostics, hidden contract checks, and source-linked review evidence. | Reports distinguish pre-existing failures from new regressions and incomplete checks. Producer time and cost comparisons require verified outcomes and matching reported model and run conditions. |

## CI-001 implementation scope

1. Extend the current Git file discovery and project path checks to gather file hashes and Rust and TypeScript manifest metadata. Apply the existing read policy before data enters the index.
2. Add the SQLite migration and incremental update logic. Key records to the canonical project root and scanner version. Keep source contents out of the index.
3. Wire the three `repo` commands with human and JSON output. `repo index` writes only to iRoute project state. `repo map` and `repo status` read the index.
4. Test rescanning after edits, renames and deletions in disposable Git repositories. Verify stale index status, secret exclusion, and isolation between projects with the same name.

## Other open work

- **Routing by task.** One routing decision per goal is implemented: fixed rules pick the slot and effort, `auto` slots rank models by role, and a high-risk goal is reviewed by a second slot. The session checks setup when it opens. Splitting a goal into separately routed steps, escalation from a smaller model to a larger one, routing to `scout`, rules for languages other than English, remote providers inside the session, and a full-screen terminal layout remain open. [How a goal picks its slot and effort](README.md#how-a-goal-picks-its-slot-and-effort)
- **v0.1 release validation.** Checkpointed reviews pass a crash-and-resume test at the specified 473-range, 26-part scale with generated sources and a simulated model. A live replay of the original review fixture, Windows testing, publisher signing, and macOS notarization remain open. The macOS and Linux ARM64 local candidates are available. [Release guide](RELEASE.md)
- **Provider coverage.** The direct Anthropic API-key adapter uses the official Messages API. Strict local-only model runs use user-pinned Ollama runtimes with Docker networking disabled. [Anthropic configuration](README.md#anthropic-api-setup) [Strict local-only configuration](README.md#run-inference-with-strict-local-only-isolation)
- **Coding from a goal.** The coding build turns scoped Rust goals into reviewable diffs. It can check and export a combined multi-file patch through offline Cargo verification. In-place multi-file application and other verification toolchains remain open. [Proposal workflow](README.md#propose-a-rust-patch-from-a-goal)
- **ChatGPT subscription routing.** The macOS build offers an explicit preview for single-report runs. Automatic subscription routing still requires a server-side output limit, which the current preview omits. [Integration requirements](RELEASE.md#conditional-integrations)
- **Delegated Claude Code** remains conditional on the supported local delegation workflow and permission tests. [Integration requirements](RELEASE.md#conditional-integrations)
