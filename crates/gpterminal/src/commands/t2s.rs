//! `t2s`: a text read aloud into an audio file.
//!
//! The models of OpenAI's speech endpoint go there, or to a compatible
//! server. The `gpt-realtime` models, which take their place when OpenAI
//! shuts that endpoint down, speak over the Realtime API instead and give
//! uncompressed audio, which is written as WAV (or raw PCM when asked).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context as _;
use clap::ValueEnum as _;
use gpterminal_ai::Realtime;
use gpterminal_ai::media::{SpeechFormat, SpeechRequest};
use gpterminal_ai::realtime::{self, Speech};
use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::usage::TokenUsage;
use gpterminal_core::{Failure, UsageSink as _};
use gpterminal_ui::components::{Spinner, Status};

use super::imagine::{chosen, media, print_saved, writable_file};
use crate::cli::t2s::{AudioFormat, T2sArgs};
use crate::context::Ctx;

pub async fn run(ctx: &Ctx, args: &T2sArgs) -> anyhow::Result<ExitCode> {
    let text = args.text();
    if text.trim().is_empty() {
        return Err(Failure::usage("the text to speak is empty").into());
    }
    let model = chosen(args.model.as_deref()).unwrap_or(ctx.settings.t2s_model());
    let voice = chosen(args.voice.as_deref()).unwrap_or(ctx.settings.t2s_voice());
    let instructions = chosen(args.instructions.as_deref());

    let realtime = speaks_over_realtime(model);
    let format = match realtime {
        true => realtime_format(model, args.format)?,
        false => args.format.as_str(),
    };
    let path = output_path(args.output.as_deref(), format);
    if realtime {
        named_for(&path, model, format)?;
    }
    writable_file(&path)?;

    let audio = if realtime {
        if format != args.format.as_str() {
            ctx.term.err().show(&Status::info(format!(
                "{model} speaks uncompressed audio: writing {}",
                format.to_uppercase()
            )))?;
        }
        let speech = {
            let _spinner = Spinner::start(&ctx.term, format!("reading aloud with {model}"));
            speak(ctx, model, &text, voice, args.speed, instructions).await?
        };
        match format {
            "wav" => wav(&speech.pcm)?,
            _ => speech.pcm,
        }
    } else {
        let request = SpeechRequest {
            input: text,
            model: Some(model.to_owned()),
            voice: Some(voice.to_owned()),
            instructions: instructions.map(str::to_owned),
            format: speech_format(args.format),
            speed: args.speed,
        };
        let _spinner = Spinner::start(&ctx.term, format!("generating speech with {model}"));
        media(ctx)?
            .synthesize(&request, &ctx.interrupts.token())
            .await?
    };

    fsutil::write_atomic(&path, &audio, Access::Keep)
        .with_context(|| format!("cannot write the audio to {}", path.display()))?;
    print_saved(&ctx.term.out(), &path)?;
    Ok(ExitCode::SUCCESS)
}

/// The Realtime models. They are not models of the speech endpoint, which
/// OpenAI's own server refuses them on; a compatible server that serves
/// them speaks the Realtime API too.
fn speaks_over_realtime(model: &str) -> bool {
    model.starts_with("gpt-realtime")
}

/// What a Realtime model's audio is written as. It arrives as PCM, which is
/// all the formats but WAV and PCM would need an encoder for; MP3, the
/// format asked for when none was named, becomes WAV.
fn realtime_format(model: &str, asked: AudioFormat) -> Result<&'static str, Failure> {
    match asked {
        AudioFormat::Mp3 | AudioFormat::Wav => Ok("wav"),
        AudioFormat::Pcm => Ok("pcm"),
        AudioFormat::Opus | AudioFormat::Aac | AudioFormat::Flac => Err(Failure::new(format!(
            "{model} speaks uncompressed audio and cannot write {}",
            asked.as_str()
        ))
        .with_hint("use `--format wav` or `--format pcm`")),
    }
}

/// Refuses to write a Realtime model's audio under the name of another
/// format, as `--output hello.mp3` holding WAV would be: a player that goes
/// by the name cannot open it. A name without such an extension is taken.
fn named_for(path: &Path, model: &str, format: &str) -> Result<(), Failure> {
    let Some(extension) = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return Ok(());
    };
    let names_another_format = extension != format
        && AudioFormat::value_variants()
            .iter()
            .any(|known| known.as_str() == extension);
    if !names_another_format {
        return Ok(());
    }
    Err(Failure::new(format!(
        "{} is named for {} audio, and {model} writes {}",
        path.display(),
        extension.to_uppercase(),
        format.to_uppercase()
    ))
    .with_hint(format!(
        "name the file {}",
        path.with_extension(format).display()
    )))
}

/// One Realtime session that reads `text` aloud. The session holds no
/// usage tracker, so the budget is checked and the call recorded here.
async fn speak(
    ctx: &Ctx,
    model: &str,
    text: &str,
    voice: &str,
    speed: f64,
    instructions: Option<&str>,
) -> anyhow::Result<Speech> {
    ctx.usage.check_budget()?;
    let request = realtime::SpeechRequest {
        model,
        text,
        voice,
        speed,
        instructions,
    };
    let speech = Realtime::from_settings(&ctx.settings, ctx.redactor.clone())
        .speak(&request, ctx.interrupts.token())
        .await?;
    // Text and audio tokens are recorded as one count: the price table
    // knows no Realtime model, so the call is priced only by a
    // `model_prices` entry, and nearly all of it is audio output.
    let tokens = speech
        .usage
        .map(|usage| {
            let (text, audio) = (usage.text, usage.audio);
            TokenUsage {
                input: text.input + audio.input,
                cached_input: text.cached_input + audio.cached_input,
                cache_write: 0,
                output: text.output + audio.output,
            }
        })
        .unwrap_or_default();
    ctx.usage
        .record(model, tokens, ctx.settings.t2s_endpoint_kind());
    Ok(speech)
}

fn speech_format(format: AudioFormat) -> SpeechFormat {
    match format {
        AudioFormat::Mp3 => SpeechFormat::Mp3,
        AudioFormat::Opus => SpeechFormat::Opus,
        AudioFormat::Aac => SpeechFormat::Aac,
        AudioFormat::Flac => SpeechFormat::Flac,
        AudioFormat::Wav => SpeechFormat::Wav,
        AudioFormat::Pcm => SpeechFormat::Pcm,
    }
}

/// `--output`, or `speech.<format>` in the working directory as in 3.x.
fn output_path(output: Option<&Path>, format: &str) -> PathBuf {
    match output.filter(|path| !path.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from(format!("speech.{format}")),
    }
}

/// `pcm` (16-bit mono at the Realtime API's rate) as a WAV file.
fn wav(pcm: &[u8]) -> Result<Vec<u8>, Failure> {
    const HEADER: usize = 44;
    const CHANNELS: u16 = 1;
    const BITS: u16 = 16;
    let block_align = CHANNELS * BITS / 8;
    let byte_rate = realtime::SAMPLE_RATE * u32::from(block_align);
    let too_long = || Failure::new("the speech is too long for a WAV file: use `--format pcm`");
    let data_size = u32::try_from(pcm.len()).map_err(|_| too_long())?;
    let riff_size = data_size.checked_add(36).ok_or_else(too_long)?;

    let mut file = Vec::with_capacity(HEADER + pcm.len());
    file.extend_from_slice(b"RIFF");
    file.extend_from_slice(&riff_size.to_le_bytes());
    file.extend_from_slice(b"WAVEfmt ");
    file.extend_from_slice(&16u32.to_le_bytes());
    // Format 1 is integer PCM.
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&CHANNELS.to_le_bytes());
    file.extend_from_slice(&realtime::SAMPLE_RATE.to_le_bytes());
    file.extend_from_slice(&byte_rate.to_le_bytes());
    file.extend_from_slice(&block_align.to_le_bytes());
    file.extend_from_slice(&BITS.to_le_bytes());
    file.extend_from_slice(b"data");
    file.extend_from_slice(&data_size.to_le_bytes());
    file.extend_from_slice(pcm);
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wav_file_describes_the_realtime_audio_it_holds() {
        let pcm: Vec<u8> = (0..=255u8).cycle().take(4_800).collect();
        let file = wav(&pcm).expect("wav");
        assert_eq!(file.len(), 44 + 4_800);
        assert_eq!(&file[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(file[4..8].try_into().unwrap()),
            36 + 4_800
        );
        assert_eq!(&file[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(file[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(file[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(file[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(file[24..28].try_into().unwrap()), 24_000);
        assert_eq!(u32::from_le_bytes(file[28..32].try_into().unwrap()), 48_000);
        assert_eq!(u16::from_le_bytes(file[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(file[34..36].try_into().unwrap()), 16);
        assert_eq!(&file[36..40], b"data");
        assert_eq!(u32::from_le_bytes(file[40..44].try_into().unwrap()), 4_800);
        assert_eq!(&file[44..], &pcm[..]);
    }

    #[test]
    fn realtime_models_write_wav_or_pcm_and_refuse_compressed_formats() {
        let model = "gpt-realtime-2.1-mini";
        assert_eq!(realtime_format(model, AudioFormat::Mp3).unwrap(), "wav");
        assert_eq!(realtime_format(model, AudioFormat::Wav).unwrap(), "wav");
        assert_eq!(realtime_format(model, AudioFormat::Pcm).unwrap(), "pcm");
        for format in [AudioFormat::Opus, AudioFormat::Aac, AudioFormat::Flac] {
            let refused = realtime_format(model, format).unwrap_err();
            assert!(refused.message().contains(format.as_str()));
            assert_eq!(refused.hint(), Some("use `--format wav` or `--format pcm`"));
        }
    }

    #[test]
    fn realtime_audio_is_not_written_under_the_name_of_another_format() {
        let model = "gpt-realtime-2.1-mini";
        let named = Path::new("out").join("hello.mp3");
        let refused = named_for(&named, model, "wav").unwrap_err();
        assert_eq!(
            refused.message(),
            format!(
                "{} is named for MP3 audio, and gpt-realtime-2.1-mini writes WAV",
                named.display()
            )
        );
        assert_eq!(
            refused.hint(),
            Some(
                format!(
                    "name the file {}",
                    Path::new("out").join("hello.wav").display()
                )
                .as_str()
            )
        );
        assert!(named_for(Path::new("take.wav"), model, "pcm").is_err());

        assert!(named_for(Path::new("hello.WAV"), model, "wav").is_ok());
        assert!(named_for(Path::new("take.pcm"), model, "pcm").is_ok());
        // A name that claims no audio format of its own is the user's.
        assert!(named_for(Path::new("hello"), model, "wav").is_ok());
        assert!(named_for(Path::new("take.raw"), model, "pcm").is_ok());
    }

    #[test]
    fn only_realtime_models_leave_the_speech_endpoint() {
        assert!(speaks_over_realtime("gpt-realtime-2.1-mini"));
        assert!(speaks_over_realtime("gpt-realtime"));
        assert!(!speaks_over_realtime("gpt-4o-mini-tts"));
        assert!(!speaks_over_realtime("tts-1"));
    }

    #[test]
    fn the_default_file_is_named_after_the_format() {
        assert_eq!(output_path(None, "flac"), Path::new("speech.flac"));
        assert_eq!(
            output_path(Some(Path::new("")), "wav"),
            Path::new("speech.wav")
        );
        assert_eq!(
            output_path(Some(Path::new("out/hello.mp3")), "mp3"),
            Path::new("out/hello.mp3")
        );
    }
}
