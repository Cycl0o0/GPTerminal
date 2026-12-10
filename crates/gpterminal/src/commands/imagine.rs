//! `imagine`: images from a description, saved beside each other without
//! ever replacing a file that is already there.
//!
//! The module also holds what the three media commands (`imagine`, `s2t`,
//! `t2s`) share: the client of the media endpoints, the check that a result
//! can be saved before it is paid for, and the `Saved:` line.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context as _;
use gpterminal_ai::client::RetryObserver;
use gpterminal_ai::media::{GeneratedImage, ImageRequest};
use gpterminal_ai::{Media, RetryNotice};
use gpterminal_core::Failure;
use gpterminal_ui::Printer;
use gpterminal_ui::components::{Spinner, Status};
use gpterminal_ui::style::Role;
use ratatui::text::{Line, Span};

use crate::cli::imagine::ImagineArgs;
use crate::context::Ctx;

/// The most images one request may ask for, as OpenAI documents it.
const MAX_IMAGES: u32 = 10;

pub async fn run(ctx: &Ctx, args: &ImagineArgs) -> anyhow::Result<ExitCode> {
    let prompt = args.prompt();
    if prompt.trim().is_empty() {
        return Err(Failure::usage("the image description is empty").into());
    }
    if args.n > MAX_IMAGES {
        return Err(Failure::usage(format!(
            "cannot generate {} images in one request: the most is {MAX_IMAGES}",
            args.n
        ))
        .into());
    }
    let model = chosen(args.model.as_deref()).unwrap_or(ctx.settings.image_model());
    let size = chosen(args.size.as_deref()).unwrap_or(ctx.settings.image_size());

    // The images are paid for once they are made: a directory they cannot
    // be saved in is found out before.
    writable_directory(&args.output)?;

    let request = ImageRequest {
        prompt,
        model: Some(model.to_owned()),
        size: Some(size.to_owned()),
        count: args.n,
    };
    let images = {
        let label = match args.n {
            1 => format!("generating an image with {model}"),
            n => format!("generating {n} images with {model}"),
        };
        let _spinner = Spinner::start(&ctx.term, label);
        media(ctx)?
            .generate_images(&request, &ctx.interrupts.token())
            .await?
    };
    ctx.usage.record_images(images.len() as u64);

    let out = ctx.term.out();
    let mut names = ImageNames::new(&args.output, args.n == 1);
    for (index, image) in images.iter().enumerate() {
        let path = names.save(image).with_context(|| {
            format!(
                "cannot save image {} of {} in {}",
                index + 1,
                images.len(),
                args.output.display()
            )
        })?;
        print_saved(&out, &path)?;
        if let Some(revised) = &image.revised_prompt {
            out.line(Line::from(vec![
                Span::styled("Revised prompt:", out.theme().style(Role::Accent)),
                Span::raw(" "),
                Span::raw(revised.clone()),
            ]))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Picks the file of each image: `image.<ext>` when one image was asked
/// for, `image_<n>.<ext>` otherwise, as 3.x named them. A name that is
/// taken is skipped for the next number, so no earlier image is replaced.
struct ImageNames<'a> {
    dir: &'a Path,
    /// The next image may take the plain name.
    plain: bool,
    next_number: u64,
}

impl<'a> ImageNames<'a> {
    fn new(dir: &'a Path, single: bool) -> ImageNames<'a> {
        ImageNames {
            dir,
            plain: single,
            next_number: 1,
        }
    }

    /// Writes `image` to a file of its own and returns the file's path.
    fn save(&mut self, image: &GeneratedImage) -> io::Result<PathBuf> {
        let extension = image.format.as_str();
        let (path, mut file) = self.reserve(extension)?;
        let written = file.write_all(&image.data).and_then(|()| file.sync_all());
        if let Err(error) = written {
            // Half an image is no image; the name is free again.
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }

    /// Creates the first free file, atomically: an image saved meanwhile by
    /// another run is not replaced either.
    fn reserve(&mut self, extension: &str) -> io::Result<(PathBuf, File)> {
        loop {
            let name = if std::mem::take(&mut self.plain) {
                format!("image.{extension}")
            } else {
                let number = self.next_number;
                self.next_number += 1;
                format!("image_{number}.{extension}")
            };
            let path = in_dir(self.dir, &name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// `name` inside `dir`, written the way a user would type it: without a
/// leading `./` for the working directory.
fn in_dir(dir: &Path, name: &str) -> PathBuf {
    if dir == Path::new(".") || dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

/// Creates `dir` when it is missing and makes sure a file can be made in
/// it. Only a file actually made there proves it: the permission bits do
/// not tell of access lists or a read-only mount.
pub(super) fn writable_directory(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("cannot create the directory {}", dir.display()))?;
    tempfile::Builder::new()
        .prefix(".gpterminal-")
        .tempfile_in(dir)
        // The error names the random file that was tried, which nobody
        // needs to see; what went wrong is said by its kind.
        .map_err(|error| io::Error::from(error.kind()))
        .with_context(|| format!("cannot write into the directory {}", dir.display()))?;
    Ok(())
}

/// Makes sure the file `path` can be written, before the request whose
/// result it is to hold is paid for: it is no directory, a file already
/// there takes writes, and its directory takes new files.
pub(super) fn writable_file(path: &Path) -> anyhow::Result<()> {
    let cannot = || format!("cannot write to {}", path.display());
    let dir = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(Failure::new(format!("{} is a directory", path.display()))
                .with_hint("give `--output` the name of a file")
                .into());
        }
        Ok(_) => {
            // Opened without truncating: the file stays as it is for now.
            OpenOptions::new()
                .write(true)
                .open(path)
                .with_context(cannot)?;
            // A file reached through a link is replaced where it really is.
            let real = std::fs::canonicalize(path).with_context(cannot)?;
            real.parent().map(Path::to_path_buf)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            path.parent().map(Path::to_path_buf)
        }
        Err(error) => return Err(anyhow::Error::new(error).context(cannot())),
    };
    let dir = dir
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    writable_directory(&dir)
}

/// An optional value of the command line, a blank one counting as none.
pub(super) fn chosen(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// The client of the image and speech endpoints. They do not depend on the
/// chat provider: `api_key` and the media base URLs decide
/// where requests go.
pub(super) fn media(ctx: &Ctx) -> anyhow::Result<Media> {
    let http = gpterminal_core::http::client()?;
    Ok(
        Media::from_settings(&ctx.settings, http, ctx.redactor.clone(), ctx.usage.clone())
            .with_retry_observer(retry_notices(ctx)),
    )
}

/// Says on stderr that a request is being sent again, so a slow answer is
/// not taken for a hang.
fn retry_notices(ctx: &Ctx) -> RetryObserver {
    let term = ctx.term.clone();
    let redactor = ctx.redactor.clone();
    Arc::new(move |notice: &RetryNotice| {
        let message = format!(
            "{}; trying again in {:.1}s (attempt {} of {})",
            notice.error,
            notice.delay.as_secs_f64(),
            notice.attempt + 1,
            notice.max_attempts
        );
        let _ = term
            .err()
            .show(&Status::caution(redactor.redact(&message).into_owned()));
    })
}

/// The `Saved: <path>` line of a file a media command wrote. Scripts read
/// it from stdout, as they did with 3.x.
pub(super) fn print_saved(out: &Printer<'_>, path: &Path) -> io::Result<()> {
    out.line(Line::from(vec![
        Span::styled("Saved:", out.theme().style(Role::Success)),
        Span::raw(" "),
        Span::styled(path.display().to_string(), out.theme().style(Role::Path)),
    ]))
}

#[cfg(test)]
mod tests {
    use gpterminal_ai::media::ImageFormat;

    use super::*;

    fn image(data: &[u8], format: ImageFormat) -> GeneratedImage {
        GeneratedImage {
            data: data.to_vec(),
            format,
            revised_prompt: None,
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read the directory")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn one_image_takes_the_plain_name_and_several_are_numbered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = ImageNames::new(dir.path(), true)
            .save(&image(b"one", ImageFormat::Png))
            .expect("save");
        assert_eq!(saved, dir.path().join("image.png"));

        let other = tempfile::tempdir().expect("tempdir");
        let mut names = ImageNames::new(other.path(), false);
        for data in [b"a", b"b"] {
            names.save(&image(data, ImageFormat::Webp)).expect("save");
        }
        assert_eq!(names_in(other.path()), ["image_1.webp", "image_2.webp"]);
        assert_eq!(
            std::fs::read(other.path().join("image_2.webp")).expect("read"),
            b"b"
        );
    }

    #[test]
    fn an_existing_image_is_never_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("image.png"), b"earlier").expect("write");
        std::fs::write(dir.path().join("image_1.png"), b"earlier 1").expect("write");
        std::fs::write(dir.path().join("image_3.png"), b"earlier 3").expect("write");

        let single = ImageNames::new(dir.path(), true)
            .save(&image(b"new", ImageFormat::Png))
            .expect("save");
        assert_eq!(single, dir.path().join("image_2.png"));

        let mut several = ImageNames::new(dir.path(), false);
        let first = several.save(&image(b"x", ImageFormat::Png)).expect("save");
        let second = several.save(&image(b"y", ImageFormat::Png)).expect("save");
        assert_eq!(first, dir.path().join("image_4.png"));
        assert_eq!(second, dir.path().join("image_5.png"));

        for (name, data) in [
            ("image.png", &b"earlier"[..]),
            ("image_1.png", b"earlier 1"),
            ("image_3.png", b"earlier 3"),
        ] {
            assert_eq!(std::fs::read(dir.path().join(name)).expect("read"), data);
        }
    }

    #[test]
    fn the_working_directory_is_not_written_into_the_name() {
        assert_eq!(in_dir(Path::new("."), "image.png"), Path::new("image.png"));
        assert_eq!(in_dir(Path::new(""), "image.png"), Path::new("image.png"));
        assert_eq!(
            in_dir(Path::new("art"), "image.png"),
            Path::new("art").join("image.png")
        );
    }

    #[test]
    fn a_file_to_write_is_checked_without_being_touched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let new = dir.path().join("out").join("speech.mp3");
        writable_file(&new).expect("a new file in a new directory");
        assert!(dir.path().join("out").is_dir());
        assert!(
            names_in(&dir.path().join("out")).is_empty(),
            "no probe is left"
        );

        let existing = dir.path().join("notes.txt");
        std::fs::write(&existing, "kept").expect("write");
        writable_file(&existing).expect("an existing file");
        assert_eq!(std::fs::read_to_string(&existing).expect("read"), "kept");

        let refused = writable_file(dir.path()).expect_err("a directory");
        let failure = crate::report::failure_of(refused);
        assert_eq!(
            failure.message(),
            format!("{} is a directory", dir.path().display())
        );
        assert_eq!(failure.hint(), Some("give `--output` the name of a file"));

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").expect("write");
        assert!(writable_file(&blocker.join("x.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_without_write_permission_is_found_out() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).expect("mkdir");
        let read_only = dir.path().join("read-only.txt");
        std::fs::write(&read_only, "kept").expect("write");
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o444))
            .expect("chmod");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // Permissions do not stop the superuser; there is nothing to see then.
        if std::fs::write(locked.join("probe"), "").is_ok() {
            return;
        }

        let error = writable_directory(&locked).expect_err("read-only directory");
        assert!(
            error.to_string().starts_with(&format!(
                "cannot write into the directory {}",
                locked.display()
            )),
            "{error}"
        );
        assert!(writable_file(&locked.join("speech.mp3")).is_err());
        assert!(writable_file(&read_only).is_err());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn a_failed_write_leaves_no_file_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("not-there");
        let error = ImageNames::new(&missing, true)
            .save(&image(b"data", ImageFormat::Png))
            .expect_err("the directory does not exist");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(names_in(dir.path()).is_empty());
    }
}
