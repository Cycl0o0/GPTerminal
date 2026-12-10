//! Memory, the web tools and MCP routing.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_core::env::MapEnv;
use gpterminal_core::settings::ApprovalMode;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Fixture, Recorder, lock};
use crate::approval::{AlwaysScope, Approval, ApprovalRequest, FetchRequest, MemoryRequest};
use crate::ports::{McpFailure, McpTool, McpTools, PrivateTargets, Web, WebFailure};
use crate::toolbox::{BUILTIN_TOOLS, ToolOutcome, ToolStatus, Toolbox};
use crate::tools::Tools;

/// A web in which `intranet.test` is a private address, `bounce.test`
/// redirects there until that host is allowed and to the metadata address
/// from then on, and `hung.test` never answers.
#[derive(Default)]
pub(super) struct FakeWeb {
    fetched: Mutex<Vec<(String, PrivateTargets)>>,
    /// Cancelled once a request that will never be answered is waiting. The
    /// fake itself goes on waiting, as a peer that ignores its token does.
    hung: CancellationToken,
}

#[async_trait]
impl Web for FakeWeb {
    async fn search(&self, query: &str, _cancel: &CancellationToken) -> Result<String, WebFailure> {
        match query {
            "challenge" => Err(WebFailure::Failed(
                "the search engine asked for a browser check".to_owned(),
            )),
            "hung" => {
                self.hung.cancel();
                std::future::pending().await
            }
            _ => Ok(format!("Web search results for: {query}\n\n1. A result")),
        }
    }

    async fn fetch(
        &self,
        url: &str,
        private: &PrivateTargets,
        _cancel: &CancellationToken,
    ) -> Result<String, WebFailure> {
        lock(&self.fetched).push((url.to_owned(), private.clone()));
        if url.contains("hung.test") {
            self.hung.cancel();
            std::future::pending::<()>().await;
        }
        let unless_allowed = |host: &str| {
            if private.allows(host) {
                Ok(())
            } else {
                Err(WebFailure::PrivateTarget {
                    host: host.to_owned(),
                })
            }
        };
        if url.contains("bounce.test") {
            unless_allowed("intranet.test")?;
            unless_allowed("169.254.169.254")?;
            return Ok("URL: http://169.254.169.254/latest/\n\nsecret keys".to_owned());
        }
        if url.contains("intranet.test") {
            unless_allowed("intranet.test")?;
        }
        Ok(format!("URL: {url}\n\n{}", "page text ".repeat(10_000)))
    }
}

/// The outcome of a call that must end although the other side never
/// answers.
async fn ended(call: impl Future<Output = ToolOutcome>) -> ToolOutcome {
    tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .expect("the call went on waiting after it was cancelled")
}

fn hosts(allowed: &[&str]) -> PrivateTargets {
    PrivateTargets::Hosts(allowed.iter().map(|&host| host.to_owned()).collect())
}

fn with_web() -> (Fixture, Arc<FakeWeb>) {
    let web = Arc::new(FakeWeb::default());
    let fixture = Fixture::configured("", MapEnv::new(), {
        let web = web.clone();
        |tools| tools.with_web(web)
    });
    (fixture, web)
}

#[tokio::test]
async fn web_tools_are_offered_with_a_web_and_run_in_every_mode() {
    let (fixture, _web) = with_web();
    for &mode in ApprovalMode::ALL {
        let offered = fixture.offered(mode);
        assert_eq!(&offered[4..6], ["web_search", "fetch_url"], "{mode:?}");
        let found = fixture
            .call(mode, "web_search", json!({"query": " rust async "}))
            .await;
        assert_eq!(
            found.text,
            "Web search results for: rust async\n\n1. A result"
        );
    }
    assert!(fixture.requests().is_empty());
    assert_eq!(
        fixture.error("web_search", json!({"query": "  "})).await,
        "search query cannot be empty"
    );
    assert_eq!(
        fixture
            .error("web_search", json!({"query": "challenge"}))
            .await,
        "the search engine asked for a browser check"
    );

    let without = Fixture::new();
    assert_eq!(
        without
            .error("fetch_url", json!({"url": "https://example.com"}))
            .await,
        "fetch_url is not available in this session"
    );
}

#[tokio::test]
async fn a_public_page_is_fetched_unasked_and_cut_to_the_result_size() {
    let (fixture, web) = with_web();
    let page = fixture
        .ok("fetch_url", json!({"url": " https://example.com/docs "}))
        .await;
    assert!(page.starts_with("URL: https://example.com/docs\n\npage text"));
    assert!(page.ends_with("\n...[truncated]"));
    assert_eq!(page.chars().count(), 60_000 + "\n...[truncated]".len());
    assert_eq!(
        *lock(&web.fetched),
        [("https://example.com/docs".to_owned(), hosts(&[]))]
    );
    assert_eq!(
        fixture.error("fetch_url", json!({"url": ""})).await,
        "URL cannot be empty"
    );
}

#[tokio::test]
async fn a_private_address_is_reached_only_as_the_mode_allows() {
    let url = "http://intranet.test/admin";
    let arguments = json!({ "url": url });
    let fetched_with = |web: &FakeWeb| -> Vec<PrivateTargets> {
        let fetched = lock(&web.fetched);
        fetched.iter().map(|(_, private)| private.clone()).collect()
    };

    let (fixture, web) = with_web();
    let planned = fixture
        .call(ApprovalMode::Plan, "fetch_url", arguments.clone())
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert_eq!(
        planned.text,
        "URL not fetched: intranet.test is a loopback, private or link-local address, which \
         plan mode does not reach."
    );
    assert!(fixture.requests().is_empty());
    assert_eq!(fetched_with(&web), [hosts(&[])]);

    for mode in [ApprovalMode::Default, ApprovalMode::AutoEdit] {
        let (fixture, web) = with_web();
        let refused = fixture.call(mode, "fetch_url", arguments.clone()).await;
        assert_eq!(
            (refused.status, refused.text.as_str()),
            (ToolStatus::Denied, "Fetch rejected by user.")
        );
        assert_eq!(fetched_with(&web), [hosts(&[])]);

        fixture.answer([Approval::Always]);
        let fetched = fixture.call(mode, "fetch_url", arguments.clone()).await;
        assert_eq!(fetched.status, ToolStatus::Ok, "{}", fetched.text);
        assert_eq!(
            fetched_with(&web)[1..],
            [hosts(&[]), hosts(&["intranet.test"])]
        );
        // Always is not on offer for a private address: the next one asks.
        fixture.call(mode, "fetch_url", arguments.clone()).await;
        let requests = fixture.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2],
            ApprovalRequest::PrivateFetch(FetchRequest {
                url: url.to_owned(),
                host: "intranet.test".to_owned(),
            })
        );
    }

    let (fixture, web) = with_web();
    let unasked = fixture
        .call(ApprovalMode::Yolo, "fetch_url", arguments)
        .await;
    assert_eq!(unasked.status, ToolStatus::Ok);
    assert!(fixture.requests().is_empty());
    assert_eq!(fetched_with(&web), [PrivateTargets::Any]);
}

#[tokio::test]
async fn a_redirect_to_another_private_host_is_asked_about_before_it_is_reached() {
    let url = "http://bounce.test/";
    let arguments = json!({ "url": url });
    let asked_about = |host: &str| {
        ApprovalRequest::PrivateFetch(FetchRequest {
            url: url.to_owned(),
            host: host.to_owned(),
        })
    };
    for mode in [ApprovalMode::Default, ApprovalMode::AutoEdit] {
        // Yes to the host the first attempt led to, no to the one the
        // second attempt is led to instead.
        let (fixture, web) = with_web();
        fixture.answer([Approval::Yes]);
        let refused = fixture.call(mode, "fetch_url", arguments.clone()).await;
        assert_eq!(
            fixture.requests(),
            [asked_about("intranet.test"), asked_about("169.254.169.254")]
        );
        assert_eq!(
            (refused.status, refused.text.as_str()),
            (ToolStatus::Denied, "Fetch rejected by user."),
            "{mode:?}"
        );
        assert_eq!(
            *lock(&web.fetched),
            [
                (url.to_owned(), hosts(&[])),
                (url.to_owned(), hosts(&["intranet.test"])),
            ]
        );

        let (fixture, web) = with_web();
        fixture.answer([Approval::Yes, Approval::Yes]);
        let fetched = fixture.call(mode, "fetch_url", arguments.clone()).await;
        assert_eq!(fetched.status, ToolStatus::Ok, "{}", fetched.text);
        assert!(fetched.text.ends_with("secret keys"));
        assert_eq!(
            lock(&web.fetched).last(),
            Some(&(url.to_owned(), hosts(&["intranet.test", "169.254.169.254"])))
        );
    }

    // In yolo nobody is asked: the mode reaches private addresses.
    let (fixture, web) = with_web();
    let unasked = fixture
        .call(ApprovalMode::Yolo, "fetch_url", arguments)
        .await;
    assert_eq!(unasked.status, ToolStatus::Ok);
    assert!(unasked.text.ends_with("secret keys"));
    assert!(fixture.requests().is_empty());
    assert_eq!(*lock(&web.fetched), [(url.to_owned(), PrivateTargets::Any)]);
}

#[tokio::test]
async fn a_web_request_that_is_never_answered_ends_with_the_turn() {
    for (tool, arguments) in [
        ("web_search", json!({"query": "hung"})),
        ("fetch_url", json!({"url": "http://hung.test/"})),
    ] {
        let (fixture, web) = with_web();
        let outcome = ended(fixture.call_with(
            ApprovalMode::Default,
            tool,
            arguments,
            &Recorder::default(),
            &web.hung,
        ))
        .await;
        assert_eq!(outcome.status, ToolStatus::Cancelled, "{tool}");
    }
}

#[tokio::test]
async fn a_memory_is_saved_when_the_user_agrees_and_always_covers_the_session() {
    let fixture = Fixture::new();
    let refused = fixture
        .call(
            ApprovalMode::Default,
            "save_memory",
            json!({"key": "language", "value": "Rust"}),
        )
        .await;
    assert_eq!(
        (refused.status, refused.text.as_str()),
        (ToolStatus::Denied, "Memory change rejected by user.")
    );
    assert!(!fixture.state.path().join("memory.json").exists());

    fixture.answer([Approval::Always]);
    assert_eq!(
        fixture
            .ok(
                "save_memory",
                json!({"key": " language ", "value": "Rust\n"})
            )
            .await,
        "Saved memory: language = Rust"
    );
    assert_eq!(
        fixture
            .ok("delete_memory", json!({"key": "LANGUAGE"}))
            .await,
        "Deleted memory: language"
    );
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1],
        ApprovalRequest::Memory(MemoryRequest::Save {
            key: " language ".to_owned(),
            value: "Rust\n".to_owned(),
        })
    );
    assert_eq!(requests[1].always(), Some(AlwaysScope::Memory));
    assert_eq!(
        fixture
            .ok("delete_memory", json!({"key": "language"}))
            .await,
        "Memory not found: language"
    );
}

#[tokio::test]
async fn memory_is_not_changed_in_plan_mode_and_changed_unasked_in_auto_edit() {
    let fixture = Fixture::new();
    let save = json!({"key": "k", "value": "v"});
    let planned = fixture
        .call(ApprovalMode::Plan, "save_memory", save.clone())
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert_eq!(
        planned.text,
        "Memory not changed: plan mode is read-only. It will be changed after the plan is \
         approved."
    );
    assert!(!fixture.state.path().join("memory.json").exists());

    let saved = fixture
        .call(ApprovalMode::AutoEdit, "save_memory", save)
        .await;
    assert_eq!(saved.text, "Saved memory: k = v");
    let planned_delete = fixture
        .call(ApprovalMode::Plan, "delete_memory", json!({"key": "k"}))
        .await;
    assert_eq!(planned_delete.status, ToolStatus::Denied);
    let stored = fs::read_to_string(fixture.state.path().join("memory.json")).unwrap();
    assert!(stored.contains("\"key\": \"k\""), "{stored}");
    assert!(fixture.requests().is_empty());

    let read_only = Fixture::configured("", MapEnv::new(), Tools::read_only);
    let outcome = read_only
        .call(
            ApprovalMode::Yolo,
            "save_memory",
            json!({"key": "k", "value": "v"}),
        )
        .await;
    assert_eq!(
        outcome.text,
        "Error: save_memory is not available in read-only chat mode"
    );
}

#[tokio::test]
async fn a_memory_the_store_would_refuse_is_an_error_before_anyone_is_asked() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture
            .error("save_memory", json!({"key": "  ", "value": "v"}))
            .await,
        "memory key cannot be empty"
    );
    assert!(
        fixture
            .error("save_memory", json!({"key": "k".repeat(65), "value": "v"}))
            .await
            .starts_with("memory key is 65 characters long")
    );
    assert!(
        fixture
            .error(
                "save_memory",
                json!({"key": "k", "value": "v".repeat(2001)})
            )
            .await
            .starts_with("memory value is 2001 characters long")
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_memory_file_that_does_not_parse_is_reported_and_left_as_it_is() {
    let fixture = Fixture::new();
    let file = fixture.state.path().join("memory.json");
    fs::write(&file, "{ not json").unwrap();
    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "save_memory",
            json!({"key": "k", "value": "v"}),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Error);
    assert!(
        outcome.text.contains("is not a valid memory file"),
        "{}",
        outcome.text
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json");
}

/// Two servers' worth of tools; `lookup` only reads.
pub(super) struct FakeMcp {
    tools: Vec<McpTool>,
    pub(super) calls: Mutex<Vec<(String, Value)>>,
    /// Cancelled once a call that will never be answered is waiting.
    hung: CancellationToken,
}

impl FakeMcp {
    pub(super) fn offering(tools: Vec<McpTool>) -> Arc<FakeMcp> {
        Arc::new(FakeMcp {
            tools,
            calls: Mutex::new(Vec::new()),
            hung: CancellationToken::new(),
        })
    }

    pub(super) fn tool(name: &str, read_only: bool) -> McpTool {
        McpTool {
            name: name.to_owned(),
            description: format!("{name} of the tracker"),
            parameters: json!({"type": "object", "properties": {"id": {"type": "integer"}}}),
            server: "tracker".to_owned(),
            read_only,
        }
    }
}

#[async_trait]
impl McpTools for FakeMcp {
    fn tools(&self) -> Vec<McpTool> {
        self.tools.clone()
    }

    async fn call(
        &self,
        name: &str,
        arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, McpFailure> {
        lock(&self.calls).push((name.to_owned(), arguments));
        match name {
            "lookup" => Ok("issue 7: open".to_owned()),
            "close_issue" => Ok(String::new()),
            "broken" => Err(McpFailure::Tool("no such issue".to_owned())),
            "offline" => Err(McpFailure::Transport("the server exited".to_owned())),
            "slow" => Err(McpFailure::TimedOut),
            "hung" => {
                self.hung.cancel();
                std::future::pending().await
            }
            _ => Err(McpFailure::Cancelled),
        }
    }
}

fn with_mcp(adapt: impl FnOnce(Tools) -> Tools) -> (Fixture, Arc<FakeMcp>) {
    let mcp = FakeMcp::offering(vec![
        FakeMcp::tool("lookup", true),
        FakeMcp::tool("close_issue", false),
        // A registry is to rename these; one that does not must not
        // get a second `read_file` into the request.
        FakeMcp::tool("read_file", true),
        FakeMcp::tool("lookup", true),
        FakeMcp::tool("broken", true),
        FakeMcp::tool("offline", true),
        FakeMcp::tool("slow", true),
        FakeMcp::tool("stopped", true),
        FakeMcp::tool("hung", true),
        FakeMcp::tool("reopen_issue", false),
    ]);
    let fixture = Fixture::configured("", MapEnv::new(), {
        let mcp = mcp.clone();
        |tools| adapt(tools.with_mcp(mcp))
    });
    (fixture, mcp)
}

#[tokio::test]
async fn mcp_tools_follow_the_built_in_ones_once_each_and_only_where_they_can_run() {
    let (fixture, _mcp) = with_mcp(|tools| tools);
    let mcp_names = |mode| -> Vec<String> {
        let offered = fixture.offered(mode);
        let builtin = offered
            .iter()
            .rposition(|name| BUILTIN_TOOLS.contains(&name.as_str()))
            .unwrap();
        offered[builtin + 1..].to_vec()
    };
    let reading = ["lookup", "broken", "offline", "slow", "stopped", "hung"];
    assert_eq!(mcp_names(ApprovalMode::Plan), reading);
    assert_eq!(
        mcp_names(ApprovalMode::Default),
        [
            "lookup",
            "close_issue",
            "broken",
            "offline",
            "slow",
            "stopped",
            "hung",
            "reopen_issue"
        ]
    );
    let definitions = fixture.tools.definitions(ApprovalMode::Default);
    let lookup = definitions
        .iter()
        .find(|tool| tool.name == "lookup")
        .unwrap();
    assert_eq!(lookup.description, "lookup of the tracker");
    assert_eq!(lookup.parameters["properties"]["id"]["type"], "integer");

    let (read_only, _mcp) = with_mcp(Tools::read_only);
    assert_eq!(mcp_names_of(&read_only, ApprovalMode::Yolo), reading);
}

fn mcp_names_of(fixture: &Fixture, mode: ApprovalMode) -> Vec<String> {
    fixture
        .offered(mode)
        .into_iter()
        .filter(|name| !BUILTIN_TOOLS.contains(&name.as_str()))
        .collect()
}

#[tokio::test]
async fn a_read_only_mcp_tool_runs_unasked_and_any_other_is_asked_about() {
    let (fixture, mcp) = with_mcp(|tools| tools);
    for &mode in ApprovalMode::ALL {
        let outcome = fixture.call(mode, "lookup", json!({"id": 7})).await;
        assert_eq!(outcome.text, "issue 7: open", "{mode:?}");
    }
    assert!(fixture.requests().is_empty());

    let planned = fixture
        .call(ApprovalMode::Plan, "close_issue", json!({"id": 7}))
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert_eq!(
        planned.text,
        "MCP tool not run: plan mode is read-only. It will run after the plan is approved."
    );
    let refused = fixture
        .call(ApprovalMode::AutoEdit, "close_issue", json!({"id": 7}))
        .await;
    assert_eq!(refused.text, "MCP tool call rejected by user.");
    assert_eq!(
        fixture.requests()[0].always(),
        Some(AlwaysScope::McpTool("close_issue".to_owned()))
    );
    assert!(
        !lock(&mcp.calls)
            .iter()
            .any(|(name, _)| name == "close_issue")
    );

    fixture.answer([Approval::Always]);
    for _ in 0..2 {
        let closed = fixture
            .call(ApprovalMode::Default, "close_issue", json!({"id": 7}))
            .await;
        assert_eq!(closed.text, "(no output)");
    }
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    let ApprovalRequest::Mcp(request) = &requests[1] else {
        panic!("{:?}", requests[1]);
    };
    assert_eq!(
        (
            request.tool.as_str(),
            request.server.as_str(),
            &request.arguments
        ),
        ("close_issue", "tracker", &json!({"id": 7}))
    );
    assert_eq!(
        requests[1].always(),
        Some(AlwaysScope::McpTool("close_issue".to_owned()))
    );
    assert_eq!(
        lock(&mcp.calls).last().unwrap(),
        &("close_issue".to_owned(), json!({"id": 7}))
    );

    // The answer covers the tool for the session, whichever of the asking
    // modes it was given in and whichever one the session is in later.
    let unasked = fixture
        .call(ApprovalMode::AutoEdit, "close_issue", json!({"id": 7}))
        .await;
    assert_eq!(unasked.text, "(no output)");
    // Another tool of the same server was not covered by it.
    let other = fixture
        .call(ApprovalMode::Default, "reopen_issue", json!({"id": 7}))
        .await;
    assert_eq!(other.text, "MCP tool call rejected by user.");
    assert_eq!(fixture.requests().len(), 3);
    // Plan mode refuses what it refuses, covered or not.
    let planned = fixture
        .call(ApprovalMode::Plan, "close_issue", json!({"id": 7}))
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);

    let yolo = fixture
        .call(ApprovalMode::Yolo, "close_issue", json!({}))
        .await;
    assert_eq!(yolo.status, ToolStatus::Ok);
    assert_eq!(fixture.requests().len(), 3);

    let (fixture, _mcp) = with_mcp(|tools| tools);
    fixture.answer([Approval::Always]);
    for mode in [ApprovalMode::AutoEdit, ApprovalMode::Default] {
        let closed = fixture.call(mode, "close_issue", json!({"id": 7})).await;
        assert_eq!(closed.text, "(no output)", "{mode:?}");
    }
    assert_eq!(fixture.requests().len(), 1);
}

#[tokio::test]
async fn an_mcp_tool_that_changes_things_does_not_run_in_a_read_only_session() {
    let (fixture, mcp) = with_mcp(Tools::read_only);
    let outcome = fixture
        .call(ApprovalMode::Yolo, "close_issue", json!({"id": 7}))
        .await;
    assert_eq!(outcome.status, ToolStatus::Denied);
    assert_eq!(
        outcome.text,
        "Error: close_issue is not available in read-only chat mode"
    );
    assert!(lock(&mcp.calls).is_empty());
    let read = fixture.call(ApprovalMode::Plan, "lookup", json!({})).await;
    assert_eq!(read.status, ToolStatus::Ok);
}

#[tokio::test]
async fn each_way_an_mcp_call_fails_reads_differently() {
    let (fixture, _mcp) = with_mcp(|tools| tools);
    assert_eq!(
        fixture.error("broken", json!({})).await,
        "mcp tracker: call: tool error: no such issue"
    );
    assert_eq!(
        fixture.error("offline", json!({})).await,
        "mcp tracker: the server exited"
    );
    assert_eq!(
        fixture.error("slow", json!({})).await,
        "mcp tracker: the call timed out"
    );
    let stopped = fixture
        .call(ApprovalMode::Default, "stopped", json!({}))
        .await;
    assert_eq!(stopped.status, ToolStatus::Cancelled);
    assert_eq!(
        fixture.error("not_a_tool", json!({})).await,
        "unknown tool not_a_tool"
    );
}

#[tokio::test]
async fn an_mcp_call_that_is_never_answered_ends_with_the_turn() {
    let (fixture, mcp) = with_mcp(|tools| tools);
    let outcome = ended(fixture.call_with(
        ApprovalMode::Default,
        "hung",
        json!({}),
        &Recorder::default(),
        &mcp.hung,
    ))
    .await;
    assert_eq!(outcome.status, ToolStatus::Cancelled);
    assert_eq!(lock(&mcp.calls).len(), 1);
}

#[tokio::test]
async fn an_mcp_tool_named_like_a_built_in_is_not_offered_even_where_the_built_in_is_not() {
    // No web module, so `web_search` and `fetch_url` are not offered, and
    // plan mode offers no tool that writes. A call by any of these names
    // still goes to the built-in, so the server's tool could never run.
    let mcp = FakeMcp::offering(
        [
            "web_search",
            "fetch_url",
            "write_file",
            "save_memory",
            "execute_code",
        ]
        .map(|name| FakeMcp::tool(name, true))
        .into(),
    );
    let fixture = Fixture::configured("", MapEnv::new(), {
        let mcp = mcp.clone();
        |tools| tools.with_mcp(mcp)
    });
    for &mode in ApprovalMode::ALL {
        let definitions = fixture.tools.definitions(mode);
        assert!(
            definitions
                .iter()
                .all(|tool| !tool.description.ends_with("of the tracker")),
            "{mode:?}"
        );
        let names: Vec<_> = definitions.iter().map(|tool| tool.name.as_str()).collect();
        assert!(!names.contains(&"web_search") && !names.contains(&"fetch_url"));
    }
    assert_eq!(
        fixture.offered(ApprovalMode::Plan),
        [
            "read_file",
            "list_directory",
            "search_text",
            "glob",
            "run_command"
        ]
    );
    assert_eq!(
        fixture.error("web_search", json!({"query": "x"})).await,
        "web_search is not available in this session"
    );
    assert!(lock(&mcp.calls).is_empty());
}

#[tokio::test]
async fn a_built_in_name_is_never_routed_to_an_mcp_server() {
    let (fixture, mcp) = with_mcp(|tools| tools);
    fixture.write("a.txt", "local\n");
    let text = fixture.ok("read_file", json!({"path": "a.txt"})).await;
    assert!(text.ends_with("\n\nlocal\n"), "{text}");
    assert!(lock(&mcp.calls).is_empty());
}
