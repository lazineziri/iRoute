use std::io::{BufRead, BufReader, Read};

use reqwest::blocking::Response;
use serde::Serialize;
use serde_json::{Value, json};

use super::{Error, request_id};
use crate::ModelReply;

const LIMIT: u64 = 128 * 1024;
pub(super) const TEST_MAX_TEXT: usize = 512;

#[derive(Serialize)]
pub struct Verification {
    pub model: String,
    pub completed: bool,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub request_id: Option<String>,
}

pub(super) fn test_request(model: &str) -> Value {
    json!({
        "model": model,
        "input": [{"role": "user", "content": "Reply with exactly the word OK."}],
        "store": false,
        "stream": true,
    })
}

pub(super) fn report_request(request: crate::ChatRequest<'_>) -> Value {
    let mut schema = request.format;
    crate::openai::strict_shape(&mut schema);
    json!({
        "model": request.model,
        "instructions": request.system,
        "input": [{"role": "user", "content": request.prompt}],
        "text": {"format": {
            "type": "json_schema", "name": "iroute_report", "strict": true, "schema": schema,
        }},
        "store": false,
        "stream": true,
    })
}

pub(super) struct StreamReply {
    pub reply: ModelReply,
    pub request_id: Option<String>,
}

pub(super) fn read(response: Response, max_text: usize) -> Result<StreamReply, Error> {
    let id = request_id(&response);
    if response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        let body: Value = super::super::read_json(response).map_err(|_| Error {
            request_id: id.clone(),
            ..Error::new(
                "chatgpt_unexpected_json",
                "OpenAI returned JSON instead of a ChatGPT event stream.",
            )
        })?;
        if let Some(code) = body["error"]["code"].as_str() {
            return Err(Error::remote(
                Some(200),
                Some(code),
                body["error"]["message"].as_str(),
                id,
            ));
        }
        return Err(Error {
            request_id: id,
            ..Error::new(
                "chatgpt_unexpected_json",
                "OpenAI returned JSON instead of a ChatGPT event stream.",
            )
        });
    }
    parse(response, max_text, id)
}

fn parse(stream: impl Read, max_text: usize, id: Option<String>) -> Result<StreamReply, Error> {
    let mut reader = BufReader::new(stream.take(LIMIT));
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut text = String::new();
    let invalid = || Error {
        request_id: id.clone(),
        ..Error::new(
            "chatgpt_malformed_event",
            "OpenAI returned a malformed ChatGPT stream event.",
        )
    };
    let incomplete = || Error {
        request_id: id.clone(),
        ..Error::new(
            "chatgpt_incomplete",
            "The ChatGPT response stream ended without a completed request.",
        )
    };
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|_| incomplete())?
            == 0
        {
            return Err(incomplete());
        }
        let line = line.strip_suffix(b"\n").unwrap_or(&line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(chunk) = line.strip_prefix(b"data:") {
            if !data.is_empty() {
                data.push(b'\n');
            }
            data.extend_from_slice(chunk.strip_prefix(b" ").unwrap_or(chunk));
        }
        if !line.is_empty() || data.is_empty() {
            continue;
        }
        if data == b"[DONE]" {
            return Err(incomplete());
        }
        let event: Value = serde_json::from_slice(&data).map_err(|_| invalid())?;
        data.clear();
        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                let delta = event["delta"].as_str().ok_or_else(invalid)?;
                if text.len() + delta.len() > max_text {
                    return Err(Error {
                        request_id: id,
                        ..Error::new(
                            "chatgpt_output_limit",
                            "The ChatGPT response exceeded iRoute’s local stream limit.",
                        )
                    });
                }
                text.push_str(delta);
            }
            Some("response.failed" | "error") => {
                // A failed response carries its error under `response`; an
                // error event carries the fields itself or in an `error`
                // object.
                let places = [&event["response"]["error"], &event["error"], &event];
                let code = places.iter().find_map(|place| place["code"].as_str());
                let text = places.iter().find_map(|place| place["message"].as_str());
                return Err(Error::remote(Some(200), code, text, id));
            }
            Some("response.incomplete") => return Err(incomplete()),
            Some("response.completed") => {
                let response = &event["response"];
                if response["status"] != "completed" || text.trim().is_empty() {
                    return Err(incomplete());
                }
                return Ok(StreamReply {
                    reply: ModelReply {
                        content: text,
                        input_tokens: response["usage"]["input_tokens"].as_u64(),
                        output_tokens: response["usage"]["output_tokens"].as_u64(),
                        actual_model: response["model"].as_str().map(str::to_owned),
                    },
                    request_id: id,
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_completed_event_and_surfaces_plan_limits() {
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\r\n\r\n";
        let completed = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":2}}}\n\n";
        let reply = parse(
            format!("{delta}{completed}").as_bytes(),
            TEST_MAX_TEXT,
            None,
        )
        .unwrap();
        assert_eq!(reply.reply.output_tokens, Some(2));
        assert_eq!(reply.reply.content, "OK");
        assert_eq!(
            parse(delta.as_bytes(), TEST_MAX_TEXT, None)
                .err()
                .unwrap()
                .code,
            "chatgpt_incomplete"
        );
        let limit = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}}\n\n";
        assert_eq!(
            parse(limit.as_bytes(), TEST_MAX_TEXT, None)
                .err()
                .unwrap()
                .code,
            "chatgpt_usage_limit"
        );
        let body = test_request("fixture");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(
            parse(delta.as_bytes(), 1, None).err().unwrap().code,
            "chatgpt_output_limit"
        );
    }

    #[test]
    fn a_failure_without_a_known_code_keeps_what_openai_reported() {
        let failure = |event: &str| {
            parse(format!("data: {event}\n\n").as_bytes(), TEST_MAX_TEXT, None)
                .err()
                .unwrap()
        };
        // A failed response with a code iRoute has no name for.
        let unnamed = failure(
            r#"{"type":"response.failed","response":{"error":{"code":"new_plan_rule","message":"Plan usage needs the \u001b[31mnew\u202e consent."}}}"#,
        );
        assert_eq!(unnamed.code, "chatgpt_request_failed");
        assert_eq!(
            unnamed.detail.as_deref(),
            Some("new_plan_rule: Plan usage needs the [31mnew consent.")
        );
        assert_eq!(
            unnamed.explained(),
            "The ChatGPT request did not complete. OpenAI reported: new_plan_rule: Plan usage needs the [31mnew consent."
        );

        // An error event that carries its fields in an `error` object.
        let nested = failure(
            r#"{"type":"error","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Limit reached"}}"#,
        );
        assert_eq!(nested.code, "chatgpt_usage_limit");
        assert_eq!(nested.detail, None);
        assert_eq!(nested.explained(), nested.message);

        // No code at all: the message is what there is to show.
        let bare = failure(r#"{"type":"error","message":"Something went wrong"}"#);
        assert_eq!(bare.code, "chatgpt_request_failed");
        assert_eq!(bare.detail.as_deref(), Some("Something went wrong"));

        // Nothing reported: nothing is added, and a long message is cut.
        assert_eq!(failure(r#"{"type":"response.failed"}"#).detail, None);
        let long = failure(&format!(
            r#"{{"type":"error","code":"x","message":"{}"}}"#,
            "a".repeat(500)
        ));
        assert_eq!(long.detail.unwrap().len(), "x: ".len() + 200);
    }

    #[test]
    fn report_uses_the_subscription_request_shape() {
        let body = report_request(crate::ChatRequest {
            model: "fixture",
            system: "Return verified JSON.",
            prompt: "Example input",
            format: json!({"type": "object", "properties": {}, "required": [], "additionalProperties": false}),
            context_tokens: 1024,
            max_output_tokens: 128,
            max_report_bytes: 4096,
            reasoning: None,
        });
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["content"], "Example input");
        assert_eq!(body["text"]["format"]["strict"], true);
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("tools").is_none());
    }
}
