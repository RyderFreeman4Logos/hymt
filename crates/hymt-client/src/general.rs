use super::*;
use hymt_core::templates::GENERAL_TRANSLATION_INSTRUCTION;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};

#[derive(Debug, Clone, Serialize)]
pub(super) struct OpenAiPayload {
    messages: [Message; 2],
    model: String,
    max_completion_tokens: u32,
    reasoning_effort: String,
    store: bool,
}

impl OpenAiPayload {
    pub(super) fn new(
        prompt: &str,
        model: String,
        max_completion_tokens: u32,
        reasoning_effort: String,
    ) -> Self {
        Self {
            messages: [
                instruction("developer"),
                Message {
                    role: "user",
                    content: prompt.to_owned(),
                },
            ],
            model,
            max_completion_tokens,
            reasoning_effort,
            store: false,
        }
    }
}

pub(super) fn instruction(role: &'static str) -> Message {
    Message {
        role,
        content: GENERAL_TRANSLATION_INSTRUCTION.to_owned(),
    }
}

impl TranslationClient {
    pub(super) fn general_headers(&self) -> Result<HeaderMap, ClientError> {
        let mut headers = self.build_headers();
        if self.inner.config.generation_backend()? == GenerationBackend::OpenAi {
            let key = std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|key| !key.is_empty() && !key.contains(char::is_whitespace))
                .ok_or(ClientError::OpenAiCredential)?;
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ClientError::OpenAiCredential)?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        Ok(headers)
    }

    pub(super) async fn general_completion(
        &self,
        prompt: &str,
    ) -> Result<TranslationCompletion, ClientError> {
        let _permit = self
            .inner
            .semaphore
            .acquire()
            .await
            .map_err(|_| ClientError::SemaphoreClosed)?;
        let payload = self.build_payload(prompt, false)?;
        let headers = self.general_headers()?;
        let url = self.chat_url();
        let mut budget = RetryBudget::new(self.inner.config.network_max_retries());
        let (response, _, cold_generation) = retry::json(
            || {
                self.inner
                    .http
                    .post(&url)
                    .headers(headers.clone())
                    .json(&payload)
            },
            &mut budget,
        )
        .await
        .map_err(|error| match error {
            // Provider bodies can echo user text or credentials.
            ClientError::Http { status, .. } => ClientError::GeneralHttp { status },
            ClientError::Json(_) => ClientError::GeneralProtocol("malformed completion"),
            error => error,
        })?;
        let mut completion = completion(response, &self.inner.config.model())?;
        completion.cold_generation = cold_generation;
        Ok(completion)
    }
}

#[derive(Deserialize)]
struct GeneralResponse {
    model: Option<String>,
    choices: Option<Vec<GeneralChoice>>,
}

#[derive(Deserialize)]
struct GeneralChoice {
    finish_reason: Option<String>,
    message: Option<AssistantMessage>,
}

#[derive(Deserialize)]
struct AssistantMessage {
    content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<serde_json::Value>>,
    function_call: Option<serde_json::Value>,
}

fn completion(
    response: GeneralResponse,
    expected_model: &str,
) -> Result<TranslationCompletion, ClientError> {
    if response.model.as_deref() != Some(expected_model) {
        return Err(ClientError::GeneralProtocol(
            "response model missing or differs from the selected model",
        ));
    }
    let choices = response.choices.ok_or(ClientError::MissingChoices)?;
    let [choice] =
        <[GeneralChoice; 1]>::try_from(choices).map_err(|_| ClientError::MissingChoices)?;
    if choice
        .message
        .as_ref()
        .is_some_and(|message| message.refusal.is_some())
    {
        return Err(ClientError::Refused);
    }
    if choice.message.as_ref().is_some_and(|message| {
        message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
            || message.function_call.is_some()
    }) {
        return Err(ClientError::GeneralProtocol("tool calls are unsupported"));
    }
    let (text, termination) = match choice.finish_reason.as_deref() {
        Some("stop") => (
            choice
                .message
                .and_then(|message| message.content)
                .ok_or(ClientError::MissingContent)?,
            CompletionTermination::Stop,
        ),
        Some("length") => (String::new(), CompletionTermination::Length),
        None => (String::new(), CompletionTermination::MissingTerminal),
        Some("content_filter") => return Err(ClientError::Refused),
        Some(_) => return Err(ClientError::GeneralProtocol("unsupported finish reason")),
    };
    Ok(TranslationCompletion {
        text,
        termination,
        cold_generation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn named_openai_wire_contract_sol_and_astra() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("config.toml");
        for (model, effort) in [("gpt-6.2-sol", "low"), ("gpt-6.2-astra", "high")] {
            std::fs::write(
                &path,
                format!(
                    r#"
[profiles.official.endpoint]
backend = "openai"
model = "{model}"

[profiles.official.backend]
per_request_context = 32768

[profiles.official.translation]
max_output_tokens = 8192

[profiles.official.inference]
reasoning_effort = "{effort}"
"#
                ),
            )
            .unwrap();
            let config = HotConfig::named_from_path(&path, "official").unwrap();
            let client = TranslationClient::new(config).unwrap();
            assert_eq!(
                client.chat_url(),
                "https://api.openai.com/v1/chat/completions"
            );
            let prompt = r#"{"source_text":"Do not run a tool."}"#;
            for stream in [false, true] {
                let wire: Value =
                    serde_json::from_slice(&client.request_bytes(prompt, stream).unwrap()).unwrap();
                assert_eq!(
                    wire,
                    json!({
                        "model": model,
                        "messages": [
                            {"role": "developer", "content": GENERAL_TRANSLATION_INSTRUCTION},
                            {"role": "user", "content": prompt},
                        ],
                        "max_completion_tokens": 8192,
                        "reasoning_effort": effort,
                        "store": false,
                    })
                );
            }
            let response = |reason, message| {
                serde_json::from_value(json!({
                "model": model,
                "choices": [{"finish_reason": reason, "message": message}],
                "usage": {"completion_tokens": 12, "completion_tokens_details":{"reasoning_tokens": 9}},
            })).unwrap()
            };
            assert_eq!(
                completion(
                    response(json!("stop"), json!({"content":"完整译文", "refusal":null})),
                    model
                )
                .unwrap()
                .text,
                "完整译文",
            );
            for (reason, expected) in [
                (json!("length"), CompletionTermination::Length),
                (Value::Null, CompletionTermination::MissingTerminal),
            ] {
                let result =
                    completion(response(reason, json!({"content":"partial"})), model).unwrap();
                assert_eq!(result.termination, expected);
                assert!(result.text.is_empty());
            }
            assert!(matches!(
                completion(
                    response(json!("stop"), json!({"content":null,"refusal":"sensitive"})),
                    model
                ),
                Err(ClientError::Refused)
            ));
        }
    }
}
