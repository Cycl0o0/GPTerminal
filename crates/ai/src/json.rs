//! Getting a JSON value out of what a model wrote.
//!
//! Commands that ask for JSON cannot rely on getting only JSON: models wrap
//! it in a code fence, put a sentence before or after it, or both. Not every
//! provider has a JSON mode, so every caller parses through [`extract`].
//!
//! What is tolerated is what surrounds the value, never what the value is.
//! A reply has one place where its value stands, and a value that is not
//! usable there makes the reply invalid: looking further on, or inside it,
//! finds something the answer quotes or a fragment of it, not the answer.

use serde::de::{DeserializeOwned, IgnoredAny};

#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    /// Nothing in the reply looks like a JSON object or array.
    #[error("the reply contains no JSON")]
    NotFound,
    /// The first thing that looked like JSON does not parse, or is not of
    /// the expected shape.
    #[error("the reply contains invalid JSON: {0}")]
    Invalid(#[source] serde_json::Error),
}

/// Reads the JSON value of `text` as a `T`.
///
/// The value is the whole reply when that is JSON; otherwise the content of
/// the first fenced code block that is JSON; otherwise whatever starts at
/// the first `{` or `[`, with anything after it ignored. The JSON parser
/// reads it, so braces and fences inside strings cannot mislead it.
///
/// Only that one place is read. A value there that is cut off or is not a
/// `T` is [`ExtractError::Invalid`], even when a later value or one nested
/// in it would have been a `T`.
pub fn extract<T: DeserializeOwned>(text: &str) -> Result<T, ExtractError> {
    let text = text.trim();
    let fenced = || {
        fenced_blocks(text)
            .into_iter()
            .map(str::trim)
            .find(|block| is_json(block))
    };
    if let Some(value) = Some(text).filter(|text| is_json(text)).or_else(fenced) {
        return serde_json::from_str(value).map_err(ExtractError::Invalid);
    }
    let start = text.find(['{', '[']).ok_or(ExtractError::NotFound)?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter()
        .next()
        .ok_or(ExtractError::NotFound)?
        .map_err(ExtractError::Invalid)
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<IgnoredAny>(text).is_ok()
}

/// The contents of the fenced code blocks of `text`: whatever stands between
/// a line that opens with three backticks (and any info string) and the next
/// such line.
fn fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut open = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        if !line.trim_start().starts_with("```") {
            continue;
        }
        match open.take() {
            Some(content_start) => blocks.push(&text[content_start..line_start]),
            None => open = Some(offset),
        }
    }
    blocks
}
