use std::sync::Mutex;

use futures_util::StreamExt;
use gpterminal_core::http::client_without_proxy;
use gpterminal_core::redact::MASK;
use gpterminal_core::settings::{EndpointKind, Overrides};
use gpterminal_core::usage::{BudgetExceeded, NoUsage, TokenUsage};
use gpterminal_core::{MapEnv, Paths};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::types::Message;

fn settings_from(yaml: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(
        &Paths::at(dir.path()),
        &MapEnv::new(),
        &Overrides::default(),
    )
    .unwrap()
}

fn connected(yaml: &str) -> Result<Client, AiError> {
    connect(
        &settings_from(yaml),
        client_without_proxy().unwrap(),
        Redactor::new(),
        Arc::new(NoUsage),
    )
}

#[tokio::test]
async fn each_provider_name_reaches_its_own_api_with_its_own_credential() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let at = server.uri();
    let cases = [
        (
            format!("provider: openai\napi_key: sk-openai\napi_base_url: {at}/v1\n"),
            ProviderKind::OpenAi,
            "/v1/models",
            ("authorization", "Bearer sk-openai"),
        ),
        (
            format!("provider: anthropic\nanthropic_api_key: sk-ant\nanthropic_base_url: {at}\n"),
            ProviderKind::Anthropic,
            "/v1/models",
            ("x-api-key", "sk-ant"),
        ),
        (
            format!("provider: gemini\ngemini_api_key: AIza-gemini\ngemini_base_url: {at}\n"),
            ProviderKind::Gemini,
            "/v1beta/models",
            ("x-goog-api-key", "AIza-gemini"),
        ),
    ];

    for (yaml, kind, models_path, (header, credential)) in cases {
        let client = connected(&yaml).unwrap();
        assert_eq!(client.kind(), kind);
        assert!(!client.runs_own_tools());

        let error = client
            .list_models(&CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.status(), Some(401), "{kind}");
        let requests = server.received_requests().await.unwrap();
        let asked = requests.last().unwrap();
        assert_eq!(asked.url.path(), models_path, "{kind}");
        assert_eq!(asked.headers.get(header).unwrap(), credential, "{kind}");
    }
}

#[test]
fn openclaw_is_the_provider_that_runs_its_own_tools() {
    let client = connected(
        "provider: openclaw\nopenclaw_url: ws://127.0.0.1:18789\nopenclaw_token: gateway-token\n",
    )
    .unwrap();
    assert_eq!(client.kind(), ProviderKind::OpenClaw);
    assert!(client.runs_own_tools());
}

#[test]
fn a_provider_without_its_credential_says_what_to_set() {
    let cases = [
        (
            "provider: openai\n",
            "no API key configured for openai",
            "run `gpterminal setup` or set OPENAI_API_KEY",
        ),
        (
            "provider: anthropic\n",
            "no API key configured for anthropic",
            "run `gpterminal setup` or set ANTHROPIC_API_KEY",
        ),
        (
            "provider: gemini\n",
            "no API key configured for gemini",
            "run `gpterminal setup` or set GEMINI_API_KEY",
        ),
        (
            "provider: openclaw\nopenclaw_url: ws://127.0.0.1:18789\n",
            "no gateway token or password configured for openclaw",
            "run `gpterminal setup` or set OPENCLAW_TOKEN",
        ),
        (
            "provider: openclaw\nopenclaw_token: gateway-token\n",
            "no gateway URL configured for openclaw",
            "set it with `gpterminal config set openclaw_url <url>` or the OPENCLAW_URL variable",
        ),
    ];
    for (yaml, message, hint) in cases {
        let error = connected(yaml).unwrap_err();
        assert_eq!(error.to_string(), message);
        assert_eq!(error.kind(), "config", "{yaml}");
        assert_eq!(error.hint().as_deref(), Some(hint), "{yaml}");
    }
}

#[test]
fn a_key_of_another_provider_does_not_stand_in() {
    let error = connected("provider: anthropic\napi_key: sk-openai\ngemini_api_key: AIza-gemini\n")
        .unwrap_err();
    assert_eq!(error.to_string(), "no API key configured for anthropic");
}

#[derive(Default)]
struct Ledger(Mutex<Vec<(String, TokenUsage)>>);

impl UsageSink for Ledger {
    fn check_budget(&self) -> Result<(), BudgetExceeded> {
        Ok(())
    }

    fn record(&self, model: &str, usage: TokenUsage, _endpoint: EndpointKind) {
        self.0.lock().unwrap().push((model.to_owned(), usage));
    }
}

#[tokio::test]
async fn requests_are_masked_by_the_given_redactor_and_counted_by_the_given_sink() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                r#"data: {"choices":[{"index":0,"delta":{"content":"Done."},"finish_reason":"stop"}]}"#,
                "\n\n",
                r#"data: {"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2,"total_tokens":11}}"#,
                "\n\n",
                "data: [DONE]\n\n",
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let settings = settings_from(&format!(
        "api_base_url: {}/v1\nmodel: llama3.2\n",
        server.uri()
    ));
    // Nothing in its shape says that this is a secret: only the redactor of
    // the process, which read it from the environment, knows.
    let redactor = Redactor::new().with_secrets(["wintergreen-harbour-42"]);
    let ledger = Arc::new(Ledger::default());
    let client = connect(
        &settings,
        client_without_proxy().unwrap(),
        redactor,
        ledger.clone(),
    )
    .unwrap();

    let request = client.request(vec![Message::user("log in with wintergreen-harbour-42")]);
    let mut events = client.stream(request, CancellationToken::new());
    while let Some(event) = events.next().await {
        event.unwrap();
    }

    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = received[0].body_json().unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        format!("log in with {MASK}")
    );
    assert_eq!(
        *ledger.0.lock().unwrap(),
        [(
            "llama3.2".to_owned(),
            TokenUsage {
                input: 9,
                output: 2,
                ..TokenUsage::default()
            }
        )]
    );
}

#[test]
fn a_configured_temperature_is_sent_only_where_the_model_takes_one() {
    let gateway = "api_base_url: http://localhost:11434/v1\n";
    for (yaml, sent) in [
        // OpenAI's own endpoint: by the family of the model, and for a
        // model that reasons on request, by the effort.
        ("model: gpt-4o-mini\n".to_owned(), true),
        ("model: gpt-6.2-sol\n".to_owned(), false),
        ("model: gpt-5.4\n".to_owned(), true),
        ("model: gpt-5.4\neffort: high\n".to_owned(), false),
        ("model: a-model-of-next-year\n".to_owned(), false),
        ("".to_owned(), false),
        // Another server: every model but OpenAI's reasoning models.
        (format!("{gateway}model: llama3.2\n"), true),
        (format!("{gateway}model: llama3.2\neffort: high\n"), true),
        (format!("{gateway}model: o3-mini\n"), false),
        ("provider: anthropic\n".to_owned(), false),
        (
            "provider: anthropic\nanthropic_base_url: http://localhost:8080\n".to_owned(),
            false,
        ),
        (
            "provider: gemini\nmodel: gemini-2.0-flash\n".to_owned(),
            true,
        ),
        (
            "provider: gemini\nmodel: models/gemini-3.5-flash-lite\n".to_owned(),
            true,
        ),
        (
            "provider: gemini\nmodel: gemini-3.6-flash\n".to_owned(),
            false,
        ),
        ("provider: gemini\n".to_owned(), false),
        ("provider: openclaw\n".to_owned(), false),
    ] {
        let settings = settings_from(&format!("temperature: 0.7\n{yaml}"));
        assert_eq!(sends_temperature(&settings), sent, "{yaml}");
    }
}
