//! The shell without a terminal: `-c`, a script file, commands on standard
//! input, startup files. Where bash is installed, a table of scripts must
//! give the same output and status under both.

use std::path::Path;

use gpterminal_exec::process::{Output, Program, Stdin, find_program};

use crate::{Sandbox, gptsh};

fn shell(sandbox: &Sandbox, args: &[&str], stdin: &str) -> Output {
    run(Program::new(gptsh()).args(args), sandbox, stdin)
}

fn run(program: Program, sandbox: &Sandbox, stdin: &str) -> Output {
    let mut program = program
        .envs(sandbox.env())
        .env("T", sandbox.home())
        .current_dir(sandbox.home())
        .stdin(Stdin::Bytes(stdin.as_bytes().to_vec()));
    // What the developer's own shell exports must not reach the one under
    // test.
    for name in ["BASH_ENV", "ENV", "PS1", "PROMPT_COMMAND", "HISTFILE"] {
        program = program.env_remove(name);
    }
    program.output_blocking().expect("the shell starts")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_command_string_gets_its_name_and_arguments_and_returns_its_status() {
    let sandbox = Sandbox::new();
    let output = shell(
        &sandbox,
        &["-c", r#"echo "$0 $1 $2 $#""#, "name", "one", "two"],
        "",
    );
    assert_eq!(stdout(&output), "name one two 2\n");
    assert_eq!(stderr(&output), "");
    assert_eq!(output.code, Some(0));

    assert_eq!(shell(&sandbox, &["-c", "exit 7"], "").code, Some(7));
    // Without a name, `$0` is the shell as it was started.
    let output = shell(&sandbox, &["-c", "echo $0"], "");
    assert_eq!(stdout(&output), format!("{}\n", gptsh().display()));
}

#[test]
fn a_command_string_prints_nothing_of_the_shell_s_own() {
    let sandbox = Sandbox::new();
    let output = shell(&sandbox, &["-c", "true"], "");
    assert_eq!(
        (stdout(&output), stderr(&output)),
        (String::new(), String::new())
    );
    assert!(
        !sandbox.config().join("shell/history").exists(),
        "a shell that reads no terminal keeps no history"
    );
}

#[test]
fn the_exit_trap_runs_and_may_decide_the_status() {
    let sandbox = Sandbox::new();
    let output = shell(
        &sandbox,
        &["-c", "trap 'echo bye; exit 9' EXIT; echo hi"],
        "",
    );
    assert_eq!(stdout(&output), "hi\nbye\n");
    assert_eq!(output.code, Some(9));
}

#[test]
fn a_script_runs_with_its_arguments() {
    let sandbox = Sandbox::new();
    let script = sandbox.home().join("job.sh");
    std::fs::write(&script, "echo \"$0|$1|$#\"\nexit 5\necho not-reached\n").expect("write");
    let path = script.display().to_string();
    let output = shell(&sandbox, &[&path, "arg"], "");
    assert_eq!(stdout(&output), format!("{path}|arg|1\n"));
    assert_eq!(output.code, Some(5));
}

#[test]
fn a_missing_script_is_reported_with_status_127() {
    let sandbox = Sandbox::new();
    let output = shell(&sandbox, &["/nonexistent/job.sh"], "");
    assert_eq!(output.code, Some(127));
    assert_eq!(stdout(&output), "");
    let message = stderr(&output);
    assert!(
        message.starts_with("gptsh: ") && message.contains("/nonexistent/job.sh"),
        "{message}"
    );
}

#[test]
fn an_invalid_option_is_a_usage_error() {
    let sandbox = Sandbox::new();
    let output = shell(&sandbox, &["-z"], "");
    assert_eq!(output.code, Some(2));
    assert_eq!(
        stderr(&output).lines().next(),
        Some("gptsh: -z: invalid option")
    );
    assert!(stderr(&output).contains("usage: gptsh"));
}

#[test]
fn commands_on_standard_input_share_it_with_what_they_run() {
    let sandbox = Sandbox::new();
    // `read` must get the line that follows it, not find it already
    // swallowed by the shell reading its script ahead; and a program that
    // reads to the end takes the rest of the script.
    let script =
        "echo first\nread word\ntaken by read\necho \"read got: $word\"\ncat\ntaken by cat\n";
    let output = shell(&sandbox, &[], script);
    assert_eq!(
        stdout(&output),
        "first\nread got: taken by read\ntaken by cat\n"
    );
    assert_eq!(output.code, Some(0));

    let output = shell(&sandbox, &[], "echo one\nexit 3\necho not-reached\n");
    assert_eq!((stdout(&output).as_str(), output.code), ("one\n", Some(3)));
}

#[test]
fn a_program_spanning_lines_on_standard_input_is_read_whole() {
    let sandbox = Sandbox::new();
    let script = "for word in a b; do\n  echo \"w:$word\"\ndone\ncat <<END\nhere $((1 + 1))\nEND\necho 'quoted\nacross lines'\n";
    let output = shell(&sandbox, &["-s", "p1"], script);
    assert_eq!(stdout(&output), "w:a\nw:b\nhere 2\nquoted\nacross lines\n");
    assert_eq!(output.code, Some(0));
}

#[test]
fn standard_input_takes_positional_parameters_with_s() {
    let sandbox = Sandbox::new();
    let output = shell(&sandbox, &["-s", "one", "two"], "echo \"$1-$2-$#\"\n");
    assert_eq!(stdout(&output), "one-two-2\n");
}

#[test]
fn set_flags_given_at_start_apply() {
    let sandbox = Sandbox::new();
    let output = shell(&sandbox, &["-e", "-c", "false; echo not-reached"], "");
    assert_eq!((stdout(&output), output.code), (String::new(), Some(1)));

    let output = shell(
        &sandbox,
        &["-u", "-c", "echo \"$unset_variable\"; echo not-reached"],
        "",
    );
    assert_eq!(stdout(&output), "");
    assert_ne!(output.code, Some(0));

    let output = shell(&sandbox, &["-x", "-c", "echo traced"], "");
    assert_eq!(stdout(&output), "traced\n");
    assert!(
        stderr(&output).contains("+ echo traced"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_login_shell_reads_the_profile_files_in_order() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.home().join(".profile"),
        "echo home-profile\nORDER=1\n",
    )
    .expect("write");
    std::fs::write(
        sandbox.config().join("shell/profile"),
        "echo own-profile after=$ORDER\n",
    )
    .expect("write");
    std::fs::write(sandbox.config().join("shell/rc"), "echo own-rc\n").expect("write");

    let output = shell(&sandbox, &["-l", "-c", "echo command"], "");
    let lines: Vec<String> = stdout(&output).lines().map(str::to_owned).collect();
    let tail: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .skip_while(|line| *line != "home-profile")
        .collect();
    assert_eq!(tail, ["home-profile", "own-profile after=1", "command"]);

    let output = shell(
        &sandbox,
        &["--login", "--noprofile", "-c", "echo command"],
        "",
    );
    assert_eq!(stdout(&output), "command\n");

    let output = shell(&sandbox, &["-c", "echo command"], "");
    assert_eq!(
        stdout(&output),
        "command\n",
        "no startup file without -l or -i"
    );
}

#[test]
fn the_first_of_the_bash_profile_files_wins() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.home().join(".profile"), "echo profile\n").expect("write");
    std::fs::write(sandbox.home().join(".bash_login"), "echo bash-login\n").expect("write");
    let output = shell(&sandbox, &["-l", "-c", "true"], "");
    assert!(
        stdout(&output).ends_with("bash-login\n"),
        "{}",
        stdout(&output)
    );
    assert!(!stdout(&output).contains("profile\n"));
}

#[test]
fn an_interactive_shell_reads_its_rc_file_and_not_bashrc() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.home().join(".bashrc"), "echo bashrc\n").expect("write");
    std::fs::write(
        sandbox.config().join("shell/rc"),
        "echo own-rc flags=$-\nalias hi='echo aliased'\n",
    )
    .expect("write");

    // Editors start `$SHELL -ilc` without a terminal to read the user's
    // environment: it must run the startup files, mark the shell
    // interactive, and return.
    let output = shell(&sandbox, &["-ic", "echo command"], "");
    let text = stdout(&output);
    assert!(text.starts_with("own-rc flags="), "{text}");
    assert!(
        text.lines().next().is_some_and(|line| line.contains('i')),
        "{text}"
    );
    assert!(text.ends_with("command\n"), "{text}");
    assert!(!text.contains("bashrc"), "{text}");

    let output = shell(&sandbox, &["-i", "--norc", "-c", "echo command"], "");
    assert_eq!(stdout(&output), "command\n");
}

#[test]
fn startup_files_that_test_ps1_see_an_interactive_shell() {
    let sandbox = Sandbox::new();
    // The old guard of `~/.bashrc`: leave unless the shell has a prompt.
    std::fs::write(
        sandbox.config().join("shell/rc"),
        "[ -z \"$PS1\" ] && return\necho rc-ran\n",
    )
    .expect("write");
    let output = shell(&sandbox, &["-ic", "true"], "");
    assert_eq!(stdout(&output), "rc-ran\n");
}

#[test]
fn a_failing_startup_file_says_so_and_the_shell_goes_on() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.config().join("shell/profile"),
        "echo before\nif then fi (\n",
    )
    .expect("write");
    let output = shell(&sandbox, &["-l", "-c", "echo still-here"], "");
    assert!(
        stdout(&output).ends_with("still-here\n"),
        "{}",
        stdout(&output)
    );
    assert_eq!(output.code, Some(0));
    assert!(stderr(&output).contains("gptsh: "), "{}", stderr(&output));
}

#[test]
fn a_startup_file_applies_up_to_its_syntax_error() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.config().join("shell/rc"),
        "echo rc-start\nalias good='echo good-ran'\nif then fi (\necho rc-end\n",
    )
    .expect("write");
    let output = shell(&sandbox, &["-ic", "good; type good"], "");
    assert_eq!(
        stdout(&output),
        "rc-start\ngood-ran\ngood is aliased to `echo good-ran'\n"
    );
    let errors = stderr(&output);
    assert_eq!(
        errors.matches("syntax error").count(),
        1,
        "the error is said once: {errors}"
    );
}

#[test]
fn a_shell_that_reads_no_terminal_sources_bash_env() {
    let sandbox = Sandbox::new();
    let file = sandbox.home().join("env.sh");
    let with_bash_env = |args: &[&str]| {
        Program::new(gptsh())
            .args(args)
            .envs(sandbox.env())
            .env("BASH_ENV", &file)
            .current_dir(sandbox.home())
            .output_blocking()
            .expect("the shell starts")
    };

    // A file that is not there is passed over in silence, as in bash.
    let output = with_bash_env(&["-c", "echo ok"]);
    assert_eq!(
        (stdout(&output), stderr(&output)),
        (String::from("ok\n"), String::new())
    );
    assert_eq!(output.code, Some(0));

    std::fs::write(&file, "FROM_BASH_ENV=yes\n").expect("write");
    let command = "echo ${FROM_BASH_ENV-unset}";
    assert_eq!(stdout(&with_bash_env(&["-c", command])), "yes\n");
    let script = sandbox.home().join("job.sh");
    std::fs::write(&script, format!("{command}\n")).expect("write");
    assert_eq!(
        stdout(&with_bash_env(&[&script.display().to_string()])),
        "yes\n"
    );
    // Interactive and login shells have startup files of their own.
    assert_eq!(stdout(&with_bash_env(&["-ic", command])), "unset\n");
    assert_eq!(stdout(&with_bash_env(&["-lc", command])), "unset\n");
}

#[test]
fn an_environment_variable_that_is_not_unicode_does_not_stop_the_shell() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    let sandbox = Sandbox::new();
    let output = Program::new(gptsh())
        .args(["-c", "echo \"hi ${BADV-left-out} $GOODV\""])
        .envs(sandbox.env())
        .env("BADV", OsString::from_vec(b"caf\xe9".to_vec()))
        .env("GOODV", "caf\u{e9}")
        .current_dir(sandbox.home())
        .output_blocking()
        .expect("the shell starts");
    assert_eq!(stdout(&output), "hi left-out caf\u{e9}\n");
    assert_eq!((stderr(&output), output.code), (String::new(), Some(0)));
}

#[test]
fn the_environment_is_taken_over_as_bash_takes_it() {
    let sandbox = Sandbox::new();
    let output = Program::new(gptsh())
        .args([
            "-c",
            "echo \"$SHLVL|$MINE|${OLDPWD-none}|$HISTFILE\"; printenv SHLVL; printenv MINE; printenv HISTFILE; greet",
        ])
        .envs(sandbox.env())
        .env("SHLVL", "3")
        .env("MINE", "kept")
        .env("OLDPWD", "/elsewhere")
        .env("HISTFILE", "/x/hist")
        .env("BASH_FUNC_greet%%", "() { echo from-function; }")
        .current_dir(sandbox.home())
        .output_blocking()
        .expect("the shell starts");
    assert_eq!(
        stdout(&output),
        "4|kept|none|/x/hist\n4\nkept\n/x/hist\nfrom-function\n"
    );

    // Without one in the environment there is no history file: the
    // engine's default is not this shell's.
    let output = shell(&sandbox, &["-c", "echo \"[${HISTFILE-unset}]\""], "");
    assert_eq!(stdout(&output), "[unset]\n");
}

fn nested(levels: usize, open: &str, close: &str) -> String {
    format!("{}echo deep{}\n", open.repeat(levels), close.repeat(levels))
}

#[test]
fn commands_nest_up_to_the_limit_and_are_refused_beyond_it() {
    let sandbox = Sandbox::new();
    let script = sandbox.home().join("deep.sh");
    let path = script.display().to_string();
    for (open, close) in [("( ", " )"), ("{ ", "; }"), ("if true; then ", "; fi")] {
        std::fs::write(&script, nested(999, open, close)).expect("write");
        let output = shell(&sandbox, &[&path], "");
        assert_eq!(
            (stdout(&output).as_str(), output.code),
            ("deep\n", Some(0)),
            "{open}"
        );

        std::fs::write(&script, nested(1001, open, close)).expect("write");
        let output = shell(&sandbox, &[&path], "");
        assert_eq!(stdout(&output), "", "{open}");
        assert_eq!(
            stderr(&output),
            "gptsh: commands are nested more than 1000 deep\n",
            "{open}"
        );
        assert_ne!(output.code, Some(0), "{open}");
    }
    // In a pipeline the nested part runs on another thread.
    let staged = format!(
        "echo x | {}",
        nested(900, "( ", " )").replace("echo deep", "cat")
    );
    let output = shell(&sandbox, &["-c", &staged], "");
    assert_eq!((stdout(&output).as_str(), output.code), ("x\n", Some(0)));
    // The same text on standard input.
    let output = shell(&sandbox, &[], &nested(1001, "( ", " )"));
    assert_eq!(stdout(&output), "");
    assert!(stderr(&output).contains("nested more than 1000 deep"));
}

/// Waits for `file` to appear: a program the shell left running writes it.
fn appears(file: &Path) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if file.exists() {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

#[test]
fn a_background_job_is_started_before_the_shell_leaves() {
    let sandbox = Sandbox::new();
    // A job that is one program outlives the shell; it only has to have
    // been started.
    for round in 0..5 {
        let marker = sandbox.home().join(format!("program-{round}"));
        let command = format!("touch {} &", marker.display());
        let output = shell(&sandbox, &["-c", &command], "");
        assert_eq!(output.code, Some(0));
        assert!(appears(&marker), "round {round}: the program never ran");
    }
    // A job that is shell code lives in the shell, which waits for it.
    let marker = sandbox.home().join("compound");
    let command = format!("(: ; : ; touch {}) &", marker.display());
    let output = shell(&sandbox, &["-c", &command], "");
    assert_eq!(output.code, Some(0));
    assert!(marker.exists(), "the shell left before its job was done");

    let script = sandbox.home().join("job.sh");
    let marker = sandbox.home().join("from-script");
    std::fs::write(
        &script,
        format!("{{ : ; touch {}; }} &\n", marker.display()),
    )
    .expect("write");
    shell(&sandbox, &[&script.display().to_string()], "");
    assert!(marker.exists());
}

#[test]
fn a_long_construct_on_standard_input_is_read_in_linear_time() {
    use std::fmt::Write as _;
    use std::time::Instant;

    let sandbox = Sandbox::new();
    let mut program = String::from("f() {\n");
    for line in 0..3000 {
        let _ = writeln!(program, "  echo line-{line}");
    }
    program.push_str("}\nf | tail -n 1\n");
    let script = sandbox.home().join("long.sh");
    std::fs::write(&script, &program).expect("write");

    let started = Instant::now();
    let from_file = shell(&sandbox, &[&script.display().to_string()], "");
    let as_file = started.elapsed();
    let started = Instant::now();
    let from_stdin = shell(&sandbox, &[], &program);
    let as_stdin = started.elapsed();

    assert_eq!(stdout(&from_file), "line-2999\n");
    assert_eq!(stdout(&from_stdin), "line-2999\n");
    // Parsing the text again after every line took a hundred times as
    // long as the file did.
    assert!(
        as_stdin < as_file * 20 + std::time::Duration::from_secs(3),
        "standard input took {as_stdin:?}, the file {as_file:?}"
    );
}

/// macOS under Terminal.app: `/etc/profile` leads to a file that moves the
/// history to one file per window, with `history` options the engine lacks.
#[cfg(target_os = "macos")]
#[test]
fn a_login_shell_under_terminal_app_keeps_its_own_history_file() {
    if !Path::new("/etc/bashrc_Apple_Terminal").is_file() {
        return;
    }
    let sandbox = Sandbox::new();
    let output = Program::new(gptsh())
        .args(["-l", "-i", "-c", "echo \"history=$HISTFILE\""])
        .envs(sandbox.env())
        .env("TERM_PROGRAM", "Apple_Terminal")
        .env("TERM_SESSION_ID", "w0t0p0:TEST-SESSION")
        .current_dir(sandbox.home())
        .stdin(Stdin::Bytes(Vec::new()))
        .output_blocking()
        .expect("the shell starts");
    assert_eq!(
        stdout(&output),
        format!(
            "history={}\n",
            sandbox.config().join("shell/history").display()
        )
    );
    let errors = stderr(&output);
    assert!(!errors.contains("error"), "{errors}");
    assert_eq!(output.code, Some(0));
}

#[test]
fn the_engine_s_own_defaults_do_not_leak_into_scripts() {
    let sandbox = Sandbox::new();
    let output = shell(
        &sandbox,
        &["-c", r#"echo "[${HISTFILE-unset}] [${PS1-unset}]""#],
        "",
    );
    assert_eq!(stdout(&output), "[unset] [unset]\n");
}

/// Scripts whose standard output and exit status must be what bash gives.
/// They keep to what bash 3.2 (the one macOS ships) and the engine both
/// have. `$T` is an empty directory, also the working directory.
const SAME_AS_BASH: &[&str] = &[
    "echo hello | tr a-z A-Z",
    "printf '%s\\n' a b c | sort -r | head -n 2",
    r#"false | true; echo "${PIPESTATUS[0]} ${PIPESTATUS[1]}""#,
    "set -o pipefail; false | true; echo $?",
    "! true; echo $?; ! false; echo $?",
    "echo out; echo err >&2",
    r#"echo text > "$T/f"; cat < "$T/f"; echo more >> "$T/f"; wc -l < "$T/f" | tr -d ' '"#,
    "{ echo a; echo b >&2; } 2>&1 | sort",
    r#"exec 3> "$T/g"; echo three >&3; exec 3>&-; cat "$T/g""#,
    "x=5; echo $((x * 2 + 1)); echo ${x:-d} ${y:-d} ${#x}",
    "s=hello.world.txt; echo ${s%.*} ${s%%.*} ${s#*.} ${s##*.} ${s/world/there}",
    r#"echo {a,b}{1,2} "$(echo sub)" `echo back`"#,
    r#"a=(one two three); echo ${a[1]} ${#a[@]} "${a[@]:1}""#,
    "for i in 1 2 3; do [ $i = 2 ] && continue; echo $i; done",
    "i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i",
    "until false; do echo once; break; done",
    "case foo.txt in *.md) echo md;; *.txt) echo txt;; *) echo other;; esac",
    r#"f() { local v=$1; echo "f:$v"; return 3; }; f arg; echo $?"#,
    "if [[ abc =~ ^a(b)c$ ]]; then echo ${BASH_REMATCH[1]}; fi",
    "[[ -d / && ! -e /nonexistent-path ]] && echo yes",
    "cat <<EOF\nvalue $((1+2)) [$unset_here]\nEOF",
    "cat <<'EOF'\nliteral $x\nEOF",
    "cat <<< 'here string'",
    r#"read a b <<< "one two three"; echo "$b|$a""#,
    r#"set -- x y z; shift; echo $# $1 "$*""#,
    "(exit 7); echo $?; (cd / && pwd)",
    "eval 'echo evaluated'; type cd",
    "printf '%05d|%-5s|%x\\n' 42 ab 255",
    r#"while getopts ab: opt -a -b val; do echo "$opt ${OPTARG-}"; done"#,
    r#"IFS=:; set -- a:b:c; for w in $1; do echo "[$w]"; done"#,
    "trap 'echo exiting' EXIT; echo body",
    "set -e; false; echo not-reached",
    "exit 42",
    "nonexistent-command-xyz 2>/dev/null; echo $?",
    r#"echo "a  b"   'c  d'  e\ \ f"#,
    r#"x='a b'; for w in $x; do echo $w; done; for w in "$x"; do echo $w; done"#,
    r#"cd "$T" && touch g1.c g2.c h.txt && echo g*.c *.txt nomatch*"#,
    "declare -i n=5; n+=3; echo $n",
    "echo $(( 10 / 3 )) $(( 10 % 3 )) $(( 2 ** 8 )) $(( 1 << 4 )) $(( 5 > 3 && 2 > 1 ))",
    r#"unset u; echo "${u:-default}" "${u:=assigned}" "$u" "${u:+alt}""#,
    "echo one; echo two | { read line; echo \"got $line\"; }",
    "x=outer; f() { local x=inner; echo $x; }; f; echo $x",
    "true && echo and; false || echo or; false && echo no; echo end",
    "echo $(echo nested $(echo deeper))",
    "v=abcdef; echo ${v:1:3} ${v: -2} ${#v}",
];

#[test]
fn scripts_behave_as_they_do_in_bash() {
    let Some(bash) = find_program("bash") else {
        return;
    };
    let mut differences = Vec::new();
    for script in SAME_AS_BASH {
        let expected = {
            let sandbox = Sandbox::new();
            run(
                Program::new(&bash).args(["--norc", "--noprofile", "-c", script]),
                &sandbox,
                "",
            )
        };
        let actual = {
            let sandbox = Sandbox::new();
            shell(&sandbox, &["-c", script], "")
        };
        if (stdout(&actual), actual.code) != (stdout(&expected), expected.code) {
            differences.push(format!(
                "{script}\n  bash:  {:?} status {:?}\n  gptsh: {:?} status {:?} (stderr {:?})",
                stdout(&expected),
                expected.code,
                stdout(&actual),
                actual.code,
                stderr(&actual),
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} scripts differ from {}:\n{}",
        differences.len(),
        SAME_AS_BASH.len(),
        Path::new(&bash).display(),
        differences.join("\n")
    );
}

#[test]
fn a_script_file_behaves_as_it_does_in_bash() {
    let Some(bash) = find_program("bash") else {
        return;
    };
    let script = "#!/bin/sh\ncount=0\nfor arg in \"$@\"; do\n  count=$((count + 1))\n  echo \"$count:$arg\"\ndone\nlist() { printf '%s,' \"$@\"; echo; }\nlist a 'b c' d\n[ \"$count\" -eq 2 ] || exit 1\nexit 6\n";
    let outputs: Vec<Output> = [Program::new(&bash).arg("--norc"), Program::new(gptsh())]
        .into_iter()
        .map(|program| {
            let sandbox = Sandbox::new();
            let file = sandbox.home().join("job.sh");
            std::fs::write(&file, script).expect("write");
            run(program.arg(&file).args(["one", "two words"]), &sandbox, "")
        })
        .collect();
    assert_eq!(stdout(&outputs[1]), stdout(&outputs[0]));
    assert_eq!(stdout(&outputs[1]), "1:one\n2:two words\na,b c,d,\n");
    assert_eq!(outputs[1].code, Some(6));
    assert_eq!(outputs[0].code, Some(6));
}
