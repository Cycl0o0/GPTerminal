//! The helper processes are this test binary started again: `child_process`
//! acts on an environment variable, which keeps every test portable instead of
//! leaning on `sh` or `cmd`.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

const CHILD_MODE: &str = "GPTERMINAL_EXEC_TEST_CHILD";
const HELPER_ARGS: [&str; 3] = ["--exact", "process::tests::child_process", "--nocapture"];

fn helper(mode: impl AsRef<str>) -> Program {
    Program::new(std::env::current_exe().expect("path of the test binary"))
        .args(HELPER_ARGS)
        .env(CHILD_MODE, mode.as_ref())
}

fn open_lock(path: &str) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .expect("open lock file")
}

fn hang() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn spawn_helper(mode: String) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().expect("path of the test binary"))
        .args(HELPER_ARGS)
        .env(CHILD_MODE, mode)
        .spawn()
        .expect("spawn grandchild")
}

/// Not a test of its own: the body of the helper processes.
#[test]
fn child_process() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return;
    };
    let (name, arg) = mode.split_once(':').unwrap_or((&mode, ""));
    match name {
        "echo" => {
            println!("out-line");
            eprintln!("err-line");
        }
        "interleave" => {
            for round in 0..40 {
                println!("out-{round}");
                eprintln!("err-{round}");
            }
        }
        "exit" => std::process::exit(arg.parse().expect("exit code")),
        "stdin" => {
            let mut data = Vec::new();
            std::io::stdin().read_to_end(&mut data).expect("read stdin");
            println!(
                "stdin-bytes={} text={}",
                data.len(),
                String::from_utf8_lossy(&data)
            );
        }
        "cat" => {
            for line in std::io::stdin().lines() {
                println!("echo:{}", line.expect("stdin line"));
            }
        }
        "flood" => {
            let lines: usize = arg.parse().expect("line count");
            let mut out = std::io::stdout().lock();
            for n in 0..lines {
                writeln!(out, "{n:07}").expect("write");
            }
        }
        "env" => println!(
            "{arg}={}",
            std::env::var(arg).unwrap_or_else(|_| "<unset>".into())
        ),
        "cwd-has" => println!("exists={}", Path::new(arg).exists()),
        "hang" => {
            println!("started");
            hang();
        }
        // Holds an exclusive lock for as long as it lives: the lock becoming
        // free is how a test observes that this process is gone.
        "hold" => {
            let file = open_lock(arg);
            file.lock().expect("lock");
            println!("ready");
            hang();
        }
        "tree" => {
            // The grandchild never exits on its own, so neither does this.
            let _ = spawn_helper(format!("hold:{arg}")).wait();
        }
        "linger" => {
            let file = open_lock(arg);
            file.lock().expect("lock");
            File::create(format!("{arg}.ready")).expect("ready marker");
            while !Path::new(&format!("{arg}.release")).exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        "background" => {
            // Exiting before the grandchild does is the point of this mode.
            drop(spawn_helper(format!("linger:{arg}")));
            while !Path::new(&format!("{arg}.ready")).exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        "relay" => {
            let inner = helper("stdin")
                .stdin(Stdin::Inherit)
                .output_blocking()
                .expect("inner helper");
            print!("{}", inner.stdout_text());
        }
        // Turns into the helper named after the colon, and says so if it
        // is still there afterwards.
        #[cfg(unix)]
        "become" => {
            println!("pid-before={}", std::process::id());
            let error = helper(arg).env("GPT_TEST_VALUE", "kept").replace_process();
            println!("still here: {error}");
        }
        #[cfg(unix)]
        "become-program" => {
            let error = Program::new(arg).replace_process();
            println!("still here: {error}");
        }
        "pid" => println!("pid-after={}", std::process::id()),
        // Leaves the process group of whoever started it, then behaves like
        // `hold`.
        #[cfg(unix)]
        "escape" => {
            nix::unistd::setsid().expect("a background child can start a session");
            let file = open_lock(arg);
            file.lock().expect("lock");
            println!("ready");
            hang();
        }
        #[cfg(unix)]
        "escape-tree" => {
            let _ = spawn_helper(format!("escape:{arg}")).wait();
        }
        "tty" => println!("tty={}", controlling_terminal()),
        "tty-relay" => {
            println!("outer-tty={}", controlling_terminal());
            let inner = helper("tty").output_blocking().expect("inner helper");
            for line in inner.stdout_text().lines() {
                if line.starts_with("tty=") {
                    println!("inner-{line}");
                }
            }
        }
        // Runs `hold` on a thread that has no cancellation token, as a
        // blocking caller would, while the main thread waits to be told to
        // end.
        "guarded" => {
            let lock = arg.to_owned();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let ended = runtime.block_on(async {
                let ended = kill_all_on_termination();
                tokio::pin!(ended);
                // The first poll installs the signal handlers. Only after it
                // may the child announce itself, because that announcement
                // is what the test waits for before it sends the signal.
                tokio::select! {
                    biased;
                    early = &mut ended => return early,
                    () = std::future::ready(()) => {}
                }
                std::thread::spawn(move || {
                    let _ = helper(format!("hold:{lock}"))
                        .on_output(|_, chunk| {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(chunk);
                            let _ = out.flush();
                        })
                        .output_blocking();
                });
                ended.await
            });
            println!("ended={:?}", ended.expect("signal handlers"));
        }
        other => panic!("unknown helper mode {other}"),
    }
    std::io::stdout().flush().expect("flush");
    // Leaving through the harness would append its summary to stdout.
    std::process::exit(0);
}

fn controlling_terminal() -> &'static str {
    match File::open("/dev/tty") {
        Ok(_) => "open",
        Err(_) => "none",
    }
}

/// Waits until a helper holds the lock: the tree under test is then complete.
#[cfg(unix)]
async fn wait_until_locked(path: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !is_locked(path) {
        assert!(Instant::now() < deadline, "the helper never took the lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until nothing holds the lock any more, which is when the process
/// that took it has died. Death follows the kill asynchronously, so this polls.
async fn wait_until_unlocked(path: &str) {
    let file = open_lock(path);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match file.try_lock() {
            Ok(()) => return,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => panic!("lock {path}: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "a process of the tree is still alive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn is_locked(path: &str) -> bool {
    matches!(open_lock(path).try_lock(), Err(TryLockError::WouldBlock))
}

fn lock_path(dir: &tempfile::TempDir) -> String {
    dir.path().join("lock").to_string_lossy().into_owned()
}

#[tokio::test]
async fn captures_stdout_and_stderr_separately() {
    let output = helper("echo").output().await.unwrap();
    assert_eq!(output.code, Some(0));
    assert_eq!(output.signal, None);
    assert!(output.success());
    assert!(!output.truncated && !output.timed_out);
    assert!(output.stdout_text().contains("out-line"));
    assert!(!output.stdout_text().contains("err-line"));
    assert_eq!(output.stderr_text().trim(), "err-line");
}

#[tokio::test]
async fn merge_stderr_folds_both_streams_into_stdout() {
    let output = helper("echo").merge_stderr().output().await.unwrap();
    let text = output.stdout_text();
    assert!(
        text.contains("out-line") && text.contains("err-line"),
        "{text}"
    );
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn merged_output_is_in_the_order_it_was_written() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let streams = Arc::clone(&seen);
    let output = helper("interleave")
        .merge_stderr()
        .on_output(move |stream, _| streams.lock().unwrap().push(stream))
        .output()
        .await
        .unwrap();
    let text = output.stdout_text();
    let written: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("out-") || line.starts_with("err-"))
        .collect();
    let expected: Vec<String> = (0..40)
        .flat_map(|round| [format!("out-{round}"), format!("err-{round}")])
        .collect();
    assert_eq!(written, expected);
    assert!(output.stderr.is_empty());
    // One pipe carries both, so every chunk is reported as stdout.
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|stream| *stream == OutputStream::Stdout));
}

#[tokio::test]
async fn reports_the_exit_code() {
    let output = helper("exit:7").output().await.unwrap();
    assert_eq!(output.code, Some(7));
    assert!(!output.success());
    assert_eq!(output.exit().shell_code(), 7);
}

/// The value a helper printed as `<key>=<value>` on a line of its own.
#[cfg(unix)]
fn printed<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
}

#[cfg(unix)]
#[tokio::test]
async fn replacing_the_process_keeps_its_id_and_ends_with_the_programs_status() {
    let output = helper("become:pid").output().await.unwrap();
    let text = output.stdout_text();
    let before = printed(&text, "pid-before").expect("the helper started");
    assert_eq!(printed(&text, "pid-after"), Some(before), "{text}");
    assert!(!text.contains("still here"), "{text}");

    // The arguments and the environment asked for are the program's.
    let output = helper("become:env:GPT_TEST_VALUE").output().await.unwrap();
    let text = output.stdout_text();
    assert_eq!(printed(&text, "GPT_TEST_VALUE"), Some("kept"), "{text}");

    let output = helper("become:exit:7").output().await.unwrap();
    assert_eq!(output.code, Some(7));
}

#[cfg(unix)]
#[tokio::test]
async fn a_program_that_cannot_take_over_leaves_the_process_running_with_the_reason() {
    let output = helper("become-program:gpterminal-no-such-program-7f3a")
        .output()
        .await
        .unwrap();
    let text = output.stdout_text();
    assert!(
        text.contains("still here: gpterminal-no-such-program-7f3a: command not found"),
        "{text}"
    );
    assert!(output.success());
}

#[tokio::test]
async fn a_missing_program_is_an_error_not_an_exit_status() {
    let error = Program::new("gpterminal-no-such-program-7f3a")
        .output()
        .await
        .unwrap_err();
    assert!(matches!(error, ProcessError::NotFound { .. }), "{error:?}");
    assert_eq!(
        error.to_string(),
        "gpterminal-no-such-program-7f3a: command not found"
    );

    let error = Program::new("gpterminal-no-such-program-7f3a")
        .status()
        .await
        .unwrap_err();
    assert!(matches!(error, ProcessError::NotFound { .. }), "{error:?}");

    let error = Program::new("gpterminal-no-such-program-7f3a")
        .spawn_piped()
        .unwrap_err();
    assert!(matches!(error, ProcessError::NotFound { .. }), "{error:?}");
}

#[tokio::test]
async fn a_missing_working_directory_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    let error = helper("echo")
        .current_dir(&gone)
        .output()
        .await
        .unwrap_err();
    match error {
        ProcessError::WorkingDir { dir, .. } => assert_eq!(dir, gone),
        other => panic!("unexpected error {other:?}"),
    }

    // The operating systems disagree on the error for an unusable working
    // directory; a file in its place gets yet another one.
    let file = dir.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let error = helper("echo")
        .current_dir(&file)
        .output()
        .await
        .unwrap_err();
    match error {
        ProcessError::WorkingDir { dir, .. } => assert_eq!(dir, file),
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test]
async fn runs_in_the_requested_directory_with_the_requested_environment() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("marker"), b"").unwrap();
    let output = helper("cwd-has:marker")
        .current_dir(dir.path())
        .output()
        .await
        .unwrap();
    assert!(output.stdout_text().contains("exists=true"));

    let output = helper("env:GPT_TEST_VALUE")
        .env("GPT_TEST_VALUE", "on")
        .output()
        .await
        .unwrap();
    assert!(output.stdout_text().contains("GPT_TEST_VALUE=on"));

    let output = helper("env:GPT_TEST_VALUE")
        .envs([("GPT_TEST_VALUE", "on")])
        .env_remove("GPT_TEST_VALUE")
        .output()
        .await
        .unwrap();
    assert!(output.stdout_text().contains("GPT_TEST_VALUE=<unset>"));
}

#[tokio::test]
async fn stdin_is_empty_by_default_for_captured_runs() {
    let output = helper("stdin").output().await.unwrap();
    assert!(
        output.stdout_text().contains("stdin-bytes=0 "),
        "{}",
        output.stdout_text()
    );
}

#[tokio::test]
async fn stdin_bytes_reach_the_child_followed_by_end_of_file() {
    let output = helper("stdin")
        .stdin(Stdin::Bytes(b"hello".to_vec()))
        .output()
        .await
        .unwrap();
    assert!(output.stdout_text().contains("stdin-bytes=5 text=hello"));
}

#[tokio::test]
async fn stdin_inherit_passes_this_process_input_through() {
    // The relay helper is given a pipe as stdin and starts a second helper
    // that inherits it.
    let output = helper("relay")
        .stdin(Stdin::Bytes(b"payload".to_vec()))
        .output()
        .await
        .unwrap();
    assert!(
        output.stdout_text().contains("stdin-bytes=7 text=payload"),
        "{}",
        output.stdout_text()
    );
}

#[tokio::test]
async fn a_child_that_ignores_its_input_does_not_fail_the_run() {
    let output = helper("exit:0")
        .stdin(Stdin::Bytes(vec![b'x'; 4 * 1024 * 1024]))
        .output()
        .await
        .unwrap();
    assert_eq!(output.code, Some(0));
}

#[tokio::test]
async fn output_past_the_cap_keeps_head_and_tail_and_the_child_still_finishes() {
    let output = helper("flood:50000")
        .max_output(4096)
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.code,
        Some(0),
        "the pipe must keep draining past the cap"
    );
    assert!(output.truncated);
    let text = output.stdout_text();
    assert!(
        text.len() <= 4096 + MARKER_ROOM,
        "{} bytes kept",
        text.len()
    );
    assert!(text.contains(" bytes omitted ...]"));
    assert!(text.contains("0000000\n"), "head is missing");
    assert!(text.ends_with("0049999\n"), "tail is missing");
}

#[tokio::test]
async fn the_sink_sees_all_output_as_it_arrives() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let output = helper("flood:20000")
        .max_output(1024)
        .on_output(move |stream, chunk| {
            let _ = tx.send((stream, chunk.len()));
        })
        .output()
        .await
        .unwrap();
    assert!(output.truncated);
    let mut seen = 0;
    while let Ok((stream, len)) = rx.try_recv() {
        assert_eq!(stream, OutputStream::Stdout);
        seen += len;
    }
    assert!(seen >= 20000 * 8, "sink saw {seen} bytes");
}

#[tokio::test]
async fn a_timeout_stops_the_process_and_says_so() {
    let output = helper("hang")
        .timeout(Duration::from_millis(300))
        .output()
        .await
        .unwrap();
    assert!(output.timed_out);
    assert!(!output.success());
    assert_eq!(output.exit().shell_code(), 124);
    #[cfg(unix)]
    assert_eq!(output.signal, Some(15), "the polite signal comes first");
}

#[tokio::test]
async fn a_timeout_kills_the_whole_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let output = helper(format!("tree:{lock}"))
        .timeout(Duration::from_millis(1500))
        .output()
        .await
        .unwrap();
    assert!(output.timed_out);
    wait_until_unlocked(&lock).await;
}

#[tokio::test]
async fn cancellation_kills_the_whole_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let token = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let run = tokio::spawn(
        helper(format!("tree:{lock}"))
            .cancel(token.clone())
            .on_output(move |_, chunk| {
                let _ = tx.send(String::from_utf8_lossy(chunk).into_owned());
            })
            .output(),
    );
    // The grandchild announces itself once it holds the lock.
    let mut seen = String::new();
    while !seen.contains("ready") {
        seen.push_str(&rx.recv().await.expect("helper output"));
    }
    assert!(is_locked(&lock));

    token.cancel();
    let error = run.await.unwrap().unwrap_err();
    assert!(matches!(error, ProcessError::Cancelled { .. }), "{error:?}");
    wait_until_unlocked(&lock).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_descendant_that_left_the_process_group_is_stopped_too() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let token = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let run = tokio::spawn(
        helper(format!("escape-tree:{lock}"))
            .cancel(token.clone())
            .on_output(move |_, chunk| {
                let _ = tx.send(String::from_utf8_lossy(chunk).into_owned());
            })
            .output(),
    );
    let mut seen = String::new();
    while !seen.contains("ready") {
        seen.push_str(&rx.recv().await.expect("helper output"));
    }
    assert!(is_locked(&lock));

    token.cancel();
    let error = run.await.unwrap().unwrap_err();
    assert!(matches!(error, ProcessError::Cancelled { .. }), "{error:?}");
    wait_until_unlocked(&lock).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_run_with_inherited_output_stops_the_descendants_of_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let token = CancellationToken::new();
    // The shell in front only silences the helper, which would otherwise
    // write into the output of the test run.
    let run = tokio::spawn(
        Program::new("sh")
            .args(["-c", r#"exec "$0" "$@" >/dev/null 2>&1"#])
            .arg(std::env::current_exe().expect("path of the test binary"))
            .args(HELPER_ARGS)
            .env(CHILD_MODE, format!("tree:{lock}"))
            .stdin(Stdin::Null)
            .cancel(token.clone())
            .status(),
    );
    wait_until_locked(&lock).await;

    token.cancel();
    let error = run.await.unwrap().unwrap_err();
    assert!(matches!(error, ProcessError::Cancelled { .. }), "{error:?}");
    wait_until_unlocked(&lock).await;
}

#[cfg(unix)]
#[test]
fn a_captured_child_has_no_controlling_terminal() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pty = native_pty_system()
        .openpty(PtySize::default())
        .expect("open a pseudo-terminal");
    let mut command = CommandBuilder::new(std::env::current_exe().expect("test binary"));
    command.args(HELPER_ARGS);
    command.env(CHILD_MODE, "tty-relay");
    let mut child = pty.slave.spawn_command(command).expect("spawn in the pty");
    drop(pty.slave);

    // Reading ends, with an error on some systems, once the last process on
    // the pseudo-terminal is gone.
    let mut reader = pty.master.try_clone_reader().expect("pty reader");
    let mut seen = String::new();
    let mut buffer = [0u8; 1024];
    while !seen.contains("inner-tty=") {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => seen.push_str(&String::from_utf8_lossy(&buffer[..n])),
        }
    }
    child.wait().expect("helper exit status");
    assert!(
        seen.contains("outer-tty=open"),
        "the helper itself must sit on the terminal: {seen:?}"
    );
    assert!(seen.contains("inner-tty=none"), "{seen:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_run_without_a_token_dies_with_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let mut parent = helper(format!("guarded:{lock}")).spawn_piped().unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines();
    loop {
        let line = lines.next_line().await.unwrap().expect("ready first");
        if line == "ready" {
            break;
        }
    }
    assert!(is_locked(&lock));

    // The parent alone is signalled, as `kill <pid>` would: its child leads
    // a session of its own and receives nothing.
    let pid = i32::try_from(parent.id().expect("still running")).unwrap();
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGTERM).unwrap();
    let mut rest = String::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        rest.push_str(&line);
    }
    assert!(rest.contains("ended=Terminate"), "{rest:?}");
    assert_eq!(parent.wait().await.unwrap().code, Some(0));
    wait_until_unlocked(&lock).await;
}

#[test]
fn every_way_of_being_told_to_end_has_its_shell_status() {
    assert_eq!(Termination::Hangup.shell_code(), 129);
    assert_eq!(Termination::Interrupt.shell_code(), 130);
    assert_eq!(Termination::Quit.shell_code(), 131);
    assert_eq!(Termination::Terminate.shell_code(), 143);
}

#[tokio::test]
async fn a_cancelled_token_prevents_the_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let token = CancellationToken::new();
    token.cancel();
    let error = helper(format!("hold:{lock}"))
        .cancel(token)
        .output()
        .await
        .unwrap_err();
    assert!(matches!(error, ProcessError::Cancelled { .. }), "{error:?}");
    assert!(
        !Path::new(&lock).exists(),
        "the helper must not have started"
    );
}

#[tokio::test]
async fn a_background_job_holding_the_pipes_does_not_block_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let output = helper(format!("background:{lock}")).output().await.unwrap();
    assert_eq!(output.code, Some(0));
    assert!(!output.timed_out);
    // The run returned although the lingering process still has stdout open.
    assert!(
        is_locked(&lock),
        "the background process should still be running"
    );

    File::create(format!("{lock}.release")).unwrap();
    wait_until_unlocked(&lock).await;
}

#[test]
fn output_blocking_works_without_a_runtime() {
    let output = helper("exit:4").output_blocking().unwrap();
    assert_eq!(output.code, Some(4));
}

#[tokio::test]
async fn output_blocking_works_inside_a_runtime() {
    let output = helper("echo").output_blocking().unwrap();
    assert!(output.stdout_text().contains("out-line"));
}

#[cfg(unix)]
fn quiet_exit(code: i32) -> Program {
    Program::new("sh").args(["-c", &format!("exit {code}")])
}

#[cfg(windows)]
fn quiet_exit(code: i32) -> Program {
    Program::new("cmd").args(["/C", &format!("exit {code}")])
}

#[tokio::test]
async fn status_reports_the_exit_code_with_inherited_output() {
    let exit = quiet_exit(3).status().await.unwrap();
    assert_eq!(exit.code, Some(3));
    assert!(!exit.success());
    assert!(quiet_exit(0).status().await.unwrap().success());
}

// Unix only: these need a program that blocks or dies by signal without
// writing to the inherited terminal, and `sh` is the one that is always there.
#[cfg(unix)]
#[tokio::test]
async fn status_honours_the_timeout() {
    let exit = Program::new("sh")
        .args(["-c", "exec sleep 30"])
        .stdin(Stdin::Null)
        .timeout(Duration::from_millis(200))
        .status()
        .await
        .unwrap();
    assert!(exit.timed_out);
    assert_eq!(exit.signal, Some(15));
}

#[cfg(unix)]
#[tokio::test]
async fn a_signal_death_is_reported_as_a_signal() {
    let output = Program::new("sh")
        .args(["-c", "kill -KILL $$"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.code, None);
    assert_eq!(output.signal, Some(9));
    assert_eq!(output.exit().shell_code(), 137);
    assert!(!output.timed_out);
}

#[tokio::test]
async fn a_piped_child_talks_over_its_streams_and_exits_at_end_of_input() {
    let mut child = helper("cat").spawn_piped().unwrap();
    assert!(child.id().is_some());
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    stdin.write_all(b"hello\n").await.unwrap();
    stdin.flush().await.unwrap();
    loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("reply before end of output");
        if line == "echo:hello" {
            break;
        }
    }
    drop(stdin);
    let exit = child.wait().await.unwrap();
    assert_eq!(exit.code, Some(0));
    assert_eq!(
        child.wait().await.unwrap(),
        exit,
        "the status is remembered"
    );
}

async fn piped_tree(lock: &str) -> PipedChild {
    let mut child = helper(format!("tree:{lock}")).spawn_piped().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("ready before end of output");
        if line == "ready" {
            return child;
        }
    }
}

#[tokio::test]
async fn killing_a_piped_child_kills_its_tree() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let mut child = piped_tree(&lock).await;
    let exit = child.kill().await.unwrap();
    assert!(!exit.success());
    #[cfg(unix)]
    assert_eq!(exit.signal, Some(9));
    wait_until_unlocked(&lock).await;
}

#[tokio::test]
async fn stopping_a_piped_child_is_polite_first_and_reaches_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let mut child = piped_tree(&lock).await;
    let exit = child.stop(Duration::from_secs(30)).await.unwrap();
    assert!(!exit.success());
    #[cfg(unix)]
    assert_eq!(exit.signal, Some(15), "the grace period was not needed");
    wait_until_unlocked(&lock).await;
}

#[tokio::test]
async fn a_piped_child_that_exited_leaves_nothing_running() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let mut child = helper(format!("background:{lock}")).spawn_piped().unwrap();
    let exit = child.wait().await.unwrap();
    assert_eq!(exit.code, Some(0));
    // Nobody releases the lingering process: it goes because the tree does.
    wait_until_unlocked(&lock).await;
}

#[test]
fn spawn_piped_outside_a_runtime_is_an_error_not_a_panic() {
    let error = helper("cat").spawn_piped().unwrap_err();
    assert!(matches!(error, ProcessError::Spawn { .. }), "{error:?}");
    assert!(
        error
            .to_string()
            .ends_with("no tokio runtime is running on this thread"),
        "{error}"
    );
}

#[tokio::test]
async fn dropping_a_piped_child_kills_its_tree() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_path(&dir);
    let child = piped_tree(&lock).await;
    assert!(is_locked(&lock));
    drop(child);
    wait_until_unlocked(&lock).await;
}

#[test]
fn find_program_resolves_names_on_the_path() {
    #[cfg(unix)]
    let name = "sh";
    #[cfg(windows)]
    let name = "cmd";
    let found = find_program(name).expect("the system shell is on PATH");
    assert!(found.is_absolute() && found.exists(), "{}", found.display());
    assert_eq!(find_program("gpterminal-no-such-program-7f3a"), None);
}

#[test]
fn capture_keeps_everything_under_the_limit() {
    let mut capture = Capture::new(10);
    capture.push(b"hello");
    capture.push(b"world");
    assert_eq!(capture.finish(), (b"helloworld".to_vec(), false));
}

/// Digits repeated to `len` bytes: any cut shows in the text.
fn digits(len: usize) -> Vec<u8> {
    (0..len).map(|n| b'0' + (n % 10) as u8).collect()
}

#[test]
fn capture_keeps_head_and_tail_around_a_marker() {
    let mut capture = Capture::new(10);
    capture.push(b"0123456789");
    capture.push(&digits(80));
    capture.push(b"KLMNOPQRST");
    let (bytes, truncated) = capture.finish();
    assert!(truncated);
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "01234\n[... 90 bytes omitted ...]\nPQRST"
    );
}

#[test]
fn capture_handles_a_chunk_larger_than_the_whole_budget() {
    let mut capture = Capture::new(4);
    let mut chunk = b"ab".to_vec();
    chunk.extend(digits(100));
    chunk.extend(b"yz");
    capture.push(&chunk);
    let (bytes, truncated) = capture.finish();
    assert!(truncated);
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "ab\n[... 100 bytes omitted ...]\nyz"
    );
}

#[test]
fn capture_with_no_budget_keeps_only_the_marker() {
    let mut capture = Capture::new(0);
    capture.push(&digits(300));
    let (bytes, truncated) = capture.finish();
    assert!(truncated);
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "\n[... 300 bytes omitted ...]\n"
    );
}

#[test]
fn a_stream_that_cutting_would_not_shorten_is_kept_whole() {
    // One byte over: 3.x-style cutting turned these eleven bytes into
    // thirty-seven.
    let mut capture = Capture::new(10);
    capture.push(b"abcdefghijk");
    assert_eq!(capture.finish(), (b"abcdefghijk".to_vec(), false));

    for (limit, len) in [(0, 1), (10, 58), (10, 59), (64, 500), (1000, 1049)] {
        let input = digits(len);
        let mut capture = Capture::new(limit);
        for chunk in input.chunks(7) {
            capture.push(chunk);
        }
        let (bytes, truncated) = capture.finish();
        assert!(bytes.len() <= len, "{len} bytes grew to {}", bytes.len());
        assert!(
            bytes.len() <= limit + MARKER_ROOM,
            "{} bytes kept under a cap of {limit}",
            bytes.len()
        );
        assert_eq!(truncated, bytes != input);
    }
}

#[test]
fn the_marker_fits_the_room_reserved_for_it() {
    let longest = format!("\n[... {} bytes omitted ...]\n", u64::MAX);
    assert!(longest.len() <= MARKER_ROOM, "{} bytes", longest.len());
}

#[test]
fn capture_never_cuts_inside_a_character() {
    // Each "é" is two bytes; a budget of 6 would cut the head after one byte
    // of the second "é" and start the tail in the middle of another.
    let text = format!("a{}", "é".repeat(40));
    assert_eq!(text.len(), 81);
    let mut capture = Capture::new(6);
    capture.push(text.as_bytes());
    let (bytes, truncated) = capture.finish();
    assert!(truncated);
    let text = String::from_utf8(bytes).expect("still valid UTF-8");
    assert_eq!(text, "aé\n[... 76 bytes omitted ...]\né");
}

#[test]
fn utf8_prefix_drops_only_an_incomplete_sequence() {
    assert_eq!(complete_utf8_prefix(b""), 0);
    assert_eq!(complete_utf8_prefix(b"abc"), 3);
    assert_eq!(complete_utf8_prefix("aé".as_bytes()), 3);
    assert_eq!(complete_utf8_prefix(&"aé".as_bytes()[..2]), 1);
    assert_eq!(complete_utf8_prefix(&"a€".as_bytes()[..3]), 1);
    assert_eq!(complete_utf8_prefix(&"a😀".as_bytes()[..4]), 1);
    assert_eq!(complete_utf8_prefix("a😀".as_bytes()), 5);
    // Not UTF-8 at all: left alone.
    assert_eq!(complete_utf8_prefix(&[0xff, 0xfe]), 2);
}

#[test]
fn shell_code_follows_shell_conventions() {
    let exit = |code, signal, timed_out| Exit {
        code,
        signal,
        timed_out,
    };
    assert_eq!(exit(Some(0), None, false).shell_code(), 0);
    assert_eq!(exit(Some(2), None, false).shell_code(), 2);
    assert_eq!(exit(None, Some(15), false).shell_code(), 143);
    assert_eq!(exit(None, Some(15), true).shell_code(), 124);
    assert_eq!(exit(None, None, false).shell_code(), 1);
    assert!(!exit(Some(0), None, true).success());
}
