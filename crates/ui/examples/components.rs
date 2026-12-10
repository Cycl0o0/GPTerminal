//! Shows each inline component in a real terminal.
//!
//! ```text
//! cargo run -p gpterminal-ui --example components -- <name>
//! ```
//!
//! `<name>` is one of `static`, `choice`, `long`, `busy`, `select`, `text`,
//! `secret`, `spinner`, `live` or `panic`. The answer of an interactive
//! component is printed on stdout, so the example also shows a prompt
//! working while stdout or stdin is a pipe.

use std::io;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use gpterminal_core::settings::ThemeMode;
use gpterminal_core::{Failure, ProcessEnv};
use gpterminal_ui::Role;
use gpterminal_ui::components::{
    Choice, ChoicePrompt, CommandCard, ErrorBlock, Heading, KeyHints, KeyValues, Policy,
    SecretInput, Select, Spinner, Status, Table, TextInput,
};
use gpterminal_ui::term::{ColorChoice, Term};
use ratatui::text::Text;

fn show_static(term: &Term) -> io::Result<()> {
    let out = term.out();
    out.show(&Heading::new("Status lines"))?;
    out.show(&Status::success("saved 3 files"))?;
    out.show(&Status::caution("config file missing"))?;
    out.show(&Status::failure("build failed"))?;
    out.show(&Status::info("continuing last chat"))?;

    out.show(&Heading::new("Error block"))?;
    let failure = Failure::new("no API key configured for openai")
        .with_source(io::Error::other("config.yaml has no api_key entry"))
        .with_hint("run `gpterminal setup` or set OPENAI_API_KEY");
    out.show(&ErrorBlock::from(&failure))?;

    out.show(&Heading::new("Command cards"))?;
    out.show(
        &CommandCard::new("sudo apt install neovim")
            .policy(Policy::NeedsConfirmation, ["uses sudo"])
            .advisory(3, "low", "installs one package system-wide"),
    )?;
    out.show(&CommandCard::new("git status --short").policy(Policy::ReadOnly, [""; 0]))?;
    out.show(
        &CommandCard::new("printf '\x1b[2K\rls' && rm -rf /")
            .policy(Policy::Blocked, ["rm targeting critical path: /"]),
    )?;
    out.show(
        &CommandCard::new("for f in *.log; do\n  gzip \"$f\"\ndone")
            .policy(Policy::Allowed, [""; 0]),
    )?;
    // Real tabs between the words, a typed backslash before the `n`.
    out.show(
        &CommandCard::new("printf 'a\tb\\n' | rm\t-rf\t~")
            .policy(Policy::Blocked, ["rm targeting home"]),
    )?;

    out.show(&Heading::new("Table"))?;
    let mut table = Table::new(["name", "kind", "updated", "preview"]);
    table
        .row([
            "bugfix",
            "code",
            "2 days ago",
            "refactor the logging module so that formatting and output are separate",
        ])
        .row([
            "notes",
            "chat",
            "5 minutes ago",
            "日本語のテキストも幅を正しく数える",
        ]);
    out.show(&table)?;

    out.show(&Heading::new("Key-value list"))?;
    let mut settings = KeyValues::new();
    settings
        .entry("provider", "openai")
        .entry("model", "gpt-6.2-sol")
        .entry(
            "config file",
            "/Users/someone/.config/gpterminal/config.yaml",
        );
    out.show(&settings)?;

    out.show(&Heading::new("Key hints"))?;
    out.show(&KeyHints::new([
        ("enter", "send"),
        ("alt+enter", "newline"),
        ("esc", "cancel"),
        ("ctrl+c", "quit"),
    ]))
}

fn main() -> ExitCode {
    let term = Term::detect(&ProcessEnv, ColorChoice::Auto, ThemeMode::Auto);
    let name = std::env::args().nth(1).unwrap_or_default();
    let shown = match name.as_str() {
        "static" => show_static(&term),
        "choice" => {
            let card = CommandCard::new("sudo apt install neovim")
                .policy(Policy::NeedsConfirmation, ["uses sudo"]);
            let prompt = ChoicePrompt::new("Run it?")
                .option(Choice::Edit)
                .option(Choice::Explain)
                .option(Choice::Quit);
            term.err().show(&card).and_then(|()| {
                let answer = prompt.ask(&term);
                term.out().line(format!("{answer:?}"))
            })
        }
        "long" => {
            // A question that would be taller than a small terminal.
            let path = format!("src/{}main.rs", "very_long_directory_name/".repeat(14));
            let answer = ChoicePrompt::new(format!("Write changes to {path}?"))
                .option_labelled(Choice::Always, "always for this file this session")
                .option(Choice::Diff)
                .ask(&term);
            term.out().line(format!("{answer:?}"))
        }
        "busy" => {
            // Another thread prints while the prompt waits, and a spinner
            // starts behind it: the lines go above the prompt, which stays.
            let printing = term.clone();
            let printer = thread::spawn(move || {
                thread::sleep(Duration::from_millis(600));
                let _ = printing
                    .err()
                    .show(&Status::caution("hook pre_command failed: exit status 1"));
                let spinner = Spinner::start(&printing, "running the next step");
                thread::sleep(Duration::from_millis(1500));
                let _ = printing.err().text("two lines\nfrom elsewhere");
                drop(spinner);
            });
            let answer = ChoicePrompt::new("Run it?").ask(&term);
            let _ = printer.join();
            term.out().line(format!("{answer:?}"))
        }
        "select" => {
            let picked = Select::new("Provider")
                .item("openai", "OpenAI and compatible servers")
                .item("anthropic", "Claude models")
                .item("gemini", "Gemini models")
                .item("openclaw", "a remote agent gateway")
                .starting_at(1)
                .pick(&term);
            term.out().line(format!("{picked:?}"))
        }
        "text" => {
            let name = TextInput::new("Session name").initial("bugfix").read(&term);
            term.out().line(format!("{name:?}"))
        }
        "secret" => {
            let key = SecretInput::new("API key").read(&term);
            term.out()
                .line(format!("{:?}", key.map(|key| key.chars().count())))
        }
        "spinner" => {
            let spinner = Spinner::start(&term, "asking claude-sonnet-5-5");
            thread::sleep(Duration::from_millis(1200));
            let printed = term.err().show(&Status::info("retrying after a 503"));
            spinner.set_label("asking claude-sonnet-5-5, attempt 2 of 3");
            thread::sleep(Duration::from_millis(2500));
            drop(spinner);
            printed.and_then(|()| term.out().line("the answer"))
        }
        "live" => {
            let out = term.out();
            let mut live = out.live();
            let dim = out.theme().style(Role::Dim);
            let words = ["The", "module", "mixes", "formatting", "and", "output"];
            for count in 1..=words.len() {
                live.update(&Text::styled(words[..count].join(" "), dim));
                thread::sleep(Duration::from_millis(300));
            }
            drop(live);
            out.line(format!("{}.", words.join(" ")))
        }
        "panic" => {
            // A panic on another thread while a prompt holds the terminal in
            // raw mode: the message must print straight and the shell must
            // get its terminal back.
            let report = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                report(info);
                std::process::exit(101);
            }));
            thread::spawn(|| {
                thread::sleep(Duration::from_secs(1));
                panic!("the terminal must still be usable after this message");
            });
            let answer = ChoicePrompt::new("Wait for the panic?").ask(&term);
            term.out().line(format!("{answer:?}"))
        }
        _ => {
            let usage = ErrorBlock::new(format!("unknown component {name:?}")).hint(
                "pass one of: static, choice, long, busy, select, text, secret, spinner, \
                     live, panic",
            );
            let _ = term.err().show(&usage);
            return ExitCode::from(2);
        }
    };
    match shown {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
