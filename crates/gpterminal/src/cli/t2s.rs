use std::path::PathBuf;

use clap::{Args, ValueEnum};

use super::help::examples;

// `--model` here names the speech model; see `imagine` for how it shares its
// name with the global option.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Read text aloud into an audio file",
    after_help = examples(&[
    "gpterminal t2s \"The build finished without errors.\"",
    "gpterminal t2s --voice cedar --format wav --output hello.wav hello there",
])
)]
pub struct T2sArgs {
    /// Text to speak
    #[arg(required = true, value_name = "TEXT")]
    pub text: Vec<String>,

    /// Speech model [default: the t2s_model setting]
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Voice [default: the t2s_voice setting]
    #[arg(long, value_name = "NAME")]
    pub voice: Option<String>,

    /// How to speak: tone, pace, accent
    #[arg(long, value_name = "TEXT")]
    pub instructions: Option<String>,

    /// Audio format
    #[arg(long, value_enum, default_value_t, ignore_case = true)]
    pub format: AudioFormat,

    /// File to write [default: speech.FORMAT in the working directory]
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Speaking speed, 1.0 being normal
    #[arg(
        long,
        value_name = "FACTOR",
        default_value_t = 1.0,
        value_parser = speed,
        allow_negative_numbers = true
    )]
    pub speed: f64,
}

impl T2sArgs {
    pub fn text(&self) -> String {
        super::joined(&self.text)
    }
}

fn speed(raw: &str) -> Result<f64, String> {
    match raw.trim().parse::<f64>() {
        Ok(factor) if factor.is_finite() && factor > 0.0 => Ok(factor),
        _ => Err("the speed must be a number greater than 0".to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum AudioFormat {
    #[default]
    Mp3,
    Opus,
    Aac,
    Flac,
    Wav,
    Pcm,
}

impl AudioFormat {
    /// The name the speech API knows the format by, which is also the file
    /// extension.
    pub fn as_str(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Opus => "opus",
            AudioFormat::Aac => "aac",
            AudioFormat::Flac => "flac",
            AudioFormat::Wav => "wav",
            AudioFormat::Pcm => "pcm",
        }
    }
}
