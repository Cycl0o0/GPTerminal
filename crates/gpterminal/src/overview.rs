//! What `gpterminal` prints when it is started without a command: whether
//! the configured provider can be used, the names of the commands by
//! purpose, and three invocations to try. It is the short answer to "what
//! can I do here"; `--help` is the reference.

use std::process::ExitCode;

use gpterminal_ai::AiError;
use gpterminal_core::Settings;
use gpterminal_core::error::exit;
use gpterminal_core::settings::{self, ProviderKind};
use gpterminal_ui::components::{Choice, ChoicePrompt, Heading, KeyValues, Status};
use gpterminal_ui::layout::{self, Breaks};
use ratatui::text::Line;

use crate::cli::help::{self, Group};
use crate::cli::setup::SetupArgs;
use crate::cli::template::callable_by_name;
use crate::commands;
use crate::context::Ctx;
use crate::templates::Templates;

/// Whether the selected provider can be used as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// What will be used: provider, model and, off the vendor's own
    /// service, the endpoint.
    Ready(String),
    Missing {
        what: String,
        hint: String,
    },
}

/// The readiness rule is the client's own: a provider is usable with its
/// credential, or without one on a gateway or local server.
pub fn readiness(settings: &Settings) -> Readiness {
    let provider = settings.provider();
    if settings.is_usable(provider) {
        let mut summary = format!("{provider} is configured, model {}", settings.model());
        if !settings.uses_vendor_endpoint(provider)
            && let Some(endpoint) = settings.base_url(provider)
        {
            let endpoint = gpterminal_core::Redactor::new().redact_url(&endpoint);
            summary.push_str(&format!(", at {endpoint}"));
        }
        return Readiness::Ready(summary);
    }
    if provider == ProviderKind::OpenClaw && settings.openclaw_url().is_none() {
        let variable = settings::lookup("openclaw_url").and_then(|key| key.env.first().copied());
        return Readiness::Missing {
            what: "no gateway URL configured for openclaw".to_string(),
            hint: match variable {
                Some(variable) => format!("run `gpterminal setup` or set {variable}"),
                None => "run `gpterminal setup`".to_string(),
            },
        };
    }
    let missing = AiError::missing_credential(provider);
    Readiness::Missing {
        what: missing.to_string(),
        hint: missing
            .hint()
            .unwrap_or_else(|| "run `gpterminal setup`".to_string()),
    }
}

/// The groups of the top level: the built-in commands, then the user's
/// templates that a built-in does not hide.
pub fn groups(tree: &clap::Command, templates: &Templates) -> Vec<Group> {
    let mut groups = help::groups(tree);
    let own: Vec<(String, String)> = callable_by_name(tree, templates)
        .map(|template| (template.name.clone(), template.description.clone()))
        .collect();
    if !own.is_empty() {
        groups.push(Group {
            title: help::TEMPLATES_TITLE,
            commands: own,
        });
    }
    groups
}

pub async fn run(ctx: &Ctx, tree: &clap::Command) -> anyhow::Result<ExitCode> {
    let ready = readiness(&ctx.settings);
    if let Readiness::Missing { what, .. } = &ready
        && ctx.config_problem().is_none()
        && ctx.term.is_interactive()
    {
        let question = ChoicePrompt::new(format!("{what}. Set it up now?"))
            .option(Choice::Yes)
            .option(Choice::No)
            .default_yes();
        let term = ctx.term.clone();
        let answer = tokio::task::spawn_blocking(move || question.ask(&term)).await?;
        if answer.is_yes() {
            return commands::setup::run(ctx, &SetupArgs {}).await;
        }
        if answer.is_interrupt() {
            return Ok(ExitCode::from(exit::INTERRUPTED));
        }
        // An offer, not a confirmation of something the user asked for:
        // turning it down is no failure, and the overview follows.
    }

    let out = ctx.term.out();
    let err = ctx.term.err();
    if let Some(problem) = ctx.config_problem() {
        err.show(&Status::caution(problem.caution()))?;
    }
    // The blank line under the status goes to the stream the status went
    // to, so that piped output starts with its first row.
    match &ready {
        Readiness::Ready(summary) => {
            out.show(&Status::success(summary.clone()))?;
            out.blank()?;
        }
        Readiness::Missing { what, hint } => {
            err.show(&Status::caution(format!("{what}; {hint}")))?;
            err.blank()?;
        }
    }

    let templates = Templates::load(&ctx.paths.templates_dir()).unwrap_or_default();
    commands::template::report_skipped(ctx, &templates.skipped)?;
    out.show(&command_names(&groups(tree, &templates)))?;
    out.show(&Heading::new("Try"))?;
    // A long example wraps at a space, its rest under its start.
    let width = out.look().width();
    for example in help::EXAMPLES {
        let line = Line::from(format!("  {example}"));
        out.text(layout::wrap_line(&line, width, 4, Breaks::Words))?;
    }
    out.blank()?;
    out.show(&Status::info(
        "`gpterminal --help` says what each command does; `gpterminal <command> --help` shows its options",
    ))?;
    Ok(ExitCode::SUCCESS)
}

/// The names of the commands, one row per group. What each command does is
/// a screenful and belongs to `--help`.
fn command_names(groups: &[Group]) -> KeyValues {
    let mut rows = KeyValues::new();
    for group in groups.iter().filter(|group| !group.commands.is_empty()) {
        let names: Vec<&str> = group
            .commands
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        rows.entry(group.title, names.join("  "));
    }
    rows
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use clap::CommandFactory as _;
    use crossterm::event::KeyCode;
    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use gpterminal_core::settings::Overrides;
    use gpterminal_ui::{Caps, Capture, ColorLevel};

    use super::*;
    use crate::cli::Cli;
    use crate::context::load_settings;
    use crate::interrupt::Interrupts;

    fn at_a_terminal(keys: &[KeyCode]) -> Capture {
        let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
        Capture::with_keys(terminal, terminal, keys.iter().copied())
    }

    async fn status_of(capture: &Capture, env: MapEnv, home: &Path) -> String {
        let env = env.with(CONFIG_DIR_VAR, home.to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        let ctx = Ctx::new(
            loaded,
            Arc::new(env),
            capture.term().clone(),
            Interrupts::new(),
        );
        let status = run(&ctx, &Cli::command()).await.expect("the overview");
        format!("{status:?}")
    }

    fn status(code: u8) -> String {
        format!("{:?}", ExitCode::from(code))
    }

    const QUESTION: &str = "Set it up now?";

    #[tokio::test]
    async fn declining_the_setup_offer_shows_the_overview_and_is_no_failure() {
        let home = tempfile::tempdir().expect("tempdir");
        for key in [KeyCode::Char('n'), KeyCode::Esc] {
            let capture = at_a_terminal(&[key]);
            let exit = status_of(&capture, MapEnv::new(), home.path()).await;
            assert_eq!(exit, status(exit::SUCCESS), "{key:?}");
            assert!(capture.err().contains(QUESTION), "{}", capture.err());
            let shown = capture.out();
            assert!(shown.contains("Run commands"), "{shown}");
            assert!(shown.contains("gpterminal chat"), "{shown}");
        }
    }

    #[tokio::test]
    async fn nothing_is_asked_when_the_provider_is_usable_or_nobody_can_answer() {
        let home = tempfile::tempdir().expect("tempdir");
        let configured = MapEnv::new().with("OPENAI_API_KEY", "sk-test-0123456789abcdefghij");
        let ready = at_a_terminal(&[]);
        assert_eq!(
            status_of(&ready, configured, home.path()).await,
            status(exit::SUCCESS)
        );
        assert!(!ready.err().contains(QUESTION), "{}", ready.err());
        assert!(
            ready.out().contains("openai is configured"),
            "{}",
            ready.out()
        );

        let piped = Capture::plain();
        assert_eq!(
            status_of(&piped, MapEnv::new(), home.path()).await,
            status(exit::SUCCESS)
        );
        assert!(!piped.err().contains(QUESTION), "{}", piped.err());
        assert!(piped.err().contains("no API key"), "{}", piped.err());
    }
}
