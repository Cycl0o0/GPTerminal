//! The programs that record the microphone for `s2t --mic`.
//!
//! Each one writes raw PCM to its standard output: signed 16-bit
//! little-endian, mono, at the Realtime API's sample rate. The command lines
//! are those of 3.x, with `--device` now honoured by every program.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_ai::realtime::SAMPLE_RATE;
use gpterminal_core::Failure;
use gpterminal_exec::{PipedChild, ProcessError, Program, find_program};

use crate::cli::s2t;

/// How long listing the audio devices may take.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Os {
    Mac,
    Windows,
    /// Linux and the BSDs.
    Other,
}

impl Os {
    pub(super) fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    PwRecord,
    Parec,
    Arecord,
    Ffmpeg,
    Sox,
}

impl Backend {
    fn program(self) -> &'static str {
        match self {
            Backend::PwRecord => "pw-record",
            Backend::Parec => "parec",
            Backend::Arecord => "arecord",
            Backend::Ffmpeg => "ffmpeg",
            Backend::Sox => "sox",
        }
    }

    fn chosen(choice: s2t::Recorder) -> Option<Backend> {
        match choice {
            s2t::Recorder::Auto => None,
            s2t::Recorder::PwRecord => Some(Backend::PwRecord),
            s2t::Recorder::Parec => Some(Backend::Parec),
            s2t::Recorder::Arecord => Some(Backend::Arecord),
            s2t::Recorder::Ffmpeg => Some(Backend::Ffmpeg),
            s2t::Recorder::Sox => Some(Backend::Sox),
        }
    }

    /// What `--recorder auto` tries, in order.
    fn preferred(os: Os) -> &'static [Backend] {
        match os {
            Os::Mac => &[Backend::Sox, Backend::Ffmpeg],
            Os::Windows => &[Backend::Ffmpeg],
            Os::Other => &[
                Backend::PwRecord,
                Backend::Parec,
                Backend::Arecord,
                Backend::Ffmpeg,
                Backend::Sox,
            ],
        }
    }
}

/// A recorder ready to start.
#[derive(Debug)]
pub(super) struct Recorder {
    backend: Backend,
    path: PathBuf,
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

impl Recorder {
    pub(super) fn name(&self) -> &'static str {
        self.backend.program()
    }

    /// Starts recording. The process gets a session of its own, so the
    /// terminal's Ctrl-C reaches this program alone, which decides when the
    /// recording stops; dropping the child stops it too.
    pub(super) fn start(&self) -> Result<PipedChild, ProcessError> {
        Program::new(&self.path)
            .args(&self.args)
            .envs(self.env.iter().map(|(name, value)| (*name, value)))
            .spawn_piped()
    }
}

/// Finds the recorder `choice` names, or the first one `auto` can use.
pub(super) async fn choose(
    choice: s2t::Recorder,
    device: Option<&str>,
    os: Os,
) -> Result<Recorder, Failure> {
    if let Some(backend) = Backend::chosen(choice) {
        let path = find_program(backend.program()).ok_or_else(|| {
            Failure::new(format!(
                "{} is not installed or not on PATH",
                backend.program()
            ))
            .with_hint(format!(
                "install it, or leave out `--recorder` to use one that is installed; {}",
                install_advice(os)
            ))
        })?;
        return prepare(backend, path, device, os).await;
    }
    for &backend in Backend::preferred(os) {
        let Some(path) = find_program(backend.program()) else {
            continue;
        };
        // An ALSA without a capture device still lists the `null` one; the
        // program is no use then, and the next is tried.
        if backend == Backend::Arecord && device.is_none() && !arecord_has_device(&path).await {
            continue;
        }
        return prepare(backend, path, device, os).await;
    }
    Err(
        Failure::new("no program to record the microphone with was found")
            .with_hint(install_advice(os)),
    )
}

fn install_advice(os: Os) -> &'static str {
    match os {
        Os::Mac => "install sox (`brew install sox`) or ffmpeg",
        Os::Windows => "install ffmpeg and make sure it is on PATH",
        Os::Other => {
            "install pw-record (PipeWire), parec (PulseAudio), arecord (ALSA), ffmpeg or sox"
        }
    }
}

/// What to try when the recorder gave no audio, on this system.
pub(super) fn no_audio_advice(os: Os) -> &'static str {
    match os {
        Os::Mac => {
            "allow the terminal to use the microphone (System Settings, Privacy & Security, \
             Microphone), or name an input with `--device`"
        }
        Os::Windows => {
            "name the microphone with `--device`; `ffmpeg -list_devices true -f dshow -i dummy` \
             lists their names"
        }
        Os::Other => "try another program with `--recorder`, or name an input with `--device`",
    }
}

async fn prepare(
    backend: Backend,
    path: PathBuf,
    device: Option<&str>,
    os: Os,
) -> Result<Recorder, Failure> {
    // DirectShow has no default device to name; 3.x's guess, "Microphone",
    // is rarely what a device is called.
    let found;
    let device = match (backend, os, device) {
        (Backend::Ffmpeg, Os::Windows, None) => {
            found = default_dshow_microphone(&path).await?;
            Some(found.as_str())
        }
        _ => device,
    };
    let (args, env) = command_line(backend, os, device);
    Ok(Recorder {
        backend,
        path,
        args,
        env,
    })
}

/// The arguments and the environment that make `backend` record `device`
/// (or the system's default input) as raw PCM on its standard output.
fn command_line(
    backend: Backend,
    os: Os,
    device: Option<&str>,
) -> (Vec<String>, Vec<(&'static str, String)>) {
    let rate = SAMPLE_RATE.to_string();
    let mut env = Vec::new();
    let args: Vec<String> = match backend {
        Backend::PwRecord => {
            let mut args = vec![
                "--media-category",
                "Capture",
                "--rate",
                &rate,
                "--channels",
                "1",
                "--format",
                "s16",
                "--raw",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            if let Some(device) = device {
                args.extend(["--target".to_owned(), device.to_owned()]);
            }
            args.push("-".to_owned());
            args
        }
        Backend::Parec => vec![
            "--raw".to_owned(),
            format!("--rate={rate}"),
            "--format=s16le".to_owned(),
            "--channels=1".to_owned(),
            format!("--device={}", device.unwrap_or("@DEFAULT_SOURCE@")),
        ],
        Backend::Arecord => {
            let mut args: Vec<String> = ["-q", "-f", "S16_LE", "-c", "1", "-r", &rate, "-t", "raw"]
                .into_iter()
                .map(str::to_owned)
                .collect();
            if let Some(device) = device {
                args.extend(["-D".to_owned(), device.to_owned()]);
            }
            args
        }
        Backend::Ffmpeg => {
            let (input_format, input) = match os {
                Os::Mac => ("avfoundation", device.unwrap_or(":default").to_owned()),
                Os::Windows => ("dshow", format!("audio={}", device.unwrap_or_default())),
                Os::Other => ("pulse", device.unwrap_or("default").to_owned()),
            };
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                input_format,
                "-i",
                &input,
                "-ac",
                "1",
                "-ar",
                &rate,
                "-f",
                "s16le",
                "-acodec",
                "pcm_s16le",
                "-",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        }
        Backend::Sox => {
            // `-d` is the default device, which sox reads from AUDIODEV on
            // every system: 3.x passed `--device` nowhere.
            if let Some(device) = device {
                env.push(("AUDIODEV", device.to_owned()));
            }
            [
                "-d",
                "-t",
                "raw",
                "-r",
                &rate,
                "-c",
                "1",
                "-b",
                "16",
                "-e",
                "signed-integer",
                "-",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        }
    };
    (args, env)
}

/// Whether `arecord -L` lists a capture device other than ALSA's `null`.
async fn arecord_has_device(arecord: &Path) -> bool {
    match Program::new(arecord)
        .arg("-L")
        .timeout(PROBE_LIMIT)
        .output()
        .await
    {
        Ok(listing) if listing.success() => lists_a_device(&listing.stdout_text()),
        _ => false,
    }
}

/// Device names start a line; their descriptions are indented under them.
fn lists_a_device(listing: &str) -> bool {
    listing
        .lines()
        .filter(|line| !line.starts_with([' ', '\t']))
        .map(str::trim)
        .any(|name| !name.is_empty() && name != "null")
}

/// The first microphone DirectShow knows, as ffmpeg lists it.
async fn default_dshow_microphone(ffmpeg: &Path) -> Result<String, Failure> {
    // The listing is written to stderr, and ffmpeg ends with an error
    // because `dummy` is no input: the status says nothing here.
    let listing = Program::new(ffmpeg)
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .timeout(PROBE_LIMIT)
        .output()
        .await
        .map(|output| output.stderr_text())
        .unwrap_or_default();
    first_dshow_microphone(&listing).ok_or_else(|| {
        Failure::new("ffmpeg lists no microphone").with_hint(no_audio_advice(Os::Windows))
    })
}

/// Reads both layouts of ffmpeg's DirectShow listing: the one that marks
/// each device `(audio)` or `(video)`, and the older one that lists audio
/// devices under a heading.
fn first_dshow_microphone(listing: &str) -> Option<String> {
    let mut in_audio_section = false;
    for line in listing.lines() {
        // `[dshow @ 000001c8] "Microphone (USB)" (audio)`
        let text = match line.trim_start().strip_prefix('[') {
            Some(rest) => rest.split_once(']').map_or(rest, |(_, text)| text),
            None => line,
        }
        .trim();
        if text.starts_with("DirectShow audio devices") {
            in_audio_section = true;
            continue;
        }
        if text.starts_with("DirectShow video devices") {
            in_audio_section = false;
            continue;
        }
        let Some(quoted) = text.strip_prefix('"') else {
            continue;
        };
        let Some((name, kind)) = quoted.split_once('"') else {
            continue;
        };
        let audio = match kind.trim() {
            "(audio)" => true,
            "" => in_audio_section,
            _ => false,
        };
        if audio && !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(backend: Backend, os: Os, device: Option<&str>) -> String {
        command_line(backend, os, device).0.join(" ")
    }

    #[test]
    fn every_recorder_writes_raw_pcm_at_the_realtime_rate() {
        assert_eq!(
            line(Backend::PwRecord, Os::Other, None),
            "--media-category Capture --rate 24000 --channels 1 --format s16 --raw -"
        );
        assert_eq!(
            line(Backend::Parec, Os::Other, None),
            "--raw --rate=24000 --format=s16le --channels=1 --device=@DEFAULT_SOURCE@"
        );
        assert_eq!(
            line(Backend::Arecord, Os::Other, None),
            "-q -f S16_LE -c 1 -r 24000 -t raw"
        );
        assert_eq!(
            line(Backend::Ffmpeg, Os::Other, None),
            "-hide_banner -loglevel error -f pulse -i default -ac 1 -ar 24000 -f s16le -acodec \
             pcm_s16le -"
        );
        assert_eq!(
            line(Backend::Ffmpeg, Os::Mac, None),
            "-hide_banner -loglevel error -f avfoundation -i :default -ac 1 -ar 24000 -f s16le \
             -acodec pcm_s16le -"
        );
        assert_eq!(
            line(Backend::Sox, Os::Mac, None),
            "-d -t raw -r 24000 -c 1 -b 16 -e signed-integer -"
        );
        assert!(command_line(Backend::Sox, Os::Mac, None).1.is_empty());
    }

    #[test]
    fn the_device_reaches_every_recorder() {
        assert_eq!(
            line(Backend::PwRecord, Os::Other, Some("alsa_input.usb")),
            "--media-category Capture --rate 24000 --channels 1 --format s16 --raw --target \
             alsa_input.usb -"
        );
        assert!(line(Backend::Parec, Os::Other, Some("mic")).ends_with("--device=mic"));
        assert!(line(Backend::Arecord, Os::Other, Some("hw:1,0")).ends_with("-D hw:1,0"));
        assert!(
            line(Backend::Ffmpeg, Os::Other, Some("alsa_input.usb")).contains("-i alsa_input.usb")
        );
        assert!(line(Backend::Ffmpeg, Os::Mac, Some(":1")).contains("-f avfoundation -i :1"));
        assert!(
            line(
                Backend::Ffmpeg,
                Os::Windows,
                Some("Microphone Array (Realtek(R) Audio)")
            )
            .contains("-f dshow -i audio=Microphone Array (Realtek(R) Audio)")
        );
        let (args, env) = command_line(Backend::Sox, Os::Other, Some("hw:1"));
        assert!(!args.iter().any(|arg| arg == "hw:1"));
        assert_eq!(env, [("AUDIODEV", "hw:1".to_owned())]);
    }

    #[test]
    fn auto_tries_what_suits_each_system() {
        assert_eq!(Backend::preferred(Os::Mac), [Backend::Sox, Backend::Ffmpeg]);
        assert_eq!(Backend::preferred(Os::Windows), [Backend::Ffmpeg]);
        assert_eq!(
            Backend::preferred(Os::Other),
            [
                Backend::PwRecord,
                Backend::Parec,
                Backend::Arecord,
                Backend::Ffmpeg,
                Backend::Sox
            ]
        );
        // The advice names what auto would have found.
        assert!(install_advice(Os::Other).contains("sox"));
        assert!(install_advice(Os::Mac).contains("brew install sox"));
    }

    #[test]
    fn alsa_with_only_the_null_device_is_passed_over() {
        assert!(!lists_a_device(
            "null\n    Discard all samples (playback) or generate zero samples (capture)\n"
        ));
        assert!(!lists_a_device(""));
        assert!(lists_a_device(
            "null\n    Discard all samples\ndefault\n    Default ALSA Output\nsysdefault:CARD=PCH\n"
        ));
    }

    #[test]
    fn the_first_microphone_is_read_from_either_ffmpeg_listing() {
        let current = "[dshow @ 000001c8] \"Integrated Camera\" (video)\n\
            [dshow @ 000001c8]   Alternative name \"@device_pnp_\\\\?\\usb#vid\"\n\
            [dshow @ 000001c8] \"Microphone Array (Realtek(R) Audio)\" (audio)\n\
            [dshow @ 000001c8]   Alternative name \"@device_cm_{33D9A762}\\wave_{1}\"\n\
            dummy: Immediate exit requested\n";
        assert_eq!(
            first_dshow_microphone(current).as_deref(),
            Some("Microphone Array (Realtek(R) Audio)")
        );

        let older = "[dshow @ 0000020] DirectShow video devices (some may be both video and audio devices)\n\
            [dshow @ 0000020]  \"Integrated Camera\"\n\
            [dshow @ 0000020]     Alternative name \"@device_pnp_\\\\?\\usb\"\n\
            [dshow @ 0000020] DirectShow audio devices\n\
            [dshow @ 0000020]  \"Headset Microphone (USB Audio)\"\n\
            [dshow @ 0000020]     Alternative name \"@device_cm_{33D9A762}\"\n";
        assert_eq!(
            first_dshow_microphone(older).as_deref(),
            Some("Headset Microphone (USB Audio)")
        );

        assert_eq!(
            first_dshow_microphone(
                "[dshow @ 01] \"Camera\" (video)\ndummy: Immediate exit requested\n"
            ),
            None
        );
    }
}
