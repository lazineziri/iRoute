//! Whether a goal typed in a session could run, and what stands in the way.
//!
//! The report is built from the effective configuration. With `probe` it also
//! asks each local Ollama provider for its models; it never contacts a remote
//! provider, never starts a container, and never reads a credential, because
//! it runs every time a session opens.

use iroute_core::{Config, Effort, Position, Profile};
use serde::Serialize;

use crate::{AppError, ProjectPaths, routing};

#[derive(Debug, Serialize)]
pub struct Readiness {
    pub initialized: bool,
    pub profile: Profile,
    pub effort: Effort,
    pub providers: Vec<ProviderReadiness>,
    pub slots: Vec<SlotReadiness>,
    pub session_goal: SessionGoal,
    /// An API provider is configured, so `iroute run --allow-remote` has
    /// somewhere to go. A session goal cannot use it.
    pub remote_run: bool,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct ProviderReadiness {
    pub id: String,
    pub kind: String,
    pub state: ProviderState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    Ready,
    Unreachable,
    /// Not contacted: probing was off, or this kind of provider is never
    /// contacted here.
    Unchecked,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct SlotReadiness {
    pub position: Position,
    /// `auto`, or the pinned `provider/model`.
    pub binding: String,
    pub provider_configured: bool,
}

/// Whether a goal typed in the session could run, or the first reason it
/// could not.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionGoal {
    Ready,
    /// A local provider is configured but was not contacted.
    Unchecked,
    NotInitialized,
    NoLocalProvider,
    LocalProviderUnreachable,
    NoLocalModel,
    ManualNeedsPinnedWorker,
    LocalOnlyNeedsIsolatedRuntime,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Warning {
    /// Every task will land on the one model; only the effort can vary.
    SingleModel,
    SlotProviderMissing {
        position: Position,
    },
    ProviderUnreachable {
        id: String,
    },
    /// The effort is fixed at a level, so the task does not choose it.
    EffortFixed {
        effort: Effort,
    },
}

pub fn readiness(
    paths: &ProjectPaths,
    config: &Config,
    probe: bool,
) -> Result<Readiness, AppError> {
    let initialized = paths.config_files()?[1].exists;
    let profile = config.execution.profile;
    let providers: Vec<ProviderReadiness> = config
        .providers
        .iter()
        .map(|(id, provider)| {
            let contact = probe && provider.kind == "ollama" && profile != Profile::LocalOnly;
            let (state, models) = if !contact {
                (ProviderState::Unchecked, None)
            } else if let Ok(count) = routing::provider_model_count(paths, config, id) {
                (ProviderState::Ready, Some(count))
            } else {
                (ProviderState::Unreachable, None)
            };
            ProviderReadiness {
                id: id.clone(),
                kind: provider.kind.clone(),
                state,
                models,
            }
        })
        .collect();
    let slots: Vec<SlotReadiness> = Position::ALL
        .into_iter()
        .map(|position| {
            let binding = position.slot(&config.slots).model.clone();
            let provider_configured = binding == "auto"
                || binding
                    .split_once('/')
                    .is_some_and(|(id, _)| config.providers.contains_key(id));
            SlotReadiness {
                position,
                binding,
                provider_configured,
            }
        })
        .collect();

    let has_isolated = providers
        .iter()
        .any(|provider| provider.kind == "ollama-isolated");
    let has_local = has_isolated || providers.iter().any(|provider| provider.kind == "ollama");
    let reached = providers
        .iter()
        .any(|provider| provider.state == ProviderState::Ready);
    let local_models: usize = providers
        .iter()
        .filter_map(|provider| provider.models)
        .sum();
    let session_goal = if !initialized {
        SessionGoal::NotInitialized
    } else if profile == Profile::Manual && config.slots.worker.model == "auto" {
        SessionGoal::ManualNeedsPinnedWorker
    } else if profile == Profile::LocalOnly && !has_isolated {
        SessionGoal::LocalOnlyNeedsIsolatedRuntime
    } else if !has_local {
        SessionGoal::NoLocalProvider
    } else if local_models > 0 {
        SessionGoal::Ready
    } else if !probe || has_isolated {
        SessionGoal::Unchecked
    } else if reached {
        SessionGoal::NoLocalModel
    } else {
        SessionGoal::LocalProviderUnreachable
    };
    let remote_run = providers
        .iter()
        .any(|provider| routing::is_api_provider(&provider.kind));

    let mut warnings = Vec::new();
    if local_models == 1 && !has_isolated && !remote_run {
        warnings.push(Warning::SingleModel);
    }
    warnings.extend(
        slots
            .iter()
            .filter(|slot| !slot.provider_configured)
            .map(|slot| Warning::SlotProviderMissing {
                position: slot.position,
            }),
    );
    warnings.extend(
        providers
            .iter()
            .filter(|provider| provider.state == ProviderState::Unreachable)
            .map(|provider| Warning::ProviderUnreachable {
                id: provider.id.clone(),
            }),
    );
    if config.execution.effort != Effort::Auto {
        warnings.push(Warning::EffortFixed {
            effort: config.execution.effort,
        });
    }

    Ok(Readiness {
        initialized,
        profile,
        effort: config.execution.effort,
        providers,
        slots,
        session_goal,
        remote_run,
        warnings,
    })
}
