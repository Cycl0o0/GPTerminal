use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use super::*;

/// A machine that has what a test says it has, and remembers what it was
/// asked to start.
#[derive(Default)]
struct FakeHost {
    programs: Vec<(&'static str, &'static str)>,
    manuals: HashMap<&'static str, String>,
    help: Option<String>,
    version: Option<String>,
    helped: Mutex<Vec<String>>,
    /// The programs asked for their `--version`.
    versioned: Mutex<Vec<String>>,
}

impl FakeHost {
    fn with(programs: &[&'static str]) -> FakeHost {
        FakeHost {
            programs: programs.iter().map(|name| (*name, "/usr/bin")).collect(),
            ..FakeHost::default()
        }
    }

    fn manual(mut self, name: &'static str, page: &str) -> FakeHost {
        self.manuals.insert(name, page.to_owned());
        self
    }

    fn helped(&self) -> Vec<String> {
        self.helped.lock().unwrap().clone()
    }

    // Windows has no userland to ask about.
    #[cfg(not(windows))]
    fn versioned(&self) -> Vec<String> {
        self.versioned.lock().unwrap().clone()
    }
}

#[async_trait]
impl Host for FakeHost {
    fn locate(&self, name: &str) -> Option<PathBuf> {
        self.programs
            .iter()
            .find(|(program, _)| *program == name)
            .map(|(program, dir)| Path::new(dir).join(program))
    }

    async fn manual(&self, name: &str) -> Option<String> {
        self.manuals.get(name).cloned()
    }

    async fn help(&self, line: &Authorized) -> Option<String> {
        self.helped.lock().unwrap().push(line.command().to_owned());
        self.help.clone()
    }

    async fn version(&self, program: &str) -> Option<String> {
        self.versioned.lock().unwrap().push(program.to_owned());
        self.version.clone()
    }
}

fn machine() -> SystemInfo {
    SystemInfo {
        os: "TestOS 12.1".to_owned(),
        arch: "aarch64".to_owned(),
        shell: "fish".to_owned(),
        shell_version: Some("4.0".to_owned()),
        package_managers: vec!["brew", "nix"],
        cpu: "Test CPU".to_owned(),
        cpu_cores: 8,
        memory_bytes: None,
        gpu: String::new(),
        locale: None,
        work_dir: "/home/someone/project".to_owned(),
    }
}

async fn scouted(topic: &str, host: &FakeHost) -> Scouted {
    let interpreter = Interpreter::for_model(Some("/bin/bash"));
    scout(topic, &machine(), None, &interpreter, host).await
}

fn names(scouted: &Scouted) -> Vec<&str> {
    scouted
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect()
}

const TAR_PAGE: &str = "TAR(1)                General Commands Manual               TAR(1)\n\
    \n\
    NAME\n     tar - manipulate tape archives\n\
    \n\
    SYNOPSIS\n     tar {-c} [options] [files | directories]\n\
    \n\
    DESCRIPTION\n     tar creates and manipulates streaming archive files.\n\
    \n\
    OPTIONS\n     -c      Create a new archive.\n     -x      Extract.\n\
    \n\
    SEE ALSO\n     bzip2(1), gzip(1)\n";

#[tokio::test]
async fn a_one_word_topic_is_a_command_and_its_manual_is_read() {
    let host = FakeHost::with(&["tar"]).manual("tar", TAR_PAGE);
    let scouted = scouted("tar", &host).await;

    assert_eq!(names(&scouted), ["tar"]);
    assert_eq!(
        scouted.commands[0].path,
        Path::new("/usr/bin").join("tar").display().to_string()
    );
    let (source, text) = scouted.commands[0].docs.as_ref().expect("the manual");
    assert_eq!(*source, Source::Manual);
    assert_eq!(
        text,
        "NAME\n     tar - manipulate tape archives\n\
         \n\
         SYNOPSIS\n     tar {-c} [options] [files | directories]\n\
         \n\
         DESCRIPTION\n     tar creates and manipulates streaming archive files.\n\
         \n\
         OPTIONS\n     -c      Create a new archive.\n     -x      Extract."
    );
    assert!(scouted.one_word);
    assert_eq!(scouted.not_installed(), None);
    assert_eq!(
        scouted.headline(),
        [
            "using local docs: man tar",
            "TestOS 12.1",
            "fish",
            "brew, nix"
        ]
    );
    assert_eq!(
        host.helped(),
        Vec::<String>::new(),
        "a manual page is enough"
    );
}

#[tokio::test]
async fn in_a_phrase_the_commands_are_found_and_grammar_words_are_not_taken_for_them() {
    // `last` is a program on most systems; here it is an adjective.
    let host = FakeHost::with(&["last", "git", "my"]).manual("git", TAR_PAGE);
    let scouted = scouted("Undo my last Git commit, please!", &host).await;

    assert_eq!(names(&scouted), ["git"]);
    assert_eq!(scouted.absent, ["Undo", "commit", "please"]);
    assert!(!scouted.one_word);
    assert_eq!(scouted.not_installed(), None);
    assert_eq!(scouted.headline()[0], "using local docs: man git");
}

#[tokio::test]
async fn a_grammar_word_is_the_command_when_it_stands_alone_or_nothing_else_is_one() {
    let host = FakeHost::with(&["less", "which"]);
    assert_eq!(names(&scouted("less", &host).await), ["less"]);
    assert_eq!(names(&scouted("page with less", &host).await), ["less"]);
    assert_eq!(
        scouted("page with less", &host).await.absent,
        ["page"],
        "only words that could have been the command are reported"
    );
}

#[tokio::test]
async fn at_most_three_programs_are_documented_and_odd_words_are_not_looked_up() {
    let host = FakeHost::with(&["find", "grep", "sed", "awk", "-rf", "a;b"]);
    let scouted = scouted("find grep -rf sed 'awk' a;b $(reboot) FIND", &host).await;
    assert_eq!(names(&scouted), ["find", "grep", "sed"]);
    assert_eq!(scouted.absent, Vec::<String>::new());
    assert_eq!(scouted.headline()[0], "no local docs for this topic");
}

#[tokio::test]
async fn a_one_word_topic_that_is_no_program_is_reported_as_not_installed() {
    let host = FakeHost::with(&["tar"]);
    let scouted = scouted("jq", &host).await;
    assert!(scouted.commands.is_empty());
    assert_eq!(scouted.not_installed(), Some("jq"));
    assert_eq!(scouted.headline()[0], "jq is not installed");
    assert_eq!(scouted.absent, ["jq"]);
}

#[tokio::test]
async fn the_summary_names_the_machine_without_who_or_where() {
    let mut host = FakeHost::with(&["tool"]);
    host.programs = vec![("tool", "/home/someone/.local/bin")];
    host.version = Some("ls (GNU coreutils) 9.4\n".to_owned());
    let interpreter = Interpreter::for_model(Some("/bin/bash"));
    let scouted = scout(
        "tool",
        &machine(),
        Some(Path::new("/home/someone")),
        &interpreter,
        &host,
    )
    .await;

    assert_eq!(
        Path::new(&scouted.commands[0].path),
        Path::new("~").join(".local/bin/tool")
    );
    let summary = scouted.system_summary();
    let expected_userland = if cfg!(windows) {
        String::new()
    } else {
        "Userland: GNU (the core tools take GNU flags)\n".to_owned()
    };
    assert_eq!(
        summary,
        format!(
            "OS: TestOS 12.1\n\
             Architecture: aarch64\n\
             The learner's shell: fish\n\
             Package managers: brew, nix\n\
             {expected_userland}\
             Practice lines are run by: {}",
            interpreter.name()
        )
    );
    assert!(!summary.contains("someone") && !summary.contains("project"));
}

// Windows has no userland to tell apart, and is not asked.
#[cfg(not(windows))]
#[tokio::test]
async fn the_userland_is_asked_of_a_core_tool_the_topic_does_not_name() {
    let host = FakeHost::with(&["tar"]);
    scouted("tar", &host).await;
    assert_eq!(host.versioned(), ["ls"]);

    // `ls` itself is run as `--help` or not at all.
    let host = FakeHost::with(&["ls"]).manual("ls", TAR_PAGE);
    scouted("ls", &host).await;
    let host_cat = FakeHost::with(&["ls", "cat"]);
    scouted("LS and cat", &host_cat).await;
    assert_eq!(
        (host.versioned(), host_cat.versioned()),
        (vec!["cat".to_owned()], vec!["wc".to_owned()])
    );

    let host = FakeHost::with(&["ls", "cat", "wc"]);
    let scouted = scouted("ls cat wc", &host).await;
    assert_eq!(host.versioned(), Vec::<String>::new());
    assert_eq!(scouted.userland, userland(None));
}

#[test]
fn the_userland_is_told_from_what_ls_says_of_itself() {
    assert_eq!(
        userland(Some("ls (GNU coreutils) 9.4")),
        Some(Userland::Gnu)
    );
    assert_eq!(
        userland(Some("ls (uutils coreutils) 0.0.30")),
        Some(Userland::Gnu)
    );
    assert_eq!(
        userland(Some(
            "ls: unrecognized option: version\nBusyBox v1.36.1 multi-call binary."
        )),
        Some(Userland::BusyBox)
    );
    // An `ls` that only complains is a BSD one where the system is.
    let complaint = userland(Some("ls: unrecognized option `--version'\nusage: ls [-1]"));
    let bsd_system = cfg!(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ));
    assert_eq!(complaint, bsd_system.then_some(Userland::Bsd));
    assert_eq!(userland(None), complaint);
}

#[test]
fn overstrikes_and_escape_sequences_are_taken_out_of_a_page() {
    let bold_name = "N\u{8}NA\u{8}AM\u{8}ME\u{8}E";
    let underlined = "_\u{8}f_\u{8}i_\u{8}l_\u{8}e";
    let page = format!(
        "{bold_name}\r\n     tar \u{1b}[1m-c\u{1b}[0m {underlined}   \n\n\n\n     \
         \u{1b}]8;;man:gzip(1)\u{1b}\\gzip\u{1b}]8;;\u{7}(1)\u{0}\n\n"
    );
    assert_eq!(plain(&page), "NAME\n     tar -c file\n\n     gzip(1)");
}

#[test]
fn a_long_manual_is_cut_to_its_useful_sections_within_the_limit() {
    let options: String = (0..600)
        .map(|n| format!("     --option-{n}   Does thing number {n} to the archive.\n"))
        .collect();
    let page = format!(
        "BIG(1)\n\nNAME\n     big - a tool\n\nSYNOPSIS\n     big [options]\n\nDESCRIPTION\n{}\n\
         OPTIONS\n{options}\nEXAMPLES\n     big --never-shown\n",
        "     A sentence of the description.\n".repeat(200)
    );
    let excerpt = manual_excerpt(&page);

    let length = excerpt.chars().count();
    assert!(
        (MAX_DOC_CHARS - 200..=MAX_DOC_CHARS).contains(&length),
        "{length}"
    );
    for heading in [
        "NAME\n",
        "\n\nSYNOPSIS\n",
        "\n\nDESCRIPTION\n",
        "\n\nOPTIONS\n",
    ] {
        assert!(excerpt.contains(heading), "{heading:?}");
    }
    assert!(excerpt.contains("--option-0 "));
    assert!(!excerpt.contains("--never-shown"));
    // The description gives way to the options, and each says it was cut.
    let description =
        &excerpt[excerpt.find("DESCRIPTION").unwrap()..excerpt.find("OPTIONS").unwrap()];
    assert!(description.chars().count() <= DESCRIPTION_HEAD_CHARS + 20);
    assert!(description.trim_end().ends_with(CUT));
    assert!(excerpt.ends_with(CUT));
}

#[test]
fn a_page_whose_options_are_in_the_description_keeps_them() {
    let description: String = (0..300)
        .map(|n| format!("     -{n}      Flag number {n}.\n"))
        .collect();
    let page = format!("NAME\n     ls - list\n\nDESCRIPTION\n{description}");
    let excerpt = manual_excerpt(&page);
    assert!(
        excerpt.chars().count() > 7_000,
        "the description has the room"
    );
    assert!(excerpt.chars().count() <= MAX_DOC_CHARS);
    assert!(excerpt.contains("-150 "));
}

#[test]
fn a_page_without_the_usual_headings_is_cut_after_its_start() {
    let page = "NOM\n     tar - archiveur\n\n".to_owned() + &"     Une phrase.\n".repeat(1_000);
    let excerpt = manual_excerpt(&page);
    assert!(excerpt.starts_with("NOM\n     tar - archiveur"));
    assert!(excerpt.chars().count() <= MAX_DOC_CHARS);
    assert!(excerpt.ends_with(CUT));

    let short = "NOM\n     tar - archiveur";
    assert_eq!(manual_excerpt(short), short);
}

// The lines below are read by the POSIX policy. On Windows the interpreter
// is PowerShell, whose policy confirms nearly everything, so nothing is
// ever started there for its help.
#[cfg(unix)]
mod help {
    use gpterminal_exec::Dialect;

    use super::*;

    fn helpful(programs: &[&'static str]) -> FakeHost {
        FakeHost {
            help: Some("usage: tool [--flag]\n".to_owned()),
            ..FakeHost::with(programs)
        }
    }

    #[tokio::test]
    async fn a_program_without_a_manual_is_asked_for_its_help() {
        let host = helpful(&["tool"]);
        let scouted = scouted("tool", &host).await;
        assert_eq!(host.helped(), ["tool --help"]);
        assert_eq!(
            scouted.commands[0].docs,
            Some((Source::Help, "usage: tool [--flag]".to_owned()))
        );
        assert_eq!(scouted.headline()[0], "using local docs: tool --help");
    }

    #[tokio::test]
    async fn long_help_is_cut_and_empty_help_is_no_documentation() {
        let mut host = helpful(&["tool"]);
        host.help = Some("usage line\n".repeat(2_000));
        let scouted_long = scouted("tool", &host).await;
        let (_, text) = scouted_long.commands[0].docs.as_ref().expect("help");
        assert!(text.chars().count() <= MAX_DOC_CHARS);
        assert!(text.ends_with(CUT));

        host.help = Some(" \n".to_owned());
        assert_eq!(scouted("tool", &host).await.commands[0].docs, None);
        host.help = None;
        assert_eq!(scouted("tool", &host).await.commands[0].docs, None);
    }

    #[tokio::test]
    async fn a_program_that_acts_on_any_argument_is_never_started() {
        for name in NEVER_STARTED {
            let host = helpful(&[name]);
            let scouted = scouted(name, &host).await;
            assert_eq!(names(&scouted), [name]);
            assert_eq!(scouted.commands[0].docs, None);
            assert_eq!(host.helped(), Vec::<String>::new(), "{name}");
        }
    }

    #[tokio::test]
    async fn help_is_asked_only_where_the_policy_allows_the_line_outright() {
        let policy = Policy::new(Dialect::Posix);
        assert!(
            !policy.classify("sudo --help").is_allowed(),
            "the test needs a line the policy does not allow outright"
        );
        assert!(policy.classify("tool --help").is_allowed());

        let host = helpful(&["sudo", "tool"]);
        let scouted = scouted("sudo tool", &host).await;
        assert_eq!(names(&scouted), ["sudo", "tool"]);
        assert_eq!(host.helped(), ["tool --help"]);
        assert_eq!(scouted.commands[0].docs, None);
    }

    #[test]
    fn the_help_line_is_authorised_as_classified() {
        let policy = Policy::new(Dialect::Posix);
        let line = help_line("tool", &policy).expect("allowed");
        assert_eq!(line.command(), "tool --help");
        assert_eq!(line.classified_as(), Some(Dialect::Posix));
        assert!(help_line("shutdown", &policy).is_none());
        assert!(help_line("sudo", &policy).is_none());
    }
}
