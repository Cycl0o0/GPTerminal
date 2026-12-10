//! `s2t`: speech to text, from an audio file or live from the microphone.

mod file;
mod live;
mod recorder;

use std::process::ExitCode;

use gpterminal_core::Failure;

use crate::cli::s2t::S2tArgs;
use crate::context::Ctx;

pub async fn run(ctx: &Ctx, args: &S2tArgs) -> anyhow::Result<ExitCode> {
    match (&args.audio_file, args.mic) {
        (None, true) => live::listen(ctx, args).await,
        (Some(audio), false) => file::transcribe(ctx, args, audio).await,
        // The argument rules let neither through; this keeps the match
        // honest without a panic.
        _ => Err(Failure::usage("name an audio file, or pass `--mic`").into()),
    }
}
