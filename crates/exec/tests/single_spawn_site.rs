//! Security invariant: `gpterminal-exec` is the only crate that starts
//! processes. Everything else calls `gpterminal_exec::process`, so every
//! spawn gets the timeout, output cap and tree kill, and every command that
//! came from a model has one place where it must pass the policy.
//!
//! Two guards hold the line. Clippy resolves names, so `crates/clippy.toml`
//! disallows the spawning types and functions by path for every crate but
//! this one, whatever they are imported as. This scan is the second guard:
//! it runs with the tests, also where clippy does not, and reads text only.

use std::fs;
use std::path::{Path, PathBuf};

/// Other ways to a new process than the `Command` types: the wrapper this
/// crate builds on, and the raw system calls.
const OTHER_SPAWNERS: [&str; 6] = [
    "process_wrap",
    "CommandWrap",
    "unistd::fork",
    "unistd::exec",
    "posix_spawn",
    "CreateProcess",
];

/// True when `source` can start a process without this crate: it names the
/// spawning type of `std` or `tokio` (directly, through a `process::{...}`
/// list, a glob import or an alias of the module) or one of the other
/// spawners. Comment lines are ignored so that documentation may talk about
/// them.
fn starts_processes_itself(source: &str) -> bool {
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    // `gpterminal_exec::process` under a glob or another name is this crate.
    let foreign = |needle: &str| {
        code.match_indices(needle)
            .any(|(start, _)| !code[..start].ends_with("gpterminal_exec::"))
    };
    if code.contains("process::Command")
        || foreign("process::*")
        || foreign("process as ")
        || OTHER_SPAWNERS.iter().any(|name| code.contains(name))
    {
        return true;
    }
    code.match_indices("process::{").any(|(start, opener)| {
        let list = &code[start + opener.len()..];
        let list = &list[..list.find('}').unwrap_or(list.len())];
        list.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == "Command")
    })
}

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn only_this_crate_constructs_process_commands() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory");
    let own = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(crates, &mut files);
    assert!(
        files.iter().any(|file| !file.starts_with(own)),
        "the scan found no other crate; the workspace layout changed"
    );

    let offenders: Vec<String> = files
        .iter()
        .filter(|file| !file.starts_with(own))
        .filter(|file| starts_processes_itself(&fs::read_to_string(file).expect("read source")))
        .map(|file| file.display().to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "these files start processes themselves instead of calling gpterminal_exec::process: {offenders:#?}"
    );
}

#[test]
fn the_scan_recognises_every_way_of_naming_the_type() {
    for hit in [
        "let c = std::process::Command::new(\"git\");",
        "use tokio::process::Command;",
        "use std::process::{Command, Stdio};",
        "use std::process::{\n    ExitStatus,\n    Command,\n};",
        "use std::process;\nfn f() { process::Command::new(\"sh\"); }",
        "use tokio::{io, process::{Child, Command}};",
        "use std::process::*;\nfn f() { Command::new(\"sh\"); }",
        "use std::process as proc;\nfn f() { proc::Command::new(\"sh\"); }",
        "use tokio::process as tp;\nfn f() { tp::Command::new(\"sh\"); }",
        "let c = process_wrap::tokio::CommandWrap::with_new(\"sh\", |_| {});",
        "use process_wrap::tokio::*;",
        "nix::unistd::execvp(&program, &args)?;",
        "match unsafe { nix::unistd::fork() }? {}",
    ] {
        assert!(starts_processes_itself(hit), "missed: {hit}");
    }
    for miss in [
        "use gpterminal_exec::process::{Program, Stdin};",
        "use std::process::{ExitCode, Stdio};",
        "let c = assert_cmd::Command::cargo_bin(\"gpterminal\");",
        "let c = portable_pty::CommandBuilder::new(\"gptsh\");",
        "// wraps std::process::Command",
        "    /// See `tokio::process::Command`.",
        "enum Command { Run }\nuse std::process::exit;",
        "use gpterminal_exec::process as run;",
        "use gpterminal_exec::process::*;\nlet p = Program::new(\"git\");",
    ] {
        assert!(!starts_processes_itself(miss), "false alarm: {miss}");
    }
}
