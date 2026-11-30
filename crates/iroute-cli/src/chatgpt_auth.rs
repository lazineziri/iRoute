use crate::{Failure, Response};

#[cfg(target_os = "macos")]
use crate::{json_value, terminal_confirmation, terminal_session::terminal_text};
#[cfg(target_os = "macos")]
use iroute_app::chatgpt::{self, Error};

#[cfg(target_os = "macos")]
pub fn login(account: &str, consent: bool, non_interactive: bool) -> Result<Response, Failure> {
    terminal_confirmation::require_terminal(
        non_interactive,
        "ChatGPT sign-in requires an interactive terminal and browser consent.",
    )?;
    status_response(chatgpt::login(account, consent, &|message| {
        eprintln!("{message}")
    })?)
}

#[cfg(target_os = "macos")]
pub fn status(account: &str) -> Result<Response, Failure> {
    status_response(chatgpt::status(account)?)
}

#[cfg(target_os = "macos")]
pub fn verify(account: &str, model: Option<&str>, wall_seconds: u64) -> Result<Response, Failure> {
    let verified = chatgpt::verify(account, model, wall_seconds)?;
    let renewed = if verified.refreshed {
        "Session renewed.\n"
    } else {
        ""
    };
    let text = format!(
        "{renewed}ChatGPT plan request completed using {}.\nManage usage at {}",
        verified.result.model,
        chatgpt::USAGE_SETTINGS
    );
    Ok(Response::new(json_value(verified)?, text))
}

#[cfg(target_os = "macos")]
pub fn logout(account: &str) -> Result<Response, Failure> {
    let result = chatgpt::logout(account)?;
    let text = match (result.local_session_removed, result.revocation_confirmed) {
        (true, true) => "Signed out of ChatGPT and revoked the renewable session.",
        (true, false) => {
            "Signed out locally. Check connected apps in ChatGPT settings for remote revocation."
        }
        (false, _) => "There is no active ChatGPT session for this account label.",
    };
    Ok(Response::new(json_value(result)?, text))
}

#[cfg(target_os = "macos")]
fn status_response(status: chatgpt::Status) -> Result<Response, Failure> {
    let mut text = format!(
        "ChatGPT account {}\n{}",
        status.account,
        match (status.connected, status.plan_usage_granted) {
            (true, true) => "Connected. ChatGPT plan usage granted.",
            (true, false) => "Connected. ChatGPT plan usage requires consent.",
            _ => "Sign-in required.",
        }
    );
    if let Some(email) = &status.email {
        text.push_str(&format!("\nAccount  {}", terminal_text(email)));
    }
    if status.refresh_needed {
        text.push_str("\nThe next request will try to renew this session.");
    }
    text.push_str(&format!("\nManage usage at {}", status.usage_settings));
    Ok(Response::new(json_value(status)?, text))
}

#[cfg(target_os = "macos")]
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Local(error) => error.into(),
            Error::Provider(error) => {
                let exit = chatgpt::provider_exit(error.code);
                let mut message = error.message.to_owned();
                if let Some(status) = error.http_status {
                    message.push_str(&format!(" HTTP {status}."));
                }
                if let Some(request_id) = error.request_id {
                    message.push_str(&format!(" Request {request_id}."));
                }
                Failure::new(exit, error.code, message)
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod unsupported {
    use super::*;

    pub fn login(_: &str, _: bool, _: bool) -> Result<Response, Failure> {
        unsupported()
    }
    pub fn status(_: &str) -> Result<Response, Failure> {
        unsupported()
    }
    pub fn logout(_: &str) -> Result<Response, Failure> {
        unsupported()
    }
    pub fn verify(_: &str, _: Option<&str>, _: u64) -> Result<Response, Failure> {
        unsupported()
    }

    fn unsupported() -> Result<Response, Failure> {
        Err(Failure::new(
            8,
            "feature_disabled",
            "ChatGPT sign-in is available in the macOS build.",
        ))
    }
}

#[cfg(not(target_os = "macos"))]
pub use unsupported::{login, logout, status, verify};
