mod loopback;

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::{Duration, Instant},
};

use iroute_providers::{
    ChatRequest, ModelReply,
    chatgpt::{Authorization, ChatGpt, Error as ProviderError, Registration, Session},
};
use serde::Serialize;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::execution::RunError;

const SERVICE: &str = "iRoute.chatgpt.oauth";
const HOST_RECORD: &str = "host-id";
pub const USAGE_SETTINGS: &str = "https://chatgpt.com/settings/usage";

pub enum Error {
    Local(RunError),
    Provider(ProviderError),
}

impl From<RunError> for Error {
    fn from(error: RunError) -> Self {
        Self::Local(error)
    }
}

impl From<ProviderError> for Error {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

impl From<Error> for RunError {
    fn from(error: Error) -> Self {
        match error {
            Error::Local(error) => error,
            Error::Provider(error) => {
                RunError::new(provider_exit(error.code), error.code, error.message)
            }
        }
    }
}

pub fn provider_exit(code: &str) -> u8 {
    match code {
        "chatgpt_not_eligible" | "chatgpt_access_denied" | "chatgpt_plan_permission_missing" => 4,
        "chatgpt_usage_limit"
        | "chatgpt_rate_limited"
        | "chatgpt_output_limit"
        | "chatgpt_test_output_limit" => 6,
        "chatgpt_incomplete" | "chatgpt_malformed_event" => 5,
        _ => 3,
    }
}

#[derive(Serialize)]
pub struct Status {
    pub provider: &'static str,
    pub account: String,
    pub email: Option<String>,
    pub connected: bool,
    pub plan_usage_granted: bool,
    pub refresh_needed: bool,
    pub usage_settings: &'static str,
}

#[derive(Serialize)]
pub struct Logout {
    pub account: String,
    pub local_session_removed: bool,
    pub revocation_confirmed: bool,
}

#[derive(Serialize)]
pub struct Verification {
    #[serde(flatten)]
    pub result: iroute_providers::chatgpt::Verification,
    pub refreshed: bool,
}

pub fn login(account: &str, consent: bool, progress: &impl Fn(&str)) -> Result<Status, Error> {
    let credential = account_entry(account)?;
    let _lock = lock()?;
    let existing = load(&credential)?;
    let host = host_id()?;
    let listener = loopback::Listener::bind()?;
    let auth = Authorization::new(
        listener.port()?,
        existing.as_ref().map(|saved| saved.client_id.as_str()),
    )?;
    let url = auth.url(&host, consent)?;
    progress(
        "Continue with ChatGPT in your browser. Choose your account and approve iRoute’s plan access.",
    );
    loopback::open(&url)?;
    let code = listener.wait(&auth)?;
    let registration = ChatGpt::new()?.exchange(&auth, code, existing.as_ref())?;
    save(&credential, &registration)?;
    describe(account, Some(registration))
}

pub fn status(account: &str) -> Result<Status, Error> {
    describe(account, load(&account_entry(account)?)?)
}

pub fn verify(
    account: &str,
    model: Option<&str>,
    wall_seconds: u64,
) -> Result<Verification, Error> {
    let connection = connect(account, Duration::from_secs(wall_seconds.min(60)))?;
    let result = connection.client.verify(connection.session()?, model)?;
    Ok(Verification {
        result,
        refreshed: connection.refreshed,
    })
}

pub(crate) struct Connection {
    client: ChatGpt,
    saved: Registration,
    pub refreshed: bool,
    _lock: File,
}

impl Connection {
    fn session(&self) -> Result<&Session, RunError> {
        self.saved.session.as_ref().ok_or_else(sign_in_required)
    }

    pub fn model(&self, requested: Option<&str>) -> Result<String, Error> {
        Ok(self.client.model(self.session()?, requested)?)
    }

    pub fn report(&self, request: ChatRequest<'_>) -> Result<ModelReply, Error> {
        Ok(self.client.report(self.session()?, request)?)
    }
}

pub(crate) fn connect(account: &str, timeout: Duration) -> Result<Connection, Error> {
    let started = Instant::now();
    let credential = account_entry(account)?;
    let lock = lock()?;
    let mut saved = load(&credential)?.ok_or_else(sign_in_required)?;
    let session = saved.session.as_ref().ok_or_else(sign_in_required)?;
    if !session.plan_enabled() {
        return Err(RunError::new(4, "chatgpt_plan_permission_missing",
            "Run 'iroute auth login chatgpt --consent' and approve ChatGPT plan access in the browser.").into());
    }
    let client = ChatGpt::new()?.with_deadline(timeout.saturating_sub(started.elapsed()));
    let refreshed = session.refresh_needed()?;
    if refreshed {
        match client.refresh(&saved) {
            Ok(replacement) => {
                saved.session = Some(replacement);
                save(&credential, &saved)?;
            }
            Err(error) => {
                if error.code == "chatgpt_reauthorization_required" {
                    saved.session = None;
                    save(&credential, &saved)?;
                }
                return Err(error.into());
            }
        }
    }
    Ok(Connection {
        client,
        saved,
        refreshed,
        _lock: lock,
    })
}

pub fn logout(account: &str) -> Result<Logout, Error> {
    let credential = account_entry(account)?;
    let _lock = lock()?;
    let Some(mut saved) = load(&credential)? else {
        return Ok(Logout {
            account: account.into(),
            local_session_removed: false,
            revocation_confirmed: false,
        });
    };
    let had_session = saved.session.is_some();
    let revoked = if had_session {
        ChatGpt::new().is_ok_and(|client| match client.revoke(&saved) {
            Ok(revoked) => revoked,
            Err(error)
                if error.http_status.is_some_and(|status| status >= 500)
                    || matches!(error.code, "chatgpt_unavailable" | "chatgpt_timeout") =>
            {
                std::thread::sleep(Duration::from_millis(300));
                client.revoke(&saved).unwrap_or(false)
            }
            Err(_) => false,
        })
    } else {
        false
    };
    saved.session = None;
    save(&credential, &saved)?;
    Ok(Logout {
        account: account.into(),
        local_session_removed: had_session,
        revocation_confirmed: revoked,
    })
}

fn describe(account: &str, saved: Option<Registration>) -> Result<Status, Error> {
    let session = saved.as_ref().and_then(|saved| saved.session.as_ref());
    Ok(Status {
        provider: "chatgpt",
        account: account.into(),
        connected: session.is_some(),
        plan_usage_granted: session.is_some_and(|session| session.plan_enabled()),
        refresh_needed: session
            .map(|session| session.refresh_needed())
            .transpose()?
            .unwrap_or(false),
        email: saved.and_then(|saved| saved.email),
        usage_settings: USAGE_SETTINGS,
    })
}

fn account_entry(account: &str) -> Result<keyring::Entry, RunError> {
    if !iroute_core::is_identifier(account) || account != account.to_ascii_lowercase() {
        return Err(RunError::invalid(
            "invalid_chatgpt_account",
            "Choose a lowercase iRoute account label, such as 'personal'.",
        ));
    }
    entry(&format!("account-{account}"))
}

fn entry(name: &str) -> Result<keyring::Entry, RunError> {
    keyring::Entry::new(SERVICE, name).map_err(|_| keychain_error())
}

fn password(credential: &keyring::Entry) -> Result<Option<Zeroizing<String>>, RunError> {
    match credential.get_password() {
        Ok(value) => Ok(Some(Zeroizing::new(value))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err(keychain_error()),
    }
}

fn load(credential: &keyring::Entry) -> Result<Option<Registration>, RunError> {
    password(credential)?
        .map(|value| {
            serde_json::from_str(&value).map_err(|_| {
                RunError::new(
                    3,
                    "chatgpt_credential_invalid",
                    "The ChatGPT Keychain record could not be read.",
                )
            })
        })
        .transpose()
}

fn save(credential: &keyring::Entry, registration: &Registration) -> Result<(), RunError> {
    let value = Zeroizing::new(serde_json::to_string(registration).map_err(|_| keychain_error())?);
    credential
        .set_password(&value)
        .map_err(|_| keychain_error())
}

fn host_id() -> Result<Zeroizing<String>, RunError> {
    let credential = entry(HOST_RECORD)?;
    if let Some(host) = password(&credential)? {
        let valid = host
            .strip_prefix("urn:uuid:")
            .and_then(|value| Uuid::parse_str(value).ok())
            .is_some_and(|uuid| *host == format!("urn:uuid:{uuid}"));
        if !valid {
            return Err(keychain_error());
        }
        return Ok(host);
    }
    let host = Zeroizing::new(format!("urn:uuid:{}", Uuid::new_v4()));
    credential
        .set_password(&host)
        .map_err(|_| keychain_error())?;
    Ok(host)
}

fn lock() -> Result<File, RunError> {
    let failure = || RunError::io("Could not lock iRoute’s local ChatGPT credential session.");
    let directory = dirs::data_local_dir().ok_or_else(failure)?.join("iRoute");
    fs::create_dir_all(&directory).map_err(|_| failure())?;
    if !directory
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(failure());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("chatgpt-session.lock"))
        .map_err(|_| failure())?;
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.nlink() == 1)
    {
        return Err(failure());
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(RunError::new(
            3,
            "chatgpt_session_busy",
            "Another iRoute process is using the ChatGPT connection.",
        )),
        Err(TryLockError::Error(_)) => Err(failure()),
    }
}

fn keychain_error() -> RunError {
    RunError::new(
        3,
        "credential_store_unavailable",
        "The macOS Keychain is unavailable or locked.",
    )
}

fn sign_in_required() -> RunError {
    RunError::new(
        3,
        "chatgpt_auth_required",
        "Sign in first with 'iroute auth login chatgpt'.",
    )
}
