use std::time::Duration;

use reqwest::{
    blocking::{Client, RequestBuilder},
    header::{AUTHORIZATION, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{
    ChatRequest, ModelReply, ProviderError, check_status, client, read_json, transport_error,
};

pub const OPENAI_ENDPOINT: &str = "https://api.openai.com";

pub struct OpenAi {
    client: Client,
    endpoint: Url,
    authorization: HeaderValue,
}

impl OpenAi {
    pub fn new(key: &str) -> Result<Self, ProviderError> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| ProviderError::Unauthorized)?;
        authorization.set_sensitive(true);
        Ok(Self {
            client: client()?,
            endpoint: Url::parse(OPENAI_ENDPOINT).map_err(|_| ProviderError::InvalidEndpoint)?,
            authorization,
        })
    }

    pub fn list(&self, timeout: Duration) -> Result<Vec<String>, ProviderError> {
        let response: List = self.send(self.client.get(self.url("v1/models")?), timeout)?;
        Ok(response.data.into_iter().map(|model| model.id).collect())
    }

    pub fn check_model(&self, model: &str, timeout: Duration) -> Result<(), ProviderError> {
        let mut url = self.url("v1/models")?;
        url.path_segments_mut()
            .map_err(|_| ProviderError::InvalidEndpoint)?
            .push(model);
        let response: Descriptor = self.send(self.client.get(url), timeout)?;
        if response.id != model {
            return Err(ProviderError::InvalidModel);
        }
        Ok(())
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
            "instructions": request.system,
            "input": request.prompt,
            "text": {"format": {
                "type": "json_schema", "name": "iroute_report", "strict": true, "schema": schema,
            }},
            "max_output_tokens": request.max_output_tokens,
            "store": false,
        });
        if let Some(reasoning) = request.reasoning {
            body["reasoning"] = json!({"effort": reasoning});
        }
        let response: Response = self.send(
            self.client.post(self.url("v1/responses")?).json(&body),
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
            .header(AUTHORIZATION, self.authorization.clone())
            .timeout(timeout)
            .send()
            .map_err(transport_error)?;
        read_json(check_status(response)?)
    }
}

pub(super) fn strict_shape(schema: &mut Value) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    // The independent verifier applies sizes and evidence requirements on both adapters.
    for field in ["minLength", "maxLength", "minItems", "maxItems", "minimum"] {
        fields.remove(field);
    }
    if let Some(properties) = fields.get_mut("properties").and_then(Value::as_object_mut) {
        properties.values_mut().for_each(strict_shape);
    }
    if let Some(items) = fields.get_mut("items") {
        strict_shape(items);
    }
}

#[derive(Deserialize)]
struct List {
    data: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    id: String,
}

#[derive(Deserialize)]
struct Response {
    status: String,
    model: String,
    #[serde(default)]
    output: Vec<Output>,
    usage: Option<Usage>,
    incomplete_details: Option<IncompleteDetails>,
}

#[derive(Deserialize)]
struct Output {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    content: Vec<Content>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
}

#[derive(Deserialize)]
struct IncompleteDetails {
    reason: Option<String>,
}

impl Response {
    fn reply(self, max_bytes: usize) -> Result<ModelReply, ProviderError> {
        if self.status != "completed" {
            let reason = self.incomplete_details.and_then(|details| details.reason);
            return Err(if reason.as_deref() == Some("max_output_tokens") {
                ProviderError::BudgetExceeded
            } else {
                ProviderError::Incomplete
            });
        }
        let mut content = String::new();
        for item in self.output {
            if item.kind == "reasoning" {
                continue;
            }
            if item.kind != "message" {
                return Err(ProviderError::InvalidResponse);
            }
            for block in item.content {
                if block.kind != "output_text" {
                    return Err(ProviderError::Incomplete);
                }
                let text = block.text.ok_or(ProviderError::InvalidResponse)?;
                if content.len() + text.len() > max_bytes {
                    return Err(ProviderError::Incomplete);
                }
                content.push_str(&text);
            }
        }
        if content.is_empty() || self.model.is_empty() {
            return Err(ProviderError::Incomplete);
        }
        Ok(ModelReply {
            content,
            input_tokens: self.usage.as_ref().map(|usage| usage.input_tokens),
            output_tokens: self.usage.as_ref().map(|usage| usage.output_tokens),
            actual_model: Some(self.model),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_response_preserves_usage_and_model() {
        let response: Response = serde_json::from_value(json!({
            "status": "completed",
            "model": "fixture-snapshot",
            "output": [{"type": "reasoning"}, {"type": "message", "content": [{"type": "output_text", "text": "{}"}]}],
            "usage": {"input_tokens": 17, "output_tokens": 8},
        })).unwrap();
        let reply = response.reply(100).unwrap();
        assert_eq!(reply.actual_model.as_deref(), Some("fixture-snapshot"));
        assert_eq!(reply.input_tokens, Some(17));
        assert_eq!(reply.output_tokens, Some(8));
    }

    #[test]
    fn responses_request_uses_private_storage_settings_and_bounded_structured_output() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            thread,
        };

        let fixture = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", fixture.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = fixture.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/responses "));
            let mut length = 0;
            let mut authorized = false;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                    if name.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == "Bearer fixture-credential";
                    }
                }
            }
            assert!(authorized);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["store"], false);
            assert_eq!(body["max_output_tokens"], 128);
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["text"]["format"]["strict"], true);
            assert!(body.get("tools").is_none());
            let reply = json!({"status":"completed", "model":"fixture-snapshot", "output":[
                {"type":"message", "content":[{"type":"output_text", "text":"{}"}]}
            ], "usage":{"input_tokens":10,"output_tokens":3}})
            .to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        });
        let mut adapter = OpenAi::new("fixture-credential").unwrap();
        adapter.endpoint = url;
        let result = adapter.chat(ChatRequest {
            model: "fixture", system: "System", prompt: "User request",
            format: json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
            context_tokens: 256, max_output_tokens: 128, max_report_bytes: 100, reasoning: Some("low"),
        }, Duration::from_secs(3)).unwrap();
        server.join().unwrap();
        assert_eq!(result.output_tokens, Some(3));
    }
}
