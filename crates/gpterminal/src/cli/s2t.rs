use std::path::PathBuf;

use clap::{Args, ValueEnum};

use super::help::examples;

// `--model` here names the transcription model; see `imagine` for how it
// shares its name with the global option.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Transcribe an audio file or the microphone",
    long_about = "Transcribe an audio file, or the microphone with --mic until Ctrl+C. \
                  You are responsible for having the consent of everyone you record or transcribe.",
    after_help = examples(&[
        "gpterminal s2t meeting.m4a",
        "gpterminal s2t interview.mp3 --format srt --output interview.srt",
        "gpterminal s2t --mic --output notes.txt",
    ])
)]
pub struct S2tArgs {
    /// Audio file to transcribe
    #[arg(
        value_name = "AUDIO_FILE",
        required_unless_present = "mic",
        conflicts_with = "mic"
    )]
    pub audio_file: Option<PathBuf>,

    /// Transcription model [default: the s2t_model setting]
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Language spoken, as a hint (for example en, fr)
    #[arg(long, value_name = "CODE")]
    pub language: Option<String>,

    /// Words or context that help the transcription (names, jargon)
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,

    /// Output format
    #[arg(long, value_enum, default_value_t, ignore_case = true)]
    pub format: TranscriptFormat,

    /// Write the transcript to this file instead of standard output
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Translate the speech into English
    #[arg(long, conflicts_with = "mic")]
    pub translate: bool,

    /// Transcribe the microphone live instead of a file
    #[arg(long)]
    pub mic: bool,

    /// Program that records the microphone (with --mic)
    #[arg(long, value_enum, default_value_t, ignore_case = true)]
    pub recorder: Recorder,

    /// Microphone device or source, as the recorder names it (with --mic)
    #[arg(long, value_name = "NAME")]
    pub device: Option<String>,

    /// Live transcription model (with --mic) [default: the realtime_model setting]
    #[arg(long, value_name = "MODEL")]
    pub session_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum TranscriptFormat {
    #[default]
    Text,
    Json,
    #[value(name = "verbose_json")]
    VerboseJson,
    Srt,
    Vtt,
}

impl TranscriptFormat {
    /// The name the transcription API knows the format by.
    pub fn as_str(self) -> &'static str {
        match self {
            TranscriptFormat::Text => "text",
            TranscriptFormat::Json => "json",
            TranscriptFormat::VerboseJson => "verbose_json",
            TranscriptFormat::Srt => "srt",
            TranscriptFormat::Vtt => "vtt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Recorder {
    /// The first one found that suits this system
    #[default]
    Auto,
    #[value(name = "pw-record")]
    PwRecord,
    Parec,
    Arecord,
    Ffmpeg,
    Sox,
}
