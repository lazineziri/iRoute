use std::time::{Duration, Instant};

use iroute_providers::{Capabilities, CatalogEntry, ChatRequest, ModelReply, Ollama};
use serde_json::{Value, json};

use crate::{execution::RunError, sandbox::Docker};

pub struct IsolatedOllama {
    image: String,
}

impl IsolatedOllama {
    pub fn new(image: String) -> Self {
        Self { image }
    }

    pub fn list(&self, timeout: Duration) -> Result<Vec<String>, RunError> {
        Ok(Ollama::decode_catalog(&self.call(
            "/api/tags",
            &Value::Null,
            timeout,
        )?)?)
    }

    pub fn catalog(&self, timeout: Duration) -> Result<Vec<CatalogEntry>, RunError> {
        Ok(Ollama::decode_catalog_entries(&self.call(
            "/api/tags",
            &Value::Null,
            timeout,
        )?)?)
    }

    pub fn model(&self, model: &str, timeout: Duration) -> Result<Capabilities, RunError> {
        Ollama::require_local_model(model)?;
        Ok(Ollama::decode_model(&self.call(
            "/api/show",
            &json!({"model": model}),
            timeout,
        )?)?)
    }

    pub fn chat(
        &self,
        request: ChatRequest<'_>,
        timeout: Duration,
    ) -> Result<ModelReply, RunError> {
        Ollama::require_local_model(request.model)?;
        let remaining = Instant::now();
        // Check the same immutable runtime independently of route selection.
        self.model(request.model, timeout)?;
        let timeout = timeout.saturating_sub(remaining.elapsed());
        let body = Ollama::chat_body(&request, false);
        Ok(Ollama::decode_chat(
            &self.call("/api/chat", &body, timeout)?,
            &request,
        )?)
    }

    fn call(&self, path: &str, input: &Value, timeout: Duration) -> Result<Vec<u8>, RunError> {
        let started = Instant::now();
        let docker = Docker::open()?;
        docker.inspect_image(&self.image)?;
        let payload = serde_json::to_vec(input)
            .map_err(|_| RunError::io("Could not encode the isolated model request."))?;
        docker.isolated_model(
            &self.image,
            path,
            payload,
            timeout.saturating_sub(started.elapsed()),
        )
    }
}
