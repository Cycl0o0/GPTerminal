use std::io::{Read as _, Write as _};
use std::path::Path;

use super::*;
use crate::builtins::{Place, Tick, TickState};
use crate::interactive::interrupt::Interrupt;
use crate::interactive::terminal::WindowSize;

async fn engine() -> Engine {
    Engine::start(Start {
        name: String::from("test"),
        interactive: true,
        ..Start::default()
    })
    .await
    .expect("the engine builds")
}

/// Runs `text` with its standard output captured.
async fn output_of(engine: &mut Engine, text: &str) -> (String, Outcome) {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("out");
    let redirected = format!("{{ {text}\n}} > {}", quote_word(&file.to_string_lossy()));
    let outcome = engine.run(redirected, "test").await.expect("runs");
    (std::fs::read_to_string(file).expect("output"), outcome)
}

#[tokio::test(flavor = "multi_thread")]
async fn state_persists_between_runs_and_exit_is_reported() {
    let mut engine = engine().await;
    engine
        .run(String::from("x=41; f() { echo $((x + 1)); }"), "test")
        .await
        .expect("runs");
    let (text, outcome) = output_of(&mut engine, "f").await;
    assert_eq!(text, "42\n");
    assert_eq!(
        outcome,
        Outcome {
            status: 0,
            exit: false
        }
    );

    let outcome = engine
        .run(String::from("(exit 7)"), "test")
        .await
        .expect("runs");
    assert_eq!(
        outcome,
        Outcome {
            status: 7,
            exit: false
        }
    );
    assert_eq!(engine.last_status(), 7);

    let outcome = engine
        .run(String::from("exit 9"), "test")
        .await
        .expect("runs");
    assert_eq!(
        outcome,
        Outcome {
            status: 9,
            exit: true
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_working_directory_is_the_engine_s_not_the_process_s() {
    let mut engine = engine().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let before = std::env::current_dir().expect("cwd");
    let target = std::fs::canonicalize(dir.path()).expect("canonical");
    engine
        .run(
            format!("cd {}", quote_word(&target.to_string_lossy())),
            "test",
        )
        .await
        .expect("runs");
    assert_eq!(engine.working_dir(), target);
    assert_eq!(std::env::current_dir().expect("cwd"), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn unfinished_programs_are_recognised() {
    let engine = engine().await;
    for text in [
        "echo 'open",
        "echo \"open",
        "for i in 1 2; do",
        "if true; then",
        "cat <<EOF\nbody\n",
        "echo one \\\n",
        "echo $(",
        "f() {",
        "true &&",
        "true |",
        "if true; then echo; else",
    ] {
        assert!(engine.needs_more_input(text), "{text:?}");
    }
    // A closing word with nothing open is an error to report, not a line
    // to continue for ever, wherever on the line it stands.
    for text in [
        "fi",
        "done",
        "}",
        ") echo",
        "esac",
        "echo hi; fi",
        "echo hi; }",
        "true; done",
        "if true; then echo x; done",
    ] {
        assert!(!engine.needs_more_input(text), "{text:?}");
    }
    for text in [
        "echo done",
        "for i in 1 2; do echo $i; done",
        "cat <<EOF\nbody\nEOF\n",
        "echo 'closed'",
        "",
    ] {
        assert!(!engine.needs_more_input(text), "{text:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn text_nested_beyond_the_limit_is_refused_unparsed() {
    let mut engine = engine().await;
    let nested = |levels: usize| format!("{}echo deep{}", "( ".repeat(levels), " )".repeat(levels));

    let too_deep = nested(MAX_NESTING + 1);
    assert!(!engine.needs_more_input(&too_deep));
    let error = engine
        .run(too_deep.clone(), "test")
        .await
        .expect_err("refused");
    assert_eq!(
        error.to_string(),
        format!("commands are nested more than {MAX_NESTING} deep")
    );
    assert!(engine.run_command_string(too_deep).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_startup_file_runs_up_to_its_syntax_error() {
    let mut engine = engine().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("rc");
    std::fs::write(
        &file,
        "before=set\nf() {\n  echo from-f\n}\nif then fi (\nafter=set\n",
    )
    .expect("write");
    engine.source_file(&file).await.expect("sourced");
    assert_eq!(engine.var("before").as_deref(), Some("set"));
    assert_eq!(engine.var("after"), None, "nothing after the error runs");
    let (text, _) = output_of(&mut engine, "f").await;
    assert_eq!(text, "from-f\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_are_gathered_into_programs() {
    let engine = engine().await;
    let mut pending = Pending::default();
    let mut programs = Vec::new();
    let text = "echo one\nf() {\n  echo 'two\nlines'\n}\ncat <<EOF\nfi\nEOF\ntrue &&\n  false\necho hi; fi\nif true; then\n";
    for line in text.split_inclusive('\n') {
        programs.extend(pending.push(line, &engine));
    }
    assert_eq!(
        programs,
        [
            "echo one\n",
            "f() {\n  echo 'two\nlines'\n}\n",
            "cat <<EOF\nfi\nEOF\n",
            "true &&\n  false\n",
            "echo hi; fi\n",
        ]
    );
    assert_eq!(pending.take(), "if true; then\n");
    assert!(pending.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_is_shell_code_is_told_from_one_that_is_a_program() {
    let mut engine = engine().await;
    engine
        .run(String::from("helper() { :; }"), "test")
        .await
        .expect("runs");
    for job in [
        "sleep 5",
        "nohup sleep 5 >/dev/null 2>&1",
        "ls -l | wc -l",
        "FOO=1 /bin/sleep 5",
    ] {
        assert!(!engine.runs_inside_the_shell(job), "{job}");
    }
    for job in [
        "(sleep 1; touch done)",
        "{ sleep 1; }",
        "sleep 1 && touch done",
        "while true; do sleep 1; done",
        "helper",
        "echo hi",
        "$program",
        "sleep $(echo 1)",
    ] {
        assert!(engine.runs_inside_the_shell(job), "{job}");
    }
}

struct Shout;

impl HostBuiltin for Shout {
    const NAME: &'static str = "shout";
    const SYNOPSIS: &'static str = "[-] [WORD...]";
    const SUMMARY: &'static str = "Print the words in upper case.";
    type State = String;

    async fn run(suffix: String, mut call: BuiltinCall<'_>) -> u8 {
        let mut words = call.args().to_vec();
        if words.first().is_some_and(|word| word == "-") {
            let mut piped = String::new();
            let _ = call.stdin().read_to_string(&mut piped);
            words = vec![piped.trim().to_owned()];
        }
        if words.is_empty() {
            let _ = writeln!(call.stderr(), "shout: nothing to say");
            return 2;
        }
        let _ = writeln!(
            call.stdout(),
            "{}{suffix} in {}",
            words.join(" ").to_uppercase(),
            call.working_dir().display()
        );
        let said = call.last_status().to_string();
        call.set_var("SHOUT_SAW_STATUS", &said);
        0
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_builtin_is_a_builtin_like_any_other() {
    let mut engine = engine().await;
    engine.register::<Shout>(String::from("!"));
    let cwd = engine.working_dir().display().to_string();

    let (text, outcome) = output_of(&mut engine, "(exit 3); shout hello there").await;
    assert_eq!(text, format!("HELLO THERE! in {cwd}\n"));
    assert_eq!(outcome.status, 0);
    assert_eq!(engine.var("SHOUT_SAW_STATUS").as_deref(), Some("3"));

    let (text, _) = output_of(&mut engine, "echo piped words | shout - | tr A-Z a-z").await;
    assert_eq!(text, format!("piped words! in {}\n", cwd.to_lowercase()));

    let (text, _) = output_of(&mut engine, "v=$(shout sub); echo \"[$v]\"; type shout").await;
    assert_eq!(text, format!("[SUB! in {cwd}]\nshout is a shell builtin\n"));

    let (text, outcome) = output_of(&mut engine, "shout 2>&1").await;
    assert_eq!(
        (text.as_str(), outcome.status),
        ("shout: nothing to say\n", 2)
    );

    let (text, _) = output_of(&mut engine, "help shout; shout --help").await;
    assert_eq!(
        text,
        "shout: shout [-] [WORD...]\n    Print the words in upper case.\n".repeat(2)
    );

    let (text, _) = output_of(
        &mut engine,
        "shout() { echo shadowed; }; shout x; builtin shout x",
    )
    .await;
    assert_eq!(text, format!("shadowed\nX! in {cwd}\n"));
}

/// Says on stderr whether its stdout is a terminal.
#[cfg(unix)]
struct Seen;

#[cfg(unix)]
impl HostBuiltin for Seen {
    const NAME: &'static str = "seen";
    const SYNOPSIS: &'static str = "";
    const SUMMARY: &'static str = "Say whether standard output is a terminal.";
    type State = ();

    async fn run((): (), call: BuiltinCall<'_>) -> u8 {
        let _ = writeln!(call.stderr(), "{}", call.stdout_is_terminal());
        0
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_builtin_knows_whether_its_output_is_a_terminal() {
    use std::os::fd::AsRawFd as _;

    let mut engine = engine().await;
    engine.register::<Seen>(());
    // A terminal of the test's own, reached through its descriptor.
    let pty = nix::pty::openpty(None, None).expect("a pseudoterminal");
    let terminal = format!("/dev/fd/{}", pty.slave.as_raw_fd());
    let (text, _) = output_of(
        &mut engine,
        &format!("seen 2>&1; seen 2>&1 >{terminal}; seen 2>&1 | cat; v=$(seen 2>&1); echo $v"),
    )
    .await;
    assert_eq!(text, "false\ntrue\nfalse\nfalse\n");
}

/// Asks for an interrupt, as SIGINT reaching the shell does.
struct Trip;

impl HostBuiltin for Trip {
    const NAME: &'static str = "trip";
    const SYNOPSIS: &'static str = "";
    const SUMMARY: &'static str = "Ask for the running line to stop.";
    type State = Interrupt;

    async fn run(interrupt: Interrupt, _call: BuiltinCall<'_>) -> u8 {
        interrupt.request();
        0
    }
}

async fn engine_with_tick() -> (Engine, Interrupt) {
    let mut engine = engine().await;
    let interrupt = Interrupt::default();
    engine.register::<Tick>(TickState {
        interrupt: interrupt.clone(),
        window: WindowSize::new(),
        place: Place::Session,
    });
    engine.register::<Trip>(interrupt.clone());
    engine.run_before_every_command(Tick::NAME);
    (engine, interrupt)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_stops_a_loop_that_never_yields() {
    let (mut engine, interrupt) = engine_with_tick().await;
    interrupt.begin();
    let finished = interrupt
        .guard(engine.run(String::from("trip; while :; do :; done"), "test"))
        .await;
    assert!(finished.is_none(), "the loop must be dropped, not finish");

    // The engine is usable afterwards.
    interrupt.begin();
    let finished = interrupt
        .guard(engine.run(
            String::from("f() { trip; while :; do :; done; }; f"),
            "test",
        ))
        .await;
    assert!(finished.is_none(), "functions are interruptible too");

    interrupt.begin();
    let (text, _) = output_of(&mut engine, "echo fine").await;
    assert_eq!(text, "fine\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_died_of_sigint_stops_the_rest_of_the_line() {
    let (mut engine, interrupt) = engine_with_tick().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let marker = dir.path().join("reached");
    let line = format!(
        "(exit {INTERRUPTED}); touch {}",
        quote_word(&marker.to_string_lossy())
    );
    interrupt.begin();
    assert!(interrupt.guard(engine.run(line, "test")).await.is_none());
    assert!(!marker.exists());
}

/// Runs a line the way the loop does and returns what it printed, or
/// `None` when it was interrupted.
async fn line(engine: &mut Engine, interrupt: &Interrupt, text: &str) -> Option<String> {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("out");
    let redirected = format!("{{ {text}\n}} > {}", quote_word(&file.to_string_lossy()));
    interrupt.begin();
    engine.begin_line();
    let finished = interrupt.guard(engine.run(redirected, "test")).await;
    if finished.is_none() {
        engine.set_last_status(INTERRUPTED);
    }
    finished.map(|_| std::fs::read_to_string(file).expect("output"))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_status_the_previous_line_left_does_not_stop_the_next() {
    let (mut engine, interrupt) = engine_with_tick().await;
    engine
        .run(String::from("ff() { echo in-ff; }"), "test")
        .await
        .expect("runs");
    // However the 130 came about: a line that was interrupted, Ctrl-C at
    // an empty prompt, a program that exits with it.
    assert_eq!(
        line(&mut engine, &interrupt, "(exit 130); echo no").await,
        None
    );
    for _ in 0..2 {
        assert_eq!(
            line(&mut engine, &interrupt, "echo e | cat")
                .await
                .as_deref(),
            Some("e\n"),
            "a pipeline: its second stage starts with the old status"
        );
        engine.set_last_status(INTERRUPTED);
    }
    assert_eq!(
        line(&mut engine, &interrupt, "ff").await.as_deref(),
        Some("in-ff\n"),
        "a function: its first command starts with the old status"
    );
    engine.set_last_status(INTERRUPTED);
    assert_eq!(
        line(
            &mut engine,
            &interrupt,
            "printf 'x\\ny\\n' | sort | head -n 1"
        )
        .await
        .as_deref(),
        Some("x\n")
    );
    engine.set_last_status(INTERRUPTED);
    assert_eq!(
        line(
            &mut engine,
            &interrupt,
            "echo \"$(ff) $(echo a | cat)\"; eval 'true; echo evald'"
        )
        .await
        .as_deref(),
        Some("in-ff a\nevald\n")
    );
    engine.set_last_status(INTERRUPTED);
    assert_eq!(
        line(&mut engine, &interrupt, "echo \"status $?\"")
            .await
            .as_deref(),
        Some("status 130\n"),
        "the status itself is still there to read"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_command_stops_the_line_right_after_an_interrupted_line() {
    let (mut engine, interrupt) = engine_with_tick().await;
    assert_eq!(
        line(&mut engine, &interrupt, "(exit 130); echo no").await,
        None
    );
    // The same again: the first command starts with status 130 and ends
    // with a 130 of its own.
    assert_eq!(
        line(&mut engine, &interrupt, "(exit 130); echo no").await,
        None
    );
    assert_eq!(
        line(&mut engine, &interrupt, "true | (exit 130); echo no").await,
        None,
        "a pipeline whose stages ran in copies of the shell"
    );
    assert_eq!(
        line(&mut engine, &interrupt, "ff() { (exit 130); echo no; }; ff").await,
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_prompt_with_a_function_survives_status_130() {
    let (mut engine, interrupt) = engine_with_tick().await;
    engine
        .run(
            String::from(
                "gp() { echo \"[fn]\"; }; pc() { ran=yes; }; PROMPT_COMMAND=pc; PS1='$(gp) custom> '",
            ),
            "test",
        )
        .await
        .expect("runs");
    engine.set_last_status(INTERRUPTED);
    interrupt.begin();
    assert!(interrupt.guard(engine.run_prompt_command()).await.is_some());
    let prompt = interrupt
        .guard(engine.user_prompt())
        .await
        .expect("not interrupted")
        .expect("expands")
        .expect("a prompt of the user's");
    assert_eq!(prompt.left, "[fn] custom> ");
    assert_eq!(engine.var("ran").as_deref(), Some("yes"));
    assert_eq!(engine.last_status(), INTERRUPTED);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_job_neither_sees_nor_uses_up_the_interrupt() {
    let (mut engine, interrupt) = engine_with_tick().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let gate = dir.path().join("gate");
    let done = dir.path().join("done");
    let announced = dir.path().join("announced");
    // The job loops over builtins until the gate opens. The shell announces
    // it on its standard error, which here would be the test process's own.
    let job = format!(
        "{{ {{ until [ -e {gate} ]; do :; done; : > {done}; }} & }} 2> {announced}",
        gate = quote_word(&gate.to_string_lossy()),
        done = quote_word(&done.to_string_lossy()),
        announced = quote_word(&announced.to_string_lossy()),
    );
    interrupt.begin();
    engine.run(job, "test").await.expect("runs");
    let announcement = std::fs::read_to_string(&announced).expect("the announcement");
    assert!(announcement.starts_with("[1]"), "{announcement}");

    // The foreground line is interrupted while the job runs.
    assert_eq!(
        line(&mut engine, &interrupt, "trip; while :; do :; done").await,
        None
    );
    // The next line is not the job's to stop.
    assert_eq!(
        line(&mut engine, &interrupt, "echo after").await.as_deref(),
        Some("after\n")
    );
    // And the job was not parked by the interrupt: it ends once it may.
    std::fs::write(&gate, "").expect("open the gate");
    engine.settle_jobs().await;
    assert!(done.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tick_keeps_the_status_and_a_debug_trap_of_the_user_s() {
    let (mut engine, interrupt) = engine_with_tick().await;
    interrupt.begin();
    let (text, _) = output_of(&mut engine, "(exit 5); echo \"status $?\"").await;
    assert_eq!(text, "status 5\n");

    interrupt.begin();
    engine
        .run(
            String::from("trap 'before=$?; seen=$((seen + 1))' DEBUG"),
            "test",
        )
        .await
        .expect("runs");
    // The user's trap replaced the tick; before the next line the tick is
    // put back, with the user's trap to run.
    engine.run_before_every_command(Tick::NAME);
    engine.run_before_every_command(Tick::NAME);
    // The user's trap sees the status the command before left.
    interrupt.begin();
    let (text, _) = output_of(&mut engine, "(exit 5); true; echo \"before=$before\"").await;
    assert_eq!(text, "before=5\n");

    interrupt.begin();
    let finished = interrupt
        .guard(engine.run(String::from("true; trip; while :; do :; done"), "test"))
        .await;
    assert!(finished.is_none(), "the tick still stops the line");
    interrupt.begin();
    let (text, _) = output_of(&mut engine, "trap - DEBUG; echo ${seen:-0}").await;
    assert!(
        text.trim().parse::<u32>().is_ok_and(|count| count >= 3),
        "the user's trap kept running: {text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tick_fires_no_err_trap() {
    let (mut engine, interrupt) = engine_with_tick().await;
    interrupt.begin();
    let (text, _) = output_of(
        &mut engine,
        "trap 'echo ERR-fired' ERR; false; echo next; false || echo recovered",
    )
    .await;
    assert_eq!(text, "ERR-fired\nnext\nrecovered\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_user_s_prompt_is_expanded_only_when_set() {
    let mut engine = engine().await;
    assert!(engine.var("PS1").is_some(), "startup files may test PS1");
    assert_eq!(engine.user_prompt().await.expect("no error"), None);

    // What a system-wide profile assigns is not the user's choice.
    engine.set_var("PS1", "system> ");
    engine.take_stock_of_the_prompt();
    assert_eq!(engine.user_prompt().await.expect("no error"), None);

    engine
        .run(String::from(r"PS1='[\W:$?]\$ '; (exit 3)"), "test")
        .await
        .expect("runs");
    let prompt = engine.user_prompt().await.expect("expands").expect("set");
    let dir = engine
        .working_dir()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    assert!(
        prompt.left == format!("[{dir}:3]$ ") || prompt.left == format!("[{dir}:3]# "),
        "{:?}",
        prompt.left
    );
    assert_eq!(prompt.continuation, "> ");
    assert_eq!(
        engine.last_status(),
        3,
        "expanding the prompt leaves $? alone"
    );

    engine.set_var("PS2", "more> ");
    let prompt = engine.user_prompt().await.expect("expands").expect("set");
    assert_eq!(prompt.continuation, "more> ");

    engine.set_var("PS1", r"\! ");
    assert!(engine.user_prompt().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn prompt_command_runs_each_element_and_leaves_the_status() {
    let mut engine = engine().await;
    engine
        .run(
            String::from("PROMPT_COMMAND=('a=1' 'b=$((a + 1)); false'); (exit 4)"),
            "test",
        )
        .await
        .expect("runs");
    engine.run_prompt_command().await;
    assert_eq!(engine.var("b").as_deref(), Some("2"));
    assert_eq!(engine.last_status(), 4);

    engine
        .run(
            String::from("unset PROMPT_COMMAND; PROMPT_COMMAND='c=3'"),
            "test",
        )
        .await
        .expect("runs");
    engine.run_prompt_command().await;
    assert_eq!(engine.var("c").as_deref(), Some("3"));
}

fn kinds(engine: &Engine, line: &str) -> Vec<(TokenKind, String)> {
    let spans = engine.highlight(line, line.len());
    let joined: String = spans.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(joined, line, "the spans cover the line");
    spans
        .into_iter()
        .map(|(kind, text)| (kind, text.trim().to_owned()))
        .filter(|(_, text)| !text.is_empty())
        .collect()
}

fn span(kind: TokenKind, text: &str) -> (TokenKind, String) {
    (kind, text.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn every_command_on_the_line_is_judged() {
    use TokenKind::{
        Command, Comment, Keyword, MissingCommand, Operator, Option, Parameter, Plain, Quoted,
    };

    let mut engine = engine().await;
    engine
        .run(
            String::from("known_function() { :; }; alias known_alias=true"),
            "test",
        )
        .await
        .expect("runs");

    assert_eq!(
        kinds(
            &engine,
            "known_function -v \"text\" $HOME | no-such-cmd-xyz arg # a \"note\" "
        ),
        [
            span(Command, "known_function"),
            span(Option, "-v"),
            span(Quoted, "\"text\""),
            span(Parameter, "$HOME"),
            span(Operator, "|"),
            span(MissingCommand, "no-such-cmd-xyz"),
            span(Plain, "arg"),
            span(Comment, "# a \"note\""),
        ]
    );
    assert_eq!(
        kinds(
            &engine,
            "FOO=1 known_alias && cd /tmp; if no-such-cmd-xyz; then echo yes > if; fi "
        ),
        [
            span(Plain, "FOO=1"),
            span(Command, "known_alias"),
            span(Operator, "&&"),
            span(Command, "cd"),
            span(TokenKind::Path, "/tmp"),
            span(Operator, ";"),
            span(Keyword, "if"),
            span(MissingCommand, "no-such-cmd-xyz"),
            span(Operator, ";"),
            span(Keyword, "then"),
            span(Command, "echo"),
            span(Plain, "yes"),
            span(Operator, ">"),
            span(Plain, "if"),
            span(Operator, ";"),
            span(Keyword, "fi"),
        ]
    );
    assert_eq!(
        kinds(
            &engine,
            "for f in a b; do echo $f; done; case $f in a) true;; b) cd;; esac "
        ),
        [
            span(Keyword, "for"),
            span(Plain, "f"),
            span(Keyword, "in"),
            span(Plain, "a b"),
            span(Operator, ";"),
            span(Keyword, "do"),
            span(Command, "echo"),
            span(Parameter, "$f"),
            span(Operator, ";"),
            span(Keyword, "done"),
            span(Operator, ";"),
            span(Keyword, "case"),
            span(Parameter, "$f"),
            span(Keyword, "in"),
            span(Plain, "a"),
            span(Operator, ")"),
            span(Command, "true"),
            span(Operator, ";;"),
            span(Plain, "b"),
            span(Operator, ")"),
            span(Command, "cd"),
            span(Operator, ";;"),
            span(Keyword, "esac"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn substitutions_and_unfinished_strings_are_painted() {
    use TokenKind::{Command, MissingCommand, Parameter, Plain, Quoted, Substitution};

    let engine = engine().await;
    assert_eq!(
        kinds(
            &engine,
            "echo \"at $HOME: $(no-such-cmd-xyz -x | cd)\" `cd` "
        ),
        [
            span(Command, "echo"),
            span(Quoted, "\"at"),
            span(Parameter, "$HOME"),
            span(Quoted, ":"),
            span(Substitution, "$("),
            span(MissingCommand, "no-such-cmd-xyz"),
            span(TokenKind::Option, "-x"),
            span(TokenKind::Operator, "|"),
            span(Command, "cd"),
            span(Substitution, ")"),
            span(Quoted, "\""),
            span(Substitution, "`"),
            span(Command, "cd"),
            span(Substitution, "`"),
        ]
    );
    // A string is green while it is typed, not only once it is closed.
    assert_eq!(
        kinds(&engine, "echo \"still open"),
        [span(Command, "echo"), span(Quoted, "\"still open")]
    );
    assert_eq!(
        kinds(&engine, "echo 'still open"),
        [span(Command, "echo"), span(Quoted, "'still open")]
    );
    assert_eq!(
        kinds(&engine, "echo $(cd /tm"),
        [
            span(Command, "echo"),
            span(Substitution, "$("),
            span(Command, "cd"),
            span(Plain, "/tm"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn arguments_that_name_something_are_paths() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir(dir.path().join("sub")).expect("create");
    std::fs::write(dir.path().join("notes.txt"), "").expect("write");
    let engine = engine_in(dir.path()).await;
    use TokenKind::{Command, Operator, Parameter, Plain, Quoted};
    assert_eq!(
        kinds(
            &engine,
            "cat notes.txt absent.txt ./sub \"notes.txt\" $x*.txt > sub/out < notes.txt "
        ),
        [
            span(Command, "cat"),
            span(TokenKind::Path, "notes.txt"),
            span(Plain, "absent.txt"),
            span(TokenKind::Path, "./sub"),
            span(Quoted, "\"notes.txt\""),
            span(Parameter, "$x"),
            span(Plain, "*.txt"),
            span(Operator, ">"),
            span(Plain, "sub/out"),
            span(Operator, "<"),
            span(TokenKind::Path, "notes.txt"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_still_being_typed_is_not_called_missing() {
    let engine = engine().await;
    let line = "no-such-cmd-xy";
    assert_eq!(
        engine.highlight(line, line.len()),
        [span(TokenKind::Plain, line)]
    );
    assert_eq!(
        engine.highlight("no-such-cmd-xy ", 15),
        [
            span(TokenKind::MissingCommand, line),
            span(TokenKind::Plain, " ")
        ]
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = format!("{}/absent --flag", dir.path().display());
    assert_eq!(
        kinds(&engine, &missing)[0].0,
        TokenKind::MissingCommand,
        "a path that does not exist"
    );
}

fn texts(candidates: &[complete::Candidate]) -> Vec<&str> {
    candidates.iter().map(|c| c.text.as_str()).collect()
}

async fn engine_in(dir: &Path) -> Engine {
    let mut engine = engine().await;
    engine
        .run(format!("cd {}", quote_word(&dir.to_string_lossy())), "test")
        .await
        .expect("runs");
    engine
}

#[tokio::test(flavor = "multi_thread")]
async fn files_complete_with_quoting_and_directories_with_a_slash() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(dir.path().join("sub dir")).expect("create");
    std::fs::write(dir.path().join("sub dir/inner.txt"), "").expect("write");
    std::fs::write(dir.path().join("file one.txt"), "").expect("write");
    std::fs::write(dir.path().join("file-two.txt"), "").expect("write");
    let mut engine = engine_in(dir.path()).await;

    let line = "cat fi";
    let candidates = engine.complete(line, line.len()).await;
    assert_eq!(texts(&candidates), ["file\\ one.txt", "file-two.txt"]);
    assert!(
        candidates
            .iter()
            .all(|c| (c.start, c.end) == (4, 6) && c.append_space)
    );

    let line = "ls su";
    let candidates = engine.complete(line, line.len()).await;
    assert_eq!(texts(&candidates), ["sub\\ dir/"]);
    assert!(candidates[0].directory && !candidates[0].append_space);

    let line = "ls sub\\ dir/in";
    let candidates = engine.complete(line, line.len()).await;
    assert_eq!(texts(&candidates), ["inner.txt"]);
    assert_eq!((candidates[0].start, candidates[0].end), (12, 14));

    let line = "cat 'file o";
    let candidates = engine.complete(line, line.len()).await;
    assert_eq!(texts(&candidates), ["'file one.txt'"]);
    assert_eq!(candidates[0].start, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_complete_wherever_a_command_starts() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut engine = engine_in(dir.path()).await;
    engine
        .run(
            String::from("zz_unique_fn() { :; }; complete -W 'alpha beta gamma' zz_unique_fn"),
            "test",
        )
        .await
        .expect("runs");

    for line in [
        "zz_uniq",
        "echo x | zz_uniq",
        "true && zz_uniq",
        "FOO=1 zz_uniq",
        "if zz_uniq",
    ] {
        let candidates = engine.complete(line, line.len()).await;
        assert_eq!(texts(&candidates), ["zz_unique_fn"], "{line}");
        let start = line.len() - "zz_uniq".len();
        assert_eq!(
            (candidates[0].start, candidates[0].end),
            (start, line.len()),
            "{line}"
        );
    }

    // Programmable completion is found for a command that is not the
    // first word of the line.
    let line = "echo x | zz_unique_fn ";
    let candidates = engine.complete(line, line.len()).await;
    assert_eq!(texts(&candidates), ["alpha", "beta", "gamma"]);

    let line = "echo $HO";
    let candidates = engine.complete(line, line.len()).await;
    assert!(texts(&candidates).contains(&"$HOME"), "{candidates:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_is_one_list_for_the_builtin_and_the_editor() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("history");
    let mut engine = engine().await;
    engine.set_var("HISTFILE", &file.to_string_lossy());
    engine.set_var("HISTCONTROL", "ignorespace:ignoredups");
    engine.load_history().await.expect("loads");

    for line in ["git status", "git status", " secret", "git log", "make"] {
        engine.add_history(line).expect("adds");
    }
    let all = engine.search_history(HistoryQuery::default());
    let lines: Vec<&str> = all.iter().map(|entry| entry.line.as_str()).collect();
    assert_eq!(lines, ["git status", "git log", "make"]);

    let newest_git = engine.search_history(HistoryQuery {
        backward: true,
        limit: Some(1),
        filter: Some(HistoryFilter::Prefix(String::from("git"))),
        ..HistoryQuery::default()
    });
    assert_eq!(newest_git[0].line, "git log");
    assert_eq!(
        engine
            .history_entry(newest_git[0].id)
            .map(|entry| entry.line),
        Some(String::from("git log"))
    );
    let older = engine.search_history(HistoryQuery {
        backward: true,
        before: Some(newest_git[0].id),
        filter: Some(HistoryFilter::Contains(String::from("stat"))),
        ..HistoryQuery::default()
    });
    assert_eq!(older.len(), 1);

    let (text, _) = output_of(&mut engine, "history | wc -l | tr -d ' '").await;
    assert_eq!(text, "3\n");

    engine.save_history().expect("saves");
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "git status\ngit log\nmake\n"
    );
    engine.delete_history_entry(all[0].id).expect("deletes");
    assert_eq!(engine.search_history(HistoryQuery::default()).len(), 2);
    engine.clear_history().expect("clears");
    assert!(engine.search_history(HistoryQuery::default()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_named_with_its_reason() {
    let mut engine = engine().await;
    let error = engine
        .source_file(Path::new("/nonexistent/startup-file"))
        .await
        .expect_err("cannot be read");
    let message = error.to_string();
    assert!(message.contains("/nonexistent/startup-file"), "{message}");
    assert!(message.to_lowercase().contains("no such file"), "{message}");
}

#[test]
fn words_are_quoted_only_when_they_need_it() {
    assert_eq!(
        quote_word("/usr/local/bin/gpterminal"),
        "/usr/local/bin/gpterminal"
    );
    assert_eq!(
        quote_word("/Users/me/My Apps/gpterminal"),
        "'/Users/me/My Apps/gpterminal'"
    );
    assert_eq!(quote_word("it's"), r"'it'\''s'");
    assert_eq!(quote_word(""), "''");
    assert_eq!(quote_word("$HOME"), "'$HOME'");
}
