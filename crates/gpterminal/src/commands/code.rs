//! `gpterminal code`: a coding conversation in the current project, in the
//! full-screen UI or the inline REPL. With standard input that is not a
//! terminal, the REPL takes one message a line from it.

use std::process::ExitCode;

use gpterminal_agent::engine::Mode;

use super::chat::interactive::{Opening, Start, converse};
use crate::cli::code::CodeArgs;
use crate::context::Ctx;

pub async fn run(ctx: &Ctx, args: &CodeArgs) -> anyhow::Result<ExitCode> {
    let mut settings = ctx.settings.clone();
    if let Some(mode) = args.approval {
        settings = settings.with_approval_mode(mode);
    }
    if let Some(effort) = args.effort {
        settings = settings.with_effort(effort);
    }
    converse(
        ctx,
        Opening {
            mode: Mode::Code,
            settings,
            start: Start::Named(args.session.clone()),
            inline: args.inline,
        },
    )
    .await
}
