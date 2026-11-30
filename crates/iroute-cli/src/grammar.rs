use std::path::PathBuf;

use clap::{Args, ColorChoice, Parser, Subcommand, ValueEnum};
use iroute_core::{Effort, Profile, Reasoning};
use serde::{Deserialize, de::value::StrDeserializer};

#[derive(Parser)]
#[command(
    name = "iroute",
    version,
    propagate_version = true,
    disable_help_subcommand = true,
    about = "Local-first model orchestration CLI",
    color = ColorChoice::Never,
    after_help = "Try: iroute init, iroute config show --json, or iroute setup --check.\nCommands marked planned require a later milestone."
)]
pub struct Cli {
    /// Override the workspace root.
    #[arg(long, global = true, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Select balanced, economy, performance, local-only or manual for this invocation.
    #[arg(long, global = true, value_parser = parse_profile)]
    pub profile: Option<Profile>,
    /// Select auto, low, medium, high or max for this invocation.
    #[arg(long, global = true, value_parser = parse_effort)]
    pub effort: Option<Effort>,
    /// Request auto or a provider-specific reasoning name.
    #[arg(long, global = true, value_parser = parse_reasoning)]
    pub reasoning: Option<Reasoning>,
    /// Emit a versioned JSON response on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Suppress progress messages.
    #[arg(long, global = true)]
    pub quiet: bool,
    /// Request detailed diagnostics.
    #[arg(long, global = true)]
    pub verbose: bool,
    /// Disable terminal colors.
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Disable interactive prompts.
    #[arg(long, global = true)]
    pub non_interactive: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Guide provider and project setup or run read-only checks.
    #[command(after_help = "Example: iroute setup --check --json")]
    Setup {
        /// Check configuration and report available capabilities without prompting.
        #[arg(long)]
        check: bool,
    },
    /// Initialize local project settings.
    #[command(after_help = "Example: iroute --project ./workspace init")]
    Init {
        /// Replace the existing project configuration with an empty versioned config.
        #[arg(long)]
        force: bool,
    },
    /// Index and inspect the current Git repository (coding feature).
    #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
    Repo(Repo),
    /// Propose a scoped patch from a goal or manage coding work.
    #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
    #[command(arg_required_else_help = true, subcommand_precedence_over_arg = true)]
    Code {
        #[command(flatten)]
        goal: CodingGoal,
        #[command(subcommand)]
        command: Option<CodeCommand>,
    },
    /// Trace dependencies and consumers of a source file or symbol.
    #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
    Impact {
        /// Project-relative source path, path:line or unambiguous symbol.
        target: String,
        #[arg(long, value_enum, default_value = "both")]
        direction: ImpactDirection,
        /// Maximum number of dependency steps.
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=8))]
        depth: u8,
        /// Opt in to a trusted local language-server executable.
        #[arg(long, value_name = "ABSOLUTE_PATH")]
        language_server: Option<PathBuf>,
    },
    /// Run a model or deterministic tool and save a verified report.
    #[command(after_help = "Example: iroute run 'Summarize the input' --input notes.txt --json")]
    Run {
        goal: String,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, value_parser = parse_budget)]
        budget_usd: Option<f64>,
        #[arg(long)]
        approval: Option<Approval>,
        /// Model position for this task (default worker).
        #[arg(long, conflicts_with = "tool")]
        slot: Option<Position>,
        /// Request an independent review of the draft using another slot.
        #[arg(long, conflicts_with = "tool")]
        verify_with: Option<Position>,
        /// Allow this run to send the task to an eligible remote provider.
        #[arg(long, conflicts_with = "tool")]
        allow_remote: bool,
        /// Run one report on your ChatGPT plan with local limits and post-run token checks.
        #[arg(long, require_equals = true, num_args = 0..=1, default_missing_value = "default",
            requires = "allow_remote", conflicts_with_all = ["tool", "reuse", "slot", "verify_with", "budget_usd"])]
        chatgpt_preview: Option<String>,
        /// Select a model from your subscription's catalog for the preview run.
        #[arg(long, requires = "chatgpt_preview")]
        chatgpt_model: Option<String>,
        /// Execute a built-in deterministic tool.
        #[arg(long)]
        tool: Option<RunTool>,
        /// Pin the already-installed Docker image for the cargo-test tool.
        #[arg(long, requires = "tool")]
        image: Option<String>,
        /// Permit reuse of a verified source-backed local JSON report.
        #[arg(long, requires = "input", conflicts_with_all = ["tool", "verify_with", "allow_remote"])]
        reuse: bool,
    },
    /// Save an immutable plan for a report or proposed patch.
    #[command(after_help = "Example: iroute plan 'Draft a summary' --output plan.json")]
    Plan {
        goal: String,
        #[arg(long)]
        output: Option<PathBuf>,
        /// Read a Git-style unified diff for existing workspace files.
        #[arg(long)]
        patch: Option<PathBuf>,
    },
    /// Preview or approve a saved patch plan.
    Apply {
        /// Select a saved plan. Defaults to the latest patch plan in the project.
        plan_id: Option<String>,
        #[arg(long)]
        approval: Option<Approval>,
        /// Show the exact diff and recheck current file hashes.
        #[arg(long, conflicts_with = "approval")]
        preview: bool,
    },
    /// Resume an interrupted run in the current project.
    #[command(after_help = "Example: iroute resume")]
    Resume {
        /// Select a specific run from this project, including a completed run.
        run_id: Option<String>,
        /// Reauthorize a previously approved remote run that still needs inference.
        #[arg(long)]
        allow_remote: bool,
    },
    /// Review Git-tracked sources and save a verified report.
    Review {
        path: Option<PathBuf>,
        #[arg(long, default_value = "quality")]
        focus: ReviewFocus,
        /// Review the selected scope in checkpointed batches.
        #[arg(long)]
        batched: bool,
        /// Allow this review to send selected excerpts to an eligible remote provider.
        #[arg(long)]
        allow_remote: bool,
        /// Export the verified report to a new file in the project.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Show selected files and fingerprints without calling a model.
        #[arg(long, conflicts_with_all = ["output", "allow_remote"])]
        preview: bool,
    },
    /// Show project status, active work and recent run history.
    Status,
    /// Connect ChatGPT subscriptions and manage provider credentials.
    #[command(subcommand)]
    Auth(Auth),
    /// Manage provider endpoints and adapters.
    #[command(subcommand)]
    Providers(Providers),
    /// Discover available models and capabilities.
    #[command(subcommand)]
    Models(Models),
    /// Inspect and configure the four model positions.
    #[command(subcommand)]
    Slots(Slots),
    /// Inspect and set default execution effort.
    #[command(subcommand)]
    Effort(EffortCommand),
    /// Inspect and select an execution profile.
    #[command(subcommand)]
    Profiles(Profiles),
    /// Inspect and validate layered configuration.
    #[command(subcommand)]
    Config(Config),
    /// List, inspect, reopen, or delete saved terminal sessions.
    #[command(subcommand)]
    Sessions(Sessions),
    /// Inspect execution tasks and dependencies.
    #[command(subcommand)]
    Tasks(Tasks),
    /// Inspect and configure permissions.
    #[command(subcommand)]
    Permissions(Permissions),
    /// Read a verified report from the current project.
    #[command(subcommand)]
    Reports(Reports),
    /// Inspect and prune the project result cache.
    #[command(subcommand)]
    Cache(Cache),
    /// Evaluate and compare runs (planned).
    #[command(subcommand)]
    Benchmark(Benchmark),
    /// Inspect built-in tools (planned).
    #[command(subcommand)]
    Tools(Tools),
    /// Manage workflow extensions (disabled).
    #[command(subcommand)]
    Modules(Modules),
    /// Diagnose the project configuration and current capabilities.
    #[command(after_help = "Example: iroute doctor --json")]
    Doctor,
    /// Show the iRoute version and platform.
    #[command(after_help = "Example: iroute version --json")]
    Version,
    /// Show contextual help for a command.
    Help { command: Vec<String> },
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, ValueEnum)]
pub enum ImpactDirection {
    Incoming,
    Outgoing,
    Both,
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Subcommand)]
pub enum CodeCommand {
    /// Explain a source target using bounded local evidence.
    Explain {
        /// Project-relative file, path:line, or unique symbol.
        #[arg(long)]
        target: String,
        #[command(flatten)]
        context: CodingContext,
    },
    /// Propose a Rust patch for a saved goal and check it against the source scope.
    Propose {
        /// Select a saved coding plan. Defaults to the latest plan in this project.
        plan_id: Option<String>,
        #[command(flatten)]
        proposal: ProposalOptions,
    },
    /// Check a Rust patch and apply one file or export the verified diff.
    Apply {
        /// Select a saved coding plan. Defaults to the latest plan in this project.
        plan_id: Option<String>,
        /// Project-relative unified diff.
        #[arg(long)]
        patch: PathBuf,
        /// Pin the trusted local Rust Docker image by its full ID.
        #[arg(long)]
        image: String,
        /// Save the verified diff to a new file after approval.
        #[arg(long)]
        export: Option<PathBuf>,
        /// Show the exact diff and sandbox snapshots without running checks.
        #[arg(long)]
        preview: bool,
    },
    /// Verify Rust patches in private worktrees and export their combined diff.
    Batch {
        /// Project-relative JSON manifest of Rust targets, patches and dependencies.
        #[arg(long)]
        manifest: PathBuf,
        /// Pin the trusted local Rust Docker image by its full ID.
        #[arg(long)]
        image: String,
        /// Show the worker order, diff and sandbox inputs without running checks.
        #[arg(long)]
        preview: bool,
    },
    /// Inspect, reconcile or cancel the latest coding batch in this project.
    BatchStatus {
        /// Select an earlier batch from this project.
        #[arg(long)]
        id: Option<String>,
        /// Request cancellation before diff publication.
        #[arg(long)]
        cancel: bool,
    },
    /// Evaluate supplied coding patches using public and hidden Cargo tests.
    Evaluate {
        /// Project-relative JSON evaluation suite.
        #[arg(long)]
        suite: PathBuf,
        /// Pin the trusted local Rust Docker image by its full ID.
        #[arg(long)]
        image: String,
        /// Show source and fixture fingerprints without running any checks.
        #[arg(long)]
        preview: bool,
    },
    /// Preview, save or check a coding plan.
    Plan {
        #[arg(required_unless_present = "check")]
        goal: Option<String>,
        /// Project-relative file, path:line, or unique symbol.
        #[arg(long, required_unless_present = "check")]
        target: Option<String>,
        /// Propose edits only to these existing files. Defaults to the target file.
        #[arg(long, value_name = "PATH", conflicts_with = "read_only")]
        write_scope: Vec<PathBuf>,
        /// Create an inspection-only plan with an empty write scope.
        #[arg(long)]
        read_only: bool,
        /// Save the plan in the current project's journal.
        #[arg(long)]
        save: bool,
        /// Check the latest saved plan in this project for drift.
        #[arg(long, conflicts_with_all = [
            "goal", "target", "write_scope", "read_only", "save",
            "read_scope", "impact_depth", "max_context_tokens"
        ])]
        check: bool,
        /// Select a specific saved plan when checking.
        #[arg(long, requires = "check")]
        plan_id: Option<String>,
        #[command(flatten)]
        context: CodingContext,
    },
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Args)]
pub struct CodingGoal {
    /// Goal for a new saved coding plan and patch proposal.
    #[arg(requires = "target")]
    pub goal: Option<String>,
    /// Project-relative file, path:line, or unique symbol.
    #[arg(long, requires = "goal")]
    pub target: Option<String>,
    /// Propose edits only to these existing files. Defaults to the target file.
    #[arg(long, value_name = "PATH", requires = "goal")]
    pub write_scope: Vec<PathBuf>,
    #[command(flatten)]
    pub context: CodingContext,
    #[command(flatten)]
    pub proposal: ProposalOptions,
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Args)]
pub struct ProposalOptions {
    /// Export the proposed diff to a new file in this project.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Allow the proposal to send the saved goal and excerpts to an eligible remote provider.
    #[arg(long)]
    pub allow_remote: bool,
    /// Use your ChatGPT subscription for this proposal.
    #[arg(long, require_equals = true, num_args = 0..=1, default_missing_value = "default",
        requires = "allow_remote")]
    pub chatgpt_preview: Option<String>,
    /// Select a model from your subscription's catalog.
    #[arg(long, requires = "chatgpt_preview")]
    pub chatgpt_model: Option<String>,
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Args)]
pub struct CodingContext {
    /// Narrow discovery to this project path. Repeat for multiple paths.
    #[arg(long, value_name = "PATH")]
    pub read_scope: Vec<PathBuf>,
    /// Maximum number of dependency steps.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=8))]
    pub impact_depth: u8,
    /// Cap source context using one budget unit per UTF-8 byte.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_context_tokens: Option<u64>,
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Args)]
pub struct Repo {
    #[command(subcommand)]
    pub command: RepoCommand,
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
#[derive(Subcommand)]
pub enum RepoCommand {
    /// Scan the worktree and update its local index.
    Index {
        /// Rewrite all entries, including unchanged ones.
        #[arg(long)]
        refresh: bool,
    },
    /// Show the directory and manifest map from a fresh index.
    Map {
        /// Maximum number of directory levels shown.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(0..=16))]
        depth: u8,
    },
    /// Report index freshness and the toolchains found in the project.
    Status,
}

#[derive(Subcommand)]
pub enum Config {
    /// Show the effective configuration.
    #[command(after_help = "Example: iroute config show --effective --json")]
    Show {
        /// Show settings after all overrides and policy limits (the default).
        #[arg(long)]
        effective: bool,
    },
    /// Get an effective configuration value by dotted key.
    #[command(after_help = "Example: iroute config get execution.effort")]
    Get {
        key: String,
        /// Return the effective value (the default).
        #[arg(long)]
        effective: bool,
    },
    /// Write a configuration value in the selected scope (planned).
    Set {
        key: String,
        value: String,
        #[arg(long)]
        scope: ConfigScope,
    },
    /// Remove an override in the selected scope (planned).
    Unset {
        key: String,
        #[arg(long)]
        scope: ConfigScope,
    },
    /// Show resolved configuration file paths.
    #[command(after_help = "Example: iroute config path --json")]
    Path,
    /// Validate the layered configuration.
    #[command(after_help = "Example: iroute config validate")]
    Validate,
    /// Show the override history for a configuration key.
    #[command(after_help = "Example: iroute config explain execution.profile")]
    Explain { key: String },
    /// Edit a configuration file in the selected scope (planned).
    Edit {
        #[arg(long)]
        scope: Option<ConfigScope>,
    },
}

#[derive(Subcommand)]
pub enum Auth {
    /// List configured credential references.
    List,
    /// Sign in using your ChatGPT subscription in the system browser.
    Login {
        provider: LoginProvider,
        /// Select an iRoute account label. Use a new label to add another account or workspace.
        #[arg(long, default_value = "default")]
        account: String,
        /// Ask ChatGPT to review the plan permission again for this registration.
        #[arg(long)]
        consent: bool,
    },
    /// Verify an existing ChatGPT connection with one fixed test request.
    Test {
        provider: LoginProvider,
        #[arg(long, default_value = "default")]
        account: String,
        /// Select a model from the signed-in account's catalog.
        #[arg(long)]
        model: Option<String>,
    },
    /// Store a provider key in the OS credential store.
    SetKey { provider: String },
    /// Show credential availability.
    Status {
        provider: Option<String>,
        #[arg(long)]
        account: Option<String>,
    },
    /// Sign out of a provider.
    Logout {
        provider: String,
        #[arg(long)]
        account: Option<String>,
    },
    /// Remove a stored provider key.
    RemoveKey { provider: String },
}

#[derive(Subcommand)]
pub enum Providers {
    /// List registered providers.
    List,
    /// Register a provider adapter.
    Add {
        provider: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        auth: Option<ProviderAuth>,
        #[arg(long)]
        endpoint: Option<String>,
        /// Pin a local image for the isolated Ollama runtime.
        #[arg(long)]
        image: Option<String>,
        #[arg(long, default_value = "user")]
        scope: SharedScope,
    },
    /// Test provider connectivity and authorized inference.
    Test {
        provider_id: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        allow_remote: bool,
    },
    /// Show provider settings.
    Show { provider_id: String },
    /// Remove a provider registration.
    Remove {
        provider_id: String,
        #[arg(long, default_value = "user")]
        scope: SharedScope,
    },
}

#[derive(Subcommand)]
pub enum Models {
    /// List discovered models.
    List {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        capability: Option<String>,
    },
    /// Show a model's capabilities.
    Show { model: String },
    /// Evaluate a model with a known fixture.
    Test {
        model: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        allow_remote: bool,
    },
}

#[derive(Subcommand)]
pub enum Slots {
    /// List configured model positions.
    List,
    /// Assign a model to a position.
    Set {
        position: Position,
        #[arg(long)]
        model: String,
        #[arg(long)]
        fallback: Vec<String>,
        #[arg(long, default_value = "project")]
        scope: SharedScope,
    },
    /// Reset a position or all positions.
    Reset {
        position: ResetPosition,
        #[arg(long, default_value = "project")]
        scope: SharedScope,
    },
    /// Check model eligibility for a position.
    Test {
        position: Option<Position>,
        #[arg(long)]
        allow_remote: bool,
    },
}

#[derive(Subcommand)]
pub enum Profiles {
    /// List execution profiles.
    List,
    /// Describe an execution profile.
    Show {
        #[arg(value_parser = parse_profile)]
        profile: Profile,
    },
    /// Select the default execution profile.
    Use {
        #[arg(value_parser = parse_profile)]
        profile: Profile,
        #[arg(long, default_value = "user")]
        scope: SharedScope,
    },
}

#[derive(Subcommand)]
pub enum EffortCommand {
    /// Show the effective effort.
    Show,
    /// Select the default effort.
    Set {
        #[arg(value_parser = parse_effort)]
        level: Effort,
        #[arg(long, default_value = "user")]
        scope: SharedScope,
    },
}

#[derive(Subcommand)]
pub enum Sessions {
    /// List sessions.
    List,
    /// Show a session.
    Show { session_id: Option<String> },
    /// Open an existing session.
    Resume { session_id: Option<String> },
    /// Delete an iRoute session.
    Delete {
        session_id: String,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
pub enum Tasks {
    /// List tasks for a run.
    List {
        #[arg(long)]
        run: Option<String>,
    },
    /// Show task details.
    Show {
        task_id: String,
        #[arg(long)]
        run: Option<String>,
    },
    /// Show task dependencies.
    Graph {
        run_id: Option<String>,
        #[arg(long, default_value = "text")]
        format: GraphFormat,
    },
}

#[derive(Subcommand)]
pub enum Permissions {
    /// Show effective permission settings.
    Show,
    /// Set an approval or sandbox preference.
    Set {
        key: PermissionKey,
        value: String,
        #[arg(long)]
        scope: SharedScope,
    },
    /// Explain tool permission requirements.
    Explain { tool_name: String },
}

#[derive(Subcommand)]
pub enum Reports {
    /// Read the latest verified report, or select a run.
    Show(ReportSelection),
    /// Export a report (planned).
    Export {
        run_id: String,
        #[arg(long)]
        format: ReportFormat,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Args)]
#[group(multiple = false)]
pub struct ReportSelection {
    /// Select the latest report, which is also the default.
    #[arg(long)]
    latest: bool,
    /// Select a particular completed run in this project.
    #[arg(long)]
    pub run: Option<String>,
}

#[derive(Subcommand)]
pub enum Cache {
    /// Show cache statistics.
    Stats,
    /// Inspect one cache entry.
    Inspect { cache_key: String },
    /// Prune entries subject to retention policy.
    Prune {
        #[arg(long)]
        older_than: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum Benchmark {
    /// Run an evaluation suite.
    Run {
        /// Built-in smoke suite or a project-relative JSON suite.
        #[arg(long)]
        suite: String,
        #[arg(long, value_delimiter = ',', value_parser = parse_profile)]
        profiles: Vec<Profile>,
        /// Repeat each paired trial in a fresh staging project.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=5))]
        repeat: u8,
        /// Override the worker binding with a registered local Ollama model.
        #[arg(long)]
        model: Option<String>,
    },
    /// Compare two saved evaluation runs, defaulting to the latest pair.
    Compare {
        #[arg(requires = "run_id_b")]
        run_id_a: Option<String>,
        #[arg(requires = "run_id_a")]
        run_id_b: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum Tools {
    /// List built-in tools.
    List,
    /// Show a tool's capabilities.
    Show { tool_id: String },
    /// Dry-run a tool's validation.
    Test {
        tool_id: String,
        #[arg(long, required = true)]
        dry_run: bool,
        /// Check a locally installed image for cargo-test.
        #[arg(long)]
        image: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum Modules {
    /// List registered extensions.
    List,
    /// Describe an extension.
    Show { module_id: String },
    /// Enable an extension in one scope.
    Enable {
        module_id: String,
        #[arg(long)]
        scope: SharedScope,
    },
    /// Disable an extension in one scope.
    Disable {
        module_id: String,
        #[arg(long)]
        scope: SharedScope,
    },
    /// Diagnose extension availability.
    Doctor,
}

#[derive(Clone, ValueEnum)]
pub enum ReviewFocus {
    Security,
    Quality,
    Architecture,
}

impl From<ReviewFocus> for iroute_core::report::ReviewFocus {
    fn from(focus: ReviewFocus) -> Self {
        match focus {
            ReviewFocus::Security => Self::Security,
            ReviewFocus::Quality => Self::Quality,
            ReviewFocus::Architecture => Self::Architecture,
        }
    }
}

#[derive(Clone, ValueEnum)]
pub enum Approval {
    OnRequest,
    Never,
    Always,
}

#[derive(Clone, ValueEnum)]
pub enum LoginProvider {
    Chatgpt,
}

#[derive(Clone, ValueEnum)]
pub enum RunTool {
    SourceSummary,
    CargoTest,
}

#[derive(Clone, ValueEnum)]
pub enum ProviderAuth {
    ApiKey,
}

#[derive(Clone, ValueEnum)]
pub enum Position {
    Architect,
    Executor,
    Worker,
    Scout,
}

#[derive(Clone, ValueEnum)]
pub enum ResetPosition {
    Architect,
    Executor,
    Worker,
    Scout,
    All,
}

#[derive(Clone, ValueEnum)]
pub enum ConfigScope {
    User,
    Project,
    ProjectLocal,
}

#[derive(Clone, ValueEnum)]
pub enum SharedScope {
    User,
    Project,
}

#[derive(Clone, ValueEnum)]
pub enum GraphFormat {
    Text,
    Mermaid,
    Json,
}

#[derive(Clone, ValueEnum)]
pub enum ReportFormat {
    Md,
    Json,
}

#[derive(Clone, ValueEnum)]
pub enum PermissionKey {
    Approval,
    Sandbox,
}

pub fn parse_profile(value: &str) -> Result<Profile, &'static str> {
    Profile::deserialize(StrDeserializer::<serde::de::value::Error>::new(value))
        .map_err(|_| "expected balanced, economy, performance, local-only or manual")
}

pub fn parse_effort(value: &str) -> Result<Effort, &'static str> {
    Effort::deserialize(StrDeserializer::<serde::de::value::Error>::new(value))
        .map_err(|_| "expected auto, low, medium, high or max")
}

pub fn parse_reasoning(value: &str) -> Result<Reasoning, &'static str> {
    Reasoning::try_from(value.to_owned())
}

fn parse_budget(value: &str) -> Result<f64, &'static str> {
    value
        .parse::<f64>()
        .ok()
        .filter(|budget| budget.is_finite() && *budget >= 0.0)
        .ok_or("expected a finite nonnegative USD amount")
}
