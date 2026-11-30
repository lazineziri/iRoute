use iroute_core::is_identifier;
use zeroize::Zeroizing;

use crate::execution::RunError;

const SERVICE: &str = "iRoute.openai.api";

pub const fn supported() -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    ))
}

pub fn put(provider_id: &str, secret: String) -> Result<(), RunError> {
    let key = Zeroizing::new(secret);
    if !(10..=4096).contains(&key.len()) || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(RunError::invalid(
            "invalid_credential",
            "The API key must be a nonempty key without whitespace.",
        ));
    }
    platform::put(provider_id, &key)
}

pub fn configured(provider_id: &str) -> Result<bool, RunError> {
    Ok(platform::get(provider_id)?.is_some())
}

pub fn remove(provider_id: &str) -> Result<(), RunError> {
    platform::remove(provider_id)
}

pub(crate) fn get(provider_id: &str) -> Result<Zeroizing<String>, RunError> {
    platform::get(provider_id)?.ok_or_else(|| {
        RunError::new(
            3,
            "auth_required",
            "Set a key in the OS credential store with 'iroute auth set-key'.",
        )
    })
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod platform {
    use super::*;

    fn entry(id: &str) -> Result<keyring::Entry, RunError> {
        if !is_identifier(id) {
            return Err(RunError::invalid(
                "invalid_provider",
                "Provide a valid provider ID.",
            ));
        }
        keyring::Entry::new(SERVICE, id).map_err(store_error)
    }

    fn store_error(_: keyring::Error) -> RunError {
        RunError::new(
            3,
            "credential_store_unavailable",
            "The OS credential store is unavailable or locked.",
        )
    }

    pub(super) fn put(id: &str, key: &str) -> Result<(), RunError> {
        entry(id)?.set_password(key).map_err(store_error)
    }

    pub(super) fn get(id: &str) -> Result<Option<Zeroizing<String>>, RunError> {
        match entry(id)?.get_password() {
            Ok(key) => Ok(Some(Zeroizing::new(key))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }

    pub(super) fn remove(id: &str) -> Result<(), RunError> {
        match entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(store_error(error)),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    use super::*;

    fn unavailable() -> RunError {
        RunError::new(
            3,
            "credential_store_unavailable",
            "This platform has no supported OS credential store.",
        )
    }

    pub(super) fn put(_: &str, _: &str) -> Result<(), RunError> {
        Err(unavailable())
    }
    pub(super) fn get(_: &str) -> Result<Option<Zeroizing<String>>, RunError> {
        Err(unavailable())
    }
    pub(super) fn remove(_: &str) -> Result<(), RunError> {
        Err(unavailable())
    }
}
