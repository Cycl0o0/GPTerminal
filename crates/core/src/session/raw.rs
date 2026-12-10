//! Changing top-level string members of a session file in its own text.
//!
//! Renaming a session must change its name and nothing else. Going through
//! serde would drop every member this build does not know, reorder the
//! keys, and round numbers it cannot hold exactly, so the values are
//! replaced where they stand and every other byte of the file is kept.

use std::ops::Range;

/// One member of the top-level object.
struct Member {
    key: String,
    /// Where the key's opening quote is.
    start: usize,
    value: Range<usize>,
}

/// `json` with each of `members` (name and new value) set to that string:
/// the value replaced where the member exists, the member added in front of
/// the others where it does not. `None` when the top level of `json` is not
/// an object; the caller passes text that has already parsed as a session.
pub(super) fn with_strings(json: &str, members: &[(&str, &str)]) -> Option<String> {
    let (body, found) = top_level(json)?;
    // New members copy what stands between the brace and the first key, a
    // line break with its indentation or nothing at all, so the file keeps
    // its layout.
    let lead = found.first().map_or("", |first| &json[body..first.start]);
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for (name, value) in members {
        let value = serde_json::to_string(value).ok()?;
        match found.iter().find(|member| member.key == *name) {
            Some(member) => edits.push((member.value.clone(), value)),
            None => {
                let key = serde_json::to_string(name).ok()?;
                let comma = if found.is_empty() && edits.is_empty() {
                    ""
                } else {
                    ","
                };
                edits.push((body..body, format!("{lead}{key}: {value}{comma}")));
            }
        }
    }
    // From the end of the text backwards, so no edit moves another's place.
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut edited = json.to_string();
    for (range, text) in edits {
        edited.replace_range(range, &text);
    }
    Some(edited)
}

/// Where the top-level object's body begins, and its members in order.
fn top_level(json: &str) -> Option<(usize, Vec<Member>)> {
    let bytes = json.as_bytes();
    let open = skip_space(bytes, 0);
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let body = open + 1;
    let mut members = Vec::new();
    let mut at = body;
    loop {
        at = skip_space(bytes, at);
        match bytes.get(at)? {
            b'}' => return Some((body, members)),
            b',' => at += 1,
            b'"' => {
                let start = at;
                let key_end = string_end(bytes, at)?;
                let key = serde_json::from_str(&json[start..key_end]).ok()?;
                at = skip_space(bytes, key_end);
                if bytes.get(at) != Some(&b':') {
                    return None;
                }
                at = skip_space(bytes, at + 1);
                let end = value_end(bytes, at)?;
                members.push(Member {
                    key,
                    start,
                    value: at..end,
                });
                at = end;
            }
            _ => return None,
        }
    }
}

fn skip_space(bytes: &[u8], from: usize) -> usize {
    let space = bytes[from.min(bytes.len())..]
        .iter()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count();
    from + space
}

/// The index after the string whose opening quote is at `start`. A
/// backslash always takes the next byte with it, which is enough to never
/// mistake an escaped quote for the closing one.
fn string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut at = start + 1;
    loop {
        match bytes.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
}

/// The index after the value that begins at `start`.
fn value_end(bytes: &[u8], start: usize) -> Option<usize> {
    match bytes.get(start)? {
        b'"' => string_end(bytes, start),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut at = start;
            loop {
                match bytes.get(at)? {
                    b'"' => {
                        at = string_end(bytes, at)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(at + 1);
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
        }
        _ => {
            let length = bytes[start..]
                .iter()
                .take_while(|byte| {
                    !matches!(byte, b',' | b'}' | b']') && !byte.is_ascii_whitespace()
                })
                .count();
            (length > 0).then_some(start + length)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_named_values_change() {
        let json = r#"{
  "kind": "chat",
  "name": "a",
  "big": 12345678901234567890123,
  "fine": 1.0000000000000000001,
  "chat": { "name": "inner", "history": [ { "content": "\"name\": \"x\" } ] \\" } ] }
}"#;
        assert_eq!(
            with_strings(json, &[("name", "b")]).unwrap(),
            json.replace(r#""name": "a""#, r#""name": "b""#)
        );
    }

    #[test]
    fn a_missing_member_is_added_in_the_file_s_own_layout() {
        let pretty = "{\n  \"kind\": \"chat\",\n  \"name\": \"a\"\n}";
        assert_eq!(
            with_strings(pretty, &[("name", "b"), ("requested_name", "my b!")]).unwrap(),
            "{\n  \"requested_name\": \"my b!\",\n  \"kind\": \"chat\",\n  \"name\": \"b\"\n}"
        );
        let compact = r#"{"kind":"chat","name":"a"}"#;
        assert_eq!(
            with_strings(compact, &[("requested_name", "b"), ("name", "b")]).unwrap(),
            r#"{"requested_name": "b","kind":"chat","name":"b"}"#
        );
        assert_eq!(
            with_strings(" {} ", &[("name", "b"), ("requested_name", "c")]).unwrap(),
            r#" {"requested_name": "c","name": "b"} "#
        );
    }

    #[test]
    fn values_of_every_kind_are_stepped_over_and_replaced() {
        let json = r#"{"a":null,"b":[1,{"name":"no"},"]"],"c":{"name":"no"},"name":"esc\"aped","d":-1.5e3,"e":true}"#;
        assert_eq!(
            with_strings(
                json,
                &[("name", "new"), ("a", "was null"), ("d", "was a number")]
            )
            .unwrap(),
            r#"{"a":"was null","b":[1,{"name":"no"},"]"],"c":{"name":"no"},"name":"new","d":"was a number","e":true}"#
        );
    }

    #[test]
    fn the_new_value_is_written_as_json() {
        assert_eq!(
            with_strings(r#"{"name":"a"}"#, &[("name", "say \"hi\"\n")]).unwrap(),
            r#"{"name":"say \"hi\"\n"}"#
        );
    }

    #[test]
    fn text_that_is_not_an_object_is_refused() {
        for text in [
            "",
            "[]",
            "\"name\"",
            "{",
            r#"{"name""#,
            r#"{"name": "#,
            r#"{"a": [1, 2}"#,
        ] {
            assert_eq!(with_strings(text, &[("name", "b")]), None, "{text:?}");
        }
    }
}
