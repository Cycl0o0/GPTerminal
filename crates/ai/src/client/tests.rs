use std::borrow::Cow;
use std::sync::Mutex;

use gpterminal_core::Paths;
use gpterminal_core::redact::MASK;
use gpterminal_core::settings::Overrides;
use gpterminal_core::usage::{BudgetExceeded, TokenUsage};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::*;
use crate::error::ApiError;
use crate::fake::{FakeProvider, Reply};
use crate::json;
use crate::types::{MessageRole, ToolCall};

/// What a caller that wants a JSON value makes of
/// [`Client::complete_checked`].
async fn complete_json<T: DeserializeOwned>(
    client: &Client,
    request: ChatRequest,
    cancel: &CancellationToken,
) -> Result<T, AiError> {
    let read = |reply: &str| json::extract(reply).map_err(|problem| problem.to_string());
    client
        .complete_checked(request, cancel, read)
        .await?
        .map_err(|problem| AiError::decode("the model's reply", problem))
}

/// A token in a vendor format the redactor knows by shape.
const KEY: &str = "sk-abcdefghij1234567890ABCD";

#[derive(Default)]
struct Ledger {
    records: Mutex<Vec<(String, TokenUsage)>>,
    /// Where each recorded call was said to have gone.
    endpoints: Mutex<Vec<EndpointKind>>,
    over_budget: Option<BudgetExceeded>,
}

impl Ledger {
    fn records(&self) -> Vec<(String, TokenUsage)> {
        self.records.lock().unwrap().clone()
    }

    fn endpoints(&self) -> Vec<EndpointKind> {
        self.endpoints.lock().unwrap().clone()
    }
}

impl UsageSink for Ledger {
    fn check_budget(&self) -> Result<(), BudgetExceeded> {
        self.over_budget.map_or(Ok(()), Err)
    }

    fn record(&self, model: &str, usage: TokenUsage, endpoint: EndpointKind) {
        self.records.lock().unwrap().push((model.to_owned(), usage));
        self.endpoints.lock().unwrap().push(endpoint);
    }
}

fn settings() -> Settings {
    Settings::default().with_model("test-model")
}

fn settings_from(yaml: &str, env: MapEnv) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
    Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap()
}

/// A client whose waits are short enough for a test.
fn client_with(fake: &FakeProvider, settings: &Settings, ledger: &Arc<Ledger>) -> Client {
    let usage: Arc<dyn UsageSink> = ledger.clone();
    let mut client = Client::new(Arc::new(fake.clone()), settings, usage);
    client.policy.first_delay = Duration::from_millis(1);
    client
}

fn client(fake: &FakeProvider) -> (Client, Arc<Ledger>) {
    let ledger = Arc::new(Ledger::default());
    (client_with(fake, &settings(), &ledger), ledger)
}

fn ask(client: &Client, text: &str) -> ChatRequest {
    client.request(vec![Message::user(text)])
}

fn status(code: u16) -> AiError {
    ApiError::new(ProviderKind::OpenAi, code, "try later").into()
}

async fn drain(mut events: ClientStream) -> Vec<Result<ClientEvent, AiError>> {
    let mut items = Vec::new();
    while let Some(item) = events.next().await {
        items.push(item);
    }
    items
}

fn retries(items: &[Result<ClientEvent, AiError>]) -> Vec<&RetryNotice> {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(ClientEvent::Retry(notice)) => Some(notice),
            _ => None,
        })
        .collect()
}

fn text_of(items: &[Result<ClientEvent, AiError>]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(ClientEvent::Model(StreamEvent::Text(text))) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_request_carries_the_model_and_limits_of_the_settings() {
    let settings = settings_from(
        "model: wide-model\ntemperature: 0\nmax_tokens: 900\neffort: high\n",
        MapEnv::new(),
    );
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("four"));
    let client = client_with(&fake, &settings, &Arc::new(Ledger::default()));

    let answer = client
        .complete(ask(&client, "two plus two"), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(answer, "four");
    let sent = &fake.requests()[0];
    assert_eq!(sent.model, "wide-model");
    assert_eq!(sent.temperature, Some(0.0));
    assert_eq!(sent.max_tokens, Some(900));
    assert_eq!(sent.effort, Effort::High);
    assert!(!sent.json);
    assert_eq!(sent.messages, vec![Message::user("two plus two")]);
}

#[test]
fn a_quick_request_never_asks_for_more_than_low_effort() {
    let cases = [
        // Unset, a hosted reasoning model would think at its own default.
        (Effort::None, Effort::Low),
        (Effort::Minimal, Effort::Minimal),
        (Effort::Low, Effort::Low),
        (Effort::Medium, Effort::Low),
        (Effort::High, Effort::Low),
        (Effort::Max, Effort::Low),
    ];
    for (configured, expected) in cases {
        let settings = settings().with_effort(configured);
        let client = client_with(&FakeProvider::new(), &settings, &Arc::default());
        let quick = client.quick_request(vec![Message::user("fix it")]);
        assert_eq!(quick.effort, expected, "configured {configured}");
        assert_eq!(
            client.request(vec![Message::user("chat")]).effort,
            configured
        );
    }
}

#[test]
fn an_unset_effort_is_capped_only_where_the_model_is_known_to_reason() {
    let hosted = settings();
    let local = settings_from("api_base_url: http://localhost:11434/v1\n", MapEnv::new());
    let cases = [
        (ProviderKind::OpenAi, &hosted, Effort::Low),
        (ProviderKind::Anthropic, &hosted, Effort::Low),
        (ProviderKind::Gemini, &hosted, Effort::Low),
        // A compatible server may reject the parameter for its model.
        (ProviderKind::OpenAi, &local, Effort::None),
        (ProviderKind::Anthropic, &local, Effort::Low),
        (ProviderKind::OpenClaw, &hosted, Effort::None),
    ];
    for (kind, settings, expected) in cases {
        let fake = FakeProvider::new().with_kind(kind);
        let client = client_with(&fake, settings, &Arc::default());
        let quick = client.quick_request(vec![Message::user("fix it")]);
        assert_eq!(quick.effort, expected, "{kind}");
    }

    // What the user did set is lowered on every endpoint.
    let fake = FakeProvider::new();
    let client = client_with(&fake, &local.with_effort(Effort::High), &Arc::default());
    assert_eq!(
        client.quick_request(vec![Message::user("fix it")]).effort,
        Effort::Low
    );
}

#[tokio::test]
async fn secrets_are_masked_in_every_text_that_leaves() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);
    let call = ToolCall::new(
        "call_1",
        "run_command",
        json!({ "command": format!("curl -H 'Authorization: Bearer {KEY}' https://example.com") })
            .to_string(),
    );
    let messages = vec![
        Message::system(format!("The deploy key is {KEY}.")),
        Message::user(vec![
            Part::Text(format!("please help with {KEY}")),
            Part::Image(Image::from_bytes("image/png", b"not text")),
        ]),
        Message::assistant_tool_calls(format!("Using {KEY}."), vec![call.clone()]),
        Message::tool_result(&call, format!("export OPENAI_API_KEY={KEY}")),
    ];
    let original = client.request(messages);

    client
        .complete(original.clone(), &CancellationToken::new())
        .await
        .unwrap();

    let sent = &fake.requests()[0];
    let rendered = serde_json::to_string(&sent.messages).unwrap();
    assert!(!rendered.contains(KEY), "{rendered}");
    assert_eq!(
        sent.messages[0].text(),
        format!("The deploy key is {MASK}.")
    );
    assert_eq!(sent.messages[1].text(), format!("please help with {MASK}"));
    assert_eq!(
        sent.messages[1].content.images().count(),
        1,
        "images are not text and pass untouched"
    );
    assert_eq!(sent.messages[2].text(), format!("Using {MASK}."));
    let arguments = sent.messages[2].tool_calls[0].parsed_arguments().unwrap();
    assert_eq!(
        arguments["command"],
        format!("curl -H 'Authorization: Bearer {MASK}' https://example.com")
    );
    assert_eq!(sent.messages[3].role, MessageRole::Tool);
    assert!(sent.messages[3].text().contains(MASK));
    // What the caller keeps for its history is the real text.
    assert!(original.messages[0].text().contains(KEY));
}

#[tokio::test]
async fn ordinary_code_reaches_the_provider_unchanged() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);
    let code = "token := parseToken(x)\nmax_tokens: 8192\nauthor: \"Jane Doe\"\n";
    let call = ToolCall::new(
        "call_1",
        "write_file",
        json!({ "content": code }).to_string(),
    );
    let request = client.request(vec![
        Message::user(code),
        Message::assistant_tool_calls("", vec![call]),
    ]);

    client
        .complete(request.clone(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(fake.requests()[0].messages, request.messages);
}

/// The arguments of a replayed call as the provider received them.
async fn replayed_arguments(arguments: &Value) -> Value {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);
    let call = ToolCall::new("call_1", "run_command", arguments.to_string());
    let request = client.request(vec![
        Message::user("go"),
        Message::assistant_tool_calls("", vec![call]),
    ]);

    client
        .complete(request, &CancellationToken::new())
        .await
        .unwrap();

    fake.requests()[0].messages[1].tool_calls[0]
        .parsed_arguments()
        .unwrap()
}

#[tokio::test]
async fn masked_tool_arguments_stay_valid_json() {
    let cases = [
        // In the JSON text the secret ends at an escaped quote.
        (
            json!({ "command": "mysql -pSup3rS3cretPassw0rd\"", "timeout": 5 }),
            json!({ "command": format!("mysql -p{MASK}\""), "timeout": 5 }),
        ),
        // A secret only its key gives away, with a quote inside.
        (
            json!({ "env": { "password": "hunter2\"secretvalue99" } }),
            json!({ "env": { "password": MASK } }),
        ),
        (
            json!({ "headers": { "Authorization": "Bearer abcdef0123456789abcdef" }, "retries": 3 }),
            json!({ "headers": { "Authorization": format!("Bearer {MASK}") }, "retries": 3 }),
        ),
    ];
    for (arguments, expected) in cases {
        assert_eq!(replayed_arguments(&arguments).await, expected);
    }
}

#[tokio::test]
async fn a_secret_in_tool_arguments_is_masked_like_the_same_text_in_a_message() {
    // Each of these is found only in the decoded text: as JSON its quotes
    // are escaped and its tab and line ends are two characters each.
    let snippets = [
        "password = \"hunter2secretvalue\"\n",
        "db:\n  password: \"hunter2secretvalue\"\n",
        "{\n  \"api_key\": \"f3a9c1d27b6e4805a1c2d3e4f5a6b7c8\"\n}\n",
        "client = Client(api_key=\"f3a9c1d27b6e4805a1c2d3e4f5a6b7c8\")\n",
        "curl -u \"admin:Sup3rS3cretPassw0rd\" https://example.com\n",
        "machine example.com login admin password\tSup3rS3cretPassw0rd\n",
        "NAME=demo\nDB_PASSWORD=correct horse battery staple\nPORT=8080\n",
    ];
    for snippet in snippets {
        let Cow::Owned(masked) = Redactor::new().redact(snippet) else {
            panic!("the redactor masks nothing in {snippet:?}");
        };
        let arguments = json!({ "path": "notes.txt", "content": snippet });

        let sent = replayed_arguments(&arguments).await;

        assert_eq!(sent, json!({ "path": "notes.txt", "content": masked }));
    }
}

#[tokio::test]
async fn a_secret_used_as_a_key_of_tool_arguments_is_masked() {
    let arguments = json!({
        "env": { KEY: "x", "HOME": "/home/me" },
        "command": "mysql -pSup3rS3cretPassw0rd\"",
    });

    let sent = replayed_arguments(&arguments).await;

    assert_eq!(
        sent,
        json!({
            "env": { MASK: "x", "HOME": "/home/me" },
            "command": format!("mysql -p{MASK}\""),
        })
    );
}

#[tokio::test]
async fn arguments_cut_off_by_the_output_limit_are_masked_as_text() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);
    let call = ToolCall::new(
        "call_1",
        "run_command",
        format!("{{\"command\": \"echo {KEY}"),
    );
    let request = client.request(vec![
        Message::user("go"),
        Message::assistant_tool_calls("", vec![call]),
    ]);

    client
        .complete(request, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        fake.requests()[0].messages[1].tool_calls[0].arguments,
        format!("{{\"command\": \"echo {MASK}")
    );
}

#[tokio::test]
async fn the_opt_out_sends_the_text_as_it_is() {
    let settings = settings_from("", MapEnv::new().with("GPTERMINAL_REDACT", "0"));
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let client = client_with(&fake, &settings, &Arc::default()).with_redactor(Redactor::new());

    client
        .complete(
            ask(&client, &format!("key {KEY}")),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(fake.requests()[0].messages[0].text(), format!("key {KEY}"));
}

#[tokio::test]
async fn the_process_redactor_replaces_the_built_in_one() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);
    let client = client.with_redactor(Redactor::new().with_secrets(["correct-horse-battery"]));

    client
        .complete(
            ask(&client, "the passphrase is correct-horse-battery"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(
        fake.requests()[0].messages[0].text(),
        format!("the passphrase is {MASK}")
    );
}

#[tokio::test]
async fn a_failure_before_the_response_is_retried_and_announced() {
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(status(429)));
    // An error the service sends as its first event, after a 200.
    fake.reply(Reply::new().fails_with(status(529)));
    fake.reply(Reply::new().text("third time lucky"));
    let (client, ledger) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    let notices = retries(&items);
    assert_eq!(notices.len(), 2);
    assert_eq!((notices[0].attempt, notices[0].max_attempts), (1, 3));
    assert_eq!(notices[0].error, status(429));
    assert_eq!(notices[1].attempt, 2);
    assert_eq!(notices[1].error, status(529));
    assert!(notices[1].delay > notices[0].delay, "the backoff grows");
    assert_eq!(text_of(&items), "third time lucky");
    assert!(items.iter().all(Result::is_ok));
    assert_eq!(fake.requests().len(), 3);
    assert_eq!(ledger.records().len(), 1, "one response, one record");
}

#[tokio::test]
async fn the_third_failure_is_returned() {
    let fake = FakeProvider::new();
    for code in [500, 502, 503] {
        fake.reply(Reply::failure(status(code)));
    }
    fake.reply(Reply::new().text("never asked for"));
    let (client, ledger) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    assert_eq!(retries(&items).len(), 2);
    assert_eq!(items.last(), Some(&Err(status(503))));
    assert_eq!(fake.requests().len(), 3);
    assert_eq!(fake.unused_replies(), 1);
    assert_eq!(
        ledger.records(),
        vec![],
        "no response arrived, so there is nothing to record"
    );
}

#[tokio::test]
async fn failures_a_retry_cannot_cure_are_returned_at_once() {
    let out_of_quota: AiError = ApiError::new(ProviderKind::OpenAi, 429, "no credit left")
        .with_code("insufficient_quota")
        .permanent()
        .into();
    let wait_too_long: AiError = ApiError::new(ProviderKind::OpenAi, 429, "slow down")
        .with_retry_after(Some(Duration::from_secs(120)))
        .into();
    for error in [status(401), status(400), out_of_quota, wait_too_long] {
        let fake = FakeProvider::new();
        fake.reply(Reply::failure(error.clone()));
        let (client, _) = client(&fake);

        let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

        assert_eq!(items, vec![Err(error)]);
        assert_eq!(fake.requests().len(), 1);
    }
}

#[tokio::test]
async fn a_failure_after_the_first_event_is_not_retried() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("The answer is")
            .usage(Usage {
                input: 40,
                cached_input: 10,
                output: 3,
                ..Usage::default()
            })
            .fails_with(status(503)),
    );
    fake.reply(Reply::new().text("a second answer"));
    let (client, ledger) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    assert_eq!(text_of(&items), "The answer is");
    assert_eq!(items.last(), Some(&Err(status(503))));
    assert_eq!(fake.requests().len(), 1);
    // The tokens of the failed turn were spent all the same.
    assert_eq!(
        ledger.records(),
        vec![(
            "test-model".to_owned(),
            TokenUsage {
                input: 40,
                cached_input: 10,
                cache_write: 0,
                output: 3
            }
        )]
    );
}

#[tokio::test]
async fn the_server_s_retry_after_sets_the_delay() {
    let asked_to_wait: AiError = ApiError::new(ProviderKind::OpenAi, 429, "slow down")
        .with_retry_after(Some(Duration::from_millis(20)))
        .into();
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(asked_to_wait));
    fake.reply(Reply::new().text("ok"));
    let (client, _) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    assert_eq!(retries(&items)[0].delay, Duration::from_millis(20));
    assert_eq!(text_of(&items), "ok");
}

#[tokio::test]
async fn cancelling_during_the_backoff_ends_the_call() {
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(status(503)));
    fake.reply(Reply::new().text("never asked for"));
    let (mut client, _) = client(&fake);
    client.policy.first_delay = Duration::from_secs(3600);
    let cancel = CancellationToken::new();
    let mut events = client.stream(ask(&client, "hi"), cancel.clone());

    assert!(matches!(
        events.next().await,
        Some(Ok(ClientEvent::Retry(_)))
    ));
    cancel.cancel();

    assert_eq!(events.next().await, Some(Err(AiError::Cancelled)));
    assert_eq!(events.next().await, None);
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn a_cancelled_turn_still_records_what_it_used() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 12,
                ..Usage::default()
            })
            .text("thinking about")
            .usage(Usage {
                input: 12,
                output: 7,
                ..Usage::default()
            })
            .hangs(),
    );
    let (client, ledger) = client(&fake);
    let cancel = CancellationToken::new();
    let mut events = client.stream(ask(&client, "hi"), cancel.clone());

    for _ in 0..3 {
        assert!(matches!(events.next().await, Some(Ok(_))));
    }
    cancel.cancel();

    assert_eq!(events.next().await, Some(Err(AiError::Cancelled)));
    assert_eq!(fake.cancellations(), 1);
    assert_eq!(
        ledger.records(),
        vec![(
            "test-model".to_owned(),
            TokenUsage {
                input: 12,
                cached_input: 0,
                cache_write: 0,
                output: 7
            }
        )]
    );
}

#[tokio::test]
async fn dropping_the_stream_records_what_was_reported_by_then() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("partial")
            .usage(Usage {
                input: 5,
                output: 2,
                ..Usage::default()
            })
            .hangs(),
    );
    let (client, ledger) = client(&fake);
    let mut events = client.stream(ask(&client, "hi"), CancellationToken::new());

    events.next().await.unwrap().unwrap();
    events.next().await.unwrap().unwrap();
    assert_eq!(ledger.records(), vec![]);
    drop(events);

    assert_eq!(ledger.records().len(), 1);
    assert_eq!(ledger.records()[0].1.total(), 7);
}

#[tokio::test]
async fn a_response_without_a_usage_report_is_still_one_recorded_call() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("from a server that reports nothing"));
    let (client, ledger) = client(&fake);

    client
        .complete(ask(&client, "hi"), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        ledger.records(),
        vec![("test-model".to_owned(), TokenUsage::default())]
    );
}

#[tokio::test]
async fn a_call_is_recorded_with_the_kind_of_endpoint_it_went_to() {
    let cases = [
        (ProviderKind::OpenAi, "", EndpointKind::Vendor),
        (
            ProviderKind::OpenAi,
            "api_base_url: http://localhost:11434/v1\n",
            EndpointKind::Other,
        ),
        (ProviderKind::Anthropic, "", EndpointKind::Vendor),
        (
            ProviderKind::Anthropic,
            "anthropic_base_url: https://gateway.example\n",
            EndpointKind::Other,
        ),
        (
            ProviderKind::Gemini,
            "gemini_base_url: https://gateway.example/v1beta\n",
            EndpointKind::Other,
        ),
        (ProviderKind::OpenClaw, "", EndpointKind::Other),
    ];
    for (kind, yaml, expected) in cases {
        let settings = settings_from(yaml, MapEnv::new());
        let fake = FakeProvider::new().with_kind(kind);
        fake.reply(Reply::new().text("ok"));
        let ledger = Arc::new(Ledger::default());
        let client = client_with(&fake, &settings, &ledger);

        client
            .complete(ask(&client, "hi"), &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(ledger.endpoints(), [expected], "{kind} with {yaml:?}");
    }
}

#[tokio::test]
async fn an_exhausted_budget_stops_the_request_before_it_is_sent() {
    let over = BudgetExceeded {
        limit: 2.0,
        spent: 2.5,
    };
    let ledger = Arc::new(Ledger {
        over_budget: Some(over),
        ..Ledger::default()
    });
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("never asked for"));
    let client = client_with(&fake, &settings(), &ledger);

    let error = client
        .complete(ask(&client, "hi"), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error, AiError::Budget(over));
    assert_eq!(fake.requests().len(), 0);
    assert_eq!(ledger.records(), vec![]);
}

#[tokio::test]
async fn a_timeout_before_the_first_event_is_retried() {
    let stalled = AiError::Timeout {
        stage: TimeoutStage::Response,
    };
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(stalled.clone()));
    fake.reply(Reply::new().text("answered the second time"));
    let (client, _) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    let notices = retries(&items);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].error, stalled);
    assert_eq!(text_of(&items), "answered the second time");
}

/// Answers `connections` requests, one after the other, with the head of an
/// event stream and a first chunk that says nothing, then stays silent on
/// each until the client hangs up.
fn serve_silence(connections: usize) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..connections {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                      data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
                )
                .unwrap();
            let mut rest = Vec::new();
            let _ = socket.read_to_end(&mut rest);
        }
    });
    (url, server)
}

#[tokio::test]
async fn a_response_that_falls_silent_on_the_wire_times_out_and_is_sent_again() {
    use crate::openai::OpenAi;

    let (url, server) = serve_silence(3);
    let settings = settings_from(
        &format!("api_base_url: {url}\nmodel: llama3.2\n"),
        MapEnv::new(),
    );
    // The shared client, which installs the TLS provider every client
    // needs, has the real limit of three minutes. This one differs from it
    // in the limit alone; like it, it must not go through a proxy.
    gpterminal_core::http::client_without_proxy().unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .read_timeout(Duration::from_millis(100))
        .build()
        .unwrap();
    let provider = OpenAi::from_settings(&settings, http).unwrap();
    let ledger = Arc::new(Ledger::default());
    let mut client = Client::new(Arc::new(provider), &settings, ledger.clone());
    client.policy.first_delay = Duration::from_millis(1);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    let silent = AiError::Timeout {
        stage: TimeoutStage::Response,
    };
    let notices = retries(&items);
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|notice| notice.error == silent));
    assert_eq!(items.last(), Some(&Err(silent)));
    assert_eq!(ledger.records(), vec![]);
    drop(client);
    // The server returns once it has answered three requests and each
    // connection is closed.
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_response_that_ends_before_it_began_is_sent_again() {
    let lost = AiError::network("the connection closed before the answer began");
    let fake = FakeProvider::new();
    fake.reply(Reply::new().cut_off());
    fake.reply(Reply::new().text("there you are"));
    let (client, ledger) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    let notices = retries(&items);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].error, lost);
    assert_eq!(text_of(&items), "there you are");
    assert_eq!(ledger.records().len(), 1);

    // A server that never gets further is an error, not an empty answer.
    let fake = FakeProvider::new();
    for _ in 0..4 {
        fake.reply(Reply::new().cut_off());
    }
    let (client, ledger) = self::client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    assert_eq!(retries(&items).len(), 2);
    assert_eq!(items.last(), Some(&Err(lost)));
    assert_eq!(fake.requests().len(), 3);
    assert_eq!(ledger.records(), vec![]);
}

#[tokio::test]
async fn a_response_that_breaks_off_ends_with_an_error() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("half a sen")
            .usage(Usage {
                input: 9,
                output: 3,
                ..Usage::default()
            })
            .cut_off(),
    );
    fake.reply(Reply::new().text("never asked for"));
    let (client, ledger) = client(&fake);

    let items = drain(client.stream(ask(&client, "hi"), CancellationToken::new())).await;

    assert_eq!(text_of(&items), "half a sen");
    assert_eq!(
        items.last(),
        Some(&Err(AiError::network(
            "the connection closed before the answer was complete"
        )))
    );
    assert_eq!(
        fake.requests().len(),
        1,
        "an answer that began is not retried"
    );
    assert_eq!(ledger.records()[0].1.total(), 12);
}

#[tokio::test]
async fn a_one_shot_call_past_its_deadline_is_cancelled_and_reported_as_a_timeout() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("still writ")
            .usage(Usage {
                input: 8,
                output: 2,
                ..Usage::default()
            })
            .hangs(),
    );
    let (client, ledger) = client(&fake);
    let client = client.with_deadline(Duration::from_millis(30));
    let mut shown = String::new();

    let error = client
        .complete_streaming(ask(&client, "hi"), &CancellationToken::new(), |piece| {
            shown.push_str(piece)
        })
        .await
        .unwrap_err();

    assert_eq!(
        error,
        AiError::Timeout {
            stage: TimeoutStage::Deadline
        }
    );
    assert_eq!(
        error.to_string(),
        "the answer took longer than this command waits"
    );
    assert_eq!(shown, "still writ");
    assert_eq!(fake.cancellations(), 1, "the provider is told to stop");
    assert_eq!(ledger.records()[0].1.total(), 10);
}

#[tokio::test]
async fn the_deadline_covers_retries_and_the_corrective_call() {
    // Every attempt fails at once; only the backoff takes time.
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(status(503)));
    fake.reply(Reply::new().text("never asked for"));
    let (mut client, _) = client(&fake);
    client.policy.first_delay = Duration::from_secs(3600);
    let client = client.with_deadline(Duration::from_millis(30));

    let error = client
        .complete(ask(&client, "hi"), &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "timeout");
    assert_eq!(fake.requests().len(), 1);

    // The second call of a JSON request starts with what the first left.
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("not json"));
    fake.reply(Reply::new().hangs());
    let (client, _) = self::client(&fake);
    let client = client.with_deadline(Duration::from_millis(30));

    let error = complete_json::<Verdict>(
        &client,
        ask(&client, "assess `ls`"),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "timeout");
    assert_eq!(fake.requests().len(), 2);
}

#[tokio::test]
async fn the_first_call_and_the_corrective_one_have_one_deadline_between_them() {
    // Each call fails once and waits 300 to 400 ms before it tries again.
    // Two such waits do not fit into 500 ms, one does: with a deadline of
    // its own the second call would get to its second attempt, and that
    // one would be answered.
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(status(503)));
    fake.reply(Reply::new().text("seven"));
    fake.reply(Reply::failure(status(503)));
    fake.reply(Reply::new().text("8"));
    let (mut client, _) = client(&fake);
    client.policy.first_delay = Duration::from_millis(400);
    let client = client.with_deadline(Duration::from_millis(500));

    let outcome = client
        .complete_checked(
            ask(&client, "a number"),
            &CancellationToken::new(),
            |reply| reply.parse::<u32>().map_err(|error| error.to_string()),
        )
        .await;

    assert_eq!(
        outcome,
        Err(AiError::Timeout {
            stage: TimeoutStage::Deadline
        })
    );
    assert!(fake.unused_replies() >= 1, "the last attempt is never made");
}

#[tokio::test]
async fn a_checked_answer_is_what_the_reader_makes_of_a_reply() {
    let even = |reply: &str| match reply.trim().parse::<u32>() {
        Ok(number) if number % 2 == 0 => Ok(number),
        Ok(_) => Err("the number is odd".to_owned()),
        Err(_) => Err("it is not a number".to_owned()),
    };
    let fake = FakeProvider::new();
    for reply in ["7", "8", "7", "seven", "8"] {
        fake.reply(Reply::new().text(reply));
    }
    let (client, _) = client(&fake);
    let cancel = CancellationToken::new();

    let corrected = client
        .complete_checked(ask(&client, "an even number"), &cancel, even)
        .await;

    assert_eq!(corrected, Ok(Ok(8)));
    let requests = fake.requests();
    assert!(requests[0].json && requests[1].json);
    assert_eq!(requests[1].messages[1], Message::assistant("7"));
    assert_eq!(
        requests[1].messages[2],
        Message::user(
            "That reply could not be used: the number is odd. Answer again with the JSON value \
             alone, in the form asked for, with no text before or after it."
        )
    );

    // Refused twice: what was wrong the second time, and no third call.
    let refused = client
        .complete_checked(ask(&client, "an even number"), &cancel, even)
        .await;

    assert_eq!(refused, Ok(Err("it is not a number".to_owned())));
    assert_eq!(fake.requests().len(), 4);
}

#[tokio::test]
async fn the_user_s_cancel_is_not_mistaken_for_the_deadline() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("thinking").hangs());
    let (client, _) = client(&fake);
    let client = client.with_deadline(Duration::from_secs(3600));
    let cancel = CancellationToken::new();

    let call = client.complete_streaming(ask(&client, "hi"), &cancel, |_| cancel.cancel());

    assert_eq!(call.await, Err(AiError::Cancelled));
}

#[tokio::test]
async fn a_slow_model_listing_ends_at_the_deadline() {
    let failing = FakeProvider::new().with_models_error(status(503));
    let (mut client, _) = client(&failing);
    client.policy.first_delay = Duration::from_secs(3600);
    let client = client.with_deadline(Duration::from_millis(30));

    let error = client
        .list_models(&CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "timeout");
}

#[tokio::test]
async fn an_answer_that_did_not_end_normally_is_an_error_not_a_short_answer() {
    let cases = [
        (
            Reply::new()
                .text("{\"files\": [")
                .stops_with(StopReason::MaxTokens),
            AiError::Incomplete {
                reason: StopReason::MaxTokens,
                detail: None,
            },
        ),
        (
            // The stop event is scripted, so the reply adds none of its own.
            Reply::new()
                .event(StreamEvent::Stop {
                    reason: StopReason::Refusal,
                    detail: Some("I can't help with that.".to_owned()),
                })
                .cut_off(),
            AiError::Incomplete {
                reason: StopReason::Refusal,
                detail: Some("I can't help with that.".to_owned()),
            },
        ),
        (
            Reply::new()
                .text("half a sen")
                .stops_with(StopReason::Filtered),
            AiError::Incomplete {
                reason: StopReason::Filtered,
                detail: None,
            },
        ),
        (Reply::new().text("  \n"), AiError::EmptyResponse),
        (
            Reply::new().text("half a sen").cut_off(),
            AiError::network("the connection closed before the answer was complete"),
        ),
    ];
    for (reply, expected) in cases {
        let fake = FakeProvider::new();
        fake.reply(reply);
        let (client, _) = client(&fake);

        let error = client
            .complete(ask(&client, "hi"), &CancellationToken::new())
            .await
            .unwrap_err();

        assert_eq!(error, expected);
    }
}

#[test]
fn a_truncated_answer_says_how_to_get_the_rest() {
    let error = AiError::Incomplete {
        reason: StopReason::MaxTokens,
        detail: None,
    };
    assert_eq!(error.to_string(), "output cut at the token limit");
    assert_eq!(
        error.hint().as_deref(),
        Some("raise the limit with `gpterminal config set max_tokens <n>`")
    );
}

#[tokio::test]
async fn streaming_hands_over_each_piece_and_returns_the_whole() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .reasoning("considering")
            .text("Hel")
            .text("lo")
            .text("."),
    );
    let (client, _) = client(&fake);
    let mut pieces = Vec::new();

    let answer = client
        .complete_streaming(ask(&client, "hi"), &CancellationToken::new(), |piece| {
            pieces.push(piece.to_owned())
        })
        .await
        .unwrap();

    assert_eq!(pieces, ["Hel", "lo", "."]);
    assert_eq!(answer, "Hello.");
}

#[tokio::test]
async fn the_one_shot_helpers_report_retries_to_the_observer() {
    let fake = FakeProvider::new();
    fake.reply(Reply::failure(status(503)));
    fake.reply(Reply::new().text("ok"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (client, _) = client(&fake);
    let client = client.with_retry_observer({
        let seen = Arc::clone(&seen);
        Arc::new(move |notice: &RetryNotice| seen.lock().unwrap().push(notice.clone()))
    });

    let answer = client
        .complete(ask(&client, "hi"), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(answer, "ok");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].error, status(503));
}

#[derive(Debug, Deserialize, PartialEq)]
struct Verdict {
    level: String,
    score: u8,
}

fn verdict() -> Verdict {
    Verdict {
        level: "low".to_owned(),
        score: 2,
    }
}

#[tokio::test]
async fn json_is_read_out_of_whatever_the_model_wrapped_it_in() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text(
        "Here is the assessment:\n```json\n{\"level\": \"low\", \"score\": 2}\n```\nLet me know.",
    ));
    let (client, _) = client(&fake);

    let parsed: Verdict = complete_json(
        &client,
        ask(&client, "assess `ls`"),
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(parsed, verdict());
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].json, "the provider's JSON mode is asked for");
}

#[tokio::test]
async fn malformed_json_gets_one_corrective_retry() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("{\"level\": \"low\", \"score\": }"));
    fake.reply(Reply::new().text("{\"level\": \"low\", \"score\": 2}"));
    let (client, ledger) = client(&fake);

    let parsed: Verdict = complete_json(
        &client,
        ask(&client, "assess `ls`"),
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(parsed, verdict());
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert!(second.json);
    assert_eq!(second.messages.len(), 3);
    assert_eq!(second.messages[0], Message::user("assess `ls`"));
    assert_eq!(
        second.messages[1],
        Message::assistant("{\"level\": \"low\", \"score\": }")
    );
    assert_eq!(second.messages[2].role, MessageRole::User);
    let correction = second.messages[2].text();
    assert!(
        correction.starts_with("That reply could not be used: the reply contains invalid JSON"),
        "{correction}"
    );
    assert_eq!(ledger.records().len(), 2, "both calls are accounted for");
}

#[tokio::test]
async fn json_that_stays_malformed_is_a_typed_error() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("I would rather describe it in prose."));
    fake.reply(Reply::new().text("Still prose."));
    fake.reply(Reply::new().text("{\"level\": \"low\", \"score\": 2}"));
    let (client, _) = client(&fake);

    let error = complete_json::<Verdict>(
        &client,
        ask(&client, "assess `ls`"),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "decode");
    assert_eq!(
        error.to_string(),
        "cannot read the model's reply: the reply contains no JSON"
    );
    assert_eq!(fake.requests().len(), 2, "one correction, not a loop");
}

#[tokio::test]
async fn truncated_json_is_reported_as_truncation_and_not_retried() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("{\"level\": \"lo")
            .stops_with(StopReason::MaxTokens),
    );
    fake.reply(Reply::new().text("{\"level\": \"low\", \"score\": 2}"));
    let (client, _) = client(&fake);

    let error = complete_json::<Verdict>(
        &client,
        ask(&client, "assess `ls`"),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(
        error,
        AiError::Incomplete {
            reason: StopReason::MaxTokens,
            detail: None
        }
    );
    assert!(error.hint().unwrap().contains("max_tokens"));
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn a_vision_call_sends_the_question_then_the_image() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("A ").text("cat."));
    let settings = settings().with_effort(Effort::High);
    let client = client_with(&fake, &settings, &Arc::default());
    let image = Image::from_bytes("image/png", &[0x89, b'P', b'N', b'G']);
    let mut shown = String::new();

    let answer = client
        .vision(
            "Describe images briefly.",
            "What is this?",
            image.clone(),
            &CancellationToken::new(),
            |piece| shown.push_str(piece),
        )
        .await
        .unwrap();

    assert_eq!(answer, "A cat.");
    assert_eq!(shown, "A cat.");
    let sent = &fake.requests()[0];
    assert_eq!(
        sent.messages,
        vec![
            Message::system("Describe images briefly."),
            Message::user(vec![
                Part::Text("What is this?".to_owned()),
                Part::Image(image)
            ]),
        ]
    );
    assert_eq!(sent.effort, Effort::High, "reading is not a quick command");
}

#[tokio::test]
async fn model_listing_goes_through_the_retry_policy() {
    let fake = FakeProvider::new().with_models(["b-model", "a-model"]);
    let (client, _) = client(&fake);
    assert_eq!(
        client.list_models(&CancellationToken::new()).await.unwrap(),
        ["b-model", "a-model"]
    );

    let failing = FakeProvider::new().with_models_error(status(503));
    let ledger = Arc::new(Ledger::default());
    let seen = Arc::new(Mutex::new(0));
    let client = client_with(&failing, &settings(), &ledger).with_retry_observer({
        let seen = Arc::clone(&seen);
        Arc::new(move |_: &RetryNotice| *seen.lock().unwrap() += 1)
    });

    let error = client
        .list_models(&CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error, status(503));
    assert_eq!(*seen.lock().unwrap(), 2, "three attempts, two retries");

    let unauthorised = FakeProvider::new().with_models_error(status(401));
    let (client, _) = self::client(&unauthorised);
    assert_eq!(
        client.list_models(&CancellationToken::new()).await,
        Err(status(401))
    );
}
