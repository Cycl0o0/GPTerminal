//! What the settings in force mean for the user, said where a setting is
//! changed or looked at: by `config`, and in the same words by `doctor`,
//! `setup` and serve's `config_set`.

use gpterminal_core::settings::{ProviderKind, Source};
use gpterminal_core::{Redactor, Settings};

/// The settings that decide which host a provider's key is sent to.
const ROUTING_SETTINGS: [&str; 2] = ["provider", "api_base_url"];

/// The environment variable that decides the value of `key`, when one does:
/// a value saved for it is then not the one in force.
pub(in crate::commands) fn overriding_variable(now: &Settings, key: &str) -> Option<&'static str> {
    match now.entry(key).ok()?.source {
        Source::Env(variable) => Some(variable),
        Source::Default | Source::File | Source::Flag | Source::Session => None,
    }
}

/// What is said when `variable` outranks what was saved: `the saved value`,
/// `the saved model`.
pub(in crate::commands) fn overridden(variable: &str, saved: &str) -> String {
    format!("{variable} is set in the environment and takes precedence over the saved {saved}")
}

/// Where Anthropic requests go when they take the gateway `api_base_url`
/// names, as the last 3.x did: the selected provider is Anthropic, it has no
/// endpoint of its own, and `api_base_url` points away from the vendor's
/// service. 3.x sent Anthropic requests there, and 4.0 still does for such
/// configurations. `None` when the provider's key goes to its own host.
pub(in crate::commands) fn gateway_inherited(now: &Settings) -> Option<String> {
    let provider = now.provider();
    let inherits = provider == ProviderKind::Anthropic
        && now.anthropic_base_url().is_none()
        && !now.uses_vendor_endpoint(provider);
    if !inherits {
        return None;
    }
    let endpoint = Redactor::new().redact_url(&now.base_url(provider)?);
    Some(format!(
        "anthropic requests, with the Anthropic key, will go to {endpoint} because api_base_url \
         points there"
    ))
}

/// After `key` was stored: [`gateway_inherited`] when `key` is one that
/// routes requests, ending in `remedy`, the way to change that where the
/// warning is given.
pub(in crate::commands) fn key_sent_elsewhere(
    now: &Settings,
    key: &str,
    remedy: &str,
) -> Option<String> {
    if !ROUTING_SETTINGS.contains(&key) {
        return None;
    }
    gateway_inherited(now).map(|warning| format!("{warning}; {remedy}"))
}

/// The configured temperature when the provider or the model takes none,
/// so that requests do not carry it; `None` when none is
/// configured or it is sent. Nothing is said per request: `config show`
/// and `doctor` are where the user learns of it.
pub(in crate::commands) fn temperature_without_effect(settings: &Settings) -> Option<String> {
    let temperature = settings.temperature()?;
    if gpterminal_ai::sends_temperature(settings) {
        return None;
    }
    Some(format!(
        "temperature {temperature} has no effect: {} takes none for the model {}",
        settings.provider(),
        settings.model()
    ))
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::Overrides;
    use gpterminal_core::{MapEnv, Paths};

    use super::*;

    fn settings(env: MapEnv) -> Settings {
        let home = tempfile::tempdir().expect("tempdir");
        Settings::load(&Paths::at(home.path()), &env, &Overrides::default()).expect("settings")
    }

    #[test]
    fn anthropic_on_an_inherited_gateway_is_warned_about() {
        let warned = settings(MapEnv::new().with("GPTERMINAL_PROVIDER", "anthropic").with(
            "OPENAI_API_BASE_URL",
            "https://user:hunter2@gateway.example/v1",
        ));
        let warning = key_sent_elsewhere(&warned, "provider", "do this").expect("a warning");
        assert!(warning.contains("gateway.example"), "{warning}");
        assert!(!warning.contains("hunter2"), "{warning}");
        assert!(warning.ends_with("points there; do this"), "{warning}");
        // Only a change of where requests go brings it up.
        assert!(key_sent_elsewhere(&warned, "api_base_url", "").is_some());
        assert_eq!(key_sent_elsewhere(&warned, "model", ""), None);
        assert!(gateway_inherited(&warned).is_some());
    }

    #[test]
    fn a_provider_on_its_own_or_chosen_endpoint_is_not_warned_about() {
        let cases = [
            MapEnv::new().with("GPTERMINAL_PROVIDER", "anthropic"),
            MapEnv::new()
                .with("GPTERMINAL_PROVIDER", "anthropic")
                .with("OPENAI_API_BASE_URL", "https://gateway.example/v1")
                .with("ANTHROPIC_BASE_URL", "https://claude.gateway.example"),
            MapEnv::new().with("OPENAI_API_BASE_URL", "http://localhost:11434/v1"),
            MapEnv::new()
                .with("GPTERMINAL_PROVIDER", "gemini")
                .with("OPENAI_API_BASE_URL", "https://gateway.example/v1"),
        ];
        for env in cases {
            let now = settings(env);
            assert_eq!(gateway_inherited(&now), None);
            assert_eq!(key_sent_elsewhere(&now, "provider", ""), None);
        }
    }

    #[test]
    fn a_variable_that_outranks_the_file_is_named() {
        let now = settings(MapEnv::new().with("OPENAI_MODEL", "from-env"));
        assert_eq!(overriding_variable(&now, "model"), Some("OPENAI_MODEL"));
        assert_eq!(overriding_variable(&now, "effort"), None);
        assert_eq!(
            overridden("OPENAI_MODEL", "model"),
            "OPENAI_MODEL is set in the environment and takes precedence over the saved model"
        );
    }
}
