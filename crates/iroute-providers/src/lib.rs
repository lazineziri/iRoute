mod anthropic;
pub mod chatgpt;
mod openai;

pub use anthropic::{ANTHROPIC_ENDPOINT, Anthropic};
pub use openai::{OPENAI_ENDPOINT, OpenAi};

use std::{
    io::{self, BufRead, BufReader, Read},
    time::Duration,
};

use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    redirect,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Host, Url};

const MAX_SHOW_BYTES: u64 = 1024 * 1024;
const MAX_STREAM_BYTES: u64 = 512 * 1024;

pub struct Ollama {
    client: Client,
    endpoint: Url,
}

#[derive(Debug)]
pub enum ProviderError {
    InvalidEndpoint,
    InvalidModel,
    RemoteModel,
    Unavailable,
    Timeout,
    BudgetExceeded,
    Incomplete,
    InvalidResponse,
    Unauthorized,
    RateLimited,
}

#[derive(Default, Serialize)]
pub struct Capabilities {
    pub features: Vec<String>,
    pub context_tokens: Option<u64>,
    pub source: &'static str,
}

pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub prompt: &'a str,
    pub format: Value,
    pub context_tokens: u64,
    pub max_output_tokens: u64,
    pub max_report_bytes: usize,
    pub reasoning: Option<&'a str>,
}

pub struct ModelReply {
    pub content: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub actual_model: Option<String>,
}

impl Ollama {
    pub fn new(endpoint: &str) -> Result<Self, ProviderError> {
        let endpoint = Self::validated_endpoint(endpoint)?;
        Ok(Self {
            client: client()?,
            endpoint,
        })
    }

    pub fn validate_endpoint(endpoint: &str) -> Result<(), ProviderError> {
        Self::validated_endpoint(endpoint).map(|_| ())
    }

    fn validated_endpoint(endpoint: &str) -> Result<Url, ProviderError> {
        let url = Url::parse(endpoint).map_err(|_| ProviderError::InvalidEndpoint)?;
        let loopback = match url.host() {
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            _ => false,
        };
        if !loopback
            || url.scheme() != "http"
            || url.path() != "/"
            || endpoint.contains('@')
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ProviderError::InvalidEndpoint);
        }
        Ok(url)
    }

    pub fn check_model(&self, model: &str, timeout: Duration) -> Result<(), ProviderError> {
        let capabilities = self.model(model, timeout)?;
        if capabilities.source == "discovered"
            && !capabilities
                .features
                .iter()
                .any(|name| name == "completion")
        {
            return Err(ProviderError::InvalidModel);
        }
        Ok(())
    }

    pub fn list(&self, timeout: Duration) -> Result<Vec<String>, ProviderError> {
        Ok(names(self.catalog(timeout)?))
    }

    /// The local models with the size the server reports for each.
    pub fn catalog(&self, timeout: Duration) -> Result<Vec<CatalogEntry>, ProviderError> {
        Ok(self.tags(timeout)?.local_entries())
    }

    pub fn decode_catalog(bytes: &[u8]) -> Result<Vec<String>, ProviderError> {
        Ok(names(Self::decode_catalog_entries(bytes)?))
    }

    pub fn decode_catalog_entries(bytes: &[u8]) -> Result<Vec<CatalogEntry>, ProviderError> {
        let data: Tags =
            serde_json::from_slice(bytes).map_err(|_| ProviderError::InvalidResponse)?;
        Ok(data.local_entries())
    }

    pub fn revision(
        &self,
        model: &str,
        timeout: Duration,
    ) -> Result<Option<String>, ProviderError> {
        let detected = self.tags(timeout)?;
        let latest = format!("{model}:latest");
        let mut matching = detected
            .models
            .into_iter()
            .filter(|tag| tag.name == model || tag.name == latest);
        let revision = matching
            .next()
            .filter(|tag| !remote(&tag.remote_host, &tag.remote_model));
        if matching.next().is_some() {
            return Ok(None);
        }
        Ok(revision
            .and_then(|tag| tag.digest)
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())))
    }

    fn tags(&self, timeout: Duration) -> Result<Tags, ProviderError> {
        let response = self
            .client
            .get(
                self.endpoint
                    .join("api/tags")
                    .map_err(|_| ProviderError::InvalidEndpoint)?,
            )
            .timeout(timeout)
            .send()
            .map_err(transport_error)?;
        read_json(check_status(response)?)
    }

    pub fn model(&self, model: &str, timeout: Duration) -> Result<Capabilities, ProviderError> {
        Self::require_local_model(model)?;
        let response = self.post("api/show", &json!({"model": model}), timeout)?;
        let response: ModelInfo = read_json(response)?;
        response.local_capabilities()
    }

    pub fn require_local_model(model: &str) -> Result<(), ProviderError> {
        if model.ends_with("-cloud") || model.ends_with(":cloud") {
            return Err(ProviderError::RemoteModel);
        }
        Ok(())
    }

    pub fn decode_model(bytes: &[u8]) -> Result<Capabilities, ProviderError> {
        let response: ModelInfo =
            serde_json::from_slice(bytes).map_err(|_| ProviderError::InvalidResponse)?;
        response.local_capabilities()
    }

    pub fn chat(
        &self,
        request: ChatRequest<'_>,
        timeout: Duration,
    ) -> Result<ModelReply, ProviderError> {
        let response = self.post("api/chat", &Self::chat_body(&request, true), timeout)?;
        read_chat(response, request.model, request.max_report_bytes)
    }

    pub fn chat_body(request: &ChatRequest<'_>, stream: bool) -> Value {
        json!({
            "model": request.model,
            "messages": [
                {"role": "system", "content": request.system},
                {"role": "user", "content": request.prompt},
            ],
            "format": request.format,
            "stream": stream,
            "options": {
                "num_ctx": request.context_tokens,
                "num_predict": request.max_output_tokens,
                "temperature": 0,
            },
        })
    }

    pub fn decode_chat(
        bytes: &[u8],
        request: &ChatRequest<'_>,
    ) -> Result<ModelReply, ProviderError> {
        read_chat(bytes, request.model, request.max_report_bytes)
    }

    fn post(&self, path: &str, body: &Value, timeout: Duration) -> Result<Response, ProviderError> {
        let url = self
            .endpoint
            .join(path)
            .map_err(|_| ProviderError::InvalidEndpoint)?;
        let response = self
            .client
            .post(url)
            .timeout(timeout)
            .json(body)
            .send()
            .map_err(transport_error)?;
        check_status(response)
    }
}

#[derive(Deserialize)]
struct ModelInfo {
    remote_host: Option<String>,
    remote_model: Option<String>,
    capabilities: Option<Vec<String>>,
    #[serde(default)]
    model_info: std::collections::BTreeMap<String, Value>,
}

impl ModelInfo {
    fn local_capabilities(self) -> Result<Capabilities, ProviderError> {
        if remote(&self.remote_host, &self.remote_model) {
            return Err(ProviderError::RemoteModel);
        }
        Ok(Capabilities {
            source: if self.capabilities.is_some() {
                "discovered"
            } else {
                "unknown"
            },
            features: self.capabilities.unwrap_or_default(),
            context_tokens: self.model_info.into_iter().find_map(|(key, value)| {
                key.ends_with(".context_length")
                    .then(|| value.as_u64())
                    .flatten()
            }),
        })
    }
}

#[derive(Deserialize)]
struct Tags {
    models: Vec<Tag>,
}

impl Tags {
    fn local_entries(self) -> Vec<CatalogEntry> {
        self.models
            .into_iter()
            .filter(|tag| !remote(&tag.remote_host, &tag.remote_model))
            .map(|tag| CatalogEntry {
                name: tag.name,
                size: tag.size,
            })
            .collect()
    }
}

/// One model in a provider's listing. `size` is in bytes where the provider
/// reports it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogEntry {
    pub name: String,
    pub size: Option<u64>,
}

fn names(entries: Vec<CatalogEntry>) -> Vec<String> {
    entries.into_iter().map(|entry| entry.name).collect()
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    size: Option<u64>,
    digest: Option<String>,
    remote_host: Option<String>,
    remote_model: Option<String>,
}

fn remote(host: &Option<String>, model: &Option<String>) -> bool {
    host.as_ref().is_some_and(|value| !value.is_empty())
        || model.as_ref().is_some_and(|value| !value.is_empty())
}

fn client() -> Result<Client, ProviderError> {
    Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(4))
        .build()
        .map_err(transport_error)
}

fn check_status(response: Response) -> Result<Response, ProviderError> {
    match response.status() {
        StatusCode::OK => Ok(response),
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => Err(ProviderError::InvalidModel),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ProviderError::Unauthorized),
        StatusCode::TOO_MANY_REQUESTS => Err(ProviderError::RateLimited),
        _ => Err(ProviderError::Unavailable),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, ProviderError> {
    serde_json::from_slice(&read_window(response, MAX_SHOW_BYTES)?)
        .map_err(|_| ProviderError::InvalidResponse)
}

#[derive(Deserialize)]
struct ChatFrame {
    model: Option<String>,
    remote_host: Option<String>,
    remote_model: Option<String>,
    error: Option<String>,
    message: Option<ChatMessage>,
    #[serde(default)]
    done: bool,
    done_reason: Option<String>,
    prompt_eval_count: Option<u64>,
    eval_count: Option<u64>,
}

#[derive(Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    tool_calls: Vec<Value>,
}

fn read_window(response: Response, max_bytes: u64) -> Result<Vec<u8>, ProviderError> {
    let mut bytes = Vec::new();
    response
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(body_error)?;
    if bytes.len() as u64 > max_bytes {
        return Err(ProviderError::InvalidResponse);
    }
    Ok(bytes)
}

fn read_chat(
    response: impl Read,
    model: &str,
    max_bytes: usize,
) -> Result<ModelReply, ProviderError> {
    let mut reader = BufReader::new(response.take(MAX_STREAM_BYTES));
    let mut frame = Vec::new();
    let mut content = String::new();
    loop {
        frame.clear();
        if reader.read_until(b'\n', &mut frame).map_err(body_error)? == 0 {
            return Err(ProviderError::Incomplete);
        }
        if frame.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: ChatFrame =
            serde_json::from_slice(&frame).map_err(|_| ProviderError::InvalidResponse)?;
        if frame.error.is_some() {
            return Err(ProviderError::Unavailable);
        }
        if frame.remote_host.is_some_and(|value| !value.is_empty())
            || frame.remote_model.is_some_and(|value| !value.is_empty())
        {
            return Err(ProviderError::RemoteModel);
        }
        if frame
            .model
            .as_deref()
            .is_some_and(|reported| normalized_model(reported) != normalized_model(model))
        {
            return Err(ProviderError::InvalidModel);
        }
        if let Some(message) = frame.message {
            if message.role != "assistant" || !message.tool_calls.is_empty() {
                return Err(ProviderError::InvalidResponse);
            }
            if content.len() + message.content.len() > max_bytes {
                return Err(ProviderError::Incomplete);
            }
            content.push_str(&message.content);
        }
        if frame.done {
            return match frame.done_reason.as_deref() {
                Some("stop") if frame.model.is_some() => Ok(ModelReply {
                    content,
                    input_tokens: frame.prompt_eval_count,
                    output_tokens: frame.eval_count,
                    actual_model: None,
                }),
                Some("length") => Err(ProviderError::BudgetExceeded),
                _ => Err(ProviderError::Incomplete),
            };
        }
    }
}

fn normalized_model(model: &str) -> &str {
    model.strip_suffix(":latest").unwrap_or(model)
}

fn transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Unavailable
    }
}

fn body_error(error: io::Error) -> ProviderError {
    if error.kind() == io::ErrorKind::TimedOut
        || error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    {
        ProviderError::Timeout
    } else {
        ProviderError::Incomplete
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_entries_keep_the_size_and_drop_remote_models() {
        let body = br#"{"models":[
            {"name":"big","size":19000000000},
            {"name":"small","size":400000000},
            {"name":"unknown"},
            {"name":"cloud","remote_host":"https://example.com","remote_model":"x"}]}"#;
        let entries = Ollama::decode_catalog_entries(body).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.name.as_str(), entry.size))
                .collect::<Vec<_>>(),
            [
                ("big", Some(19_000_000_000)),
                ("small", Some(400_000_000)),
                ("unknown", None)
            ]
        );
        assert_eq!(
            Ollama::decode_catalog(body).unwrap(),
            ["big", "small", "unknown"]
        );
        assert!(Ollama::decode_catalog_entries(b"not json").is_err());
    }
}
