use std::io::{self, Read};
use std::process::ExitCode;

use gpterminal_core::settings::{self, KeyDef, KeyKind, Overrides, SettingsError};
use gpterminal_core::{Failure, Redactor, Settings};
use gpterminal_ui::components::{SecretInput, Status};
use tokio_util::sync::CancellationToken;

use super::rules::{key_sent_elsewhere, overridden, overriding_variable};
use crate::context::Ctx;

/// The most a secret read from standard input may hold. A key is a line of
/// text; anything longer was piped in by mistake and is refused, not cut.
const MAX_SECRET_BYTES: u64 = 64 * 1024;

/// `config set <key> [value]` and every `set-*` command.
pub async fn run(ctx: &Ctx, key: &str, value: Option<&str>) -> anyhow::Result<ExitCode> {
    let definition = settings::lookup(key).ok_or_else(|| SettingsError::UnknownKey {
        key: key.trim().to_string(),
    })?;
    let value = match value {
        Some(value) => value.to_string(),
        None if definition.is_secret() => read_secret(ctx, definition).await?,
        None => {
            return Err(
                Failure::usage(format!("missing a value for {}", definition.name))
                    .with_hint(format!(
                        "usage: gpterminal config set {} <value>",
                        definition.name
                    ))
                    .into(),
            );
        }
    };

    let saved = ctx.store.set(definition.name, &value)?;
    let shown = match definition.kind {
        KeyKind::Url { .. } => Redactor::new().redact_url(&saved.display),
        _ => saved.display,
    };
    let out = ctx.term.out();
    out.show(&Status::success(format!("saved {} = {shown}", saved.key)))?;

    // What is in force now, read the way the next command will read it.
    if let Ok(now) = Settings::load(&ctx.paths, ctx.env.as_ref(), &Overrides::default()) {
        let err = ctx.term.err();
        if let Some(variable) = overriding_variable(&now, definition.name) {
            err.show(&Status::caution(overridden(variable, "value")))?;
        }
        if let Some(warning) = key_sent_elsewhere(
            &now,
            definition.name,
            "run `gpterminal config set anthropic_base_url <url>` to send them elsewhere",
        ) {
            err.show(&Status::caution(warning))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `config unset <key>`.
pub fn unset(ctx: &Ctx, key: &str) -> anyhow::Result<ExitCode> {
    let definition = settings::lookup(key).ok_or_else(|| SettingsError::UnknownKey {
        key: key.trim().to_string(),
    })?;
    let file = ctx.store.path();
    let out = ctx.term.out();
    if ctx.store.unset(definition.name)? {
        out.show(&Status::success(format!(
            "removed {} from {}",
            definition.name,
            file.display()
        )))?;
    } else {
        out.show(&Status::info(format!(
            "{} is not set in {}",
            definition.name,
            file.display()
        )))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// A secret that was not given on the command line: asked for without echo
/// on a terminal, otherwise read from standard input.
async fn read_secret(ctx: &Ctx, definition: &'static KeyDef) -> anyhow::Result<String> {
    let term = ctx.term.clone();
    let entered = if term.stdin_is_terminal() {
        // The prompt ends by itself when the command is told to stop, and
        // must be waited for: it puts the terminal back as it was.
        tokio::task::spawn_blocking(move || SecretInput::new(definition.description).read(&term))
            .await??
    } else {
        piped(std::io::stdin(), &ctx.interrupts.token())
            .await?
            .map_err(|error| {
                Failure::new(format!(
                    "cannot read {} from standard input",
                    definition.name
                ))
                .with_source(error)
            })?
    };
    Ok(secret_from(definition, &entered)?)
}

/// What was piped in, up to one byte past the limit (which tells a value of
/// exactly the limit from one that goes on), or an interruption when `stop`
/// fires first. A read from a pipe nobody writes to cannot be stopped: the
/// command stops waiting for it instead, and the process ends with the
/// thread still blocked.
async fn piped(
    input: impl Read + Send + 'static,
    stop: &CancellationToken,
) -> Result<io::Result<String>, Failure> {
    let reading = tokio::task::spawn_blocking(move || {
        let mut text = String::new();
        input
            .take(MAX_SECRET_BYTES + 1)
            .read_to_string(&mut text)
            .map(|_| text)
    });
    let read = tokio::select! {
        read = reading => read,
        () = stop.cancelled() => return Err(Failure::interrupted()),
    };
    read.map_err(|error| Failure::new("reading standard input failed").with_source(error))
}

/// The value in what was entered or piped in: one line, with the line end
/// `echo` and editors add taken off.
fn secret_from(definition: &KeyDef, entered: &str) -> Result<String, Failure> {
    let name = definition.name;
    if entered.len() as u64 > MAX_SECRET_BYTES {
        return Err(Failure::new(format!(
            "the value for {name} is longer than {} KiB",
            MAX_SECRET_BYTES / 1024
        ))
        .with_hint(format!(
            "pipe in the value alone: `printf %s \"$VALUE\" | gpterminal config set {name}`"
        )));
    }
    let value = entered.trim();
    if value.is_empty() {
        return Err(Failure::new(format!("no value given for {name}")).with_hint(format!(
            "run `gpterminal config set {name}` in a terminal to be asked for it, or pipe the value in"
        )));
    }
    if value.contains(['\n', '\r']) {
        return Err(Failure::new(format!("{name} must be a single line"))
            .with_hint("pipe in one value, without anything before or after it"));
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piped_secret_is_one_line_within_the_limit() {
        let key = settings::lookup("api_key").expect("api_key is a setting");
        assert_eq!(
            secret_from(key, "  sk-test-0123456789abcdefghij\r\n").expect("one line"),
            "sk-test-0123456789abcdefghij"
        );
        let limit = usize::try_from(MAX_SECRET_BYTES).expect("the limit fits");
        assert_eq!(
            secret_from(key, &"a".repeat(limit))
                .expect("exactly the limit")
                .len(),
            limit
        );

        let too_long = secret_from(key, &"a".repeat(limit + 1)).expect_err("over the limit");
        assert_eq!(
            too_long.message(),
            "the value for api_key is longer than 64 KiB"
        );
        let two_lines = secret_from(key, "sk-line-one\nsk-line-two\n").expect_err("two lines");
        assert_eq!(two_lines.message(), "api_key must be a single line");
        let nothing = secret_from(key, " \n").expect_err("nothing");
        assert_eq!(nothing.message(), "no value given for api_key");
    }

    /// Input that never arrives until the test lets go of the other end.
    struct Silent(std::sync::mpsc::Receiver<()>);

    impl Read for Silent {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    #[tokio::test]
    async fn an_interrupted_command_does_not_wait_for_a_pipe_nobody_writes_to() {
        let (writer, silent) = std::sync::mpsc::channel();
        let stop = CancellationToken::new();
        stop.cancel();
        let stopped = piped(Silent(silent), &stop)
            .await
            .expect_err("the read is given up");
        assert_eq!(stopped.exit_code(), 130);
        // The reading thread ends once its input does.
        drop(writer);

        let read = piped(io::Cursor::new("sk-piped\n"), &CancellationToken::new())
            .await
            .expect("not interrupted")
            .expect("read");
        assert_eq!(read, "sk-piped\n");
        let limit = usize::try_from(MAX_SECRET_BYTES).expect("the limit fits");
        let long = piped(
            io::Cursor::new("a".repeat(limit * 3)),
            &CancellationToken::new(),
        )
        .await
        .expect("not interrupted")
        .expect("read");
        assert_eq!(long.len(), limit + 1);
    }
}
