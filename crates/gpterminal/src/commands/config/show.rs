use std::process::ExitCode;

use gpterminal_core::settings::{ProviderKind, Source};
use gpterminal_core::{Redactor, Settings};
use gpterminal_ui::components::{Heading, KeyValues, Status, Table};

use super::UNSET;
use super::rules::temperature_without_effect;
use crate::context::Ctx;
use crate::overview::{Readiness, readiness};

/// The whole configuration in effect: every setting with where its value
/// comes from, the endpoint each provider and media feature calls, the
/// config file, what was skipped while loading it, and a temperature that
/// is set but not sent.
pub fn run(ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let settings = &ctx.settings;
    let out = ctx.term.out();
    let err = ctx.term.err();

    match readiness(settings) {
        Readiness::Ready(summary) => out.show(&Status::success(summary))?,
        Readiness::Missing { what, hint } => {
            out.show(&Status::caution(format!("{what}; {hint}")))?
        }
    }
    out.blank()?;

    let mut table = Table::new(["setting", "value", "source"]);
    for entry in settings.entries() {
        let source = match (&entry.value, entry.source) {
            (None, _) => String::new(),
            (Some(_), Source::Env(variable)) => format!("environment ({variable})"),
            (Some(_), source) => source.to_string(),
        };
        table.row([
            entry.key.name.to_string(),
            entry.value.unwrap_or_else(|| UNSET.to_string()),
            source,
        ]);
    }
    out.show(&table)?;

    out.show(&Heading::new("Endpoints"))?;
    out.show(&endpoints(settings))?;

    out.show(&Heading::new("Config file"))?;
    let file = ctx.store.path();
    if file.exists() {
        out.line(file.display().to_string())?;
    } else {
        out.line(format!("{} (not created yet)", file.display()))?;
    }

    if let Some(problem) = ctx.config_problem() {
        err.show(&Status::caution(problem.caution()))?;
        if let Some(hint) = &problem.hint {
            err.show(&Status::info(hint.clone()))?;
        }
    }
    for warning in settings.warnings() {
        err.show(&Status::caution(warning.to_string()))?;
    }
    if let Some(note) = temperature_without_effect(settings) {
        err.show(&Status::info(note))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Where each kind of request goes, credentials in the address masked.
fn endpoints(settings: &Settings) -> KeyValues {
    let redactor = Redactor::new();
    let mut endpoints = KeyValues::new();
    for provider in ProviderKind::ALL {
        let address = match settings.base_url(*provider) {
            Some(url) => redactor.redact_url(&url),
            None => "(not configured)".to_string(),
        };
        endpoints.entry(provider.as_str(), address);
    }
    endpoints
        .entry("images", redactor.redact_url(&settings.image_endpoint()))
        .entry(
            "speech to text",
            redactor.redact_url(&settings.s2t_endpoint()),
        )
        .entry(
            "text to speech",
            redactor.redact_url(&settings.t2s_endpoint()),
        )
        .entry(
            "live transcription",
            redactor.redact_url(&settings.realtime_endpoint()),
        );
    endpoints
}
