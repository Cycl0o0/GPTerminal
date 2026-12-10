//! What an assistant turn needs back that its text and tool calls do not
//! hold: the thinking blocks with their signatures, and the order in which
//! the blocks of the turn arrived.
//!
//! The API checks thinking blocks when they return. They must be the ones it
//! sent, whole and in place, so the turn is rebuilt block for block: the
//! stored layout says where each thinking block, text block and tool call
//! sat, and the text and the calls themselves come from the message, where
//! redaction reaches them.

use std::ops::Range;

use gpterminal_core::settings::ProviderKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::Message;

/// Put between the text blocks of one response as they are streamed, so two
/// blocks do not run together on screen, and taken out again when the turn
/// is split back into its blocks.
pub(super) const TEXT_SEPARATOR: &str = "\n\n";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TurnState {
    pub blocks: Vec<StateBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum StateBlock {
    /// `thinking` is the summary, and is empty when none was requested: the
    /// reasoning itself travels in `signature`.
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    /// A text block of `len` bytes. The text is the message's.
    Text {
        len: usize,
    },
    /// The next tool call of the message.
    ToolUse,
}

/// Where the text of a turn goes when it is rebuilt.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TextSpans {
    /// One byte range of the message text per `Text` block, in order.
    pub blocks: Vec<Range<usize>>,
    /// Text that arrived after the last recorded block: the turn was
    /// stopped while a further text block was streaming.
    pub rest: Range<usize>,
}

impl TurnState {
    /// The state stored with `message`, if this provider wrote it in a form
    /// this version reads.
    pub(super) fn of(message: &Message) -> Option<TurnState> {
        let data = message.state_for(ProviderKind::Anthropic)?;
        TurnState::deserialize(data).ok()
    }

    /// The form stored with the message. Strings and lengths always
    /// serialise; were that ever to fail, the null written instead is read
    /// back as "no state".
    pub(super) fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// True when the turn is at most one text block followed by tool calls.
    /// That is what a message without state is rebuilt as, so there is
    /// nothing to store.
    pub(super) fn is_plain(&self) -> bool {
        self.blocks
            .iter()
            .enumerate()
            .all(|(index, block)| match block {
                StateBlock::ToolUse => true,
                StateBlock::Text { .. } => index == 0,
                StateBlock::Thinking { .. } | StateBlock::RedactedThinking { .. } => false,
            })
    }

    /// Cuts the text of the message into the text blocks it was received as.
    ///
    /// The text may no longer be what was received: redaction masks secrets
    /// before a request is built, and a stopped turn is stored as far as it
    /// got. When the recorded lengths do not fit, the whole text goes where
    /// the first text block was. That turn then differs from the original,
    /// which is all that can be done for text that did change.
    pub(super) fn split_text(&self, text: &str) -> TextSpans {
        self.exact_spans(text).unwrap_or_else(|| {
            let texts = self
                .blocks
                .iter()
                .filter(|block| matches!(block, StateBlock::Text { .. }))
                .count();
            let mut blocks = vec![text.len()..text.len(); texts];
            match blocks.first_mut() {
                Some(first) => {
                    *first = 0..text.len();
                    TextSpans {
                        blocks,
                        rest: text.len()..text.len(),
                    }
                }
                None => TextSpans {
                    blocks,
                    rest: 0..text.len(),
                },
            }
        })
    }

    fn exact_spans(&self, text: &str) -> Option<TextSpans> {
        let mut blocks = Vec::new();
        let mut cursor = 0;
        for block in &self.blocks {
            let StateBlock::Text { len } = block else {
                continue;
            };
            if !blocks.is_empty() {
                text.get(cursor..)?.strip_prefix(TEXT_SEPARATOR)?;
                cursor += TEXT_SEPARATOR.len();
            }
            let end = cursor.checked_add(*len)?;
            // `get` refuses a range that leaves the text or splits a character.
            text.get(cursor..end)?;
            blocks.push(cursor..end);
            cursor = end;
        }
        let mut rest = cursor..text.len();
        if !blocks.is_empty() && !rest.is_empty() {
            text[rest.clone()].strip_prefix(TEXT_SEPARATOR)?;
            rest.start += TEXT_SEPARATOR.len();
        }
        Some(TextSpans { blocks, rest })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::ProviderState;

    fn text(len: usize) -> StateBlock {
        StateBlock::Text { len }
    }

    fn thinking() -> StateBlock {
        StateBlock::Thinking {
            thinking: String::new(),
            signature: "sig".into(),
        }
    }

    fn state(blocks: Vec<StateBlock>) -> TurnState {
        TurnState { blocks }
    }

    #[test]
    fn the_stored_form_names_each_block_by_type() {
        let stored = state(vec![
            thinking(),
            StateBlock::RedactedThinking {
                data: "opaque".into(),
            },
            text(5),
            StateBlock::ToolUse,
        ])
        .to_value();
        assert_eq!(
            stored,
            json!({"blocks": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "len": 5},
                {"type": "tool_use"},
            ]})
        );
    }

    #[test]
    fn state_is_read_back_only_from_this_provider_and_only_when_understood() {
        let stored = state(vec![thinking(), text(2)]);
        let with = |provider, data| Message {
            provider_state: Some(ProviderState::new(provider, data)),
            ..Message::assistant("hi")
        };
        assert_eq!(
            TurnState::of(&with(ProviderKind::Anthropic, stored.to_value())),
            Some(stored.clone())
        );
        assert_eq!(
            TurnState::of(&with(ProviderKind::Gemini, stored.to_value())),
            None
        );
        assert_eq!(
            TurnState::of(&with(
                ProviderKind::Anthropic,
                json!({"blocks": [{"type": "hologram"}]})
            )),
            None
        );
        assert_eq!(TurnState::of(&Message::assistant("hi")), None);
    }

    #[test]
    fn only_a_turn_with_thinking_or_split_text_needs_state() {
        assert!(state(vec![]).is_plain());
        assert!(state(vec![text(3), StateBlock::ToolUse, StateBlock::ToolUse]).is_plain());
        assert!(state(vec![StateBlock::ToolUse]).is_plain());
        assert!(!state(vec![thinking(), text(3)]).is_plain());
        assert!(!state(vec![text(3), text(4)]).is_plain());
        assert!(!state(vec![StateBlock::ToolUse, text(4)]).is_plain());
        assert!(!state(vec![StateBlock::RedactedThinking { data: "d".into() }]).is_plain());
    }

    #[test]
    fn text_is_cut_back_into_the_blocks_it_arrived_as() {
        let spans = state(vec![text(5), thinking(), text(5)]).split_text("first\n\nlater");
        assert_eq!(spans.blocks, [0..5, 7..12]);
        assert!(spans.rest.is_empty());
    }

    #[test]
    fn text_after_the_last_recorded_block_is_kept_apart() {
        let stopped = "first\n\nsecond bl";
        let spans = state(vec![text(5), StateBlock::ToolUse]).split_text(stopped);
        assert_eq!(spans.blocks.len(), 1);
        assert_eq!(&stopped[spans.blocks[0].clone()], "first");
        assert_eq!(&stopped[spans.rest], "second bl");

        let spans = state(vec![thinking()]).split_text("partial");
        assert!(spans.blocks.is_empty());
        assert_eq!(spans.rest, 0..7);
    }

    #[test]
    fn text_that_no_longer_fits_goes_where_the_first_block_was() {
        let masked = "key «REDACTED» and more";
        for layout in [
            vec![text(4), text(9)],
            vec![text(500)],
            // Would cut the mask's first character in half.
            vec![text(5), text(3)],
            // Fits, but the blocks are not separated.
            vec![text(3), text(3)],
        ] {
            let spans = state(layout.clone()).split_text(masked);
            assert_eq!(spans.blocks[0], 0..masked.len(), "{layout:?}");
            assert!(spans.blocks[1..].iter().all(Range::is_empty), "{layout:?}");
            assert!(spans.rest.is_empty(), "{layout:?}");
        }
    }
}
