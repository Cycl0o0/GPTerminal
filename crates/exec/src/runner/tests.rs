use super::*;
use crate::decision::{Consent, Refusal};
use crate::policy::classify;

fn found(paths: &'static [&'static str]) -> impl Fn(&str) -> Option<PathBuf> {
    move |wanted| {
        paths
            .iter()
            .find(|path| **path == wanted || path.rsplit('/').next() == Some(wanted))
            .map(PathBuf::from)
    }
}

#[test]
fn the_model_gets_the_users_shell_only_when_the_policy_reads_it() {
    let installed = found(&[
        "/bin/zsh",
        "/bin/bash",
        "/bin/sh",
        "/usr/bin/fish",
        "/bin/dash",
    ]);
    for (shell, name) in [
        (Some("/bin/zsh"), "zsh"),
        (Some("/bin/bash"), "bash"),
        (Some("/bin/sh"), "sh"),
        (Some("/bin/dash"), "dash"),
        (Some("/usr/bin/fish"), "bash"),
        (Some("/usr/local/bin/gptsh"), "bash"),
        (Some("/usr/bin/nu"), "bash"),
        (Some("/opt/missing/zsh"), "bash"),
        (Some(""), "bash"),
        (None, "bash"),
    ] {
        let interpreter = Interpreter::select_for_model(false, shell, &installed);
        assert_eq!(interpreter.name(), name, "{shell:?}");
        assert_eq!(interpreter.dialect(), Dialect::Posix);
    }

    let without_bash = found(&["/bin/sh", "/usr/bin/fish"]);
    let interpreter = Interpreter::select_for_model(false, Some("/usr/bin/fish"), &without_bash);
    assert_eq!(interpreter.name(), "sh");
    assert_eq!(interpreter.program(), Path::new("sh"));
}

#[test]
fn on_windows_the_model_gets_powershell_and_cmd_as_the_last_resort() {
    let both = found(&[
        "C:/Program Files/PowerShell/7/pwsh.exe",
        "C:/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
    ]);
    let lookup = |name: &str| both(&format!("{name}.exe"));
    let interpreter = Interpreter::select_for_model(true, Some("/bin/bash"), &lookup);
    assert_eq!(interpreter.name(), "pwsh");
    assert_eq!(interpreter.dialect(), Dialect::PowerShell);

    let old = found(&["C:/Windows/System32/WindowsPowerShell/v1.0/powershell.exe"]);
    let lookup = |name: &str| old(&format!("{name}.exe"));
    let interpreter = Interpreter::select_for_model(true, None, &lookup);
    assert_eq!(interpreter.name(), "powershell");
    assert_eq!(interpreter.dialect(), Dialect::PowerShell);

    let interpreter = Interpreter::select_for_model(true, None, &|_| None);
    assert_eq!(interpreter.name(), "cmd");
    assert_eq!(interpreter.dialect(), Dialect::Cmd);
}

#[test]
fn hooks_get_the_users_own_shell() {
    let installed = found(&["/bin/bash", "/usr/bin/fish", "/usr/local/bin/pwsh"]);
    let fish = Interpreter::select_for_user(false, Some("/usr/bin/fish"), &installed);
    assert_eq!(fish.name(), "fish");
    assert_eq!(fish.program(), Path::new("/usr/bin/fish"));

    let pwsh = Interpreter::select_for_user(false, Some("/usr/local/bin/pwsh"), &installed);
    assert_eq!(pwsh.dialect(), Dialect::PowerShell);

    for shell in [None, Some(""), Some("/gone/zsh")] {
        let fallback = Interpreter::select_for_user(false, shell, &installed);
        assert_eq!(fallback.name(), "bash", "{shell:?}");
    }
    assert_eq!(
        Interpreter::select_for_user(false, None, &|_| None).name(),
        "sh"
    );
    let windows = Interpreter::select_for_user(true, Some("/bin/bash"), &installed);
    assert_eq!(windows.name(), "cmd");
    assert_eq!(windows.dialect(), Dialect::Cmd);
}

#[test]
fn a_transcript_under_the_limit_is_kept_whole() {
    let mut transcript = Transcript::default();
    transcript.push(b"hello ");
    transcript.push("wörld\n".as_bytes());
    assert_eq!(transcript.finish(), ("hello wörld\n".to_owned(), false));
    assert_eq!(Transcript::default().finish(), (String::new(), false));
}

#[test]
fn a_transcript_over_the_limit_keeps_head_and_tail_around_a_marker() {
    let mut transcript = Transcript::default();
    for line in 0..10_000 {
        transcript.push(format!("{line:09}\n").as_bytes());
    }
    let (text, truncated) = transcript.finish();
    assert!(truncated);
    let marker = "\n[... 40000 characters omitted ...]\n";
    assert_eq!(text.chars().count(), MAX_OUTPUT_CHARS + marker.len());
    assert!(text.starts_with("000000000\n000000001\n"));
    assert!(text.ends_with("000009998\n000009999\n"));
    assert_eq!(&text[30_000..30_000 + marker.len()], marker);

    // Exactly at the limit nothing is cut.
    let mut exact = Transcript::default();
    exact.push("x".repeat(MAX_OUTPUT_CHARS).as_bytes());
    let (text, truncated) = exact.finish();
    assert!(!truncated);
    assert_eq!(text.len(), MAX_OUTPUT_CHARS);
}

#[test]
fn the_limit_counts_characters_and_never_cuts_inside_one() {
    let mut transcript = Transcript::default();
    let chunk = "é".repeat(1000);
    for _ in 0..70 {
        transcript.push(chunk.as_bytes());
    }
    let (text, truncated) = transcript.finish();
    assert!(truncated);
    assert_eq!(text.matches('é').count(), MAX_OUTPUT_CHARS);
    assert!(text.contains("[... 10000 characters omitted ...]"));
}

#[test]
fn a_character_split_across_chunks_is_put_back_together() {
    let bytes = "a€b".as_bytes();
    for cut in 1..bytes.len() {
        let mut transcript = Transcript::default();
        transcript.push(&bytes[..cut]);
        transcript.push(&bytes[cut..]);
        assert_eq!(transcript.finish().0, "a€b", "cut at {cut}");
    }
}

#[test]
fn bytes_that_are_not_text_become_replacement_characters() {
    let mut transcript = Transcript::default();
    transcript.push(b"ok \xff\xfe end ");
    // The start of a character that never completes.
    transcript.push(b"\xe2\x82");
    assert_eq!(transcript.finish().0, "ok \u{fffd}\u{fffd} end \u{fffd}");
}

#[test]
fn a_denied_command_cannot_be_turned_into_something_the_runner_takes() {
    for consent in [Consent::None, Consent::User, Consent::Flag] {
        let refusal = classify("rm -rf /").authorize(consent).unwrap_err();
        assert!(matches!(refusal, Refusal::Denied { .. }));
        assert_eq!(
            refusal.to_string(),
            "command denied by local policy: rm targeting critical path: /; recursive force delete: rm -rf /"
        );
    }
    assert_eq!(
        classify("git clean -fdx")
            .authorize(Consent::None)
            .unwrap_err(),
        Refusal::ConfirmationRequired
    );
}

/// Applies `line` as a `cd` from `cwd`. The interpreter does not exist, so
/// a line that gets an answer got it without a process.
async fn cd_without_a_shell(
    line: &str,
    cwd: &Path,
    home: Option<&Path>,
    previous: Option<&Path>,
) -> Option<Result<PathBuf, CdError>> {
    let nowhere = Runner::new(Interpreter::at(PathBuf::from(
        "/nonexistent/gpt-test-shell",
    )));
    let command = classify(line).authorize(Consent::Flag).unwrap();
    nowhere
        .command(&command)
        .current_dir(cwd)
        .change_directory(home, previous)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_cd_written_out_is_resolved_without_a_shell() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir_all(cwd.join("child/deeper")).unwrap();
    std::fs::create_dir(cwd.join("~")).unwrap();
    std::fs::write(cwd.join("file"), "x").unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("projects")).unwrap();
    let root = Path::new("/");

    let go = async |line: &str| cd_without_a_shell(line, cwd, Some(home.path()), Some(root)).await;
    assert_eq!(go("cd child").await.unwrap().unwrap(), cwd.join("child"));
    assert_eq!(
        go("cd child/deeper/..").await.unwrap().unwrap(),
        cwd.join("child")
    );
    assert_eq!(go("cd ./child/").await.unwrap().unwrap(), cwd.join("child"));
    assert_eq!(go("cd .").await.unwrap().unwrap(), cwd);
    assert_eq!(go("cd").await.unwrap().unwrap(), home.path());
    assert_eq!(go("cd ~").await.unwrap().unwrap(), home.path());
    assert_eq!(
        go("cd ~/projects").await.unwrap().unwrap(),
        home.path().join("projects")
    );
    assert_eq!(
        go("cd \"$HOME/projects\"").await.unwrap().unwrap(),
        home.path().join("projects")
    );
    assert_eq!(go("cd -").await.unwrap().unwrap(), root);
    let absolute = format!("cd '{}'", cwd.join("child").display());
    assert_eq!(go(&absolute).await.unwrap().unwrap(), cwd.join("child"));

    // A quoted tilde is a directory of that name, not the home directory.
    assert_eq!(go("cd '~'").await.unwrap().unwrap(), cwd.join("~"));
    assert_eq!(go("cd \\~").await.unwrap().unwrap(), cwd.join("~"));
    let literal = go("cd '$HOME'").await.unwrap().unwrap_err();
    assert!(
        matches!(&literal, CdError::Inaccessible { dir, .. } if *dir == cwd.join("$HOME")),
        "{literal}"
    );

    let missing = go("cd nowhere").await.unwrap().unwrap_err();
    assert!(matches!(missing, CdError::Inaccessible { .. }), "{missing}");
    assert!(missing.to_string().starts_with("cd: "), "{missing}");
    let file = go("cd file").await.unwrap().unwrap_err();
    assert_eq!(
        file.to_string(),
        format!("cd: not a directory: {}", cwd.join("file").display())
    );

    assert!(go("cd child && ls").await.is_none());
    assert!(go("cd \"$(pwd)\"").await.is_none());
    assert!(go("ls").await.is_none());
}

/// Like a shell, `cd` refuses a directory that can be listed but
/// not entered.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_without_search_permission_is_not_entered() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    let go = async || cd_without_a_shell("cd locked", dir.path(), None, None).await;
    // Whoever may enter any directory (root) has nothing to be refused.
    let privileged = std::fs::metadata(locked.join(".")).is_ok();
    let refused = go().await.unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    if !privileged {
        let refused = refused.unwrap_err();
        assert!(
            matches!(
                &refused,
                CdError::Inaccessible { dir, source }
                    if *dir == locked && source.kind() == io::ErrorKind::PermissionDenied
            ),
            "{refused}"
        );
        assert!(
            refused.to_string().starts_with("cd: ") && refused.to_string().contains("ermission"),
            "{refused}"
        );
    }
    assert_eq!(go().await.unwrap().unwrap(), locked);
}

#[tokio::test]
async fn a_cd_without_a_home_or_a_previous_directory_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let go = async |line: &str| {
        cd_without_a_shell(line, dir.path(), None, None)
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
    };
    assert_eq!(go("cd").await, "cd: HOME is not set");
    assert_eq!(go("cd ~/x").await, "cd: HOME is not set");
    assert_eq!(go("cd -").await, "cd: no previous directory");
}

/// The runs below go through a real `sh`.
#[cfg(unix)]
mod running {
    use super::*;
    use crate::hooks::HookOutcome;
    use crate::policy::Policy;

    fn sh() -> Interpreter {
        Interpreter::for_model(Some("/bin/sh"))
    }

    fn runner() -> Runner {
        Runner::new(sh())
    }

    /// Authorises a line the policy allows as it is.
    fn allowed(line: &str) -> Authorized {
        classify(line).authorize(Consent::None).unwrap()
    }

    /// A line the test wrote, with shell features the policy would ask
    /// about: run as the user's own.
    fn typed(line: &str) -> Authorized {
        Authorized::user_issued(line)
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Out(String),
        Hook(HookEvent, HookOutcome, String),
    }

    fn recorder() -> (
        Arc<Mutex<Vec<Seen>>>,
        impl FnMut(RunEvent<'_>) + Send + 'static,
    ) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let seen = Arc::clone(&seen);
            move |event: RunEvent<'_>| {
                let entry = match event {
                    RunEvent::Output(bytes) => {
                        Seen::Out(String::from_utf8_lossy(bytes).into_owned())
                    }
                    RunEvent::Hook(report) => {
                        Seen::Hook(report.event, report.outcome.clone(), report.output.clone())
                    }
                };
                seen.lock().unwrap().push(entry);
            }
        };
        (seen, sink)
    }

    #[tokio::test]
    async fn an_allowed_command_runs_and_its_output_is_captured() {
        let result = runner()
            .command(&allowed("echo hi"))
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, "hi\n");
        assert_eq!(result.exit.code, Some(0));
        assert!(result.success());
        assert!(!result.truncated);
    }

    #[tokio::test]
    async fn a_confirmed_command_runs_and_keeps_its_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let verdict = classify("chmod -R 755 .");
        assert_eq!(verdict.decision(), crate::Decision::NeedsConfirm);
        let confirmed = verdict.authorize(Consent::Flag).unwrap();
        let result = runner()
            .command(&confirmed)
            .current_dir(dir.path())
            .output()
            .await
            .unwrap();
        assert!(result.success(), "{}", result.output);
    }

    #[tokio::test]
    async fn stdout_and_stderr_come_back_as_one_text_in_the_order_written() {
        let line = "i=0; while [ $i -lt 30 ]; do echo out-$i; echo err-$i >&2; i=$((i+1)); done";
        let expected: String = (0..30).map(|i| format!("out-{i}\nerr-{i}\n")).collect();
        let (seen, sink) = recorder();
        let result = runner()
            .command(&typed(line))
            .on_event(sink)
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, expected);

        let live: String = seen
            .lock()
            .unwrap()
            .iter()
            .map(|entry| match entry {
                Seen::Out(text) => text.as_str(),
                Seen::Hook(..) => "",
            })
            .collect();
        assert_eq!(live, expected);
    }

    #[tokio::test]
    async fn the_command_runs_in_the_given_directory_with_the_given_variables() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let result = runner()
            .command(&typed("pwd -P; printf '%s' \"$GPT_RUNNER_TEST\""))
            .current_dir(&real)
            .env("GPT_RUNNER_TEST", "forty two")
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, format!("{}\nforty two", real.display()));
    }

    #[tokio::test]
    async fn a_captured_command_reads_nothing_unless_it_is_given_input() {
        let nothing = runner().command(&allowed("cat")).output().await.unwrap();
        assert_eq!(nothing.output, "");
        assert!(nothing.success());

        let fed = runner()
            .command(&allowed("cat"))
            .stdin(Stdin::Bytes(b"from the caller".to_vec()))
            .output()
            .await
            .unwrap();
        assert_eq!(fed.output, "from the caller");
    }

    #[tokio::test]
    async fn exit_statuses_and_signals_are_told_apart() {
        let failed = runner().command(&typed("exit 3")).output().await.unwrap();
        assert_eq!(failed.exit.code, Some(3));
        assert_eq!(failed.exit.shell_code(), 3);
        assert!(!failed.success());

        let killed = runner()
            .command(&typed("kill -TERM $$"))
            .output()
            .await
            .unwrap();
        assert_eq!(killed.exit.code, None);
        assert_eq!(killed.exit.signal, Some(15));
        assert_eq!(killed.exit.shell_code(), 143);
        assert!(!killed.exit.timed_out);
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_is_an_error_not_an_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let error = runner()
            .command(&allowed("echo hi"))
            .current_dir(dir.path().join("gone"))
            .output()
            .await
            .unwrap_err();
        assert!(
            matches!(error, RunError::Process(ProcessError::WorkingDir { .. })),
            "{error}"
        );
        assert!(error.to_string().contains("does not exist"), "{error}");

        let nowhere = Runner::new(Interpreter::at(PathBuf::from(
            "/nonexistent/gpt-test-shell",
        )));
        let error = nowhere
            .command(&allowed("echo hi"))
            .output()
            .await
            .unwrap_err();
        assert!(
            matches!(error, RunError::Process(ProcessError::NotFound { .. })),
            "{error}"
        );
        assert!(!error.is_cancelled());
    }

    #[tokio::test]
    async fn a_command_over_the_time_limit_is_stopped_with_what_it_printed() {
        let started = Instant::now();
        let result = runner()
            .timeout(Some(Duration::from_millis(300)))
            .command(&typed("echo begun; sleep 30"))
            .output()
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(result.exit.timed_out);
        assert_eq!(result.exit.shell_code(), 124);
        assert!(!result.success());
        assert_eq!(result.output, "begun\n");
    }

    #[tokio::test]
    async fn the_time_limit_stops_background_children_too() {
        let started = Instant::now();
        let result = runner()
            .timeout(Some(Duration::from_millis(300)))
            .command(&typed("sleep 30 & sleep 30 & wait"))
            .output()
            .await
            .unwrap();
        assert!(result.exit.timed_out);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn without_a_time_limit_a_command_runs_to_its_end() {
        let result = Runner::new(sh())
            .timeout(None)
            .command(&allowed("echo done"))
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, "done\n");
        assert!(!result.exit.timed_out);
    }

    #[tokio::test]
    async fn cancelling_stops_the_command() {
        let cancel = CancellationToken::new();
        let started = Instant::now();
        // The command says when it is running; that is when it is cancelled.
        let trigger = cancel.clone();
        let error = runner()
            .command(&typed("echo running; sleep 30"))
            .cancel(cancel)
            .on_event(move |event| {
                if matches!(event, RunEvent::Output(_)) {
                    trigger.cancel();
                }
            })
            .output()
            .await
            .unwrap_err();
        assert!(error.is_cancelled(), "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
        // What the command printed before it was stopped is not lost.
        assert!(
            matches!(&error, RunError::Cancelled { output, truncated: false } if output == "running\n"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_run_cancelled_before_it_starts_runs_nothing() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let dir = tempfile::tempdir().unwrap();
        let error = runner()
            .command(&typed("touch started"))
            .current_dir(dir.path())
            .cancel(cancel)
            .output()
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RunError::Cancelled { output, .. } if output.is_empty()),
            "{error:?}"
        );
        assert!(!dir.path().join("started").exists());
    }

    #[tokio::test]
    async fn long_output_is_capped_while_all_of_it_is_forwarded() {
        let forwarded = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&forwarded);
        let line = "i=0; while [ $i -lt 7000 ]; do echo 0123456789; i=$((i+1)); done";
        let result = runner()
            .command(&typed(line))
            .on_event(move |event| {
                if let RunEvent::Output(bytes) = event {
                    *counter.lock().unwrap() += bytes.len();
                }
            })
            .output()
            .await
            .unwrap();
        assert!(result.success());
        assert!(result.truncated);
        assert_eq!(*forwarded.lock().unwrap(), 77_000);
        let marker = "\n[... 17000 characters omitted ...]\n";
        assert_eq!(result.output.len(), MAX_OUTPUT_CHARS + marker.len());
        assert!(result.output.starts_with("0123456789\n"));
        assert!(result.output.ends_with("0123456789\n"));
        assert!(result.output.contains(marker));
    }

    #[tokio::test]
    async fn hooks_fire_around_the_command_and_are_told_how_it_went() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let hooks = Hooks {
            pre_command: vec!["printf 'pre:%s:' \"$GPT_COMMAND\"; pwd -P".into()],
            post_command: vec![
                "printf 'post:%s:%s:' \"$GPT_EXIT_CODE\" \"$GPT_COMMAND\"; cat".into(),
            ],
            ..Hooks::default()
        };
        let (seen, sink) = recorder();
        let result = runner()
            .hooks(hooks, Interpreter::for_user(Some("/bin/sh")))
            .command(&typed("echo body; exit 4"))
            .current_dir(&real)
            .on_event(sink)
            .output()
            .await
            .unwrap();
        assert_eq!(result.exit.code, Some(4));

        let seen = seen.lock().unwrap();
        assert_eq!(
            *seen,
            [
                Seen::Hook(
                    HookEvent::PreCommand,
                    HookOutcome::Succeeded,
                    format!("pre:echo body; exit 4:{}\n", real.display())
                ),
                Seen::Out("body\n".into()),
                Seen::Hook(
                    HookEvent::PostCommand,
                    HookOutcome::Succeeded,
                    "post:4:echo body; exit 4:body\n".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_failing_hook_does_not_stop_the_command() {
        let hooks = Hooks {
            pre_command: vec!["exit 9".into()],
            ..Hooks::default()
        };
        let (seen, sink) = recorder();
        let result = runner()
            .hooks(hooks, sh())
            .command(&allowed("echo still-runs"))
            .on_event(sink)
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, "still-runs\n");
        assert_eq!(
            seen.lock().unwrap()[0],
            Seen::Hook(HookEvent::PreCommand, HookOutcome::Failed(9), String::new())
        );
    }

    #[tokio::test]
    async fn a_line_classified_for_another_shell_is_not_run() {
        let verdict = Policy::new(Dialect::PowerShell).classify("Get-ChildItem");
        let authorized = verdict.authorize(Consent::None).unwrap();
        let hooks = Hooks {
            pre_command: vec!["echo fired".into()],
            ..Hooks::default()
        };
        let (seen, sink) = recorder();
        let error = runner()
            .hooks(hooks, sh())
            .command(&authorized)
            .on_event(sink)
            .output()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the command was classified as a powershell line but would be run by sh"
        );
        assert!(seen.lock().unwrap().is_empty());

        let error = runner()
            .command(&authorized)
            .interactive()
            .await
            .unwrap_err();
        assert!(matches!(error, RunError::DialectMismatch { .. }));
    }

    #[tokio::test]
    async fn an_interactive_run_reports_the_exit_and_fires_the_hooks() {
        let hooks = Hooks {
            post_command: vec!["printf '%s' \"$GPT_EXIT_CODE\"".into()],
            ..Hooks::default()
        };
        let (seen, sink) = recorder();
        let exit = runner()
            .hooks(hooks, sh())
            .command(&typed("exit 3"))
            .stdin(Stdin::Null)
            .on_event(sink)
            .interactive()
            .await
            .unwrap();
        assert_eq!(exit.code, Some(3));
        assert_eq!(
            *seen.lock().unwrap(),
            [Seen::Hook(
                HookEvent::PostCommand,
                HookOutcome::Succeeded,
                "3".into()
            )]
        );
    }

    #[tokio::test]
    async fn a_hook_is_told_where_the_command_runs_even_without_a_directory() {
        let hooks = Hooks {
            pre_command: vec!["printf '%s' \"${GPT_WORK_DIR-UNSET}\"".into()],
            ..Hooks::default()
        };
        let (seen, sink) = recorder();
        runner()
            .hooks(hooks, sh())
            .command(&allowed("true"))
            .on_event(sink)
            .output()
            .await
            .unwrap();
        let here = std::env::current_dir().unwrap();
        assert_eq!(
            seen.lock().unwrap()[0],
            Seen::Hook(
                HookEvent::PreCommand,
                HookOutcome::Succeeded,
                here.display().to_string()
            )
        );
    }

    #[tokio::test]
    async fn a_cd_carries_over_to_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(cwd.join("child")).unwrap();

        let runner = runner();
        let command = allowed("cd child");
        let run = runner.command(&command).current_dir(&cwd);
        let next = run.change_directory(None, None).await.unwrap().unwrap();
        let next = next.unwrap();
        let result = runner
            .command(&allowed("pwd"))
            .current_dir(&next)
            .output()
            .await
            .unwrap();
        assert_eq!(result.output, format!("{}\n", cwd.join("child").display()));

        // A line that is more than a `cd` is run like any other.
        let command = allowed("cd child && pwd");
        let run = runner.command(&command).current_dir(&cwd);
        assert!(run.change_directory(None, None).await.unwrap().is_none());
        let result = run.output().await.unwrap();
        assert_eq!(result.output, format!("{}\n", cwd.join("child").display()));
    }

    #[tokio::test]
    async fn a_cd_only_the_shell_can_expand_is_run_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(cwd.join("child/deeper")).unwrap();
        std::fs::create_dir(cwd.join("before")).unwrap();
        let previous = cwd.join("before");

        let go = async |line: &str, from: &Path| {
            let command = classify(line).authorize(Consent::Flag).unwrap();
            runner()
                .command(&command)
                .current_dir(from)
                .env("GPT_CD_TEST", cwd.join("child"))
                .change_directory(None, Some(&previous))
                .await
                .unwrap()
                .expect("a cd line")
        };
        assert_eq!(
            go("cd $GPT_CD_TEST", &cwd).await.unwrap(),
            cwd.join("child")
        );
        assert_eq!(
            go("cd \"$GPT_CD_TEST/deeper\" # there", &cwd)
                .await
                .unwrap(),
            cwd.join("child/deeper")
        );
        assert_eq!(go("cd chi*", &cwd).await.unwrap(), cwd.join("child"));
        assert_eq!(go("cd \"$PWD/..\"", &cwd.join("child")).await.unwrap(), cwd);
        // `$OLDPWD` rather than `~-`: these lines run under /bin/sh, which
        // is dash on Debian and Ubuntu, and dash has no `~-`.
        assert_eq!(go("cd $OLDPWD", &cwd).await.unwrap(), previous);

        let refused = go("cd \"$GPT_CD_TEST/missing\"", &cwd).await.unwrap_err();
        assert!(matches!(refused, CdError::Refused(_)), "{refused:?}");
        assert!(refused.to_string().contains("missing"), "{refused}");
    }

    #[tokio::test]
    async fn hooks_fire_around_a_cd_as_around_any_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("child")).unwrap();
        let hooks = Hooks {
            pre_command: vec!["printf 'pre:%s' \"$GPT_COMMAND\"".into()],
            post_command: vec!["printf 'post:%s' \"$GPT_EXIT_CODE\"".into()],
            ..Hooks::default()
        };
        for (line, status) in [("cd child", "0"), ("cd nowhere", "1"), ("cd chi*", "0")] {
            let (seen, sink) = recorder();
            let command = allowed(line);
            let moved = runner()
                .hooks(hooks.clone(), sh())
                .command(&command)
                .current_dir(dir.path())
                .on_event(sink)
                .change_directory(None, None)
                .await
                .unwrap()
                .expect("a cd line");
            assert_eq!(moved.is_ok(), status == "0", "{line}");
            assert_eq!(
                *seen.lock().unwrap(),
                [
                    Seen::Hook(
                        HookEvent::PreCommand,
                        HookOutcome::Succeeded,
                        format!("pre:{line}")
                    ),
                    Seen::Hook(
                        HookEvent::PostCommand,
                        HookOutcome::Succeeded,
                        format!("post:{status}")
                    ),
                ],
                "{line}"
            );
        }
    }
}

/// The runs below go through the real `cmd` and PowerShell. No test above
/// starts either: they are the only check that a line reaches them as it
/// was written.
#[cfg(windows)]
mod windows_shells {
    use super::*;
    use crate::hooks::HookOutcome;

    fn cmd() -> Runner {
        Runner::new(Interpreter::named("cmd"))
    }

    fn powershell() -> Runner {
        let interpreter = Interpreter::for_model(None);
        assert_eq!(interpreter.dialect(), Dialect::PowerShell);
        Runner::new(interpreter)
    }

    fn typed(line: &str) -> Authorized {
        Authorized::user_issued(line)
    }

    fn lines(output: &str) -> Vec<&str> {
        output.lines().map(str::trim_end).collect()
    }

    #[tokio::test]
    async fn cmd_gets_quotes_and_operators_as_they_were_typed() {
        let result = cmd()
            .command(&typed("echo \"a b\"& echo c"))
            .output()
            .await
            .unwrap();
        assert_eq!(lines(&result.output), ["\"a b\"", "c"]);
        assert!(result.success());
    }

    #[tokio::test]
    async fn cmd_reports_the_exit_code_of_the_line() {
        let result = cmd().command(&typed("exit /b 3")).output().await.unwrap();
        assert_eq!(result.exit.code, Some(3));
        assert!(!result.success());
    }

    #[tokio::test]
    async fn powershell_gets_quotes_as_they_were_typed_and_reports_the_exit_code() {
        let result = powershell()
            .command(&typed("Write-Output \"a 'b' c\"; exit 3"))
            .output()
            .await
            .unwrap();
        assert_eq!(lines(&result.output), ["a 'b' c"]);
        assert_eq!(result.exit.code, Some(3));
    }

    #[tokio::test]
    async fn a_hook_runs_under_cmd_with_its_environment() {
        let hooks = Hooks {
            pre_command: vec!["echo %GPT_EVENT%:%GPT_COMMAND%".into()],
            ..Hooks::default()
        };
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let reports = Arc::clone(&reports);
            move |event: RunEvent<'_>| {
                if let RunEvent::Hook(report) = event {
                    let said = report.output.trim().to_owned();
                    reports.lock().unwrap().push((report.outcome.clone(), said));
                }
            }
        };
        cmd()
            .hooks(hooks, Interpreter::for_user(None))
            .command(&typed("ver"))
            .on_event(sink)
            .output()
            .await
            .unwrap();
        assert_eq!(
            *reports.lock().unwrap(),
            [(HookOutcome::Succeeded, "pre_command:ver".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_cd_is_run_by_the_shell_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(cwd.join("child dir")).unwrap();
        let target = std::fs::canonicalize(cwd.join("child dir")).unwrap();

        for (runner, line) in [
            (cmd(), "cd \"child dir\""),
            (powershell(), "Set-Location 'child dir'"),
        ] {
            let command = typed(line);
            let moved = runner
                .command(&command)
                .current_dir(dir.path())
                .change_directory(None, None)
                .await
                .unwrap()
                .expect("a cd line")
                .unwrap();
            assert_eq!(std::fs::canonicalize(moved).unwrap(), target, "{line}");

            let command = typed("cd no-such-directory");
            let refused = runner
                .command(&command)
                .current_dir(dir.path())
                .change_directory(None, None)
                .await
                .unwrap()
                .expect("a cd line");
            assert!(matches!(refused, Err(CdError::Refused(_))), "{refused:?}");
        }
    }
}
