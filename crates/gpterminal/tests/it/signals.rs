//! A signal during a command cancels the work in flight and the process
//! exits with the status of the signal, without an error block.

#![cfg(unix)]

use std::sync::Mutex;
use std::time::Duration;

use gpterminal_exec::Program;
use tokio::sync::oneshot;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::Sandbox;

/// Answers far too late, and tells the test when the request has arrived.
struct Stalled {
    arrived: Mutex<Option<oneshot::Sender<()>>>,
}

impl Respond for Stalled {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        if let Some(arrived) = self.arrived.lock().expect("lock").take() {
            let _ = arrived.send(());
        }
        ResponseTemplate::new(200).set_delay(Duration::from_secs(120))
    }
}

async fn exit_code_after(signal: &str) -> (Option<i32>, String) {
    let (arrived, request_arrived) = oneshot::channel();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(Stalled {
            arrived: Mutex::new(Some(arrived)),
        })
        .mount(&server)
        .await;

    let sandbox = Sandbox::new();
    let (set, removed) = sandbox.environment();
    let mut program = Program::new(env!("CARGO_BIN_EXE_gpterminal"))
        .args(["--api-base-url", &format!("{}/v1", server.uri())])
        .args([
            "--api-key",
            "sk-test-0123456789abcdefghij",
            "config",
            "models",
        ])
        .envs(set);
    for name in removed {
        program = program.env_remove(name);
    }
    let mut child = program.spawn_piped().expect("start the binary");
    let mut stderr = child.stderr.take().expect("stderr is piped");

    // The command is now waiting for the provider: that is the work the
    // signal has to cancel.
    request_arrived
        .await
        .expect("the request reaches the server");
    let pid = child.id().expect("the process is running").to_string();
    let sent = Program::new("kill")
        .args([signal, &pid])
        .output()
        .await
        .expect("send the signal");
    assert!(sent.success(), "kill failed: {}", sent.stderr_text());

    let exit = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("the process exits promptly after the signal")
        .expect("wait for the binary");
    let mut printed = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut printed)
        .await
        .expect("read stderr");
    (exit.code, printed)
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_cancels_the_request_and_exits_130_quietly() {
    let (code, stderr) = exit_code_after("-INT").await;
    assert_eq!(code, Some(130));
    assert_eq!(stderr, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn termination_exits_with_the_status_of_the_signal() {
    let (code, stderr) = exit_code_after("-TERM").await;
    assert_eq!(code, Some(143));
    assert_eq!(stderr, "");
}

/// Ctrl-\ is handled like SIGTERM, not left to end the process
/// where it stands, without a core dump and with its children behind.
#[tokio::test(flavor = "multi_thread")]
async fn quit_is_handled_like_termination() {
    let (code, stderr) = exit_code_after("-QUIT").await;
    assert_eq!(code, Some(131));
    assert_eq!(stderr, "");
}
