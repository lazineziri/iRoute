use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize, Serializer};
use url::Url;

pub const CONFIG_SCHEMA_VERSION: i64 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    Balanced,
    Economy,
    Performance,
    LocalOnly,
    Manual,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effort {
    Auto,
    Low,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Approval {
    OnRequest,
    Never,
    Always,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sandbox {
    ReadOnly,
    WorkspaceWrite,
    RestrictedFullAccess,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String")]
pub struct Reasoning(String);

impl Reasoning {
    pub fn is_auto(&self) -> bool {
        self.0 == "auto"
    }

    pub fn name(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Reasoning {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !is_identifier(&value) {
            return Err("expected auto or a provider reasoning name");
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Eq, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub struct SecretRef(String);

impl SecretRef {
    pub fn identifier(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SecretRef {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let id = value
            .strip_prefix("credential-store:")
            .filter(|id| is_identifier(id))
            .ok_or("expected a credential-store reference")?;
        Ok(Self(id.to_owned()))
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretRef([redacted])")
    }
}

impl Serialize for SecretRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("credential-store:[redacted]")
    }
}

pub fn is_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && !value.starts_with("sk-")
        && !value.starts_with("sk_")
}

pub fn is_model_ref(value: &str) -> bool {
    value.split_once('/').is_some_and(|(provider, model)| {
        is_identifier(provider)
            && !model.is_empty()
            && model.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
            })
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: i64,
    pub execution: Execution,
    pub budget: Budget,
    pub security: Security,
    pub slots: Slots,
    pub providers: BTreeMap<String, Provider>,
    pub context: Context,
    pub cache: Cache,
    pub reporting: Reporting,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub profile: Profile,
    pub effort: Effort,
    pub reasoning: Reasoning,
    pub max_parallel_tasks: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub max_model_calls: u64,
    pub max_total_tokens: u64,
    pub max_api_cost_usd: f64,
    pub max_wall_time_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Security {
    pub approval: Approval,
    pub sandbox: Sandbox,
    pub allow_network_for_tools: bool,
    pub allowed_paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slots {
    pub architect: Slot,
    pub executor: Slot,
    pub worker: Slot,
    pub scout: Slot,
}

#[derive(Clone, Copy, Default, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Position {
    Architect,
    Executor,
    #[default]
    Worker,
    Scout,
}

impl Position {
    pub const ALL: [Self; 4] = [Self::Architect, Self::Executor, Self::Worker, Self::Scout];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Architect => "architect",
            Self::Executor => "executor",
            Self::Worker => "worker",
            Self::Scout => "scout",
        }
    }

    pub fn slot(self, slots: &Slots) -> &Slot {
        match self {
            Self::Architect => &slots.architect,
            Self::Executor => &slots.executor,
            Self::Worker => &slots.worker,
            Self::Scout => &slots.scout,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub model: String,
    pub fallback: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_ref: Option<SecretRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelPolicy>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPolicy {
    pub id: String,
    pub context_tokens: u64,
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default)]
    pub reasoning: Vec<Reasoning>,
    #[serde(default)]
    pub structured_output: bool,
}

impl ModelPolicy {
    pub fn estimated_cost(&self, input: u64, output: u64) -> f64 {
        (input as f64 * self.input_usd_per_million + output as f64 * self.output_usd_per_million)
            / 1_000_000.0
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub respect_gitignore: bool,
    pub max_input_files: u64,
    pub max_context_tokens: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SensitivePolicy {
    ProjectIsolated,
    Disabled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub enabled: bool,
    pub ttl_seconds: u64,
    pub max_size_mb: u64,
    pub sensitive_policy: SensitivePolicy,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    Md,
    Json,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reporting {
    pub output_format: OutputFormat,
    pub redact_paths: bool,
    pub include_usage: bool,
}

impl Config {
    /// Validate semantic constraints that TOML deserialization cannot express.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err("schema_version must be 1");
        }
        if !(1..=128).contains(&self.execution.max_parallel_tasks) {
            return Err("execution.max_parallel_tasks must be between 1 and 128");
        }
        let positive_limits = [
            (
                self.budget.max_model_calls,
                "budget.max_model_calls must be positive",
            ),
            (
                self.budget.max_total_tokens,
                "budget.max_total_tokens must be positive",
            ),
            (
                self.budget.max_wall_time_seconds,
                "budget.max_wall_time_seconds must be positive",
            ),
            (
                self.context.max_input_files,
                "context.max_input_files must be positive",
            ),
            (
                self.context.max_context_tokens,
                "context.max_context_tokens must be positive",
            ),
            (self.cache.max_size_mb, "cache.max_size_mb must be positive"),
        ];
        for (value, message) in positive_limits {
            if value == 0 {
                return Err(message);
            }
        }
        if !self.budget.max_api_cost_usd.is_finite() || self.budget.max_api_cost_usd < 0.0 {
            return Err("budget.max_api_cost_usd must be finite and nonnegative");
        }
        for (slot, message) in [
            (
                &self.slots.architect,
                "slots.architect has an invalid model or fallback",
            ),
            (
                &self.slots.executor,
                "slots.executor has an invalid model or fallback",
            ),
            (
                &self.slots.worker,
                "slots.worker has an invalid model or fallback",
            ),
            (
                &self.slots.scout,
                "slots.scout has an invalid model or fallback",
            ),
        ] {
            if (slot.model != "auto" && !is_model_ref(&slot.model))
                || slot.fallback.iter().any(|model| !is_model_ref(model))
            {
                return Err(message);
            }
        }
        for (id, provider) in &self.providers {
            if !is_identifier(id) || !is_identifier(&provider.kind) {
                return Err("providers requires named entries with a valid identifier and type");
            }
            let mut model_ids = BTreeSet::new();
            for model in &provider.models {
                if !is_model_ref(&format!("{id}/{}", model.id))
                    || model.context_tokens == 0
                    || !model.input_usd_per_million.is_finite()
                    || !model.output_usd_per_million.is_finite()
                    || model.input_usd_per_million <= 0.0
                    || model.output_usd_per_million <= 0.0
                    || !model_ids.insert(&model.id)
                {
                    return Err(
                        "provider models require unique IDs, a context limit and positive finite rates",
                    );
                }
            }
            if let Some(endpoint) = &provider.endpoint {
                let safe = Url::parse(endpoint).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && !endpoint.contains('@')
                        && url.query().is_none()
                        && url.fragment().is_none()
                });
                if !safe {
                    return Err(
                        "provider endpoints must be HTTP(S) URLs without credentials, query or fragment",
                    );
                }
            }
        }
        Ok(())
    }
}

pub struct PolicyCeiling {
    pub require_local_only: bool,
    pub max_budget: Option<Budget>,
    pub max_sandbox: Sandbox,
    pub allow_network_for_tools: bool,
}

impl Default for PolicyCeiling {
    fn default() -> Self {
        Self {
            require_local_only: false,
            max_budget: None,
            max_sandbox: Sandbox::WorkspaceWrite,
            allow_network_for_tools: false,
        }
    }
}

impl PolicyCeiling {
    pub fn apply(&self, config: &mut Config) {
        if self.require_local_only {
            config.execution.profile = Profile::LocalOnly;
        }
        config.security.sandbox = config.security.sandbox.min(self.max_sandbox);
        config.security.allow_network_for_tools &= self.allow_network_for_tools;
        if let Some(maximum) = &self.max_budget {
            let budget = &mut config.budget;
            budget.max_model_calls = budget.max_model_calls.min(maximum.max_model_calls);
            budget.max_total_tokens = budget.max_total_tokens.min(maximum.max_total_tokens);
            budget.max_api_cost_usd = budget.max_api_cost_usd.min(maximum.max_api_cost_usd);
            budget.max_wall_time_seconds = budget
                .max_wall_time_seconds
                .min(maximum.max_wall_time_seconds);
        }
    }
}
