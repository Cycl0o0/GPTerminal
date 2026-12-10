//! The one place a failure is turned into what the user sees:
//!
//! ```text
//! Error: no API key configured for openai
//!   hint: run `gpterminal setup` or set OPENAI_API_KEY
//! ```
//!
//! Commands return `anyhow::Error`. The lower crates' errors say what to do
//! next and which status to exit with through [`Explain`]; an `anyhow` chain
//! cannot be asked for a trait, so the types that implement it are named
//! here once. An error wrapped in context keeps its hint and exit status:
//! the context becomes the message and the error a `cause:` line.
//!
//! Every line of the block is masked on its way out. An error message
//! repeats what it was given: a key typed where a setting's name belongs, a
//! header a server echoed back, a URL with a password in it.

use std::error::Error;

use gpterminal_agent::compact::CompactError;
use gpterminal_agent::engine::{ResumeError, SaveError};
use gpterminal_ai::assist::AssistError;
use gpterminal_ai::{AiError, MediaError};
use gpterminal_core::history::HistoryError;
use gpterminal_core::http::HttpError;
use gpterminal_core::memory::MemoryError;
use gpterminal_core::paths::PathsError;
use gpterminal_core::session::SessionError;
use gpterminal_core::settings::SettingsError;
use gpterminal_core::{BudgetExceeded, Explain, Failure, Redactor};
use gpterminal_exec::ProcessError;
use gpterminal_ui::components::ErrorBlock;
use gpterminal_ui::{Dismissed, Term};

/// The failure to show for whatever a command returned.
pub fn failure_of(error: anyhow::Error) -> Failure {
    // `downcast` also finds a failure under context; only one that is the
    // whole error is shown unchanged.
    let ready_made = error
        .chain()
        .next()
        .is_some_and(|outermost| outermost.is::<Failure>());
    let error = if ready_made {
        match error.downcast::<Failure>() {
            Ok(failure) => return failure,
            Err(error) => error,
        }
    } else {
        error
    };
    let explained = error.chain().find_map(explanation);
    let mut failure = Failure::new(error.to_string());
    if let Some((hint, exit_code)) = explained {
        failure = failure.with_exit_code(exit_code);
        if let Some(hint) = hint {
            failure = failure.with_hint(hint);
        }
    }
    failure.with_source(error.into_boxed_dyn_error())
}

/// The hint and exit status of one link of an error chain, when its type
/// offers them.
fn explanation(link: &(dyn Error + 'static)) -> Option<(Option<String>, u8)> {
    if let Some(failure) = link.downcast_ref::<Failure>() {
        return Some((failure.hint().map(str::to_owned), failure.exit_code()));
    }
    macro_rules! explained_by {
        ($($kind:ty),+ $(,)?) => {
            $(if let Some(error) = link.downcast_ref::<$kind>() {
                return Some((Explain::hint(error), Explain::exit_code(error)));
            })+
        };
    }
    explained_by!(
        AiError,
        AssistError,
        MediaError,
        CompactError,
        ResumeError,
        SaveError,
        SettingsError,
        SessionError,
        MemoryError,
        HistoryError,
        HttpError,
        PathsError,
        BudgetExceeded,
        ProcessError,
        Dismissed,
    );
    None
}

/// Prints the error block on standard error, credentials masked. `redactor`
/// is the invocation's own once the settings are loaded; before that, one
/// that knows credentials by their shape.
pub fn print(term: &Term, redactor: &Redactor, failure: &Failure) {
    // Standard error is the last place a failure can be reported; when it is
    // closed there is nowhere left to say so.
    let _ = term.err().show(&block(redactor, failure));
}

fn block(redactor: &Redactor, failure: &Failure) -> ErrorBlock {
    let mut block = ErrorBlock::new(redactor.redact(failure.message()));
    for cause in failure.causes() {
        block = block.cause(redactor.redact(&cause));
    }
    match failure.hint() {
        Some(hint) => block.hint(redactor.redact(hint)),
        None => block,
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context as _;
    use gpterminal_core::settings::ProviderKind;
    use gpterminal_ui::Capture;

    use super::*;

    const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

    fn printed(redactor: &Redactor, failure: &Failure) -> String {
        let capture = Capture::plain();
        print(capture.term(), redactor, failure);
        assert_eq!(capture.out(), "");
        capture.err()
    }

    #[test]
    fn a_key_in_a_usage_error_is_masked() {
        let failure = Failure::usage(format!("unknown setting {KEY:?}")).with_hint(format!(
            "did you mean `gpterminal config set api_key {KEY}`?"
        ));
        let shown = printed(&Redactor::new(), &failure);
        assert!(!shown.contains("SECRET"), "{shown}");
        assert_eq!(
            shown,
            "Error: unknown setting \"«REDACTED»\"\n  hint: did you mean `gpterminal config set api_key «REDACTED»`?\n"
        );
    }

    #[test]
    fn a_key_anywhere_in_an_error_chain_is_masked() {
        let refused = std::io::Error::other(format!(
            "the server answered 401 to `Authorization: Bearer {KEY}`"
        ));
        let result: anyhow::Result<()> =
            Err(refused).context(format!("cannot list the models with {KEY}"));
        let shown = printed(&Redactor::new(), &failure_of(result.unwrap_err()));
        assert!(!shown.contains("SECRET"), "{shown}");
        assert_eq!(shown.matches("«REDACTED»").count(), 2, "{shown}");
        assert!(shown.starts_with("Error: cannot list the models with "));
        assert!(shown.contains("\n  cause: the server answered 401 to "));
    }

    #[test]
    fn a_configured_secret_is_masked_whatever_it_looks_like() {
        let redactor = Redactor::new().with_secrets(["correct-horse-battery"]);
        let failure = Failure::new("the gateway refused the password correct-horse-battery");
        assert_eq!(
            printed(&redactor, &failure),
            "Error: the gateway refused the password «REDACTED»\n"
        );
    }

    #[test]
    fn an_error_without_credentials_is_printed_as_written() {
        let missing = failure_of(AiError::missing_credential(ProviderKind::OpenAi).into());
        let shown = printed(&Redactor::new(), &missing);
        assert!(!shown.contains("«REDACTED»"), "{shown}");
        assert!(shown.starts_with("Error: "));
        assert!(shown.contains("\n  hint: "));

        let usage = Failure::usage("--api-key needs a value")
            .with_hint("usage: gpterminal config set api_key <value>");
        assert_eq!(
            printed(&Redactor::new(), &usage),
            "Error: --api-key needs a value\n  hint: usage: gpterminal config set api_key <value>\n"
        );
    }

    #[test]
    fn a_failure_built_by_a_command_is_shown_as_it_is() {
        let failure = failure_of(
            Failure::usage("nothing to translate")
                .with_hint("name a file")
                .into(),
        );
        assert_eq!(failure.message(), "nothing to translate");
        assert_eq!(failure.hint(), Some("name a file"));
        assert_eq!(failure.exit_code(), 2);
    }

    #[test]
    fn a_lower_crate_error_keeps_its_hint_and_exit_status() {
        let failure = failure_of(AiError::missing_credential(ProviderKind::OpenAi).into());
        assert!(
            failure.message().contains("openai"),
            "{}",
            failure.message()
        );
        assert!(failure.hint().is_some());
        assert_eq!(failure.causes(), Vec::<String>::new());

        let cancelled = failure_of(AiError::Cancelled.into());
        assert_eq!(cancelled.exit_code(), 130);
    }

    #[test]
    fn context_becomes_the_message_and_the_error_a_cause_with_its_hint() {
        let error = AiError::missing_credential(ProviderKind::Anthropic);
        let hint = Explain::hint(&error);
        let text = error.to_string();
        let result: anyhow::Result<()> = Err(error).context("cannot write a commit message");

        let failure = failure_of(result.unwrap_err());
        assert_eq!(failure.message(), "cannot write a commit message");
        assert_eq!(failure.causes(), [text]);
        assert_eq!(failure.hint().map(str::to_owned), hint);
    }

    #[test]
    fn a_failure_under_context_still_decides_hint_and_exit_status() {
        let inner: anyhow::Error = Failure::usage("no such session")
            .with_hint("list them")
            .into();
        let failure = failure_of(inner.context("cannot resume"));
        assert_eq!(failure.message(), "cannot resume");
        assert_eq!(failure.causes(), ["no such session"]);
        assert_eq!(failure.hint(), Some("list them"));
        assert_eq!(failure.exit_code(), 2);
    }

    #[test]
    fn the_errors_of_a_conversation_keep_their_hints_and_exit_statuses() {
        let elsewhere = ResumeError::WrongDirectory {
            name: "tidy".into(),
            saved: "/work/notes".into(),
            current: "/tmp".into(),
        };
        let failure = failure_of(anyhow::Error::from(elsewhere).context("cannot resume"));
        assert_eq!(
            failure.hint(),
            Some("change to /work/notes and run `gpterminal resume tidy` there")
        );
        assert_eq!(failure.exit_code(), 1);

        let unnamed = failure_of(SaveError::Unnamed.into());
        assert_eq!(unnamed.message(), "the conversation has no session name");
        assert_eq!(unnamed.hint(), Some("name it with `/save <name>`"));

        // What stopped the model call decides, also from inside the error
        // of the operation that made the call.
        let interrupted = failure_of(CompactError::Model(AiError::Cancelled).into());
        assert_eq!(interrupted.exit_code(), 130);
        let no_key = AiError::missing_credential(ProviderKind::OpenAi);
        let hint = Explain::hint(&no_key);
        assert!(hint.is_some());
        let compacting = failure_of(CompactError::Model(no_key).into());
        assert_eq!(compacting.hint().map(str::to_owned), hint);

        let masked = failure_of(AssistError::MaskedSecret.into());
        assert_eq!(
            masked.hint(),
            Some("put the secret in an environment variable and write the variable in its place")
        );
        let stopped = failure_of(AssistError::Ai(AiError::Cancelled).into());
        assert_eq!(stopped.exit_code(), 130);
    }

    #[test]
    fn an_unexplained_error_is_a_plain_failure_with_its_causes() {
        let io = std::io::Error::other("disk full");
        let result: anyhow::Result<()> = Err(io).context("cannot save the report");
        let failure = failure_of(result.unwrap_err());
        assert_eq!(failure.message(), "cannot save the report");
        assert_eq!(failure.causes(), ["disk full"]);
        assert_eq!(failure.hint(), None);
        assert_eq!(failure.exit_code(), 1);
    }

    #[test]
    fn every_explained_type_is_recognised_in_a_chain() {
        let dismissed: anyhow::Error = Dismissed::Interrupted.into();
        assert_eq!(failure_of(dismissed.context("asking")).exit_code(), 130);

        let session: anyhow::Error = SessionError::NotFound {
            name: "nope".into(),
        }
        .into();
        let expected = Explain::hint(&SessionError::NotFound {
            name: "nope".into(),
        });
        assert_eq!(
            failure_of(session.context("resume"))
                .hint()
                .map(str::to_owned),
            expected
        );

        let process: anyhow::Error = ProcessError::NotFound {
            program: "git".into(),
        }
        .into();
        assert_eq!(
            failure_of(process).hint(),
            Some("install git or add it to PATH")
        );
    }
}
