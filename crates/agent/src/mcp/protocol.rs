//! The MCP messages this client sends and what it reads out of the answers.
//!
//! Everything a server sends is untrusted: a field of the wrong type is
//! treated as absent, and nothing here fails on a shape it does not know.

use gpterminal_core::fsutil::head;
use serde_json::{Map, Value, json};

use super::connection::RpcError;

/// The protocol revision this client asks for.
pub(super) const PROTOCOL_VERSION: &str = "2025-06-18";

/// The revisions a server may settle on, oldest first. A server answers
/// `initialize` with the revision it will speak, which is its own latest
/// when it does not know the one asked for; outside this list the two
/// cannot talk.
const ACCEPTED_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", PROTOCOL_VERSION];

/// The JSON-RPC code for a request whose parameters the server rejects,
/// which is what the protocol has a server say to a revision it lacks.
const INVALID_PARAMS: i64 = -32602;

/// What OpenAI accepts as a function description. A longer one fails every
/// request that carries the tool list.
const MAX_DESCRIPTION_CHARS: usize = 1024;

pub(super) fn initialize_params(revision: &str) -> Value {
    json!({
        "protocolVersion": revision,
        "capabilities": {},
        "clientInfo": {"name": "gpterminal", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// The revision to ask for after a server refused `initialize` for `asked`:
/// the newest this client speaks among those the server says it supports,
/// or the oldest, which 3.x asked for, when the server says no more than
/// that the parameters were wrong. `None` when no other revision would mend
/// the refusal.
pub(super) fn revision_to_retry(asked: &str, refusal: &RpcError) -> Option<&'static str> {
    let mut untried = ACCEPTED_VERSIONS
        .iter()
        .copied()
        .filter(|rev| *rev != asked);
    match refusal.data.get("supported").and_then(Value::as_array) {
        Some(supported) => untried
            .rev()
            .find(|revision| supported.iter().any(|listed| listed == revision)),
        None if refusal.code == INVALID_PARAMS => {
            untried.find(|revision| *revision == ACCEPTED_VERSIONS[0])
        }
        None => None,
    }
}

/// Why the answer to `initialize` rules a server out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unusable {
    Revision(String),
    NoTools,
}

pub(super) fn check_initialize(result: &Value) -> Result<(), Unusable> {
    let revision = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !ACCEPTED_VERSIONS.contains(&revision) {
        return Err(Unusable::Revision(revision.to_owned()));
    }
    // Without the capability the server has no `tools/list` to answer.
    match result.pointer("/capabilities/tools") {
        Some(Value::Object(_)) => Ok(()),
        _ => Err(Unusable::NoTools),
    }
}

/// A tool as its server describes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Listed {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub read_only: bool,
}

/// One answer to `tools/list`.
#[derive(Debug, PartialEq)]
pub(super) struct Page {
    pub tools: Vec<Listed>,
    pub next_cursor: Option<String>,
}

pub(super) fn list_params(cursor: Option<&str>) -> Option<Value> {
    cursor.map(|cursor| json!({ "cursor": cursor }))
}

/// Reads one page of tools. `None` when the answer carries no tool list at
/// all; an entry without a name is left out.
pub(super) fn read_tools_page(server: &str, result: &Value) -> Option<Page> {
    let tools = result.get("tools")?.as_array()?;
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned);
    Some(Page {
        tools: tools
            .iter()
            .filter_map(|tool| read_tool(server, tool))
            .collect(),
        next_cursor,
    })
}

fn read_tool(server: &str, tool: &Value) -> Option<Listed> {
    let name = tool.get("name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let described = ["/description", "/title", "/annotations/title"]
        .iter()
        .filter_map(|field| tool.pointer(field)?.as_str())
        .map(str::trim)
        .find(|text| !text.is_empty());
    // Gemini rejects a declaration without a description.
    let description = match described {
        Some(text) => head(text, MAX_DESCRIPTION_CHARS).to_owned(),
        None => format!("The tool `{name}` of the MCP server `{server}`."),
    };
    Some(Listed {
        name: name.to_owned(),
        description,
        schema: arguments_schema(tool.get("inputSchema")),
        read_only: tool.pointer("/annotations/readOnlyHint") == Some(&Value::Bool(true)),
    })
}

/// The schema as the server gave it. Providers want an object schema, so a
/// missing one becomes the schema of a call without arguments and a missing
/// `type` is filled in.
fn arguments_schema(given: Option<&Value>) -> Value {
    match given {
        Some(Value::Object(schema)) => {
            let mut schema = schema.clone();
            schema
                .entry("type")
                .or_insert_with(|| Value::String("object".into()));
            Value::Object(schema)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

/// The arguments object to send, or `None` when the model sent something
/// that is not one. No arguments at all is an empty object: servers that
/// validate against their schema reject `null`.
pub(super) fn call_params(tool: &str, arguments: Value) -> Option<Value> {
    let arguments = match arguments {
        Value::Null => Value::Object(Map::new()),
        Value::Object(fields) => Value::Object(fields),
        _ => return None,
    };
    Some(json!({ "name": tool, "arguments": arguments }))
}

/// Turns the answer to `tools/call` into text: `Ok` is the tool's output,
/// `Err` the message of a tool that reported failure.
pub(super) fn read_call_result(result: &Value) -> Result<String, String> {
    let mut parts = Vec::new();
    let mut has_text = false;
    let blocks = result.get("content").and_then(Value::as_array);
    for block in blocks.into_iter().flatten() {
        let (part, is_text) = read_block(block);
        has_text |= is_text;
        parts.push(part);
    }
    // A tool with an output schema may answer in structured form alone.
    if !has_text && let Some(structured) = result.get("structuredContent") {
        parts.insert(0, structured.to_string());
    }
    let text = parts.join("\n");
    if result.get("isError") == Some(&Value::Bool(true)) {
        return Err(if text.trim().is_empty() {
            "the tool reported an error without a message".to_owned()
        } else {
            text
        });
    }
    Ok(text)
}

/// The text of one content block, and whether it is text the tool wrote. A
/// block this client cannot pass to a model is named instead of dropped, so
/// the model knows something was there.
fn read_block(block: &Value) -> (String, bool) {
    let field = |name: &str| block.get(name).and_then(Value::as_str);
    let kind = field("type").unwrap_or("unknown");
    match kind {
        "text" => (field("text").unwrap_or_default().to_owned(), true),
        "resource" => match block.pointer("/resource/text").and_then(Value::as_str) {
            Some(text) => (text.to_owned(), true),
            None => {
                let uri = block.pointer("/resource/uri").and_then(Value::as_str);
                (placeholder("resource", uri), false)
            }
        },
        "resource_link" => (placeholder("resource link", field("uri")), false),
        "image" | "audio" => (placeholder(kind, field("mimeType")), false),
        other => (placeholder(other, None), false),
    }
}

fn placeholder(kind: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) => format!("[{kind}: {detail}]"),
        None => format!("[{kind} content]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handshake_asks_for_the_current_revision_under_the_program_name() {
        assert_eq!(
            initialize_params(PROTOCOL_VERSION),
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "gpterminal", "version": "4.0.0"},
            })
        );
    }

    #[test]
    fn every_accepted_revision_passes_and_any_other_is_named() {
        for revision in ["2024-11-05", "2025-03-26", "2025-06-18"] {
            let answer = json!({"protocolVersion": revision, "capabilities": {"tools": {}}});
            assert_eq!(check_initialize(&answer), Ok(()), "{revision}");
        }
        let answer = json!({"protocolVersion": "1999-01-01", "capabilities": {"tools": {}}});
        assert_eq!(
            check_initialize(&answer),
            Err(Unusable::Revision("1999-01-01".into()))
        );
        assert_eq!(
            check_initialize(&json!({"capabilities": {"tools": {}}})),
            Err(Unusable::Revision(String::new()))
        );
    }

    #[test]
    fn a_refused_revision_is_followed_by_one_the_server_has() {
        let refusal = |code: i64, data: Value| RpcError {
            code,
            message: "Unsupported protocol version".into(),
            data,
        };
        let newest = PROTOCOL_VERSION;

        // The newest revision both sides speak, whatever order it is listed in.
        let listed = refusal(
            -32602,
            json!({"supported": ["2024-11-05", "2025-03-26", "1999-01-01"], "requested": newest}),
        );
        assert_eq!(revision_to_retry(newest, &listed), Some("2025-03-26"));
        // Never the one that was just refused.
        let same = refusal(-32602, json!({"supported": [newest, "2024-11-05"]}));
        assert_eq!(revision_to_retry(newest, &same), Some("2024-11-05"));
        // A server that names none this client speaks cannot be talked to.
        let foreign = refusal(-32602, json!({"supported": ["1999-01-01"]}));
        assert_eq!(revision_to_retry(newest, &foreign), None);

        // Without a list, the oldest is the one 3.x asked for.
        let bare = refusal(-32602, Value::Null);
        assert_eq!(revision_to_retry(newest, &bare), Some("2024-11-05"));
        assert_eq!(revision_to_retry("2024-11-05", &bare), None);
        // Another kind of refusal is not about the revision.
        let other = refusal(-32000, json!({"reason": "no API key"}));
        assert_eq!(revision_to_retry(newest, &other), None);
    }

    #[test]
    fn a_server_without_the_tools_capability_is_ruled_out() {
        let answer = json!({"protocolVersion": "2025-06-18", "capabilities": {"prompts": {}}});
        assert_eq!(check_initialize(&answer), Err(Unusable::NoTools));
        let answer = json!({"protocolVersion": "2025-06-18"});
        assert_eq!(check_initialize(&answer), Err(Unusable::NoTools));
    }

    #[test]
    fn a_page_keeps_the_order_the_cursor_and_the_read_only_mark() {
        let page = read_tools_page(
            "files",
            &json!({
                "tools": [
                    {"name": "stat", "description": "File facts", "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}}, "annotations": {"readOnlyHint": true}},
                    {"name": "remove", "description": "Deletes", "annotations": {"readOnlyHint": false, "destructiveHint": true}},
                ],
                "nextCursor": "page-2",
            }),
        )
        .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
        assert_eq!(
            page.tools,
            vec![
                Listed {
                    name: "stat".into(),
                    description: "File facts".into(),
                    schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                    read_only: true,
                },
                Listed {
                    name: "remove".into(),
                    description: "Deletes".into(),
                    schema: json!({"type": "object", "properties": {}}),
                    read_only: false,
                },
            ]
        );
    }

    #[test]
    fn a_read_only_mark_of_the_wrong_type_does_not_count() {
        let page = read_tools_page(
            "s",
            &json!({"tools": [{"name": "a", "annotations": {"readOnlyHint": "true"}}]}),
        )
        .unwrap();
        assert!(!page.tools[0].read_only);
    }

    #[test]
    fn entries_without_a_name_are_left_out_and_an_empty_cursor_ends_the_list() {
        let page = read_tools_page(
            "s",
            &json!({"tools": [{"description": "nameless"}, {"name": "  "}, {"name": 7}, {"name": "kept"}], "nextCursor": ""}),
        )
        .unwrap();
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.tools.len(), 1);
        assert_eq!(page.tools[0].name, "kept");
    }

    #[test]
    fn an_answer_without_a_tool_list_is_not_a_page() {
        assert_eq!(read_tools_page("s", &json!({})), None);
        assert_eq!(read_tools_page("s", &json!({"tools": "none"})), None);
    }

    #[test]
    fn a_missing_description_falls_back_to_the_title_and_then_names_the_server() {
        let page = read_tools_page(
            "notes",
            &json!({"tools": [
                {"name": "a", "title": "Adds a note"},
                {"name": "b", "description": "  ", "annotations": {"title": "Lists notes"}},
                {"name": "c"},
            ]}),
        )
        .unwrap();
        let descriptions: Vec<_> = page.tools.iter().map(|t| t.description.as_str()).collect();
        assert_eq!(
            descriptions,
            [
                "Adds a note",
                "Lists notes",
                "The tool `c` of the MCP server `notes`."
            ]
        );
    }

    #[test]
    fn a_description_is_cut_to_what_every_provider_accepts() {
        let long = "é".repeat(3000);
        let page =
            read_tools_page("s", &json!({"tools": [{"name": "a", "description": long}]})).unwrap();
        assert_eq!(page.tools[0].description.chars().count(), 1024);
    }

    #[test]
    fn a_schema_without_a_type_gets_one_and_keeps_the_rest() {
        let page = read_tools_page(
            "s",
            &json!({"tools": [
                {"name": "a", "inputSchema": {"properties": {"n": {"type": "integer"}}, "required": ["n"]}},
                {"name": "b", "inputSchema": null},
                {"name": "c", "inputSchema": "anything"},
            ]}),
        )
        .unwrap();
        assert_eq!(
            page.tools[0].schema,
            json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]})
        );
        assert_eq!(
            page.tools[1].schema,
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            page.tools[2].schema,
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn the_cursor_is_only_sent_when_there_is_one() {
        assert_eq!(list_params(None), None);
        assert_eq!(list_params(Some("c1")), Some(json!({"cursor": "c1"})));
    }

    #[test]
    fn missing_arguments_are_sent_as_an_empty_object() {
        assert_eq!(
            call_params("list", Value::Null),
            Some(json!({"name": "list", "arguments": {}}))
        );
    }

    #[test]
    fn arguments_reach_the_server_unchanged() {
        let arguments =
            json!({"id": 9_007_199_254_740_993_u64, "nested": {"keep": [1, 2.5, null]}});
        let params = call_params("get", arguments.clone()).unwrap();
        assert_eq!(params["arguments"], arguments);
        assert!(params.to_string().contains("9007199254740993"));
    }

    #[test]
    fn arguments_that_are_not_an_object_are_refused() {
        assert_eq!(call_params("t", json!([1, 2])), None);
        assert_eq!(call_params("t", json!("text")), None);
    }

    #[test]
    fn text_blocks_are_joined_by_newlines() {
        let result =
            json!({"content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]});
        assert_eq!(read_call_result(&result), Ok("one\ntwo".into()));
    }

    #[test]
    fn a_failed_tool_is_an_error_with_its_own_message() {
        let result =
            json!({"content": [{"type": "text", "text": "no such issue"}], "isError": true});
        assert_eq!(read_call_result(&result), Err("no such issue".into()));
        assert_eq!(
            read_call_result(&json!({"content": [], "isError": true})),
            Err("the tool reported an error without a message".into())
        );
    }

    #[test]
    fn blocks_that_are_not_text_are_named_instead_of_dropped() {
        let result = json!({"content": [
            {"type": "image", "data": "aGk=", "mimeType": "image/png"},
            {"type": "audio", "data": "aGk=", "mimeType": "audio/wav"},
            {"type": "resource", "resource": {"uri": "file:///a.bin", "blob": "aGk="}},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "embedded text"}},
            {"type": "resource_link", "uri": "file:///b.txt", "name": "b"},
            {"type": "hologram"},
            {"text": "typeless"},
        ]});
        assert_eq!(
            read_call_result(&result),
            Ok("[image: image/png]\n[audio: audio/wav]\n[resource: file:///a.bin]\nembedded text\n[resource link: file:///b.txt]\n[hologram content]\n[unknown content]".into())
        );
    }

    #[test]
    fn structured_content_stands_in_when_there_is_no_text() {
        let structured = json!({"structuredContent": {"temperature": 21.5}});
        assert_eq!(
            read_call_result(&structured),
            Ok(r#"{"temperature":21.5}"#.into())
        );
        let with_image = json!({
            "content": [{"type": "image", "mimeType": "image/png", "data": ""}],
            "structuredContent": {"ok": true},
        });
        assert_eq!(
            read_call_result(&with_image),
            Ok("{\"ok\":true}\n[image: image/png]".into())
        );
    }

    #[test]
    fn structured_content_is_not_repeated_beside_its_text_form() {
        let result = json!({
            "content": [{"type": "text", "text": "{\"ok\":true}"}],
            "structuredContent": {"ok": true},
        });
        assert_eq!(read_call_result(&result), Ok("{\"ok\":true}".into()));
    }

    #[test]
    fn an_answer_of_an_unknown_shape_is_empty_output() {
        assert_eq!(read_call_result(&json!({})), Ok(String::new()));
        assert_eq!(
            read_call_result(&json!({"content": "text"})),
            Ok(String::new())
        );
    }
}
