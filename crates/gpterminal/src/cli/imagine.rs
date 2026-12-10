use std::path::PathBuf;

use clap::Args;

use super::help::examples;

// `--model` here names the image model. It shares its name with the global
// option on purpose: clap lets a command's own argument stand in for the
// global one, and the chat model plays no part in this command.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Generate images from a description",
    after_help = examples(&[
    "gpterminal imagine \"a lighthouse at dusk, watercolour\"",
    "gpterminal imagine --n 2 --size 1536x1024 --output art/ a tidy desk seen from above",
])
)]
pub struct ImagineArgs {
    /// What the image shows
    #[arg(required = true, value_name = "PROMPT")]
    pub prompt: Vec<String>,

    /// Image model [default: the image_model setting]
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Image size, for example 1024x1024 [default: the image_size setting]
    #[arg(long, value_name = "WIDTHxHEIGHT")]
    pub size: Option<String>,

    /// Number of images
    #[arg(
        long,
        value_name = "N",
        default_value_t = 1,
        value_parser = super::at_least_one,
        allow_negative_numbers = true
    )]
    pub n: u32,

    /// Directory to write the images to
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub output: PathBuf,
}

impl ImagineArgs {
    pub fn prompt(&self) -> String {
        super::joined(&self.prompt)
    }
}
