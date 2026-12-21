mod stream;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;
use zeroize::Zeroizing;

use super::{ChatRequest, ModelReply, OPENAI_ENDPOINT, client, read_json};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const JWKS: &str = "https://auth.openai.com/.well-known/jwks.json";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
pub const CALLBACK_PATH: &str = "/auth/callback";

pub use stream::Verification;

#[derive(Debug)]
pub struct Error {
    pub code: &'static str,
    pub message: &'static str,
    pub http_status: Option<u16>,
    pub request_id: Option<String>,
    /// What OpenAI reported for a failure iRoute has no name for, made safe
    /// to print. Without it such a failure cannot be told from any other.
    pub detail: Option<String>,
}

impl Error {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            http_status: None,
            request_id: None,
            detail: None,
        }
    }

    /// The message, followed by what OpenAI reported when that is known.
    pub fn explained(&self) -> String {
        match &self.detail {
            Some(detail) if detail.ends_with(['.', '!', '?']) => {
                format!("{} OpenAI reported: {detail}", self.message)
            }
            Some(detail) => format!("{} OpenAI reported: {detail}.", self.message),
            None => self.message.to_owned(),
        }
    }

    /// The code and message of a remote error as printable ASCII, each cut
    /// to 200 characters. The text comes from the network.
    fn reported(code: Option<&str>, text: Option<&str>) -> Option<String> {
        let parts: Vec<String> = [code, text]
            .into_iter()
            .flatten()
            .map(|part| {
                part.chars()
                    .filter(|character| character.is_ascii_graphic() || *character == ' ')
                    .take(200)
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .filter(|part| !part.is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join(": "))
    }

    fn invalid() -> Self {
        Self::new(
            "chatgpt_invalid_response",
            "OpenAI returned invalid sign-in or request data.",
        )
    }

    fn network(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::new("chatgpt_timeout", "The OpenAI request timed out.")
        } else {
            Self::new(
                "chatgpt_unavailable",
                "Could not reach the official OpenAI endpoint.",
            )
        }
    }

    fn remote(
        status: Option<u16>,
        code: Option<&str>,
        text: Option<&str>,
        request_id: Option<String>,
    ) -> Self {
        let reported = Self::reported(code, text);
        let (code, message) = match code {
            Some(
                "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused",
            ) => (
                "chatgpt_reauthorization_required",
                "The ChatGPT grant is invalid or expired. Sign in again.",
            ),
            Some("subscription_sharing_user_not_eligible") => (
                "chatgpt_not_eligible",
                "ChatGPT plan usage is unavailable for this account or workspace.",
            ),
            Some("subscription_sharing_usage_limit_exceeded") => (
                "chatgpt_usage_limit",
                "This connection reached its ChatGPT plan usage limit. Check ChatGPT Settings → Usage.",
            ),
            Some(
                "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable",
            ) => (
                "chatgpt_usage_unavailable",
                "OpenAI could not check ChatGPT plan usage. Try again later.",
            ),
            Some(
                "subscription_sharing_unsupported_capability"
                | "subscription_sharing_route_not_supported",
            ) => (
                "chatgpt_unsupported_request",
                "This model or request is unsupported for ChatGPT plan usage.",
            ),
            Some(
                "chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context",
            ) => (
                "chatgpt_plan_permission_missing",
                "OpenAI did not accept the ChatGPT plan authorization.",
            ),
            Some("subscription_sharing_invalid_user") => (
                "chatgpt_identity_rejected",
                "OpenAI could not validate this ChatGPT account.",
            ),
            Some("invalid_client") => (
                "chatgpt_invalid_client",
                "OpenAI rejected the iRoute client registration.",
            ),
            _ if status == Some(401) => (
                "chatgpt_unauthorized",
                "OpenAI did not accept this ChatGPT connection.",
            ),
            _ if status == Some(403) => (
                "chatgpt_access_denied",
                "OpenAI denied ChatGPT plan access for this request.",
            ),
            _ if status == Some(429) => (
                "chatgpt_rate_limited",
                "OpenAI rate limited this ChatGPT request.",
            ),
            _ => (
                "chatgpt_request_failed",
                "The ChatGPT request did not complete.",
            ),
        };
        Self {
            code,
            message,
            http_status: status,
            request_id,
            detail: reported.filter(|_| code == "chatgpt_request_failed"),
        }
    }
}

pub struct Authorization {
    redirect: String,
    state: Zeroizing<String>,
    nonce: Zeroizing<String>,
    verifier: Zeroizing<String>,
    client_id: Option<String>,
}

pub enum Callback {
    Authorized(AuthorizationCode),
    Denied,
    Invalid,
}

pub struct AuthorizationCode {
    code: Zeroizing<String>,
    client_id: String,
}

impl Authorization {
    pub fn new(port: u16, client_id: Option<&str>) -> Result<Self, Error> {
        Ok(Self {
            redirect: format!("http://127.0.0.1:{port}{CALLBACK_PATH}"),
            state: random()?,
            nonce: random()?,
            verifier: random()?,
            client_id: client_id.map(str::to_owned),
        })
    }

    pub fn url(&self, host_id: &str, reconsent: bool) -> Result<Url, Error> {
        let mut url = Url::parse(AUTHORIZE).map_err(|_| Error::invalid())?;
        let mut query = url.query_pairs_mut();
        query.extend_pairs([
            (
                "client_id",
                self.client_id.as_deref().unwrap_or("dynamic_agent_client"),
            ),
            ("ext_agent_host_id", host_id),
            ("response_type", "code"),
            ("redirect_uri", self.redirect.as_str()),
            ("resource", RESOURCE),
            ("scope", SCOPE),
            ("state", self.state.as_str()),
            ("nonce", self.nonce.as_str()),
            ("code_challenge_method", "S256"),
            (
                "code_challenge",
                &B64.encode(Sha256::digest(self.verifier.as_bytes())),
            ),
        ]);
        if self.client_id.is_none() {
            query.append_pair("agent_name_hint", "iRoute");
        } else if reconsent {
            query.append_pair("prompt", "consent");
        }
        drop(query);
        Ok(url)
    }

    pub fn callback(&self, query: &str) -> Callback {
        let mut state = None;
        let mut code = None;
        let mut client = None;
        let mut error = None;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let place = match key.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "client_id" => &mut client,
                "error" => &mut error,
                _ => continue,
            };
            if place.replace(value).is_some() {
                return Callback::Invalid;
            }
        }
        if !state.is_some_and(|state| state.as_bytes().ct_eq(self.state.as_bytes()).into()) {
            return Callback::Invalid;
        }
        if error.is_some() {
            return Callback::Denied;
        }
        let Some(code) = code.filter(|value| safe_token(value, 4096)) else {
            return Callback::Invalid;
        };
        let client_id = match (&self.client_id, client) {
            (Some(saved), None) => saved.clone(),
            (Some(saved), Some(value)) if saved == value.as_ref() => saved.clone(),
            (None, Some(value)) if valid_client(&value) => value.into_owned(),
            _ => return Callback::Invalid,
        };
        Callback::Authorized(AuthorizationCode {
            code: Zeroizing::new(code.into_owned()),
            client_id,
        })
    }
}

fn random() -> Result<Zeroizing<String>, Error> {
    let mut bytes = Zeroizing::new([0; 32]);
    SystemRandom::new().fill(bytes.as_mut()).map_err(|_| {
        Error::new(
            "random_unavailable",
            "Could not obtain secure randomness for sign-in.",
        )
    })?;
    Ok(Zeroizing::new(B64.encode(bytes.as_ref())))
}

fn valid_client(value: &str) -> bool {
    value != "dynamic_agent_client"
        && (8..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn safe_token(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Deserialize, Serialize)]
pub struct Registration {
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub session: Option<Session>,
}

#[derive(Deserialize, Serialize)]
pub struct Session {
    access_token: Zeroizing<String>,
    refresh_token: Option<Zeroizing<String>>,
    id_token: Zeroizing<String>,
    scopes: String,
    expires_at: u64,
}

impl Session {
    pub fn plan_enabled(&self) -> bool {
        ["chatgpt.tokens.use.direct", "resource.invoke"]
            .into_iter()
            .all(|scope| {
                self.scopes
                    .split_ascii_whitespace()
                    .any(|value| value == scope)
            })
    }

    pub fn refresh_needed(&self) -> Result<bool, Error> {
        Ok(self.expires_at <= now()?.saturating_add(60))
    }
}

#[derive(Deserialize)]
struct Tokens {
    token_type: String,
    access_token: Zeroizing<String>,
    refresh_token: Option<Zeroizing<String>>,
    id_token: Option<Zeroizing<String>>,
    expires_in: u64,
    scope: Option<String>,
}

impl Tokens {
    fn session(self, id_token: Zeroizing<String>, retained_scopes: &str) -> Result<Session, Error> {
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || !safe_token(&self.access_token, 32768)
            || !(1..=86400).contains(&self.expires_in)
            || self
                .refresh_token
                .as_ref()
                .is_some_and(|token| !safe_token(token, 32768))
        {
            return Err(Error::invalid());
        }
        Ok(Session {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            id_token,
            scopes: self.scope.unwrap_or_else(|| retained_scopes.to_owned()),
            expires_at: now()?.saturating_add(self.expires_in),
        })
    }
}

pub struct ChatGpt(Client, Option<Instant>);

impl ChatGpt {
    pub fn new() -> Result<Self, Error> {
        Ok(Self(
            client().map_err(|_| {
                Error::new(
                    "chatgpt_client_unavailable",
                    "Could not initialize the ChatGPT HTTP client.",
                )
            })?,
            None,
        ))
    }

    pub fn with_deadline(mut self, duration: Duration) -> Self {
        self.1 = Some(Instant::now() + duration);
        self
    }

    pub fn exchange(
        &self,
        authorization: &Authorization,
        code: AuthorizationCode,
        existing: Option<&Registration>,
    ) -> Result<Registration, Error> {
        let mut tokens = self.tokens(&[
            ("grant_type", "authorization_code"),
            ("client_id", &code.client_id),
            ("code", &code.code),
            ("code_verifier", &authorization.verifier),
            ("redirect_uri", &authorization.redirect),
            ("resource", RESOURCE),
        ])?;
        let id = tokens.id_token.take().ok_or_else(Error::invalid)?;
        let identity = self.identity(&id, &code.client_id, Some(&authorization.nonce))?;
        if existing
            .is_some_and(|saved| saved.subject != identity.sub || saved.client_id != code.client_id)
        {
            return Err(Error::new(
                "chatgpt_account_mismatch",
                "The browser returned a different ChatGPT account. Choose the matching account or a new iRoute account label.",
            ));
        }
        Ok(Registration {
            client_id: code.client_id,
            subject: identity.sub,
            email: identity.email,
            session: Some(tokens.session(id, "")?),
        })
    }

    pub fn refresh(&self, account: &Registration) -> Result<Session, Error> {
        let saved = account.session.as_ref().ok_or_else(reauthorize)?;
        let refresh = saved.refresh_token.as_ref().ok_or_else(reauthorize)?;
        let mut tokens = self.tokens(&[
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            ("refresh_token", refresh),
            ("resource", RESOURCE),
        ])?;
        if tokens.refresh_token.is_none() {
            return Err(Error::invalid());
        }
        let id = match tokens.id_token.take() {
            Some(id) => {
                if self.identity(&id, &account.client_id, None)?.sub != account.subject {
                    return Err(Error::invalid());
                }
                id
            }
            None => saved.id_token.clone(),
        };
        tokens.session(id, &saved.scopes)
    }

    pub fn revoke(&self, account: &Registration) -> Result<bool, Error> {
        let Some(token) = account
            .session
            .as_ref()
            .and_then(|session| session.refresh_token.as_ref())
        else {
            return Ok(false);
        };
        let discovery: Discovery =
            read_json(self.send(self.0.get(DISCOVERY))?).map_err(|_| Error::invalid())?;
        let endpoint = Url::parse(&discovery.revocation_endpoint).map_err(|_| Error::invalid())?;
        if endpoint.scheme() != "https"
            || endpoint.host_str() != Some("auth.openai.com")
            || endpoint.port().is_some()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(Error::invalid());
        }
        let response = self.send(self.0.post(endpoint).form(&[
            ("token", token.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", &account.client_id),
        ]))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Error::invalid());
        }
        Ok(true)
    }

    pub fn verify(
        &self,
        session: &Session,
        requested: Option<&str>,
    ) -> Result<Verification, Error> {
        let model = self.model(session, requested)?;
        let completed =
            self.responses(session, stream::test_request(&model), stream::TEST_MAX_TEXT)?;
        if completed.reply.content.trim() != "OK" {
            return Err(Error {
                request_id: completed.request_id,
                ..Error::new(
                    "chatgpt_test_unverified",
                    "The completed ChatGPT request did not return the expected test result.",
                )
            });
        }
        if completed
            .reply
            .output_tokens
            .is_some_and(|count| count > 256)
        {
            return Err(Error {
                request_id: completed.request_id,
                ..Error::new(
                    "chatgpt_test_output_limit",
                    "Observed usage exceeded the ChatGPT test’s output allowance.",
                )
            });
        }
        Ok(Verification {
            model,
            completed: true,
            input_tokens: completed.reply.input_tokens,
            output_tokens: completed.reply.output_tokens,
            request_id: completed.request_id,
        })
    }

    pub fn model(&self, session: &Session, requested: Option<&str>) -> Result<String, Error> {
        let catalog_response = self.send(
            self.0
                .get(format!("{OPENAI_ENDPOINT}/v1/models"))
                .header(AUTHORIZATION, Self::authorization(session)?),
        )?;
        let catalog_id = request_id(&catalog_response);
        let catalog: Models = read_json(catalog_response).map_err(|_| Error {
            request_id: catalog_id,
            ..Error::new(
                "chatgpt_catalog_invalid",
                "OpenAI returned an unreadable ChatGPT model catalog.",
            )
        })?;
        catalog.select(requested)
    }

    pub fn report(&self, session: &Session, request: ChatRequest<'_>) -> Result<ModelReply, Error> {
        let max_text = request.max_report_bytes;
        Ok(self
            .responses(session, stream::report_request(request), max_text)?
            .reply)
    }

    fn authorization(session: &Session) -> Result<HeaderValue, Error> {
        if !session.plan_enabled() {
            return Err(Error::new(
                "chatgpt_plan_permission_missing",
                "Allow ChatGPT plan usage in the browser before requesting inference.",
            ));
        }
        let bearer = Zeroizing::new(format!("Bearer {}", session.access_token.as_str()));
        let mut auth = HeaderValue::from_str(&bearer).map_err(|_| {
            Error::new(
                "chatgpt_invalid_token",
                "The stored ChatGPT access token could not be used.",
            )
        })?;
        auth.set_sensitive(true);
        Ok(auth)
    }

    fn responses(
        &self,
        session: &Session,
        body: serde_json::Value,
        max_text: usize,
    ) -> Result<stream::StreamReply, Error> {
        let response = self.send(
            self.0
                .post(format!("{OPENAI_ENDPOINT}/v1/responses"))
                .header(AUTHORIZATION, Self::authorization(session)?)
                .header(ACCEPT, "text/event-stream")
                .json(&body),
        )?;
        stream::read(response, max_text)
    }

    fn tokens(&self, form: &[(&str, &str)]) -> Result<Tokens, Error> {
        let body = Zeroizing::new(
            super::read_window(self.send(self.0.post(TOKEN).form(form))?, 128 * 1024)
                .map_err(|_| Error::invalid())?,
        );
        serde_json::from_slice(&body).map_err(|_| Error::invalid())
    }

    fn identity(
        &self,
        token: &str,
        client_id: &str,
        nonce: Option<&str>,
    ) -> Result<Identity, Error> {
        let keys: Keys = read_json(self.send(self.0.get(JWKS))?).map_err(|_| Error::invalid())?;
        identity(token, client_id, nonce, now()?, &keys)
    }

    fn send(&self, request: RequestBuilder) -> Result<Response, Error> {
        let timeout = self.1.map_or(HTTP_TIMEOUT, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(HTTP_TIMEOUT)
        });
        if timeout.is_zero() {
            return Err(Error::new(
                "chatgpt_timeout",
                "The ChatGPT request reached its deadline.",
            ));
        }
        let response = request.timeout(timeout).send().map_err(Error::network)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let request_id = request_id(&response);
        let data = super::read_window(response, 16 * 1024)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let code = data.as_ref().and_then(|data| {
            data["error"]["code"]
                .as_str()
                .or_else(|| data["error"].as_str())
        });
        let text = data
            .as_ref()
            .and_then(|data| data["error"]["message"].as_str());
        Err(Error::remote(Some(status), code, text, request_id))
    }
}

fn reauthorize() -> Error {
    Error::new(
        "chatgpt_reauthorization_required",
        "Sign in to ChatGPT again to renew this connection.",
    )
}

fn request_id(response: &Response) -> Option<String> {
    response
        .headers()
        .get("x-request-id")?
        .to_str()
        .ok()
        .filter(|value| {
            value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
        .map(str::to_owned)
}

fn now() -> Result<u64, Error> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::invalid())?
        .as_secs())
}

#[derive(Deserialize)]
struct Discovery {
    revocation_endpoint: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Models {
    Plan { models: Vec<PlanModel> },
    Standard { data: Vec<StandardModel> },
}

#[derive(Deserialize)]
struct PlanModel {
    slug: Option<String>,
    visibility: Option<String>,
}

#[derive(Deserialize)]
struct StandardModel {
    id: String,
}

impl Models {
    fn select(self, requested: Option<&str>) -> Result<String, Error> {
        let candidates: Vec<_> = match self {
            Self::Plan { models } => models
                .into_iter()
                .filter(|model| model.visibility.as_deref() == Some("list"))
                .filter_map(|model| model.slug)
                .collect(),
            Self::Standard { data } => data.into_iter().map(|model| model.id).collect(),
        };
        let models: Vec<_> = candidates
            .into_iter()
            .filter(|model| {
                model.starts_with("gpt-")
                    && model.len() <= 128
                    && model.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
                    && ![
                        "-audio",
                        "-realtime",
                        "-image",
                        "-transcribe",
                        "-tts",
                        "-search",
                    ]
                    .iter()
                    .any(|kind| model.contains(kind))
            })
            .collect();
        let preferred = ["gpt-6.2-sol", "gpt-6.1-sol"];
        requested
            .map_or_else(
                || {
                    preferred
                        .iter()
                        .find_map(|name| models.iter().find(|model| *model == name))
                        .or_else(|| models.first())
                },
                |name| models.iter().find(|model| model.as_str() == name),
            )
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    "chatgpt_model_unavailable",
                    "No matching GPT model is available in this account’s ChatGPT catalog.",
                )
            })
    }
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: String,
    kty: String,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Several(Vec<String>),
}

#[derive(Deserialize)]
struct Identity {
    sub: String,
    iss: String,
    aud: Audience,
    exp: u64,
    nonce: Option<String>,
    azp: Option<String>,
    email: Option<String>,
}

fn identity(
    token: &str,
    client_id: &str,
    nonce: Option<&str>,
    now: u64,
    keys: &Keys,
) -> Result<Identity, Error> {
    let decode = |value: &str| B64.decode(value).map_err(|_| Error::invalid());
    if !safe_token(token, 32768) {
        return Err(Error::invalid());
    }
    let (signed, signature) = token.rsplit_once('.').ok_or_else(Error::invalid)?;
    let (header, claims) = signed.split_once('.').ok_or_else(Error::invalid)?;
    let header: Header = serde_json::from_slice(&decode(header)?).map_err(|_| Error::invalid())?;
    if header.alg != "RS256" {
        return Err(Error::invalid());
    }
    let key = keys
        .keys
        .iter()
        .find(|key| key.kid == header.kid && key.kty == "RSA")
        .ok_or_else(Error::invalid)?;
    signature::RsaPublicKeyComponents {
        n: decode(key.n.as_deref().ok_or_else(Error::invalid)?)?,
        e: decode(key.e.as_deref().ok_or_else(Error::invalid)?)?,
    }
    .verify(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &decode(signature)?,
    )
    .map_err(|_| Error::invalid())?;
    let claims: Identity =
        serde_json::from_slice(&decode(claims)?).map_err(|_| Error::invalid())?;
    let audience_ok = match &claims.aud {
        Audience::One(value) => value == client_id,
        Audience::Several(values) => {
            values.iter().any(|value| value == client_id)
                && (values.len() == 1 || claims.azp.as_deref() == Some(client_id))
        }
    };
    if claims.iss != ISSUER
        || claims.exp <= now
        || claims.sub.is_empty()
        || !audience_ok
        || claims
            .azp
            .as_deref()
            .is_some_and(|value| value != client_id)
        || nonce.is_some_and(|value| claims.nonce.as_deref() != Some(value))
    {
        return Err(Error::invalid());
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oidc_requires_a_trusted_signature_and_matching_claims() {
        #[derive(Deserialize)]
        struct Fixture {
            jwks: Keys,
            segments: [String; 3],
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("chatgpt/identity_fixture.json")).unwrap();
        let token = fixture.segments.join(".");
        assert_eq!(
            identity(
                &token,
                "oaiapp_fixture",
                Some("fixture-nonce"),
                1000,
                &fixture.jwks
            )
            .unwrap()
            .sub,
            "test-identity"
        );
        assert!(
            identity(
                &token,
                "oaiapp_other",
                Some("fixture-nonce"),
                1000,
                &fixture.jwks
            )
            .is_err()
        );
        assert!(
            identity(
                &token,
                "oaiapp_fixture",
                Some("different-nonce"),
                1000,
                &fixture.jwks
            )
            .is_err()
        );
        assert!(
            identity(
                &token,
                "oaiapp_fixture",
                Some("fixture-nonce"),
                2000,
                &fixture.jwks
            )
            .is_err()
        );
        let (prefix, signature) = token.rsplit_once('.').unwrap();
        let forged = format!(
            "{prefix}.{}{}",
            if signature.starts_with('A') { 'B' } else { 'A' },
            &signature[1..]
        );
        assert!(
            identity(
                &forged,
                "oaiapp_fixture",
                Some("fixture-nonce"),
                1000,
                &fixture.jwks
            )
            .is_err()
        );
    }

    #[test]
    fn registration_validates_state_client_and_pkce() {
        let first = Authorization::new(49152, None).unwrap();
        let second = Authorization::new(49152, None).unwrap();
        assert_ne!(first.state.as_str(), second.state.as_str());
        let url = first.url("urn:uuid:fixture", false).unwrap();
        let parameters: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(url.path(), "/api/accounts/authorize");
        assert_eq!(parameters["agent_name_hint"], "iRoute");
        assert_eq!(
            parameters["redirect_uri"],
            "http://127.0.0.1:49152/auth/callback"
        );
        assert_eq!(parameters["code_challenge_method"], "S256");
        assert_eq!(
            parameters["code_challenge"],
            B64.encode(Sha256::digest(first.verifier.as_bytes()))
        );
        let state = first.state.as_str();
        assert!(matches!(
            first.callback("state=bad&error=access_denied"),
            Callback::Invalid
        ));
        assert!(matches!(
            first.callback(&format!("state={state}&error=access_denied")),
            Callback::Denied
        ));
        assert!(matches!(
            first.callback(&format!("state={state}&code=fixture")),
            Callback::Invalid
        ));
        assert!(matches!(
            first.callback(&format!(
                "state={state}&state=other&code=fixture&client_id=oaiapp_fixture"
            )),
            Callback::Invalid
        ));
        assert!(matches!(
            first.callback(&format!(
                "state={state}&code=fixture&client_id=oaiapp_fixture"
            )),
            Callback::Authorized(_)
        ));

        let returning = Authorization::new(49153, Some("oaiapp_fixture")).unwrap();
        let state = returning.state.as_str();
        assert!(matches!(
            returning.callback(&format!("state={state}&code=fixture")),
            Callback::Authorized(_)
        ));
        assert!(matches!(
            returning.callback(&format!(
                "state={state}&code=fixture&client_id=oaiapp_different"
            )),
            Callback::Invalid
        ));
        let url = returning.url("urn:uuid:fixture", true).unwrap();
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "prompt" && value == "consent")
        );
        assert!(!url.query_pairs().any(|(key, _)| key == "agent_name_hint"));
    }

    #[test]
    fn session_requires_both_plan_scopes_and_a_valid_catalog_model() {
        let response: Tokens = serde_json::from_value(serde_json::json!({
            "token_type": "Bearer", "access_token": "fixture", "expires_in": 3600,
            "scope": "openid resource.invoke"
        }))
        .unwrap();
        let session = response
            .session(Zeroizing::new("identity".into()), "")
            .unwrap();
        assert!(!session.plan_enabled());
        let catalog: Models = serde_json::from_value(serde_json::json!({
            "models": [
                {"slug": "gpt-hidden", "visibility": "hide"},
                {"slug": "gpt-fixture", "visibility": "list"}
            ]
        }))
        .unwrap();
        assert_eq!(catalog.select(None).unwrap(), "gpt-fixture");
        let standard: Models = serde_json::from_value(serde_json::json!({
            "data": [{"id": "gpt-audio"}, {"id": "gpt-6.2-sol"}]
        }))
        .unwrap();
        assert_eq!(standard.select(None).unwrap(), "gpt-6.2-sol");
    }

    #[test]
    fn expired_and_near_expiry_sessions_require_renewal() {
        let mut session = Session {
            access_token: Zeroizing::new("fixture".into()),
            refresh_token: Some(Zeroizing::new("rotating-fixture".into())),
            id_token: Zeroizing::new("fixture".into()),
            scopes: "openid resource.invoke chatgpt.tokens.use.direct".into(),
            expires_at: 0,
        };
        assert!(session.refresh_needed().unwrap());
        session.expires_at = now().unwrap().saturating_add(30);
        assert!(session.refresh_needed().unwrap());
        session.expires_at = now().unwrap().saturating_add(120);
        assert!(!session.refresh_needed().unwrap());
    }
}
