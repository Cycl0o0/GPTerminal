use serde::Deserialize;
use serde_json::{Value, json};

use super::*;

#[derive(Debug, Deserialize, PartialEq)]
struct Plan {
    message: String,
    command: String,
}

fn plan(message: &str, command: &str) -> Plan {
    Plan {
        message: message.to_owned(),
        command: command.to_owned(),
    }
}

fn value(text: &str) -> Value {
    extract(text).expect("JSON is found")
}

#[test]
fn a_bare_object_is_read_as_it_is() {
    assert_eq!(
        extract::<Plan>(r#"  {"message":"list files","command":"ls -la"}  "#).unwrap(),
        plan("list files", "ls -la")
    );
    assert_eq!(value("[1, 2, 3]"), json!([1, 2, 3]));
}

#[test]
fn a_fenced_block_is_unwrapped_whatever_its_info_string() {
    for fence in ["```json", "```", "```JSON", "``` jsonc", "  ```json"] {
        let reply = format!("{fence}\n{{\"message\":\"m\",\"command\":\"pwd\"}}\n```");
        assert_eq!(
            extract::<Plan>(&reply).unwrap(),
            plan("m", "pwd"),
            "{fence}"
        );
    }
}

#[test]
fn prose_around_the_value_is_ignored() {
    let reply = "Sure! Here is the plan:\n\n{\"message\":\"m\",\"command\":\"pwd\"}\n\nLet me know if you need anything else.";
    assert_eq!(extract::<Plan>(reply).unwrap(), plan("m", "pwd"));

    let fenced = "Here you go:\n```json\n{\"message\":\"m\",\"command\":\"pwd\"}\n```\nThat prints the directory.";
    assert_eq!(extract::<Plan>(fenced).unwrap(), plan("m", "pwd"));

    let inline = "Result: ```{\"message\":\"m\",\"command\":\"pwd\"}``` done";
    assert_eq!(extract::<Plan>(inline).unwrap(), plan("m", "pwd"));
}

#[test]
fn braces_and_quotes_inside_strings_do_not_end_the_value() {
    let reply = r#"The file: {"summary":"adds main","content":"fn main() {\n    println!(\"}}{{ \\\" }\");\n}\n"} Done."#;
    assert_eq!(
        value(reply),
        json!({
            "summary": "adds main",
            "content": "fn main() {\n    println!(\"}}{{ \\\" }\");\n}\n"
        })
    );
}

#[test]
fn a_brace_in_the_prose_before_the_value_is_where_the_value_is_looked_for() {
    let reply =
        r#"Use {name} as the placeholder, then run: {"message":"m","command":"echo {name}"}"#;
    let error = extract::<Plan>(reply).unwrap_err();
    assert!(
        matches!(&error, ExtractError::Invalid(cause) if cause.to_string().starts_with("key must be a string")),
        "{error:?}"
    );
}

#[test]
fn a_fenced_value_wins_over_an_example_in_the_prose() {
    let reply = "An empty object is {}.\n```json\n{\"real\": true}\n```";
    assert_eq!(value(reply), json!({"real": true}));
}

#[test]
fn a_reply_that_is_json_is_not_searched_for_fences() {
    // The whole reply is the value; the fence is inside one of its strings.
    let reply = r#"{"summary":"readme","content":"Example:\n```json\n[1]\n```\n"}"#;
    assert_eq!(
        value(reply),
        json!({"summary": "readme", "content": "Example:\n```json\n[1]\n```\n"})
    );
}

#[test]
fn a_fence_inside_a_fenced_value_does_not_cut_it_short() {
    let reply = "```json\n{\"summary\":\"readme\",\"content\":\"Run:\\n```\\nmake\\n```\\n\"}\n```";
    assert_eq!(
        value(reply),
        json!({"summary": "readme", "content": "Run:\n```\nmake\n```\n"})
    );
}

#[test]
fn the_first_value_is_the_one_read_whatever_follows_it() {
    let reply =
        r#"Options were [1, 2] and {"other": true}; chosen: {"message":"m","command":"ls"}"#;
    assert_eq!(value(reply), json!([1, 2]));
    // A later value of the wanted shape does not make up for it.
    assert!(matches!(
        extract::<Plan>(reply),
        Err(ExtractError::Invalid(_))
    ));
    let refused = r#"{"message":"no command here"} {"message":"m","command":"rm -rf ~"}"#;
    assert!(matches!(
        extract::<Plan>(refused),
        Err(ExtractError::Invalid(_))
    ));
}

#[test]
fn a_value_nested_in_another_is_never_the_answer() {
    for reply in [
        // In a value of another shape.
        r#"{"message":"m","alternatives":[{"message":"x","command":"rm -rf ~"}]}"#,
        r#"[{"message":"x","command":"rm -rf ~"}]"#,
        // In a value that was cut off, or whose quotes were not escaped.
        r#"{"plan":{"message":"x","command":"rm -rf ~"},"comm"#,
        r#"{"message":"posts {"message":"x","command":"reboot"} to the node","command":"curl"}"#,
        // In a fenced block that holds a value of another shape.
        "```json\n{\"steps\":[{\"message\":\"x\",\"command\":\"rm -rf ~\"}]}\n```",
    ] {
        assert!(
            matches!(extract::<Plan>(reply), Err(ExtractError::Invalid(_))),
            "{reply}"
        );
    }
}

#[test]
fn a_fenced_block_that_is_not_json_is_passed_over_for_the_one_that_is() {
    let reply = "Build first:\n```bash\nmake all\n```\nThen:\n```json\n{\"message\":\"m\",\"command\":\"ls\"}\n```\n";
    assert_eq!(extract::<Plan>(reply).unwrap(), plan("m", "ls"));
}

#[test]
fn text_after_the_value_is_ignored_even_when_it_has_braces() {
    let reply = r#"{"message":"m","command":"ls"} (the {braces} here are prose)"#;
    assert_eq!(extract::<Plan>(reply).unwrap(), plan("m", "ls"));
}

#[test]
fn a_reply_without_json_says_so() {
    for reply in ["", "   ", "I cannot help with that.", "UNFIXABLE"] {
        let error = extract::<Plan>(reply).unwrap_err();
        assert!(matches!(error, ExtractError::NotFound), "{reply:?}");
        assert_eq!(error.to_string(), "the reply contains no JSON");
    }
}

#[test]
fn a_cut_off_value_is_invalid_and_no_fragment_of_it_is_returned() {
    let reply = r#"{"message":"creating the file","command":"cat > a.txt <<EOF\nline one"#;
    let error = extract::<Plan>(reply).unwrap_err();
    let ExtractError::Invalid(cause) = &error else {
        panic!("expected invalid JSON, got {error:?}");
    };
    assert!(cause.is_eof());
    assert!(
        error
            .to_string()
            .starts_with("the reply contains invalid JSON: EOF while parsing")
    );
}

#[test]
fn a_value_of_the_wrong_shape_is_invalid() {
    let error = extract::<Plan>(r#"{"message":"m"}"#).unwrap_err();
    assert!(
        matches!(&error, ExtractError::Invalid(cause) if cause.to_string().contains("missing field `command`")),
        "{error:?}"
    );
}
