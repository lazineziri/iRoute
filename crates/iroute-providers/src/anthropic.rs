use std::time::{Duration, Instant};

use reqwest::{
    blocking::{Client, RequestBuilder},
    header::HeaderValue,
};
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::{
    Capabilities, ChatRequest, ModelReply, ProviderError, check_status, client,
    openai::strict_shape, read_json, transport_error,
};

pub const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com";
const VERSION: &str = "2026-10-21";

pub struct Anthropic {
    client: Client,
    endpoint: Url,
    key: HeaderValue,
}

impl Anthropic {
    pub fn new(key: &str) -> Result<Self, ProviderError> {
        let mut key = HeaderValue::from_str(key).map_err(|_| ProviderError::Unauthorized)?;
        key.set_sensitive(true);
        Ok(Self {
            client: client()?,
            endpoint: Url::parse(ANTHROPIC_ENDPOINT).map_err(|_| ProviderError::InvalidEndpoint)?,
            key,
        })
    }

    pub fn list(&self, timeout: Duration) -> Result<Vec<String>, ProviderError> {
        let started = Instant::now();
        let mut models = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..16 {
            let mut url = self.url("v1/models")?;
            if let Some(cursor) = &after {
                url.query_pairs_mut().append_pair("after_id", cursor);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(ProviderError::Timeout);
            }
            let page: ModelList = self.send(self.client.get(url), remaining)?;
            models.extend(
                page.data
                    .into_iter()
                    .filter(|model| model.lifecycle.as_deref() != Some("retired"))
                    .map(|model| model.id),
            );
            if !page.has_more {
                return Ok(models);
            }
            let cursor = page
                .last_id
                .filter(|cursor| !cursor.is_empty() && Some(cursor) != after.as_ref())
                .ok_or(ProviderError::InvalidResponse)?;
            after = Some(cursor);
        }
        Err(ProviderError::InvalidResponse)
    }

    pub fn model(&self, model: &str, timeout: Duration) -> Result<Capabilities, ProviderError> {
        let mut url = self.url("v1/models")?;
        url.path_segments_mut()
            .map_err(|_| ProviderError::InvalidEndpoint)?
            .push(model);
        let descriptor: Model = self.send(self.client.get(url), timeout)?;
        if descriptor.id.is_empty() || descriptor.lifecycle.as_deref() == Some("retired") {
            return Err(ProviderError::InvalidModel);
        }
        let support = descriptor
            .capabilities
            .and_then(|capabilities| capabilities.structured_outputs);
        let source = if support.is_some() {
            "discovered"
        } else {
            "unknown"
        };
        let mut features = vec!["completion".into()];
        if support.is_some_and(|support| support.supported) {
            features.push("structured_output".into());
        }
        Ok(Capabilities {
            features,
            context_tokens: descriptor.max_input_tokens,
            source,
        })
    }

    pub fn chat(
        &self,
        request: ChatRequest<'_>,
        timeout: Duration,
    ) -> Result<ModelReply, ProviderError> {
        let mut schema = request.format;
        strict_shape(&mut schema);
        let mut body = json!({
            "model": request.model,
            "system": request.system,
            "messages": [{"role": "user", "content": request.prompt}],
            "max_tokens": request.max_output_tokens,
            "output_config": {"format": {"type": "json_schema", "schema": schema}},
        });
        if let Some(effort) = request.reasoning {
            body["output_config"]["effort"] = json!(effort);
        }
        let response: Message = self.send(
            self.client.post(self.url("v1/messages")?).json(&body),
            timeout,
        )?;
        response.reply(request.max_report_bytes)
    }

    fn url(&self, path: &str) -> Result<Url, ProviderError> {
        self.endpoint
            .join(path)
            .map_err(|_| ProviderError::InvalidEndpoint)
    }

    fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: RequestBuilder,
        timeout: Duration,
    ) -> Result<T, ProviderError> {
        let response = request
            .header("x-api-key", self.key.clone())
            .header("anthropic-version", VERSION)
            .timeout(timeout)
            .send()
            .map_err(transport_error)?;
        read_json(check_status(response)?)
    }
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<Model>,
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    lifecycle: Option<String>,
    capabilities: Option<ModelCapabilities>,
    max_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ModelCapabilities {
    structured_outputs: Option<Support>,
}

#[derive(Deserialize)]
struct Support {
    supported: bool,
}

#[derive(Deserialize)]
struct Message {
    model: String,
    stop_reason: Option<String>,
    content: Vec<Block>,
    usage: Meter,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Meter {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

impl Message {
    fn reply(self, max_bytes: usize) -> Result<ModelReply, ProviderError> {
        match self.stop_reason.as_deref() {
            Some("end_turn") => {}
            Some("max_tokens" | "model_context_window_exceeded") => {
                return Err(ProviderError::BudgetExceeded);
            }
            _ => return Err(ProviderError::Incomplete),
        }
        let mut content = String::new();
        for block in self.content {
            if matches!(block.kind.as_str(), "thinking" | "redacted_thinking") {
                continue;
            }
            if block.kind != "text" {
                return Err(ProviderError::Incomplete);
            }
            let text = block.text.ok_or(ProviderError::InvalidResponse)?;
            if content.len() + text.len() > max_bytes {
                return Err(ProviderError::Incomplete);
            }
            content.push_str(&text);
        }
        if content.is_empty() || self.model.is_empty() {
            return Err(ProviderError::Incomplete);
        }
        Ok(ModelReply {
            content,
            input_tokens: Some(
                self.usage
                    .input_tokens
                    .saturating_add(self.usage.cache_read_input_tokens.unwrap_or(0))
                    .saturating_add(self.usage.cache_creation_input_tokens.unwrap_or(0)),
            ),
            output_tokens: Some(self.usage.output_tokens),
            actual_model: Some(self.model),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn messages_use_scoped_schema_and_provider_enforced_token_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/messages "));
            let mut headers = std::collections::BTreeMap::new();
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
            }
            assert_eq!(headers["x-api-key"], "fixture-key");
            assert_eq!(headers["anthropic-version"], VERSION);
            let mut body = vec![0; headers["content-length"].parse().unwrap()];
            reader.read_exact(&mut body).unwrap();
            let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(data["max_tokens"], 100);
            assert_eq!(data["output_config"]["format"]["type"], "json_schema");
            assert_eq!(data["system"], "System");
            assert!(data.get("tools").is_none());
            let body = json!({
                "model": "claude-fixture-v1", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "{}"}],
                "usage": {"input_tokens": 17, "output_tokens": 3},
            })
            .to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let mut adapter = Anthropic::new("fixture-key").unwrap();
        adapter.endpoint = local;
        let result = adapter
            .chat(
                ChatRequest {
                    model: "claude-fixture",
                    system: "System",
                    prompt: "Fixture",
                    format: json!({"type": "object", "additionalProperties": false}),
                    context_tokens: 1024,
                    max_output_tokens: 100,
                    max_report_bytes: 1024,
                    reasoning: None,
                },
                Duration::from_secs(3),
            )
            .unwrap();
        worker.join().unwrap();
        assert_eq!(result.actual_model.as_deref(), Some("claude-fixture-v1"));
        assert_eq!(result.input_tokens, Some(17));
        assert_eq!(result.output_tokens, Some(3));
    }
}
