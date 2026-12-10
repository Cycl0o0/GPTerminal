use std::path::PathBuf;
use std::sync::Arc;

use gpterminal_ai::fake::FakeProvider;
use gpterminal_core::MapEnv;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_ui::{Caps, Capture, ColorLevel};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::checks::{Scene, offline};
use super::*;
use crate::context::{LoadedSettings, load_settings};
use crate::interrupt::Interrupts;

const KEY: &str = "sk-test-0123456789abcdefghij";

/// A machine as the checks see it: a home directory with the state
/// directory inside, an environment, a shell, and the programs on PATH.
struct Machine {
    home: TempDir,
    env: MapEnv,
    shell: &'static str,
    programs: &'static [&'static str],
}

impl Machine {
    fn new() -> Machine {
        let home = tempfile::tempdir().expect("tempdir");
        let env = MapEnv::new()
            .with(CONFIG_DIR_VAR, home.path().join("state").to_string_lossy())
            .with("HOME", home.path().to_string_lossy())
            .with("USERPROFILE", home.path().to_string_lossy());
        Machine {
            home,
            env,
            shell: "zsh",
            programs: &["git"],
        }
    }

    fn with(mut self, name: &str, value: &str) -> Machine {
        self.env = self.env.with(name, value);
        self
    }

    fn state(&self) -> PathBuf {
        self.home.path().join("state")
    }

    fn write_config(&self, yaml: &str) {
        std::fs::create_dir_all(self.state()).expect("state directory");
        std::fs::write(self.state().join("config.yaml"), yaml).expect("write config");
    }

    fn loaded(&self) -> LoadedSettings {
        load_settings(&self.env, &Overrides::default()).expect("settings load")
    }

    fn checks(&self) -> Vec<Check> {
        let loaded = self.loaded();
        offline(&Scene {
            settings: &loaded.settings,
            paths: &loaded.paths,
            env: &self.env,
            config_file: self.state().join("config.yaml"),
            config_problem: loaded.problem.as_ref(),
            work_dir: Some(PathBuf::from("/work/app")),
            shell: self.shell,
            has_program: &|name| self.programs.contains(&name),
        })
    }

    fn check(&self, name: &str) -> Check {
        self.checks()
            .into_iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("no check named {name}"))
    }

    fn ctx(&self, capture: &Capture) -> Ctx {
        Ctx::new(
            self.loaded(),
            Arc::new(self.env.clone()),
            capture.term().clone(),
            Interrupts::new(),
        )
    }
}

fn status(code: u8) -> String {
    format!("{:?}", ExitCode::from(code))
}

#[test]
fn the_3x_checks_come_first_under_their_names_and_the_new_ones_after() {
    let machine = Machine::new().with("OPENAI_API_KEY", KEY);
    let names: Vec<&str> = machine.checks().iter().map(|check| check.name).collect();
    let mut expected = vec![
        "provider",
        "model",
        "config_file",
        "exec_policy",
        "redaction",
        "mcp_allowlist",
        "git",
        "workspace",
        "endpoints",
        "approval_mode",
    ];
    if cfg!(unix) {
        expected.push("permissions");
    }
    expected.extend(["state_dir", "mcp_servers", "shell_integration"]);
    assert_eq!(names, expected);

    let failing: Vec<Check> = machine
        .checks()
        .into_iter()
        .filter(|check| check.status == Level::Fail)
        .collect();
    assert_eq!(failing, []);
    assert_eq!(
        machine.check("provider").detail,
        "openai, credential configured"
    );
    assert_eq!(
        machine.check("model").detail,
        "gpt-6.2-sol (the default for openai)"
    );
    assert_eq!(machine.check("workspace").detail, "/work/app");
}

#[test]
fn the_policy_switch_is_reported_as_a_warning() {
    let off = Machine::new().with("GPTERMINAL_EXEC_POLICY", "0");
    let check = off.check("exec_policy");
    assert_eq!(check.status, Level::Warn);
    assert!(
        check.detail.contains("denied commands stay denied"),
        "{check:?}"
    );
    let on = Machine::new().with("GPTERMINAL_EXEC_POLICY", "1");
    assert_eq!(on.check("exec_policy").status, Level::Ok);

    let unmasked = Machine::new().with("GPTERMINAL_REDACT", "off");
    assert_eq!(unmasked.check("redaction").status, Level::Warn);
    assert_eq!(Machine::new().check("redaction").status, Level::Ok);
}

#[test]
fn the_provider_check_follows_the_clients_rule() {
    let nothing = Machine::new().check("provider");
    assert_eq!(nothing.status, Level::Fail);
    assert_eq!(
        nothing.detail,
        "no API key configured for openai; run `gpterminal setup` or set OPENAI_API_KEY"
    );

    // 3.x failed this documented setup: a local server needs no key.
    let local = Machine::new()
        .with("OPENAI_API_BASE_URL", "http://localhost:11434/v1")
        .check("provider");
    assert_eq!(local.status, Level::Ok);
    assert!(
        local.detail.contains("http://localhost:11434/v1"),
        "{local:?}"
    );

    // 3.x passed this one, which the client refuses.
    let gateway_without_url = Machine::new()
        .with("GPTERMINAL_PROVIDER", "openclaw")
        .with("OPENCLAW_TOKEN", "a-gateway-token")
        .check("provider");
    assert_eq!(gateway_without_url.status, Level::Fail);
    assert!(
        gateway_without_url.detail.contains("no gateway URL"),
        "{gateway_without_url:?}"
    );

    let anthropic = Machine::new()
        .with("GPTERMINAL_PROVIDER", "anthropic")
        .with("ANTHROPIC_API_KEY", "sk-ant-test-0123456789abcdef")
        .check("provider");
    assert_eq!(anthropic.detail, "anthropic, credential configured");
}

#[test]
fn a_model_of_another_provider_is_a_warning_on_the_vendors_own_endpoint_only() {
    let leftover = Machine::new()
        .with("GPTERMINAL_PROVIDER", "anthropic")
        .with("GPTERMINAL_MODEL", "gpt-4o-mini");
    let check = leftover.check("model");
    assert_eq!(check.status, Level::Warn);
    assert!(
        check.detail.starts_with(
            "gpt-4o-mini looks like one of openai's models, and the provider is anthropic; "
        ),
        "{check:?}"
    );
    assert!(check.detail.contains("claude-sonnet-5-5"), "{check:?}");

    let gateway = leftover.with("ANTHROPIC_BASE_URL", "https://llm.example.test");
    assert_eq!(gateway.check("model").status, Level::Ok);

    let own = Machine::new().with("GPTERMINAL_MODEL", "o3-mini");
    assert_eq!(own.check("model").detail, "o3-mini");
    let local = Machine::new()
        .with("OPENAI_API_BASE_URL", "http://localhost:11434/v1")
        .with("GPTERMINAL_MODEL", "llama3");
    assert_eq!(local.check("model").status, Level::Ok);
}

#[test]
fn a_config_file_that_does_not_parse_fails_the_report() {
    let machine = Machine::new().with("OPENAI_API_KEY", KEY);
    let absent = machine.check("config_file");
    assert_eq!(absent.status, Level::Ok);
    assert!(absent.detail.starts_with("none yet ("), "{absent:?}");

    machine.write_config("model: gpt-x\n");
    let present = machine.check("config_file");
    assert_eq!(present.status, Level::Ok);
    assert!(present.detail.ends_with("config.yaml"), "{present:?}");

    // 3.x read a stray `config.json` instead of `config.yaml`.
    std::fs::write(machine.state().join("config.json"), "{}").expect("write");
    let shadowed = machine.check("config_file");
    assert_eq!(shadowed.status, Level::Warn);
    assert!(shadowed.detail.contains("config.json"), "{shadowed:?}");
    assert!(
        shadowed.detail.contains("3.x read this file"),
        "{shadowed:?}"
    );
    std::fs::remove_file(machine.state().join("config.json")).expect("remove");

    // `config.yml` is read only in the absence of `config.yaml`: beside
    // one, what it holds is not in use, and that was passed over in silence.
    let alternate = machine.state().join("config.yml");
    std::fs::write(&alternate, "provider: gemini\n").expect("write");
    let passed_over = machine.check("config_file");
    assert_eq!(passed_over.status, Level::Warn);
    assert!(
        passed_over.detail.contains(&format!(
            "{}: read only when there is no config.yaml, so its settings are not in use",
            alternate.display()
        )),
        "{passed_over:?}"
    );
    assert_eq!(machine.loaded().settings.provider(), ProviderKind::OpenAi);
    std::fs::remove_file(&alternate).expect("remove");

    machine.write_config("model: [unclosed\n");
    let broken = machine.check("config_file");
    assert_eq!(broken.status, Level::Fail, "3.x called this file fine");
    assert!(
        broken.detail.contains("is not a valid settings file"),
        "{broken:?}"
    );
    assert!(broken.detail.contains("; fix line "), "{broken:?}");
}

#[test]
fn the_allowlist_warns_only_where_a_server_is_configured() {
    let bare = Machine::new();
    assert_eq!(bare.check("mcp_allowlist").status, Level::Ok);
    assert_eq!(bare.check("mcp_servers").detail, "none configured");

    let machine = Machine {
        programs: &["git", "npx"],
        ..Machine::new()
    };
    machine.write_config(
        "mcp_servers:\n  files:\n    command: npx\n    args: [server-files]\n  search:\n    command: /opt/tools/search-server\n",
    );
    assert_eq!(machine.check("mcp_allowlist").status, Level::Warn);
    let servers = machine.check("mcp_servers");
    assert_eq!(servers.status, Level::Warn);
    assert_eq!(
        servers.detail,
        "search: `/opt/tools/search-server` was not found"
    );

    let limited = machine.with("GPTERMINAL_MCP_ALLOWLIST", "search-server");
    assert_eq!(
        limited.check("mcp_allowlist").detail,
        "enforced: search-server"
    );
    assert_eq!(
        limited.check("mcp_servers").detail,
        "files: `npx` is not on the allowlist; search: `/opt/tools/search-server` was not found"
    );
}

#[test]
fn a_missing_git_and_a_risky_mode_are_warnings() {
    let machine = Machine {
        programs: &[],
        ..Machine::new().with("GPTERMINAL_APPROVAL_MODE", "yolo")
    };
    assert_eq!(machine.check("git").status, Level::Warn);
    let mode = machine.check("approval_mode");
    assert_eq!(mode.status, Level::Warn);
    assert!(mode.detail.starts_with("yolo: "), "{mode:?}");
    assert_eq!(Machine::new().check("approval_mode").status, Level::Ok);
}

#[test]
fn an_inherited_gateway_and_an_ignored_temperature_are_pointed_out() {
    let plain = Machine::new();
    let endpoints = plain.check("endpoints");
    assert_eq!(endpoints.status, Level::Ok);
    assert_eq!(
        endpoints.detail,
        "openai https://api.openai.com/v1, anthropic https://api.anthropic.com, \
         gemini https://generativelanguage.googleapis.com, openclaw not configured"
    );
    assert!(
        plain
            .checks()
            .iter()
            .all(|check| check.name != "temperature")
    );

    let inherited = Machine::new()
        .with("GPTERMINAL_PROVIDER", "anthropic")
        .with(
            "OPENAI_API_BASE_URL",
            "https://user:hunter2@gateway.example.test/v1",
        );
    let endpoints = inherited.check("endpoints");
    assert_eq!(endpoints.status, Level::Warn);
    assert!(!endpoints.detail.contains("hunter2"), "{endpoints:?}");
    assert!(
        endpoints.detail.contains("anthropic https://")
            && endpoints.detail.contains("gateway.example.test"),
        "{endpoints:?}"
    );

    let local = Machine::new()
        .with("OPENAI_API_BASE_URL", "http://localhost:11434/v1")
        .with("GPTERMINAL_MODEL", "llama3");
    local.write_config("temperature: 0.7\n");
    let sent = local.check("temperature");
    assert_eq!(
        (sent.status, sent.detail.as_str()),
        (Level::Ok, "0.7, sent with requests")
    );

    let hosted = Machine::new().with("OPENAI_API_KEY", KEY);
    hosted.write_config("temperature: 0.7\n");
    let settings = hosted.loaded().settings;
    let check = hosted.check("temperature");
    assert_eq!(
        check.status == Level::Warn,
        !gpterminal_ai::sends_temperature(&settings)
    );
    if check.status == Level::Warn {
        assert_eq!(
            check.detail,
            "temperature 0.7 has no effect: openai takes none for the model gpt-6.2-sol"
        );
    }
}

#[cfg(unix)]
#[test]
fn state_that_others_can_read_is_a_warning_with_the_command_that_closes_it() {
    use std::os::unix::fs::PermissionsExt;

    let machine = Machine::new();
    assert_eq!(machine.check("permissions").status, Level::Ok);
    assert!(
        machine
            .check("state_dir")
            .detail
            .ends_with("does not exist yet and can be created")
    );

    machine.write_config("api_key: sk-test-0123456789abcdefghij\n");
    let chmod = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    chmod(&machine.state(), 0o700);
    chmod(&machine.state().join("config.yaml"), 0o600);
    assert_eq!(machine.check("permissions").status, Level::Ok);
    assert!(machine.check("state_dir").detail.ends_with("is writable"));

    chmod(&machine.state().join("config.yaml"), 0o644);
    let open = machine.check("permissions");
    assert_eq!(open.status, Level::Warn);
    assert!(open.detail.contains("config.yaml (mode 644)"), "{open:?}");
    assert!(
        open.detail.ends_with(&format!(
            "run `chmod -R go-rwx {}`",
            machine.state().display()
        )),
        "{open:?}"
    );

    chmod(&machine.state(), 0o500);
    let read_only = machine.check("state_dir");
    chmod(&machine.state(), 0o700);
    // Root writes wherever it likes; for everyone else this is a warning.
    if read_only.status == Level::Warn {
        assert!(
            read_only.detail.contains("cannot be written to"),
            "{read_only:?}"
        );
    }
}

#[test]
fn shell_integration_is_found_in_the_session_or_in_the_startup_file() {
    let machine = Machine::new();
    let missing = machine.check("shell_integration");
    assert_eq!(missing.status, Level::Warn);
    assert!(
        missing
            .detail
            .contains("add `eval \"$(gpterminal init zsh)\"` to "),
        "{missing:?}"
    );
    assert!(missing.detail.contains(".zshrc"), "{missing:?}");

    std::fs::write(
        machine.home.path().join(".zshrc"),
        "eval \"$(gpterminal init zsh)\"\n",
    )
    .expect("write");
    let installed = machine.check("shell_integration");
    assert_eq!(installed.status, Level::Ok);
    assert!(
        installed.detail.starts_with("zsh loads it from "),
        "{installed:?}"
    );

    let loaded = Machine::new().with("GPTERMINAL_SHELL", "zsh");
    assert_eq!(
        loaded.check("shell_integration").detail,
        "loaded in this zsh session"
    );
    // The variable is inherited: a bash started from that zsh has nothing.
    let inner = Machine {
        shell: "bash",
        ..Machine::new().with("GPTERMINAL_SHELL", "zsh")
    };
    assert_eq!(inner.check("shell_integration").status, Level::Warn);

    let own = Machine {
        shell: "gptsh",
        ..Machine::new()
    };
    assert_eq!(own.check("shell_integration").detail, "built into gptsh");
    let other = Machine {
        shell: "tcsh",
        ..Machine::new()
    };
    let unsupported = other.check("shell_integration");
    assert_eq!(unsupported.status, Level::Warn);
    assert!(unsupported.detail.starts_with("none for the shell tcsh; "));
}

#[test]
fn the_report_masks_credentials_and_counts_only_failures_against_ok() {
    let leaky = Check::warn(
        "endpoints",
        "the server said: invalid key sk-abcdefghij1234567890ABCD",
    );
    let report = Report::new(
        vec![Check::ok("git", "found on PATH"), leaky],
        &Redactor::new(),
    );
    assert!(report.ok, "a warning does not fail the report");
    let json = serde_json::to_string_pretty(&report).expect("JSON");
    assert!(!json.contains("sk-abcdefghij1234567890ABCD"), "{json}");
    assert_eq!(
        json,
        "{\n  \"ok\": true,\n  \"checks\": [\n    {\n      \"name\": \"git\",\n      \"status\": \"ok\",\n      \
         \"detail\": \"found on PATH\"\n    },\n    {\n      \"name\": \"endpoints\",\n      \"status\": \"warn\",\n      \
         \"detail\": \"the server said: invalid key «REDACTED»\"\n    }\n  ]\n}"
    );

    let failed = Report::new(
        vec![
            Check::fail("provider", "no key"),
            Check::warn("git", "not found"),
            Check::warn("mcp_allowlist", "not set"),
        ],
        &Redactor::new(),
    );
    assert!(!failed.ok);
    let capture = Capture::plain();
    let out = capture.term().out();
    for line in failed.lines(out.glyphs()) {
        out.show(&line).expect("print");
    }
    out.show(&failed.verdict()).expect("print");
    assert_eq!(
        capture.out(),
        "✗ provider       no key\n\
         ! git            not found\n\
         ! mcp_allowlist  not set\n\
         ✗ 1 required check failed, 2 warnings\n"
    );
    let passed = Report::new(vec![Check::ok("git", "found on PATH")], &Redactor::new());
    let capture = Capture::plain();
    capture.term().out().show(&passed.verdict()).expect("print");
    assert_eq!(capture.out(), "✓ all required checks passed\n");
}

#[test]
fn the_columns_line_up_under_glyphs_of_unequal_width() {
    let report = Report::new(
        vec![
            Check::ok("mcp_servers", "none configured"),
            Check::warn("shell_integration", "not loaded by zsh"),
            Check::fail("provider", "no key"),
        ],
        &Redactor::new(),
    );
    // A terminal without Unicode: `ok` is two columns, `!` and `x` one.
    let ascii = Caps::new(ColorLevel::None, false, Some(100), false);
    let capture = Capture::new(ascii, ascii);
    let out = capture.term().out();
    for line in report.lines(out.glyphs()) {
        out.show(&line).expect("print");
    }
    assert_eq!(
        capture.out(),
        "ok mcp_servers        none configured\n\
         !  shell_integration  not loaded by zsh\n\
         x  provider           no key\n"
    );
}

#[tokio::test]
async fn the_json_report_stays_json_whatever_a_setting_holds() {
    // A line separator in a value: serde_json writes it as it is, and the
    // printer would spell it `\u{2028}`, which no JSON parser takes.
    let machine = Machine::new().with("OPENAI_API_KEY", KEY);
    machine.write_config("model: \"gpt\\u2028x \\u2068y\\u2069\"\n");
    let capture = Capture::plain();
    let args = DoctorArgs {
        json: true,
        online: false,
    };
    let exit = run(&machine.ctx(&capture), &args).await.expect("runs");
    assert_eq!(format!("{exit:?}"), status(0));
    assert!(capture.out().is_ascii(), "{}", capture.out());
    let report: serde_json::Value = serde_json::from_str(&capture.out()).expect("JSON");
    let model = report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"] == "model")
        .expect("the model check");
    assert_eq!(model["detail"], "gpt\u{2028}x \u{2068}y\u{2069}");
}

#[tokio::test]
async fn the_command_exits_1_only_when_a_check_fails() {
    let unconfigured = Machine::new();
    let capture = Capture::plain();
    let args = DoctorArgs {
        json: true,
        online: false,
    };
    let exit = run(&unconfigured.ctx(&capture), &args).await.expect("runs");
    assert_eq!(format!("{exit:?}"), status(1));
    let report: serde_json::Value = serde_json::from_str(&capture.out()).expect("JSON");
    assert_eq!(report["ok"], false);
    let checks = report["checks"].as_array().expect("checks");
    assert_eq!(checks[0]["name"], "provider");
    assert_eq!(checks[0]["status"], "fail");
    for check in checks {
        let members: Vec<&String> = check.as_object().expect("an object").keys().collect();
        assert_eq!(members, ["detail", "name", "status"], "the 3.x shape");
    }

    let warned = Machine::new()
        .with("OPENAI_API_KEY", KEY)
        .with("GPTERMINAL_APPROVAL_MODE", "yolo");
    let capture = Capture::plain();
    let text = DoctorArgs {
        json: false,
        online: false,
    };
    let exit = run(&warned.ctx(&capture), &text).await.expect("runs");
    assert_eq!(format!("{exit:?}"), status(0), "warnings change nothing");
    let shown = capture.out();
    assert!(shown.starts_with("✓ provider "), "{shown}");
    assert!(shown.contains("\n! approval_mode "), "{shown}");
    assert!(!shown.contains(KEY), "{shown}");
    let verdict = shown.lines().last().expect("a verdict");
    assert!(
        verdict.starts_with("✓ all required checks passed, "),
        "{verdict}"
    );
}

/// The client `doctor` would make, without the proxies of the machine the
/// tests run on.
fn local_client(ctx: &Ctx) -> anyhow::Result<Client> {
    Ok(gpterminal_ai::connect(
        &ctx.settings,
        gpterminal_core::http::client_without_proxy()?,
        ctx.redactor.clone(),
        ctx.usage.clone(),
    )?)
}

#[tokio::test]
async fn online_tells_a_key_that_works_from_one_that_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {KEY}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [{"id": "local-large"}, {"id": "local-small"}],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"message": format!("Incorrect API key provided: {KEY}x"), "code": "invalid_api_key"},
        })))
        .mount(&server)
        .await;
    let endpoint = format!("{}/v1", server.uri());

    let capture = Capture::plain();
    let accepted = Machine::new()
        .with("OPENAI_API_BASE_URL", &endpoint)
        .with("OPENAI_API_KEY", KEY);
    let ctx = accepted.ctx(&capture);
    let check = online(&ctx, || local_client(&ctx)).await.expect("a check");
    assert_eq!(
        (check.status, check.detail.as_str()),
        (Level::Ok, "the openai endpoint answered and lists 2 models")
    );

    let wrong_key = format!("{KEY}x");
    let refused = Machine::new()
        .with("OPENAI_API_BASE_URL", &endpoint)
        .with("OPENAI_API_KEY", &wrong_key);
    let ctx = refused.ctx(&capture);
    let check = online(&ctx, || local_client(&ctx)).await.expect("a check");
    assert_eq!(check.status, Level::Fail);
    assert!(check.detail.contains("401"), "{check:?}");
    let report = Report::new(vec![check], &ctx.redactor);
    assert!(!report.ok);
    assert!(!report.checks[0].detail.contains(&wrong_key), "{report:?}");
}

#[tokio::test]
async fn online_is_not_tried_where_it_cannot_tell_anything() {
    let capture = Capture::plain();
    let never = || -> anyhow::Result<Client> { panic!("no client is made") };

    let gateway = Machine::new()
        .with("GPTERMINAL_PROVIDER", "openclaw")
        .with("OPENCLAW_URL", "ws://gateway.example.test:18789")
        .with("OPENCLAW_TOKEN", "a-gateway-token");
    let check = online(&gateway.ctx(&capture), never)
        .await
        .expect("a check");
    assert_eq!(check.status, Level::Warn);
    assert!(check.detail.starts_with("not tried: "), "{check:?}");

    let broken = Machine::new().with("OPENAI_API_KEY", KEY);
    broken.write_config("model: [unclosed\n");
    let check = online(&broken.ctx(&capture), never).await.expect("a check");
    assert_eq!(check.status, Level::Fail);

    let no_key = Machine::new();
    let ctx = no_key.ctx(&capture);
    let check = online(&ctx, || ctx.client()).await.expect("a check");
    assert_eq!(check.status, Level::Fail);
    assert!(check.detail.contains("OPENAI_API_KEY"), "{check:?}");
}

#[tokio::test]
async fn a_model_list_that_does_not_come_names_the_endpoint_and_not_a_model() {
    let capture = Capture::plain();
    let machine = Machine::new()
        .with(
            "OPENAI_API_BASE_URL",
            "http://user:hunter2secret@127.0.0.1:9/v1",
        )
        .with("OPENAI_API_KEY", KEY);
    let ctx = machine.ctx(&capture);
    let cases = [
        (
            TimeoutStage::Deadline,
            "http://user:«REDACTED»@127.0.0.1:9/v1 did not answer the model list within 20 s; \
             check the address and the server, then try again",
        ),
        (
            TimeoutStage::Connect,
            "could not connect to http://user:«REDACTED»@127.0.0.1:9/v1 in time; \
             check the address and the network",
        ),
        (
            TimeoutStage::Response,
            "http://user:«REDACTED»@127.0.0.1:9/v1 stopped answering while it listed its models; \
             check the server, then try again",
        ),
    ];
    for (stage, detail) in cases {
        let silent = FakeProvider::new().with_models_error(AiError::Timeout { stage });
        let check = online(&ctx, || {
            Ok(Client::new(
                Arc::new(silent),
                &ctx.settings,
                ctx.usage.clone(),
            ))
        })
        .await
        .expect("a check");
        assert_eq!((check.status, check.detail.as_str()), (Level::Fail, detail));
        assert!(
            !check.detail.contains("--model") && !check.detail.contains("doctor --online"),
            "the error's own next steps do not apply here: {check:?}"
        );
    }
}

#[test]
fn a_file_where_the_state_directory_belongs_is_a_warning() {
    let home = tempfile::tempdir().expect("tempdir");
    let file = home.path().join("afile");
    std::fs::write(&file, "").expect("write");

    let in_its_place = Machine::new().with(CONFIG_DIR_VAR, &file.to_string_lossy());
    let check = in_its_place.check("state_dir");
    assert_eq!(check.status, Level::Warn, "it passed as `can be created`");
    assert!(
        check
            .detail
            .starts_with(&format!("{} is not a directory; ", file.display())),
        "{check:?}"
    );

    let below = file.join("state");
    let above_it = Machine::new().with(CONFIG_DIR_VAR, &below.to_string_lossy());
    let check = above_it.check("state_dir");
    assert_eq!(check.status, Level::Warn);
    assert!(
        check.detail.starts_with(&format!(
            "{} cannot be created, because {} is not a directory; ",
            below.display(),
            file.display()
        )),
        "{check:?}"
    );

    let fresh = Machine::new().check("state_dir");
    assert_eq!(fresh.status, Level::Ok);
    assert!(
        fresh
            .detail
            .ends_with("does not exist yet and can be created"),
        "{fresh:?}"
    );
}

#[test]
fn on_the_vendors_endpoint_the_configured_model_is_looked_up_in_the_list() {
    let listed = |machine: &Machine, models: &[&str]| {
        let models: Vec<String> = models.iter().map(ToString::to_string).collect();
        listed_check(&machine.loaded().settings, &models)
    };
    let openai = Machine::new().with("OPENAI_API_KEY", KEY);
    let found = listed(&openai, &["gpt-6.2-sol", "gpt-6-luna"]);
    assert_eq!(
        (found.status, found.detail.as_str()),
        (
            Level::Ok,
            "openai accepted the credential; gpt-6.2-sol is one of the 2 models it lists"
        )
    );
    let absent = listed(&openai, &["gpt-6-luna"]);
    assert_eq!(absent.status, Level::Warn);
    assert!(
        absent
            .detail
            .contains("gpt-6.2-sol is not among the 1 model it lists"),
        "{absent:?}"
    );

    // Gemini lists its ids bare and takes them with the prefix too.
    let gemini = Machine::new()
        .with("GPTERMINAL_PROVIDER", "gemini")
        .with("GEMINI_API_KEY", "AIza-test-0123456789abcdefghij")
        .with("GPTERMINAL_MODEL", "models/gemini-4-neon");
    assert_eq!(listed(&gemini, &["gemini-4-neon"]).status, Level::Ok);
}

#[cfg(unix)]
#[test]
fn a_state_directory_with_a_space_is_quoted_in_the_command_to_run() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("tempdir");
    let state = home.path().join("it's here");
    std::fs::create_dir(&state).expect("mkdir");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let machine = Machine::new().with(CONFIG_DIR_VAR, &state.to_string_lossy());

    let open = machine.check("permissions");
    assert_eq!(open.status, Level::Warn);
    let quoted = format!("'{}/it'\\''s here'", home.path().display());
    assert!(
        open.detail
            .ends_with(&format!("run `chmod -R go-rwx {quoted}`")),
        "{open:?}"
    );
}
