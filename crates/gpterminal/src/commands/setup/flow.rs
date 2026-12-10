//! The questions of `setup`, and the order they come in.
//!
//! Each provider has its own list of steps: OpenAI asks which server, an
//! OpenClaw gateway for its URL and agent, the others go straight to the
//! key. Esc at a step leads back to the one answered before it. Everything
//! chosen is kept in [`Answers`] until the last step is done; nothing here
//! writes a file.
//!
//! What is configured is each step's default. A URL or an agent that only
//! a variable or an option of the command line sets is named and left where
//! it is: it gets into the file when it is typed, never by confirming it.
//!
//! The 3.x wizard had one list of eight steps for every provider, offered
//! OpenAI's URL and model to all of them, never looked at the existing
//! configuration, dropped the error of the one request it made, and saved
//! after every step.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use gpterminal_ai::AiError;
use gpterminal_core::integration::ALIASES;
use gpterminal_core::settings::{
    self, OPENAI_BASE_URL, Overrides, ProviderKind, Secret, SettingsError, Source,
};
use gpterminal_core::system::SHELL_VAR;
use gpterminal_core::{Env, Redactor, Settings};
use gpterminal_ui::components::{
    ChoicePrompt, Escape, Reason, SecretInput, Select, Spinner, Status, TextInput,
};
use gpterminal_ui::{Dismissed, Term};

use super::shell_rc::{self, Integration};
use crate::cli::init::ShellKind;
use crate::commands::config;
use crate::context::Ctx;

/// How long the provider gets to list its models, retries included.
const CHECK_DEADLINE: Duration = Duration::from_secs(20);

/// What a local server listens on when nothing else is known: Ollama's.
const LOCAL_SERVER: &str = "http://localhost:11434/v1";

/// The model of each kind a provider's own service offers. The middle one
/// is the provider's default.
fn recommended(provider: ProviderKind) -> &'static [(&'static str, &'static str)] {
    match provider {
        ProviderKind::OpenAi => &[
            ("gpt-6-luna", "fast"),
            ("gpt-6.2-sol", "balanced"),
            ("gpt-6.2-astra", "most capable"),
        ],
        ProviderKind::Anthropic => &[
            ("claude-haiku-5-5", "fast"),
            ("claude-sonnet-5-5", "balanced"),
            ("claude-fable-5-2", "most capable"),
        ],
        ProviderKind::Gemini => &[
            ("gemini-4-hydrogen", "fast"),
            ("gemini-4-neon", "balanced"),
            ("gemini-4-carbon", "most capable"),
        ],
        ProviderKind::OpenClaw => &[],
    }
}

/// The models to choose from, each with what it is for: the provider's own
/// three first, then whatever else it listed. Where a list was fetched it
/// decides what exists, since an account may lack one of the three; another
/// server knows none of them, and `known` is empty for it.
fn offered_models(
    known: &[(&'static str, &'static str)],
    listed: &[String],
) -> Vec<(String, &'static str)> {
    let mut offered: Vec<(String, &str)> = known
        .iter()
        .filter(|(id, _)| listed.is_empty() || listed.iter().any(|listed| listed == id))
        .map(|(id, kind)| ((*id).to_string(), *kind))
        .collect();
    for id in listed {
        if !offered.iter().any(|(offered, _)| offered == id) {
            offered.push((id.clone(), ""));
        }
    }
    offered
}

/// What the user chose. A value that was not asked for, or that keeps what
/// is configured, is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Answers {
    pub provider: ProviderKind,
    /// The server of an OpenAI-compatible provider, or the gateway of
    /// OpenClaw.
    pub endpoint: Option<String>,
    /// A credential typed in this run. One that is already configured is
    /// kept by not writing any.
    pub credential: Option<Secret>,
    pub model: Option<String>,
    /// The agent of an OpenClaw gateway.
    pub agent: Option<String>,
    /// The startup file the integration line is to be added to.
    pub startup_file: Option<(PathBuf, ShellKind)>,
    /// The provider listed its models with these answers.
    pub checked: bool,
}

impl Answers {
    fn new(provider: ProviderKind) -> Answers {
        Answers {
            provider,
            endpoint: None,
            credential: None,
            model: None,
            agent: None,
            startup_file: None,
            checked: false,
        }
    }

    /// The setting that holds this provider's credential.
    fn credential_key(&self) -> &'static str {
        match self.provider {
            ProviderKind::OpenAi => "api_key",
            ProviderKind::Anthropic => "anthropic_api_key",
            ProviderKind::Gemini => "gemini_api_key",
            ProviderKind::OpenClaw => "openclaw_token",
        }
    }

    /// The settings these answers come to, in the order they are written.
    pub(super) fn changes(&self) -> Vec<(&'static str, String)> {
        let mut changes = vec![("provider", self.provider.as_str().to_string())];
        let endpoint_key = match self.provider {
            ProviderKind::OpenAi => Some("api_base_url"),
            ProviderKind::OpenClaw => Some("openclaw_url"),
            ProviderKind::Anthropic | ProviderKind::Gemini => None,
        };
        if let (Some(key), Some(endpoint)) = (endpoint_key, &self.endpoint) {
            changes.push((key, endpoint.clone()));
        }
        if let Some(credential) = &self.credential {
            changes.push((self.credential_key(), credential.expose().to_string()));
        }
        if let Some(model) = &self.model {
            changes.push(("model", model.clone()));
        }
        if let Some(agent) = &self.agent {
            changes.push(("openclaw_agent", agent.clone()));
        }
        changes
    }
}

/// The environment with the answers given so far laid over it, each under
/// the variable of its setting: read through it, the settings are what the
/// next command will see once the answers are saved.
struct Overlay<'a> {
    base: &'a dyn Env,
    answered: BTreeMap<&'static str, String>,
}

impl Env for Overlay<'_> {
    fn var(&self, name: &str) -> Option<String> {
        self.answered
            .get(name)
            .cloned()
            .or_else(|| self.base.var(name))
    }

    fn vars(&self) -> Vec<(String, String)> {
        let mut vars: BTreeMap<String, String> = self.base.vars().into_iter().collect();
        for (name, value) in &self.answered {
            vars.insert((*name).to_string(), value.clone());
        }
        vars.into_iter().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Provider,
    /// OpenAI itself, or another server that speaks its API.
    Server,
    ServerUrl,
    GatewayUrl,
    Credential,
    /// Lists the models with what was entered; asks only when that fails.
    Check,
    Model,
    ModelId,
    Agent,
    Shell,
}

/// What a step came to.
enum Asked {
    Answered,
    /// Esc: to the step before.
    Back,
}

/// Where the value a setting has in this run comes from, when something
/// set it.
enum Configured {
    /// The config file holds it.
    Saved(String),
    /// A variable of the environment or an option of this command line
    /// sets it. It is in force without being in the file, and setup leaves
    /// it there: it writes such a value only when it is typed in.
    Outside { value: String, set_by: String },
}

/// What a step that takes a line of text came to.
enum Entered {
    Text(String),
    /// Enter alone, after a line that said what this keeps.
    Kept,
    Back,
}

/// The option of the command line that sets `key`.
fn option_of(key: &str) -> String {
    format!("--{}", key.replace('_', "-"))
}

/// What a prompt returned: `None` for Esc, which leads back a step. Every
/// other way out of a prompt (Ctrl-C, a terminal that went away) ends the
/// flow.
fn back_or<T>(read: Result<T, Dismissed>) -> anyhow::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(Dismissed::Escaped) => Ok(None),
        Err(gone) => Err(gone.into()),
    }
}

pub(super) struct Flow<'a> {
    ctx: &'a Ctx,
    http: reqwest::Client,
    /// The shell the user sits in, as `user_shell` names it.
    shell: String,
    answers: Answers,
    /// What the provider listed when the credential was checked.
    listed: Vec<String>,
    /// The model step led on to typing an id.
    types_model: bool,
}

impl<'a> Flow<'a> {
    pub(super) fn new(ctx: &'a Ctx, http: reqwest::Client, shell: String) -> Flow<'a> {
        Flow {
            ctx,
            http,
            shell,
            answers: Answers::new(ctx.settings.provider()),
            listed: Vec::new(),
            types_model: false,
        }
    }

    /// Asks every question. `Err` is a prompt the user left (Esc at the
    /// first step, Ctrl-C anywhere) or one that could not be shown.
    pub(super) async fn run(mut self) -> anyhow::Result<Answers> {
        let mut answered = Vec::new();
        let mut step = Step::Provider;
        loop {
            match self.ask(step).await? {
                Asked::Answered => {
                    if step != Step::Check {
                        answered.push(step);
                    }
                    match self.after(step) {
                        Some(next) => step = next,
                        None => return Ok(self.answers),
                    }
                }
                Asked::Back => match answered.pop() {
                    Some(previous) => step = previous,
                    None => return Err(Dismissed::Escaped.into()),
                },
            }
        }
    }

    /// The step list of the chosen provider.
    fn after(&self, step: Step) -> Option<Step> {
        let provider = self.answers.provider;
        Some(match step {
            Step::Provider => match provider {
                ProviderKind::OpenAi => Step::Server,
                ProviderKind::OpenClaw => Step::GatewayUrl,
                ProviderKind::Anthropic | ProviderKind::Gemini => Step::Credential,
            },
            Step::Server if self.answers.endpoint.as_deref() == Some(OPENAI_BASE_URL) => {
                Step::Credential
            }
            Step::Server => Step::ServerUrl,
            Step::ServerUrl | Step::GatewayUrl => Step::Credential,
            // A gateway is contacted only when a message is sent.
            Step::Credential if provider == ProviderKind::OpenClaw => Step::Agent,
            Step::Credential => Step::Check,
            Step::Check => Step::Model,
            Step::Model if self.types_model => Step::ModelId,
            Step::Model | Step::ModelId | Step::Agent => Step::Shell,
            Step::Shell => return None,
        })
    }

    async fn ask(&mut self, step: Step) -> anyhow::Result<Asked> {
        match step {
            Step::Provider => self.provider().await,
            Step::Server => self.server().await,
            Step::ServerUrl => self.server_url().await,
            Step::GatewayUrl => self.gateway_url().await,
            Step::Credential => self.credential().await,
            Step::Check => self.check().await,
            Step::Model => self.model().await,
            Step::ModelId => self.model_id().await,
            Step::Agent => self.agent().await,
            Step::Shell => self.shell_integration().await,
        }
    }

    /// Runs a prompt off the async threads: it blocks until it is answered.
    async fn prompt<T: Send + 'static>(
        &self,
        ask: impl FnOnce(&Term) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let term = self.ctx.term.clone();
        Ok(tokio::task::spawn_blocking(move || ask(&term)).await?)
    }

    fn note(&self, text: impl Into<String>) -> anyhow::Result<()> {
        Ok(self.ctx.term.err().show(&Status::info(text))?)
    }

    fn caution(&self, text: impl Into<String>) -> anyhow::Result<()> {
        Ok(self.ctx.term.err().show(&Status::caution(text))?)
    }

    /// The options of this command line that no answer has replaced. Like
    /// the environment they are in force for this run, its check included,
    /// and none of them is written.
    fn options_in_force(&self) -> Overrides {
        let settings = &self.ctx.settings;
        let answered = self.answers.changes();
        let in_force = |key: &str| {
            settings
                .entry(key)
                .is_ok_and(|entry| entry.source == Source::Flag)
                && !answered.iter().any(|(answered, _)| *answered == key)
        };
        Overrides {
            api_key: settings.api_key().filter(|_| in_force("api_key")).cloned(),
            api_base_url: in_force("api_base_url").then(|| settings.api_base_url().to_string()),
            // The provider is always answered, and nothing asks these
            // settings for the model.
            ..Overrides::default()
        }
    }

    /// Where `in_force`, the value `key` has in this run, comes from.
    fn configured(&self, key: &str, in_force: Option<&str>) -> Option<Configured> {
        let value = in_force?.to_string();
        match self.ctx.settings.entry(key).ok()?.source {
            Source::File => Some(Configured::Saved(value)),
            Source::Env(variable) => Some(Configured::Outside {
                value,
                set_by: variable.to_string(),
            }),
            Source::Flag => Some(Configured::Outside {
                value,
                set_by: option_of(key),
            }),
            Source::Default | Source::Session => None,
        }
    }

    /// The settings of this run with the answers so far, and a redactor
    /// that knows a credential typed in it.
    fn candidate(&self) -> Result<(Settings, Redactor), SettingsError> {
        let answered = self
            .answers
            .changes()
            .into_iter()
            .filter_map(|(key, value)| {
                let variable = settings::lookup(key)?.env.first()?;
                Some((*variable, value))
            })
            .collect();
        let env = Overlay {
            base: self.ctx.env.as_ref(),
            answered,
        };
        let file = self.ctx.store.read()?;
        let settings = Settings::resolve(&file, &env, &self.options_in_force())?;
        let redactor = Redactor::for_session(&env, &settings);
        Ok((settings, redactor))
    }

    async fn provider(&mut self) -> anyhow::Result<Asked> {
        let current = ProviderKind::ALL
            .iter()
            .position(|provider| *provider == self.answers.provider)
            .unwrap_or(0);
        let list = ProviderKind::ALL
            .iter()
            .fold(Select::new("Provider"), |list, provider| {
                let what = match provider {
                    ProviderKind::OpenAi => {
                        "OpenAI, or any server with its API (Ollama, a gateway)"
                    }
                    ProviderKind::Anthropic => "Claude models",
                    ProviderKind::Gemini => "Google Gemini models",
                    ProviderKind::OpenClaw => "an OpenClaw gateway, whose agent has its own tools",
                };
                list.item(provider.as_str(), what)
            })
            .starting_at(current);
        let Some(picked) = back_or(self.prompt(move |term| list.pick(term)).await?)? else {
            return Ok(Asked::Back);
        };
        let provider = ProviderKind::ALL[picked];
        if provider != self.answers.provider {
            // What was answered for another provider does not carry over.
            self.answers = Answers::new(provider);
        }
        Ok(Asked::Answered)
    }

    /// The custom server in force now: what `another server` starts from.
    fn current_server(&self) -> Option<String> {
        let settings = &self.ctx.settings;
        (settings.api_base_url() != OPENAI_BASE_URL).then(|| settings.api_base_url().to_string())
    }

    async fn server(&mut self) -> anyhow::Result<Asked> {
        let elsewhere = match &self.answers.endpoint {
            Some(endpoint) => endpoint != OPENAI_BASE_URL,
            None => self.current_server().is_some(),
        };
        let list = Select::new("Server")
            .item("OpenAI", "api.openai.com")
            .item(
                "another server",
                "Ollama, LM Studio, a gateway: its URL comes next",
            )
            .starting_at(usize::from(elsewhere))
            .escape(Escape::Back);
        let Some(picked) = back_or(self.prompt(move |term| list.pick(term)).await?)? else {
            return Ok(Asked::Back);
        };
        if picked == 0 {
            self.answers.endpoint = Some(OPENAI_BASE_URL.to_string());
        } else if self.answers.endpoint.as_deref() == Some(OPENAI_BASE_URL) {
            self.answers.endpoint = None;
        }
        Ok(Asked::Answered)
    }

    /// Asks for the URL of the setting `key` until one is given that the
    /// setting accepts.
    ///
    /// A URL can carry a password (`https://user:secret@host/v1`), so one
    /// that was not typed at this very prompt is put into the line only
    /// when it has none; otherwise Enter alone keeps it and a line above
    /// names it with the password masked. One that a variable or an option
    /// sets is never put into the line: confirming it there would write it
    /// to the file.
    async fn url(
        &self,
        label: &str,
        key: &str,
        entered: Option<String>,
        configured: Option<Configured>,
        suggestion: &str,
    ) -> anyhow::Result<Entered> {
        let masked = |url: &str| Redactor::new().redact_url(url);
        let (mut start, keeps) = match (entered, configured) {
            (Some(url), _) | (None, Some(Configured::Saved(url))) if masked(&url) == url => {
                (url, None)
            }
            (Some(url), _) => (
                String::new(),
                Some(format!(
                    "enter alone keeps the one entered before ({})",
                    masked(&url)
                )),
            ),
            (None, Some(Configured::Saved(url))) => (
                String::new(),
                Some(format!(
                    "enter alone keeps the one that is saved ({})",
                    masked(&url)
                )),
            ),
            (None, Some(Configured::Outside { value, set_by })) => (
                String::new(),
                Some(format!(
                    "{set_by} sets {}; enter alone leaves it at that and saves no URL",
                    masked(&value)
                )),
            ),
            (None, None) => (suggestion.to_string(), None),
        };
        if let Some(keeps) = &keeps {
            self.note(keeps.as_str())?;
        }
        loop {
            let input = TextInput::new(label)
                .initial(start.clone())
                .url()
                .escape(Escape::Back);
            let Some(typed) = back_or(self.prompt(move |term| input.read(term)).await?)? else {
                return Ok(Entered::Back);
            };
            if keeps.is_some() && typed.trim().is_empty() {
                return Ok(Entered::Kept);
            }
            match settings::lookup(key).map(|definition| definition.parse(&typed)) {
                Some(Ok(_)) => return Ok(Entered::Text(typed.trim().to_string())),
                Some(Err(reason)) => self.caution(reason)?,
                None => anyhow::bail!("the setting {key} is not known"),
            }
            start = typed;
        }
    }

    /// What the URL step came to: a typed URL is the answer, a kept one
    /// leaves the answer as it was.
    fn endpoint_entered(&mut self, entered: Entered) -> Asked {
        match entered {
            Entered::Text(url) => self.answers.endpoint = Some(url),
            Entered::Kept => {}
            Entered::Back => return Asked::Back,
        }
        Asked::Answered
    }

    async fn server_url(&mut self) -> anyhow::Result<Asked> {
        let configured = self.configured("api_base_url", self.current_server().as_deref());
        let entered = self
            .url(
                "Base URL",
                "api_base_url",
                self.answers.endpoint.clone(),
                configured,
                LOCAL_SERVER,
            )
            .await?;
        Ok(self.endpoint_entered(entered))
    }

    async fn gateway_url(&mut self) -> anyhow::Result<Asked> {
        let configured = self.configured("openclaw_url", self.ctx.settings.openclaw_url());
        if self.answers.endpoint.is_none() && configured.is_none() {
            self.note("the gateway's address, for example ws://your-server:18789")?;
        }
        let entered = self
            .url(
                "Gateway URL",
                "openclaw_url",
                self.answers.endpoint.clone(),
                configured,
                "",
            )
            .await?;
        Ok(self.endpoint_entered(entered))
    }

    /// The credential the candidate settings already hold, for the line
    /// that says what Enter keeps: its masked form and, when it comes from
    /// the environment, the variable.
    fn held_credential(&self, candidate: &Settings) -> Option<String> {
        if let Some(typed) = &self.answers.credential {
            return Some(format!("the one entered before ({})", typed.masked()));
        }
        let keys: &[&str] = match self.answers.provider {
            ProviderKind::OpenClaw => &["openclaw_token", "openclaw_password"],
            _ => &[self.answers.credential_key()],
        };
        keys.iter().find_map(|key| {
            let entry = candidate.entry(key).ok()?;
            let masked = entry.value?;
            Some(match entry.source {
                Source::Env(variable) => format!("the one in {variable} ({masked})"),
                Source::Flag => format!("the one given with {} ({masked})", option_of(key)),
                _ => format!("the one that is saved ({masked})"),
            })
        })
    }

    async fn credential(&mut self) -> anyhow::Result<Asked> {
        let (candidate, _) = self.candidate()?;
        let provider = self.answers.provider;
        let endpoint = candidate
            .base_url(provider)
            .map(|url| Redactor::new().redact_url(&url));
        // A key is typed for a host: where it will go is said before it is
        // asked for, when that is not the provider's own service.
        if provider != ProviderKind::OpenClaw
            && !candidate.uses_vendor_endpoint(provider)
            && let Some(endpoint) = &endpoint
        {
            if let Some(inherited) = config::gateway_inherited(&candidate) {
                self.caution(format!(
                    "{inherited}; `gpterminal config set anthropic_base_url <url>` sends them \
                     elsewhere"
                ))?;
            } else {
                self.note(format!("{provider} requests go to {endpoint}"))?;
            }
        }

        let held = self.held_credential(&candidate);
        // Away from the vendor's own service a server may take no key.
        let optional = provider != ProviderKind::OpenClaw && candidate.is_usable(provider);
        match (&held, optional) {
            (Some(held), _) => self.note(format!("enter alone keeps {held}"))?,
            (None, true) => {
                self.note("enter alone goes on without a key, which a local server does not need")?
            }
            (None, false) => {}
        }
        let label = settings::lookup(self.answers.credential_key())
            .map_or("Credential", |definition| definition.description);
        loop {
            let input = SecretInput::new(label).escape(Escape::Back);
            let Some(typed) = back_or(self.prompt(move |term| input.read(term)).await?)? else {
                return Ok(Asked::Back);
            };
            let typed = typed.trim();
            if !typed.is_empty() {
                self.answers.credential = Some(Secret::new(typed));
                return Ok(Asked::Answered);
            }
            if held.is_some() || optional {
                return Ok(Asked::Answered);
            }
            self.caution(format!("{provider} cannot be used without it"))?;
        }
    }

    /// One model-list request with what was entered. A credential the
    /// provider refuses is found here, not at the first chat; the list is
    /// what the model step offers.
    async fn check(&mut self) -> anyhow::Result<Asked> {
        loop {
            let (candidate, redactor) = self.candidate()?;
            let provider = self.answers.provider;
            let listed = {
                let _spinner =
                    Spinner::start(&self.ctx.term, format!("asking {provider} for its models"));
                match gpterminal_ai::connect(
                    &candidate,
                    self.http.clone(),
                    redactor.clone(),
                    self.ctx.usage.clone(),
                ) {
                    Ok(client) => {
                        client
                            .with_deadline(CHECK_DEADLINE)
                            .list_models(&self.ctx.interrupts.token())
                            .await
                    }
                    Err(error) => Err(error),
                }
            };
            let error = match listed {
                Ok(models) => {
                    let count = match models.len() {
                        1 => "1 model".to_string(),
                        count => format!("{count} models"),
                    };
                    let accepted = if candidate.has_credential(provider) {
                        format!("{provider} accepted the key and lists {count}")
                    } else {
                        format!("the server answered and lists {count}")
                    };
                    self.ctx.term.err().show(&Status::success(accepted))?;
                    self.listed = models;
                    self.answers.checked = true;
                    return Ok(Asked::Answered);
                }
                Err(AiError::Cancelled) => return Err(AiError::Cancelled.into()),
                Err(error) => error,
            };

            // The error's own next step is a command to run; here the next
            // step is one of the three below.
            self.ctx
                .term
                .err()
                .show(&Status::failure(redactor.redact(&error.to_string())))?;
            let list = Select::new("The check failed")
                .item("try again", "")
                .item("go back", "change what was entered")
                .item("go on", "save it unchecked")
                .escape(Escape::Back);
            match back_or(self.prompt(move |term| list.pick(term)).await?)? {
                Some(0) => {}
                Some(2) => {
                    self.listed.clear();
                    self.answers.checked = false;
                    return Ok(Asked::Answered);
                }
                _ => return Ok(Asked::Back),
            }
        }
    }

    async fn model(&mut self) -> anyhow::Result<Asked> {
        const TYPE_IT: &str = "another model";
        let provider = self.answers.provider;
        let settings = &self.ctx.settings;
        let (candidate, _) = self.candidate()?;
        let known: &[(&str, &str)] = if candidate.uses_vendor_endpoint(provider) {
            recommended(provider)
        } else {
            &[]
        };
        let offered = offered_models(known, &self.listed);

        let preferred = match &self.answers.model {
            Some(chosen) => chosen.as_str(),
            None if provider == settings.provider() => settings.model(),
            None => provider.default_model(),
        };
        let position = |wanted: &str| offered.iter().position(|(id, _)| id == wanted);
        let start = position(preferred)
            .or_else(|| position(provider.default_model()))
            .unwrap_or(0);
        let list = offered
            .iter()
            .fold(Select::new("Model"), |list, (id, kind)| {
                list.item(id.clone(), *kind)
            })
            .item(TYPE_IT, "type its id")
            .starting_at(start)
            .escape(Escape::Back);
        let Some(picked) = back_or(self.prompt(move |term| list.pick(term)).await?)? else {
            return Ok(Asked::Back);
        };
        match offered.get(picked) {
            Some((id, _)) => {
                self.answers.model = Some(id.clone());
                self.types_model = false;
            }
            None => self.types_model = true,
        }
        Ok(Asked::Answered)
    }

    async fn model_id(&mut self) -> anyhow::Result<Asked> {
        let mut start = self.answers.model.clone().unwrap_or_default();
        loop {
            let input = TextInput::new("Model id")
                .initial(start.clone())
                .escape(Escape::Back);
            let Some(typed) = back_or(self.prompt(move |term| input.read(term)).await?)? else {
                return Ok(Asked::Back);
            };
            if typed.trim().is_empty() {
                self.caution("a model id is needed, as the provider spells it")?;
                start = typed;
                continue;
            }
            self.answers.model = Some(typed.trim().to_string());
            return Ok(Asked::Answered);
        }
    }

    async fn agent(&mut self) -> anyhow::Result<Asked> {
        let configured = self.configured("openclaw_agent", self.ctx.settings.openclaw_agent());
        // An agent that only a variable names is not put into the line:
        // confirming it there would write it to the file.
        let (kept_by_empty, saved) = match configured {
            Some(Configured::Saved(agent)) => (format!("empty keeps {agent}"), Some(agent)),
            Some(Configured::Outside { value, set_by }) => (
                format!("empty leaves it to {set_by}, which names {value}"),
                None,
            ),
            None => ("empty leaves it to the gateway".to_string(), None),
        };
        self.note(format!("the agent to talk to; {kept_by_empty}"))?;
        let start = self.answers.agent.clone().or(saved).unwrap_or_default();
        let input = TextInput::new("Agent").initial(start).escape(Escape::Back);
        let Some(typed) = back_or(self.prompt(move |term| input.read(term)).await?)? else {
            return Ok(Asked::Back);
        };
        let typed = typed.trim();
        self.answers.agent = (!typed.is_empty()).then(|| typed.to_string());
        Ok(Asked::Answered)
    }

    /// The one step that may change a file of the user's own. It asks
    /// outright, names the file and the line, and takes only `y` for a yes;
    /// 3.x appended to the startup file on Enter, under a heading that read
    /// like instructions.
    async fn shell_integration(&mut self) -> anyhow::Result<Asked> {
        self.answers.startup_file = None;
        let shell = &self.shell;
        let startup = match shell_rc::inspect(shell, &self.ctx.paths, self.ctx.env.as_ref()) {
            Integration::BuiltIn => {
                self.note(format!("{shell} has the shell integration built in"))?;
                return Ok(Asked::Answered);
            }
            Integration::Unsupported => {
                self.note(format!(
                    "there is no shell integration for {shell}; `gpterminal init --help` lists the shells that have one"
                ))?;
                return Ok(Asked::Answered);
            }
            Integration::Loadable(startup) => startup,
        };
        let line = shell_rc::line(startup.shell);
        if self.ctx.env.get(SHELL_VAR).as_deref() == Some(shell_rc::name_of(startup.shell)) {
            self.note("the shell integration is loaded in this session")?;
            return Ok(Asked::Answered);
        }
        if let Some(file) = &startup.loaded_by {
            self.note(format!(
                "{} already loads the shell integration",
                shell_rc::shown(file, &self.ctx.paths)
            ))?;
            return Ok(Asked::Answered);
        }
        let Some(file) = startup.file else {
            self.note(format!(
                "to load the shell integration, add this line to the file `$PROFILE` names: {line}"
            ))?;
            return Ok(Asked::Answered);
        };

        let err = self.ctx.term.err();
        err.show(&Status::info(format!(
            "the shell integration defines {} aliases (gptchat, gptdo, vibe, fuck and others), \
             binds Ctrl+G to complete the command line, and hands the last command to `fix`. \
             {shell} loads it with this line:",
            ALIASES.len()
        )))?;
        err.line(format!("    {line}"))?;
        let question = ChoicePrompt::new(format!(
            "Add the line to {}?",
            shell_rc::shown(&file, &self.ctx.paths)
        ))
        .escape(Escape::Back);
        let answer = self.prompt(move |term| question.ask(term)).await?;
        match answer.reason {
            Reason::Dismissed(Dismissed::Escaped) => return Ok(Asked::Back),
            Reason::Dismissed(gone) => return Err(gone.into()),
            Reason::Pressed | Reason::Default | Reason::Unrecognised => {}
        }
        if answer.is_yes() {
            self.answers.startup_file = Some((file, startup.shell));
        }
        Ok(Asked::Answered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_providers_default_is_one_of_its_recommended_models() {
        for provider in ProviderKind::ALL {
            let models = recommended(*provider);
            if *provider == ProviderKind::OpenClaw {
                assert!(models.is_empty());
                continue;
            }
            let kinds: Vec<&str> = models.iter().map(|(_, kind)| *kind).collect();
            assert_eq!(kinds, ["fast", "balanced", "most capable"], "{provider}");
            assert!(
                models.iter().any(|(id, _)| *id == provider.default_model()),
                "{provider}"
            );
        }
    }

    #[test]
    fn the_recommended_models_lead_the_list_where_the_provider_has_them() {
        let ids = |offered: Vec<(String, &'static str)>| -> Vec<String> {
            offered
                .into_iter()
                .map(|(id, kind)| {
                    if kind.is_empty() {
                        id
                    } else {
                        format!("{id} ({kind})")
                    }
                })
                .collect()
        };
        let known = recommended(ProviderKind::Anthropic);
        let listed =
            |models: &[&str]| -> Vec<String> { models.iter().map(ToString::to_string).collect() };

        // Nothing was listed (the check was passed over): the three alone.
        assert_eq!(
            ids(offered_models(known, &[])),
            [
                "claude-haiku-5-5 (fast)",
                "claude-sonnet-5-5 (balanced)",
                "claude-fable-5-2 (most capable)"
            ]
        );
        // An account without the most capable one, and with an older model.
        assert_eq!(
            ids(offered_models(
                known,
                &listed(&["claude-3-opus", "claude-haiku-5-5", "claude-sonnet-5-5"])
            )),
            [
                "claude-haiku-5-5 (fast)",
                "claude-sonnet-5-5 (balanced)",
                "claude-3-opus"
            ]
        );
        // Another server: what it lists, as it lists it.
        assert_eq!(
            ids(offered_models(
                &[],
                &listed(&["llama3", "claude-sonnet-5-5"])
            )),
            ["llama3", "claude-sonnet-5-5"]
        );
    }

    #[test]
    fn answers_become_the_settings_of_their_provider_only() {
        let mut answers = Answers::new(ProviderKind::OpenAi);
        answers.endpoint = Some("http://localhost:11434/v1".to_string());
        answers.model = Some("llama3".to_string());
        assert_eq!(
            answers.changes(),
            [
                ("provider", "openai".to_string()),
                ("api_base_url", "http://localhost:11434/v1".to_string()),
                ("model", "llama3".to_string()),
            ],
            "a key that was not typed is not written"
        );

        let mut answers = Answers::new(ProviderKind::Gemini);
        answers.credential = Some(Secret::new("AIza-test"));
        answers.model = Some("gemini-4-neon".to_string());
        assert_eq!(
            answers.changes(),
            [
                ("provider", "gemini".to_string()),
                ("gemini_api_key", "AIza-test".to_string()),
                ("model", "gemini-4-neon".to_string()),
            ]
        );

        let mut answers = Answers::new(ProviderKind::OpenClaw);
        answers.endpoint = Some("ws://gateway:18789".to_string());
        answers.credential = Some(Secret::new("token"));
        answers.agent = Some("main".to_string());
        assert_eq!(
            answers.changes(),
            [
                ("provider", "openclaw".to_string()),
                ("openclaw_url", "ws://gateway:18789".to_string()),
                ("openclaw_token", "token".to_string()),
                ("openclaw_agent", "main".to_string()),
            ]
        );
    }
}
