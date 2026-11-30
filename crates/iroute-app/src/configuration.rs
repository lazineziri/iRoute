pub(crate) mod editing;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use iroute_core::{
    CONFIG_SCHEMA_VERSION, Config, Effort, PolicyCeiling, Profile, Provider, Reasoning,
};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use toml::{Table, Value};

use crate::{AppError, ProjectPaths};

pub(crate) const DEFAULT_CONFIG: &str = include_str!("defaults.toml");

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "scope", rename_all = "kebab-case")]
pub enum Origin {
    Defaults,
    User { path: PathBuf },
    Project { path: PathBuf },
    ProjectLocal { path: PathBuf },
    Environment,
    Session,
    Cli,
    Task,
    Policy,
}

#[derive(Debug, Serialize)]
pub struct Change {
    pub origin: Origin,
    pub value: Value,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecutionOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

impl ExecutionOverrides {
    fn is_empty(&self) -> bool {
        self.profile.is_none() && self.effort.is_none() && self.reasoning.is_none()
    }
}

#[derive(Default)]
pub struct ConfigOverrides {
    pub environment: ExecutionOverrides,
    pub session: ExecutionOverrides,
    pub cli: ExecutionOverrides,
    pub task: ExecutionOverrides,
}

pub struct EffectiveConfig {
    pub config: Config,
    values: Table,
    history: BTreeMap<String, Vec<Change>>,
}

impl EffectiveConfig {
    pub fn load(
        paths: &ProjectPaths,
        overrides: ConfigOverrides,
        policy: &PolicyCeiling,
    ) -> Result<Self, AppError> {
        let mut merged = DEFAULT_CONFIG
            .parse::<Table>()
            .map_err(|_| AppError::Internal("Invalid compiled defaults"))?;
        let mut config =
            decode(merged.clone()).map_err(|_| AppError::Internal("Invalid compiled defaults"))?;
        let mut history = BTreeMap::new();
        record_layer(&merged, &encode(&config)?, &Origin::Defaults, &mut history);

        for (path, origin) in [
            (
                paths.user.as_ref(),
                paths.user.clone().map(|path| Origin::User { path }),
            ),
            (
                Some(&paths.project),
                Some(Origin::Project {
                    path: paths.project.clone(),
                }),
            ),
            (
                Some(&paths.local),
                Some(Origin::ProjectLocal {
                    path: paths.local.clone(),
                }),
            ),
        ] {
            let (Some(path), Some(origin)) = (path, origin) else {
                continue;
            };
            if !ProjectPaths::config_exists(path, !matches!(origin, Origin::User { .. }))? {
                continue;
            }
            let source =
                fs::read_to_string(path).map_err(|error| AppError::io(path, "read", error))?;
            let layer = parse_layer(&source, path)?;
            merge(&mut merged, layer.clone());
            config = decode(merged.clone()).map_err(|message| AppError::invalid(path, message))?;
            record_layer(&layer, &encode(&config)?, &origin, &mut history);
        }

        for (execution, origin) in [
            (overrides.environment, Origin::Environment),
            (overrides.session, Origin::Session),
            (overrides.cli, Origin::Cli),
            (overrides.task, Origin::Task),
        ] {
            if execution.is_empty() {
                continue;
            }
            let table = Table::try_from(OverridesLayer { execution })
                .map_err(|_| AppError::Internal("Could not encode execution overrides"))?;
            merge(&mut merged, table.clone());
            config = decode(merged.clone())
                .map_err(|_| AppError::Internal("Invalid typed execution overrides"))?;
            record_layer(&table, &encode(&config)?, &origin, &mut history);
        }

        let requested = encode(&config)?;
        policy.apply(&mut config);
        config
            .validate()
            .map_err(|_| AppError::Internal("Invalid mandatory policy ceiling"))?;
        let values = encode(&config)?;
        for (key, value) in leaves(&values) {
            if lookup(&requested, &key) != Some(value) {
                history.entry(key).or_default().push(Change {
                    origin: Origin::Policy,
                    value: value.clone(),
                });
            }
        }

        Ok(Self {
            config,
            values,
            history,
        })
    }

    pub fn values(&self) -> &Table {
        &self.values
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        lookup(&self.values, key)
    }

    pub fn explain(&self, key: &str) -> Option<&[Change]> {
        self.history.get(key).map(Vec::as_slice)
    }
}

#[derive(Serialize)]
struct OverridesLayer {
    execution: ExecutionOverrides,
}

fn parse_layer(source: &str, path: &Path) -> Result<Table, AppError> {
    let table = source.parse::<Table>().map_err(|error| {
        let message = error.span().map_or_else(
            || "Malformed TOML".to_owned(),
            |span| {
                let before_error = &source.as_bytes()[..span.start.min(source.len())];
                let line = before_error.iter().filter(|&&byte| byte == b'\n').count() + 1;
                format!("Malformed TOML near line {line}")
            },
        );
        AppError::invalid(path, message)
    })?;
    if table.get("schema_version").and_then(Value::as_integer) != Some(CONFIG_SCHEMA_VERSION) {
        return Err(AppError::invalid(path, "schema_version must be 1"));
    }
    Ok(table)
}

fn decode(table: Table) -> Result<Config, String> {
    let config: Config = serde_path_to_error::deserialize(Value::Table(table).into_deserializer())
        .map_err(|error| {
            let path = error.path().to_string();
            let section = path.split('.').next().unwrap_or_default();
            if [
                "execution",
                "budget",
                "security",
                "slots",
                "providers",
                "context",
                "cache",
                "reporting",
            ]
            .contains(&section)
            {
                format!("Invalid key or value in [{section}]")
            } else {
                "Invalid configuration key or value".to_owned()
            }
        })?;
    config.validate().map_err(str::to_owned)?;
    Ok(config)
}

fn encode(config: &Config) -> Result<Table, AppError> {
    Table::try_from(config).map_err(|_| AppError::Internal("Could not encode configuration"))
}

fn merge(base: &mut Table, layer: Table) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(Value::Table(base)), Value::Table(layer)) => merge(base, layer),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn record_layer(
    layer: &Table,
    values: &Table,
    origin: &Origin,
    history: &mut BTreeMap<String, Vec<Change>>,
) {
    for (key, _) in leaves(layer) {
        if let Some(value) = lookup(values, &key) {
            history.entry(key).or_default().push(Change {
                origin: origin.clone(),
                value: value.clone(),
            });
        }
    }
}

fn leaves(table: &Table) -> Vec<(String, &Value)> {
    fn collect<'a>(table: &'a Table, prefix: &str, output: &mut Vec<(String, &'a Value)>) {
        for (key, value) in table {
            let path = format!("{prefix}{key}");
            match value {
                Value::Table(child) => collect(child, &format!("{path}."), output),
                _ => output.push((path, value)),
            }
        }
    }
    let mut output = Vec::new();
    collect(table, "", &mut output);
    output
}

fn lookup<'a>(table: &'a Table, key: &str) -> Option<&'a Value> {
    match key.split_once('.') {
        Some((head, tail)) => lookup(table.get(head)?.as_table()?, tail),
        None => table.get(key),
    }
}

pub(crate) fn user_providers(paths: &ProjectPaths) -> Result<BTreeMap<String, Provider>, AppError> {
    let mut defaults = DEFAULT_CONFIG
        .parse::<Table>()
        .map_err(|_| AppError::Internal("Invalid compiled defaults"))?;
    if let Some(path) = &paths.user
        && ProjectPaths::config_exists(path, false)?
    {
        let text = fs::read_to_string(path).map_err(|error| AppError::io(path, "read", error))?;
        merge(&mut defaults, parse_layer(&text, path)?);
    }
    decode(defaults)
        .map(|config| config.providers)
        .map_err(AppError::InvalidConfig)
}
