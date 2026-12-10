//! From settings to a client: the one place that knows every provider.

use std::sync::Arc;

use gpterminal_core::redact::Redactor;
use gpterminal_core::settings::{ProviderKind, Settings};
use gpterminal_core::usage::UsageSink;

use crate::anthropic::Anthropic;
use crate::client::Client;
use crate::error::AiError;
use crate::gemini::{self, Gemini};
use crate::openai::{self, OpenAi};
use crate::openclaw::OpenClaw;
use crate::provider::Provider;

#[cfg(test)]
mod tests;

/// The client for the provider `settings` name.
///
/// `http` is the client of [`gpterminal_core::http::client`], which follows
/// no redirect and gives up on a silent response; the providers rely on
/// both. `redactor` is the one built for the process with
/// [`Redactor::for_session`], so that requests are masked for the secrets of
/// the environment too. `usage` is asked before every call and told what
/// each one used.
///
/// Fails when the provider cannot be used as configured: its credential is
/// missing where one is needed, or its address or key cannot be sent.
/// Nothing is connected or sent here.
pub fn connect(
    settings: &Settings,
    http: reqwest::Client,
    redactor: Redactor,
    usage: Arc<dyn UsageSink>,
) -> Result<Client, AiError> {
    let provider: Arc<dyn Provider> = match settings.provider() {
        ProviderKind::OpenAi => Arc::new(OpenAi::from_settings(settings, http)?),
        ProviderKind::Anthropic => Arc::new(Anthropic::from_settings(settings, http)?),
        ProviderKind::Gemini => Arc::new(Gemini::from_settings(settings, http)?),
        // The gateway is reached over a WebSocket of its own.
        ProviderKind::OpenClaw => Arc::new(OpenClaw::from_settings(settings)?),
    };
    Ok(Client::new(provider, settings, usage).with_redactor(redactor))
}

/// Whether a temperature configured in `settings` is sent with the requests
/// of a conversation. Each provider answers from the table its requests are
/// built from, for the model and the effort the settings name. Where the
/// answer is no the setting has no effect, which is for `doctor` and
/// `config show` to say; nothing is said per request.
///
/// A quick command asks for low effort whatever the setting, so an OpenAI
/// model that reasons only on request may take a temperature in a
/// conversation and none there.
pub fn sends_temperature(settings: &Settings) -> bool {
    let model = settings.model();
    match settings.provider() {
        ProviderKind::OpenAi => {
            let vendor = settings.uses_vendor_endpoint(ProviderKind::OpenAi);
            openai::takes_temperature(vendor, model, settings.effort())
        }
        ProviderKind::Gemini => gemini::takes_temperature(model),
        // The Messages API rejects sampling parameters on every model, and
        // the agent behind a gateway chooses its own.
        ProviderKind::Anthropic | ProviderKind::OpenClaw => false,
    }
}
