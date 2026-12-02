//! The núcleo↔**OpenAI-compatible chat** boundary.
//!
//! `OpenAiCompatibleChat` is a second `crate::models::local_agent::LocalChat` implementation, beside
//! `runner::OllamaChat`, so the same tool loop can be pointed at any endpoint speaking OpenAI's
//! `/chat/completions`. The dialect is what this module knows; the vendor is not (OpenRouter over
//! TLS with a key, or a keyless local server). Its job is to make that dialect answer in the shape
//! the Ollama path already produces, so nothing upstream of `LocalChat` learns a second dialect.
//!
//! Nothing else in the crate should build a `/chat/completions` request directly: a second copy of
//! the base URL, the auth header or the response parsing is what drifts first. What is true of
//! OpenRouter alone keeps its name: `OPENROUTER_BASE_URL` and `OPENROUTER_EXCHANGE_TIMEOUT` are not
//! facts about `/chat/completions`.

use async_trait::async_trait;
use serde_json::Value;

/// OpenRouter's API base. `/chat/completions` is appended by the call, as with
/// `runner::OllamaChat`'s `base_url`, so a test can substitute a stub server.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// An OpenAI-compatible `/chat/completions` client, as the one exchange `local_agent`'s loop needs
/// — `runner::OllamaChat`'s sibling and not a variant of it (different dialect). `base_url` is a
/// field so pointing it elsewhere costs a different string and nothing else.
///
/// `key` is an `Option` because the dialect is not the credential. A hosted endpoint must be told
/// who is asking; a loopback server (`llama.cpp`, vLLM, LM Studio) asks for nobody, and sending it
/// a key puts a secret on a wire that never wanted one (`secrets.rs`: an `Authorization` header is
/// a secret leaving the process whether or not the receiver reads it). `None` says that absence
/// outright, rather than a caller passing an empty string.
pub struct OpenAiCompatibleChat {
    client: reqwest::Client,
    base_url: String,
    model: String,
    key: Option<String>,
    /// The vendor's name in a refusal ("OpenRouter", "Gemini API"); the wire does not depend on it.
    provider: &'static str,
}

/// The Gemini API's OpenAI-compatible base (Google's documented endpoint). The trailing
/// slash is trimmed by the constructors, like every base here.
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai/";

/// Ceiling on one exchange with the hosted model.
///
/// Per round rather than per turn (a turn is up to `MAX_TOOL_ROUNDS` of these; the caller bounds
/// the turn, as with `runner::OLLAMA_EXCHANGE_TIMEOUT`). Generous because OpenRouter's routing can
/// retry across several upstream providers before answering.
pub const OPENROUTER_EXCHANGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

impl OpenAiCompatibleChat {
    /// Builds the client, or refuses.
    ///
    /// `key` arrives as `Option<String>` because the caller has already done the one read of the OS
    /// Credential Manager (`secrets::load_secret`; never a config file). This function never calls
    /// it itself, as with `github::spawn_gh`, so the refusal below is testable without a Credential
    /// Manager.
    ///
    /// Refusing HERE instead of letting the first request come back 401 is the point: a 401 arrives
    /// after the request left the machine and reads like a network fault (the confusion
    /// `runner::ollama_chat`'s `classify` prevents), while a missing key is knowable up front.
    ///
    /// The refusal STAYS even though the struct's `key` is an `Option`: this is the HOSTED
    /// constructor (a sibling of `assistants::Refusal::HostedModelNamedButNoKey`). A keyless server
    /// is reached by handing `with_client` a `None` deliberately, never by `new` deciding that no
    /// key was fine.
    pub fn new(base_url: String, model: String, key: Option<String>) -> std::io::Result<Self> {
        let key = key.ok_or_else(|| {
            std::io::Error::other(
                "no OpenRouter key is stored; add one before starting a hosted chat",
            )
        })?;
        Ok(Self {
            // A client timeout, not a default client (see `assistants::ConfiguredAssistants::new`'s
            // `local_client`): `reqwest::Client::new()` waits for ever, which here means the chat
            // slot is never released. `expect` rather than a fallback, because `Client::default()`
            // would panic on the same TLS/proxy misconfiguration with a less useful message.
            client: reqwest::Client::builder()
                .timeout(OPENROUTER_EXCHANGE_TIMEOUT)
                .build()
                .expect("HTTP client for the hosted model (check TLS and proxy environment)"),
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            key: Some(key),
            provider: "OpenRouter",
        })
    }

    /// Builds from a client the caller already owns, so every `OpenAiCompatibleChat` that
    /// `assistants::ConfiguredAssistants` hands out shares the ONE `reqwest::Client`. `key` is taken
    /// at its word both ways: `Some` is the hosted route (the refusal `new` performs lives in
    /// `assistants::Refusal::HostedModelNamedButNoKey`, read before this runs); `None` is a local
    /// server that asks for no key, which `new` cannot express because it refuses it.
    pub fn with_client(
        client: reqwest::Client,
        base_url: String,
        model: String,
        key: Option<String>,
    ) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            key,
            provider: "OpenRouter",
        }
    }

    /// The Gemini API client: the same wire, Google's key and Google's errors. `model` may be a
    /// stored pick (`gemini-api/x`), Google's own id shape (`models/x`) or the bare id; the wire
    /// carries the bare id. The key is mandatory and always sent as `Bearer`.
    pub fn gemini_with_client(
        client: reqwest::Client,
        base_url: String,
        model: String,
        key: String,
    ) -> Self {
        let bare = model.strip_prefix("gemini-api/").unwrap_or(&model);
        let bare = bare.strip_prefix("models/").unwrap_or(bare).to_string();
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            model: bare,
            key: Some(key),
            provider: "Gemini API",
        }
    }

    /// The model ids this endpoint lists (`GET {base}/models`, `data[].id`), without the `models/`
    /// prefix Google puts on them. Sent with the same bearer key as a chat.
    pub async fn list_models(&self) -> std::io::Result<Vec<String>> {
        let mut request = self.client.get(format!("{}/models", self.base_url));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .map_err(std::io::Error::other)?
            .json::<Value>()
            .await
            .map_err(std::io::Error::other)?;
        let response = response
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&response);
        let Some(data) = response.get("data").and_then(Value::as_array) else {
            let reason = response
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("returned no model list");
            return Err(std::io::Error::other(format!(
                "{}: {reason}",
                self.provider
            )));
        };
        Ok(data
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .map(|id| id.strip_prefix("models/").unwrap_or(id).to_string())
            .collect())
    }
}

/// PURE: turns an OpenRouter `/chat/completions` response body into the assistant message
/// `local_agent`'s loop consumes: the shape the Ollama path already produces (`runner.rs`'s
/// `ollama_message`), an object that may carry `content` and/or `tool_calls`, so
/// `local_agent::tool_calls` reads either provider's answer (arguments arriving as a JSON STRING
/// are what an OpenAI-shaped `tool_calls` entry sends).
///
/// OpenRouter can answer 200 with an `error` object and no usable `choices` (model unavailable on
/// this key, a content filter, every upstream declining). Reading only the HTTP status would take
/// that for success; this reads the BODY, so the `Err` carries OpenRouter's own stated reason.
#[cfg(test)]
fn assistant_message(response: &Value) -> std::io::Result<Value> {
    assistant_message_of(response, "OpenRouter")
}

/// `assistant_message` with the provider named in the error: the dialect is shared, the vendor's
/// name in a refusal is not.
fn assistant_message_of(response: &Value, provider: &str) -> std::io::Result<Value> {
    // Google can answer an error as a one-element array holding the same `{"error": ...}` object.
    let response = response
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(response);
    if let Some(message) = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
    {
        return Ok(message.clone());
    }

    // No usable choice: read OpenRouter's own `error.message` rather than a generic one; "Insufficient
    // credits" or "rate-limited" tells the person what to do next, "the model did not answer" does not.
    let reason = response
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{provider} returned no usable choices"));

    Err(std::io::Error::other(format!("{provider}: {reason}")))
}

#[async_trait]
impl crate::models::local_agent::LocalChat for OpenAiCompatibleChat {
    async fn exchange(
        &self,
        messages: Vec<Value>,
        tools: Option<Vec<Value>>,
    ) -> std::io::Result<Value> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });
        // `tools` is omitted rather than sent as `null` when there are none: a null `tools` key can
        // still draw a tool call nobody in this turn can execute (as `runner::ollama_message`).
        if let Some(tools) = tools {
            body.as_object_mut()
                .expect("body is constructed as an object literal above")
                .insert("tools".to_string(), Value::from(tools));
        }

        // Same split as `runner::ollama_message`'s `classify`: a timeout concerns this request only,
        // any other failure means the endpoint is unreachable. The client's timeout covers the body
        // read as well, so this is applied to both awaits below.
        fn classify(error: reqwest::Error) -> std::io::Error {
            if error.is_timeout() {
                std::io::Error::new(std::io::ErrorKind::TimedOut, error)
            } else {
                std::io::Error::other(error)
            }
        }

        // The BODY, not the status, decides success: `assistant_message` already turns OpenRouter's
        // failure shape (`{"error": {"message", "code"}}`) into an actionable reason whether it
        // arrives on a 200 or on a 402/429; a status-first branch would duplicate that reading.
        let mut request = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .json(&body);
        // The header is attached only when there is a key, never with an empty string standing in
        // for none. A loopback server that needs no key must not be sent one: an `Authorization`
        // header is a secret leaving the process whether or not the receiver reads it
        // (`secrets.rs`). `Some` still bears `Bearer <key>`.
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }

        let send = async {
            request
                .send()
                .await
                .map_err(classify)?
                .json::<Value>()
                .await
                .map_err(classify)
        };
        // Only a keyless endpoint is a local server; the hosted routes always carry a key and have
        // no GPU to share, so they bypass the gate.
        let response = if self.key.is_none() {
            crate::models::local_gate::run(send).await?
        } else {
            send.await?
        };

        assistant_message_of(&response, self.provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::local_agent::LocalChat;

    // `choices[0].message` is where the reader must look, and this response carries BOTH `content`
    // and `tool_calls` on it (`local_agent::tool_calls` and `content_of` each read a half), so a
    // reader copying only one field would still break the loop.
    #[test]
    fn the_response_reader_maps_choices_zero_message_to_the_message_the_loop_consumes() {
        let response = serde_json::json!({
            "id": "gen-abc123",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "The gate is green.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "run_gate",
                            "arguments": "{}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let message =
            assistant_message(&response).expect("a response with a usable choice must parse");

        assert_eq!(
            message,
            serde_json::json!({
                "role": "assistant",
                "content": "The gate is green.",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "run_gate",
                        "arguments": "{}"
                    }
                }]
            }),
            "the reader must hand back choices[0].message untouched, not a repackaged copy of it"
        );
    }

    // OpenRouter answers a routing failure with HTTP 200 and an `error` object rather than a
    // non-2xx status — a model unavailable on this key, most often — so a caller reading only the
    // status code would call this success. The test insists on the provider's OWN words, not just
    // `is_err()`: otherwise a configuration mistake is indistinguishable from a network one.
    #[test]
    fn a_response_with_no_usable_choices_carries_the_providers_own_reason_in_the_error() {
        let response = serde_json::json!({
            "error": {
                "message": "anthropic/claude-opus-5 is not available on this key",
                "code": 404
            }
        });

        let error = assistant_message(&response)
            .expect_err("a response with no choices must not parse into a message");

        assert!(
            error
                .to_string()
                .contains("anthropic/claude-opus-5 is not available on this key"),
            "the error dropped OpenRouter's own reason and said only: {error}"
        );
    }

    // The Credential Manager has no fake (as `github::spawn_gh`), so "no key" is exercised by
    // passing `None` in. This pins the REFUSAL itself: an empty-key client would not fail until its
    // first request came back 401.
    #[test]
    fn construction_without_a_key_is_refused_rather_than_producing_a_client_that_will_401_later() {
        let result = OpenAiCompatibleChat::new(
            OPENROUTER_BASE_URL.to_string(),
            "anthropic/claude-sonnet-4.5".to_string(),
            None,
        );

        assert!(
            result.is_err(),
            "new() built a client with no key instead of refusing outright"
        );
    }

    /// A loopback `/chat/completions` that KEEPS the HEADERS it was sent, answering the one shape
    /// `assistant_message` above reads. Copied from `assistants::tests::stub_completions_recording`
    /// (private, and it records BODIES; this one needs headers). `127.0.0.1:0` so the OS picks the
    /// port: no test may reach a real endpoint, and a fixed port collides under a parallel gate.
    async fn stub_completions_recording_headers() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<axum::http::HeaderMap>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(_body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        recorded
                            .lock()
                            .expect("the stub's recorder is never held across an await")
                            .push(headers);
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "ok" } }]
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), seen)
    }

    /// A server that asks for no key must not be sent one.
    ///
    /// An `Authorization` header sent to a loopback `/chat/completions` that never asked is a leak
    /// whether or not the receiver reads it (`secrets.rs`). Only a stub that records the request
    /// headers can witness this; a response does not carry them back.
    #[tokio::test]
    async fn a_keyless_local_server_is_asked_with_no_authorization_header() {
        let (base_url, seen) = stub_completions_recording_headers().await;

        let chat = OpenAiCompatibleChat::with_client(
            reqwest::Client::new(),
            base_url,
            "qwen3:8b".to_string(),
            None,
        );
        chat.exchange(
            vec![serde_json::json!({ "role": "user", "content": "hello" })],
            None,
        )
        .await
        .expect("the stub answers one usable choice");

        let seen = seen
            .lock()
            .expect("the stub's recorder is never held across an await");
        assert_eq!(
            seen.len(),
            1,
            "the keyless route made {} requests, not one",
            seen.len()
        );
        assert!(
            seen[0].get(axum::http::header::AUTHORIZATION).is_none(),
            "a key-less client still sent an Authorization header: {:?}",
            seen[0].get(axum::http::header::AUTHORIZATION)
        );
    }

    /// The other half of the same change: making the key OPTIONAL must not quietly unauthenticate
    /// the hosted route.
    ///
    /// A `None`-tolerant `bearer_auth` on the wrong side of its condition drops the header for every
    /// caller, and OpenRouter's 401 reaches the person as "the model did not answer". An
    /// `is_err()` assertion would not catch it (a stub answers anything); only the header that
    /// actually arrived can.
    #[tokio::test]
    async fn the_hosted_route_still_carries_its_bearer_key() {
        let (base_url, seen) = stub_completions_recording_headers().await;

        let chat = OpenAiCompatibleChat::with_client(
            reqwest::Client::new(),
            base_url,
            "anthropic/claude-sonnet-4.5".to_string(),
            Some("sk-or-v1-test".to_string()),
        );
        chat.exchange(
            vec![serde_json::json!({ "role": "user", "content": "hello" })],
            None,
        )
        .await
        .expect("the stub answers one usable choice");

        let seen = seen
            .lock()
            .expect("the stub's recorder is never held across an await");
        assert_eq!(
            seen.len(),
            1,
            "the hosted route made {} requests, not one",
            seen.len()
        );
        assert_eq!(
            seen[0]
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer sk-or-v1-test"),
            "the hosted route lost its bearer key when the key became optional"
        );
    }

    /// A loopback stand-in for Google's OpenAI-compatible endpoint that records every request it is
    /// sent (method, path, Authorization header, body) and answers `chat/completions` with one
    /// usable choice and `models` with Google's `models/`-prefixed id shape. No real Google call.
    async fn stub_gemini() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, Option<String>, String)>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                let recorded = recorded.clone();
                async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    recorded.lock().unwrap().push((
                        method.to_string(),
                        uri.path().to_owned(),
                        auth,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    if uri.path().ends_with("/models") {
                        axum::Json(serde_json::json!({
                            "data": [{ "id": "models/gemini-2.5-flash" }, { "id": "models/gemini-2.5-pro" }]
                        }))
                    } else {
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "ok" } }]
                        }))
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // A trailing slash and a path prefix, as in `GEMINI_BASE_URL`.
        (format!("http://{address}/v1beta/openai/"), seen)
    }

    /// `gemini_with_client(client, base_url, model, key)` normalises the model id and always sends
    /// Bearer; `list_models` is `GET {base}/models` with Bearer, ids with the `models/` prefix
    /// stripped.
    #[tokio::test]
    async fn gemini_chat_sends_bearer_to_chat_completions_and_models() {
        assert_eq!(
            GEMINI_BASE_URL,
            "https://generativelanguage.googleapis.com/v1beta/openai/"
        );
        let (base_url, seen) = stub_gemini().await;
        let chat = OpenAiCompatibleChat::gemini_with_client(
            reqwest::Client::new(),
            base_url,
            "gemini-api/gemini-2.5-flash".to_string(),
            "AIza-test-key".to_string(),
        );

        chat.exchange(
            vec![serde_json::json!({ "role": "user", "content": "hello" })],
            None,
        )
        .await
        .expect("the stub answers one usable choice");
        let ids = chat.list_models().await.expect("the stub lists models");
        assert_eq!(ids, ["gemini-2.5-flash", "gemini-2.5-pro"]);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one chat request and one models request");
        let (method, path, auth, _) = &seen[0];
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("POST", "/v1beta/openai/chat/completions")
        );
        assert_eq!(auth.as_deref(), Some("Bearer AIza-test-key"));
        let (method, path, auth, _) = &seen[1];
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("GET", "/v1beta/openai/models")
        );
        assert_eq!(auth.as_deref(), Some("Bearer AIza-test-key"));
    }

    /// Whichever way the pick is written, the wire
    /// carries the bare model id. A stored pin keeps its `gemini-api/` prefix; only the wire loses it.
    #[tokio::test]
    async fn gemini_model_id_models_prefix_is_stripped() {
        for given in ["gemini-api/x", "gemini-api/models/x", "models/x", "x"] {
            let (base_url, seen) = stub_gemini().await;
            let chat = OpenAiCompatibleChat::gemini_with_client(
                reqwest::Client::new(),
                base_url,
                given.to_string(),
                "AIza-test-key".to_string(),
            );
            chat.exchange(
                vec![serde_json::json!({ "role": "user", "content": "hello" })],
                None,
            )
            .await
            .expect("the stub answers one usable choice");

            let seen = seen.lock().unwrap();
            let body: serde_json::Value = serde_json::from_str(&seen[0].3).unwrap();
            assert_eq!(
                body["model"], "x",
                "{given:?} must go on the wire as the bare id"
            );
        }
    }

    /// The measured number always beats the stated one.
    ///
    /// An OpenAI-compatible server may or may not publish `context_length` on `/models`, so a
    /// declared window is a FALLBACK, never an override: a declared 8192 replacing a probed 32768
    /// would silently truncate prompts for a server that told the truth.
    #[test]
    fn a_probed_context_length_is_discovered_and_never_replaced_by_a_declared_one() {
        let catalogue = serde_json::json!({
            "data": [{
                "id": "qwen/qwen3-8b",
                "context_length": 32768,
                "supported_parameters": ["tools"]
            }]
        })
        .to_string();

        let window = crate::capabilities::resolve_context_window(
            &catalogue,
            "qwen/qwen3-8b",
            Some(8192),
            crate::models::local_ctx::local_num_ctx(),
        );

        assert_eq!(
            window,
            Ok(crate::capabilities::ContextWindow::Discovered(32768)),
            "a declared window overrode the one the server itself published"
        );
    }

    /// The fallback, and the fact that it says it is one.
    ///
    /// A catalogue entry without `context_length` is `MissingContextLength` and refused by
    /// discovery alone; when the operator stated the window, that number is the answer, carried as
    /// `Declared` and not `Discovered` so configuration is never reported as a fact about the server.
    #[test]
    fn a_catalogue_with_no_context_length_falls_back_to_the_declared_window_and_says_so() {
        let catalogue = serde_json::json!({
            "data": [{
                "id": "qwen/qwen3-8b",
                "supported_parameters": ["tools"]
            }]
        })
        .to_string();

        let window = crate::capabilities::resolve_context_window(
            &catalogue,
            "qwen/qwen3-8b",
            Some(65536),
            crate::models::local_ctx::local_num_ctx(),
        );

        assert_eq!(
            window,
            Ok(crate::capabilities::ContextWindow::Declared(65536)),
            "a window nobody probed came back as if the server had published it"
        );
    }

    /// Neither probed nor declared is refused, never guessed.
    ///
    /// `local_ctx::local_num_ctx`'s guard on a wire with no `num_ctx` field. A turn ACCUMULATES
    /// (system message, question, every tool schema and result again each round), so an assumed
    /// window silently shortens a long conversation. Any default would make this always succeed and
    /// move the failure to a truncated answer nothing attributes to the window.
    #[test]
    fn a_window_neither_probed_nor_declared_is_refused_with_the_missing_context_length() {
        let catalogue = serde_json::json!({
            "data": [{
                "id": "qwen/qwen3-8b",
                "supported_parameters": ["tools"]
            }]
        })
        .to_string();

        let window = crate::capabilities::resolve_context_window(
            &catalogue,
            "qwen/qwen3-8b",
            None,
            crate::models::local_ctx::local_num_ctx(),
        );

        assert_eq!(
            window,
            Err(crate::execution::runner::ModelError::MissingContextLength),
            "a window neither probed nor declared was answered with a guess"
        );
    }
}
