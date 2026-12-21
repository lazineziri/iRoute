use iroute_core::{
    Approval, Effort, Position, Profile, Provider, Sandbox, is_identifier, is_model_ref,
};
use toml_edit::{Array, value};

use crate::{
    AppError, ProjectPaths, SettingsScope, edit_settings, execution::RunError,
    routing::validate_provider,
};

pub fn bind(
    paths: &ProjectPaths,
    scope: SettingsScope,
    position: Position,
    model: &str,
    fallbacks: &[String],
) -> Result<(), AppError> {
    if (model != "auto" && !is_model_ref(model))
        || fallbacks.iter().any(|model| !is_model_ref(model))
    {
        return Err(AppError::InvalidConfig(
            "Use 'auto' or provider-qualified model IDs.".into(),
        ));
    }
    edit_settings(paths, scope, |document| {
        let slot = &mut document["slots"][position.name()];
        slot["model"] = value(model);
        let mut fallback = Array::new();
        for model in fallbacks {
            fallback.push(model.as_str());
        }
        slot["fallback"] = value(fallback);
        Ok(())
    })
}

pub fn reset(
    paths: &ProjectPaths,
    scope: SettingsScope,
    positions: &[Position],
) -> Result<(), AppError> {
    edit_settings(paths, scope, |document| {
        if let Some(table) = document
            .get_mut("slots")
            .and_then(|item| item.as_table_like_mut())
        {
            for position in positions {
                table.remove(position.name());
            }
        }
        Ok(())
    })
}

pub fn use_profile(
    paths: &ProjectPaths,
    scope: SettingsScope,
    profile: Profile,
) -> Result<(), AppError> {
    set_execution(paths, scope, "profile", profile)
}

pub fn set_effort(
    paths: &ProjectPaths,
    scope: SettingsScope,
    effort: Effort,
) -> Result<(), AppError> {
    set_execution(paths, scope, "effort", effort)
}

pub fn set_approval(
    paths: &ProjectPaths,
    scope: SettingsScope,
    setting: Approval,
) -> Result<(), AppError> {
    set_named(paths, scope, "security", "approval", setting)
}

pub fn set_sandbox(
    paths: &ProjectPaths,
    scope: SettingsScope,
    setting: Sandbox,
) -> Result<(), AppError> {
    set_named(paths, scope, "security", "sandbox", setting)
}

fn set_execution(
    paths: &ProjectPaths,
    scope: SettingsScope,
    key: &str,
    setting: impl serde::Serialize,
) -> Result<(), AppError> {
    set_named(paths, scope, "execution", key, setting)
}

fn set_named(
    paths: &ProjectPaths,
    scope: SettingsScope,
    section: &str,
    key: &str,
    setting: impl serde::Serialize,
) -> Result<(), AppError> {
    let name = serde_json::to_value(setting)
        .map_err(|_| AppError::Internal("Could not encode an execution setting"))?;
    let name = name
        .as_str()
        .ok_or(AppError::Internal("Invalid execution setting"))?;
    edit_settings(paths, scope, |document| {
        document[section][key] = value(name);
        Ok(())
    })
}

/// Records what the guided setup chose. The worker model and the effort are
/// written only when given, so a setup that leaves them alone keeps both on
/// `auto` and lets each task decide.
pub fn setup_ollama(
    paths: &ProjectPaths,
    model: Option<&str>,
    effort: Option<Effort>,
    register: bool,
) -> Result<(), AppError> {
    if model.is_some_and(|model| model != "auto" && !is_model_ref(model)) {
        return Err(AppError::InvalidConfig(
            "Use a provider-qualified model ID.".into(),
        ));
    }
    edit_settings(paths, SettingsScope::Project, |document| {
        if register
            && document
                .get("providers")
                .and_then(|table| table.get("ollama"))
                .is_none()
        {
            document["providers"]["ollama"]["type"] = value("ollama");
        }
        if let Some(model) = model {
            document["slots"]["worker"]["model"] = value(model);
        }
        if let Some(effort) = effort {
            document["execution"]["effort"] = value(crate::classify::effort_name(effort));
        }
        Ok(())
    })
}

pub fn register(
    paths: &ProjectPaths,
    scope: SettingsScope,
    id: &str,
    kind: &str,
    endpoint: Option<&str>,
    image: Option<&str>,
) -> Result<(), RunError> {
    if !is_identifier(id) {
        return Err(RunError::invalid(
            "invalid_provider",
            "Provide a valid provider ID.",
        ));
    }
    let provider = Provider {
        kind: kind.to_owned(),
        endpoint: endpoint.map(str::to_owned),
        image: image.map(str::to_owned),
        auth_ref: None,
        models: vec![],
    };
    validate_provider(&provider)?;
    edit_settings(paths, scope, |document| {
        let exists = document
            .get("providers")
            .and_then(|table| table.get(id))
            .is_some();
        if exists {
            return Err(AppError::InvalidConfig(
                "The provider already exists in this scope.".into(),
            ));
        }
        let entry = &mut document["providers"][id];
        entry["type"] = value(kind);
        if let Some(endpoint) = endpoint {
            entry["endpoint"] = value(endpoint);
        }
        if let Some(image) = image {
            entry["image"] = value(image);
        }
        Ok(())
    })
    .map_err(settings_error)
}

pub fn unregister(paths: &ProjectPaths, scope: SettingsScope, id: &str) -> Result<(), RunError> {
    if !is_identifier(id) {
        return Err(RunError::invalid(
            "invalid_provider",
            "Provide a valid provider ID.",
        ));
    }
    edit_settings(paths, scope, |document| {
        if document
            .get_mut("providers")
            .and_then(|item| item.as_table_like_mut())
            .and_then(|table| table.remove(id))
            .is_none()
        {
            return Err(AppError::InvalidConfig(
                "This provider has no registration in the selected scope.".into(),
            ));
        }
        Ok(())
    })
    .map_err(settings_error)
}

fn settings_error(error: AppError) -> RunError {
    match error {
        AppError::InvalidConfig(_) => RunError::invalid(
            "invalid_config",
            "The provider change conflicts with the current configuration or scope.",
        ),
        _ => RunError::io("Could not write provider configuration."),
    }
}
