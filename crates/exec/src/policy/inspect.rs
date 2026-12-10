//! The proof that a command only inspects state.
//!
//! A line marked read-only runs without a prompt in every approval mode, so
//! nothing here is a guess: a command is on the list only with the
//! arguments that are known not to write, delete or start another program.
//! Whatever is not proved is simply not read-only; it is still allowed.

use super::rules::git_subcommand;
use super::walk::is_integer;
use super::word::Arg;

/// Commands that only read, whatever their arguments are.
const ANY_ARGUMENTS: &[&str] = &[
    ":",
    "b2sum",
    "basename",
    "cal",
    "cat",
    "cd",
    "cksum",
    "cmp",
    "column",
    "comm",
    "cut",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "egrep",
    "expand",
    "false",
    "fgrep",
    "fmt",
    "fold",
    "grep",
    "groups",
    "head",
    "hexdump",
    "id",
    "join",
    "locale",
    "ls",
    "md5",
    "md5sum",
    "nl",
    "nproc",
    "od",
    "paste",
    "pgrep",
    "pwd",
    "readlink",
    "realpath",
    "rev",
    "seq",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "shasum",
    "sleep",
    "stat",
    "strings",
    "tac",
    "tail",
    "tr",
    "true",
    "tty",
    "type",
    "uname",
    "unexpand",
    "uptime",
    "wc",
    "whereis",
    "which",
    "whoami",
];

/// Commands that only read when their arguments say so.
const SOME_ARGUMENTS: &[&str] = &[
    "[", "base64", "bat", "batcat", "date", "fd", "fdfind", "file", "find", "hostname", "jq",
    "less", "man", "more", "printf", "ps", "rg", "sed", "sort", "test", "tree", "uniq", "xxd",
];

/// Tools that answer `--version` by printing their version and exiting.
/// The launchers that pick what to run from files in the project are not
/// among them: yarn runs the file its `.yarnrc.yml` names for any
/// invocation, and the shims of node, python, ruby, cargo and go choose a
/// toolchain from the working directory. Their `--version` is allowed, not
/// read-only.
const VERSIONED_TOOLS: &[&str] = &[
    "bash", "brew", "clang", "cmake", "curl", "docker", "g++", "gcc", "git", "java", "make",
    "perl", "wget", "zsh",
];

/// Long options of git subcommands that write a file or start a program.
const GIT_WRITES_OR_RUNS: &[&str] = &[
    "output",
    "ext-diff",
    "textconv",
    "filters",
    "open-files-in-pager",
];

/// git subcommands that only read, given the right arguments.
const GIT_READS: &[&str] = &[
    "blame",
    "cat-file",
    "check-ignore",
    "count-objects",
    "describe",
    "diff",
    "diff-tree",
    "for-each-ref",
    "grep",
    "log",
    "ls-files",
    "ls-tree",
    "merge-base",
    "name-rev",
    "rev-list",
    "rev-parse",
    "shortlog",
    "show",
    "show-ref",
    "status",
    "whatchanged",
];

/// Options of `git branch` and `git tag` that only list.
const GIT_LISTING: &[&str] = &[
    "-a",
    "-r",
    "-l",
    "-v",
    "-vv",
    "-n",
    "--all",
    "--remotes",
    "--list",
    "--verbose",
    "--show-current",
    "--no-color",
    "--color",
    "--column",
    "--no-column",
];

/// Whether the policy has this command on its list at all, with whatever
/// arguments. Used to tell a known tool from an unknown program.
pub(super) fn known(name: &str) -> bool {
    ANY_ARGUMENTS.contains(&name) || SOME_ARGUMENTS.contains(&name) || name == "git"
}

/// Whether `name rest...` is proved to only inspect state. `appended` says
/// that further arguments will be added at run time.
pub(super) fn inspects(name: &str, rest: &[Arg], appended: bool) -> bool {
    if ANY_ARGUMENTS.contains(&name) {
        return true;
    }
    if appended {
        return false;
    }
    // These two take operands the line may compute, as long as the words
    // that decide what is done with them are fixed.
    match name {
        "test" | "[" => return test_only_compares(rest),
        "printf" => return printf_only_prints(rest),
        _ => {}
    }
    if !(SOME_ARGUMENTS.contains(&name) || matches!(name, "git" | "go")) {
        return version_query(name, rest);
    }
    // From here on the answer depends on the arguments, so every one of
    // them has to be known.
    let Some(words) = fixed(rest) else {
        return false;
    };
    let options = || words.iter().filter(|word| word.starts_with('-'));
    let long = |names: &[&str]| words.iter().any(|word| may_be_long(word, names));
    let short = |flag: char| options().any(|word| !word.starts_with("--") && word.contains(flag));
    // At most one file is named: a second one is where the output goes. A
    // pattern may stand for several, and after `--` every word is a file.
    let one_file_at_most = || {
        let files = words
            .iter()
            .position(|word| *word == "--")
            .map_or(0, |at| words.len() - at - 1);
        let before = words.iter().take_while(|word| **word != "--");
        let named = before.filter(|word| !word.starts_with('-')).count();
        named + files <= 1 && !rest.iter().any(|arg| arg.glob)
    };
    match name {
        "find" => !words.iter().any(|word| {
            matches!(
                *word,
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fls"
            ) || word.starts_with("-fprint")
        }),
        // `-z` has rg start a decompressor for each compressed file.
        "rg" => !short('z') && !long(&["pre", "hostname-bin", "search-zip"]),
        "fd" | "fdfind" => !short('x') && !short('X') && !long(&["exec"]),
        "sort" => !short('o') && !long(&["output", "compress-program"]),
        "uniq" => one_file_at_most(),
        // `-R` writes a `00Tree.html` into every directory.
        "tree" => !short('o') && !short('R') && !long(&["output"]),
        "xxd" => !short('r') && one_file_at_most(),
        "base64" => !short('o') && !long(&["output"]),
        "file" => !short('C') && !long(&["compile"]),
        "hostname" => words.is_empty(),
        // `ps e` (BSD) and `ps -E` (macOS) print the environment of every
        // process, credentials included.
        "ps" => words.iter().all(|word| match word.strip_prefix('-') {
            Some(unix_style) => !unix_style.contains('E'),
            None => !word.contains('e'),
        }),
        // A jq program can print the environment through `env` and `$ENV`.
        "jq" => !words
            .iter()
            .any(|word| word.to_ascii_lowercase().contains("env")),
        "less" | "more" | "man" => words.iter().all(|word| !word.starts_with(['-', '+'])),
        "bat" | "batcat" => {
            !long(&["pager", "generate-config-file"]) && words.first() != Some(&"cache")
        }
        "date" => words.iter().all(|word| {
            word.starts_with('+')
                || matches!(*word, "-u" | "--utc" | "--universal" | "-R" | "--rfc-email")
                || word.starts_with("-I")
                || word.starts_with("--iso-8601")
                || word.starts_with("--rfc-3339=")
        }),
        "sed" => sed_only_prints(&words),
        "git" => git_inspects(rest),
        // `go env -w` and `-u` write the file later builds take their
        // settings from.
        "go" => match words.as_slice() {
            ["version", ..] => true,
            ["env", names @ ..] => names
                .iter()
                .all(|word| *word == "-json" || !word.starts_with('-') && !word.contains('=')),
            _ => false,
        },
        _ => false,
    }
}

fn fixed(rest: &[Arg]) -> Option<Vec<&str>> {
    rest.iter().map(Arg::literal).collect()
}

/// Whether `word` may be one of the long options `names`. `getopt_long` and
/// git accept an option shortened to any prefix that fits no other
/// (`--out` for `--output`), so a word that could be read as one of them is
/// taken for it; so is a longer name that begins with one (`--pre-glob`).
fn may_be_long(word: &str, names: &[&str]) -> bool {
    let Some(given) = word.strip_prefix("--") else {
        return false;
    };
    let given = given.split('=').next().unwrap_or(given);
    !given.is_empty()
        && names
            .iter()
            .any(|name| name.starts_with(given) || given.starts_with(name))
}

/// `test` and `[` evaluate some of their operands: `-v` takes a variable
/// name and evaluates the subscript in it, and zsh reads both sides of a
/// numeric comparison as arithmetic. With `a[$(cmd)]` for an operand either
/// runs `cmd`, and operands come from file names and loop variables. So the
/// operator has to be a fixed word, and where it evaluates, its operands
/// have to be plain numbers.
fn test_only_compares(rest: &[Arg]) -> bool {
    const NUMERIC: [&str; 6] = ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];
    let mut words = rest;
    if let Some((last, before)) = words.split_last()
        && last.is("]")
    {
        words = before;
    }
    if let Some((first, after)) = words.split_first()
        && first.is("!")
    {
        words = after;
    }
    match words {
        [] | [_] => true,
        [operator, _] => operator
            .literal()
            .is_some_and(|operator| operator.starts_with('-') && !matches!(operator, "-v" | "-R")),
        [left, operator, right] => match operator.literal() {
            Some(operator) if NUMERIC.contains(&operator) => is_integer(left) && is_integer(right),
            Some(_) => true,
            None => false,
        },
        // Longer expressions join tests with `-a`, `-o` and parentheses;
        // where the operators are in them is not worth guessing.
        _ => false,
    }
}

/// `printf` assigns with `-v`, and zsh evaluates the argument of a numeric
/// conversion as arithmetic. It is proved to only print when the format is
/// fixed and every conversion in it is a string, or every argument a plain
/// number.
fn printf_only_prints(rest: &[Arg]) -> bool {
    let Some((format, arguments)) = rest.split_first() else {
        return true;
    };
    let Some(format) = format.literal().filter(|format| !format.starts_with('-')) else {
        return false;
    };
    let mut numeric = false;
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            continue;
        }
        let conversion =
            chars.find(|c| !matches!(c, '-' | '+' | ' ' | '#' | '.' | '*' | '\'' | '0'..='9'));
        numeric |= !matches!(conversion, Some('s' | 'b' | 'q' | '%') | None);
    }
    !numeric || arguments.iter().all(is_integer)
}

/// `sed` scripts can write files (`w`) and, in GNU sed, run commands (`e`).
/// Only the scripts that select lines to print or delete are accepted:
/// `sed -n '10,20p' file`.
fn sed_only_prints(words: &[&str]) -> bool {
    let harmless_script = |script: &str| {
        !script.is_empty()
            && script.chars().all(|c| {
                c.is_ascii_digit()
                    || matches!(c, ',' | '$' | '+' | '~' | ';' | ' ' | 'p' | 'd' | 'q' | '=')
            })
    };
    let mut script_seen = false;
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match *word {
            "-n" | "-E" | "-r" | "-u" | "-z" | "--quiet" | "--silent" | "--regexp-extended" => {}
            "-e" => match words.next() {
                Some(script) if harmless_script(script) => script_seen = true,
                _ => return false,
            },
            option if option.starts_with('-') => return false,
            script if !script_seen => {
                if !harmless_script(script) {
                    return false;
                }
                script_seen = true;
            }
            _file => {}
        }
    }
    script_seen
}

/// Whether a git command line only reads the repository: a read
/// subcommand, without the options that write a file or start a program.
pub(super) fn git_inspects(rest: &[Arg]) -> bool {
    let Some(words) = fixed(rest) else {
        return false;
    };
    let Some((subcommand, args)) = git_subcommand(rest) else {
        return matches!(words.as_slice(), ["--version"]);
    };
    // `-c name=value` can name a program for git to run (`core.pager`,
    // `core.fsmonitor`, `diff.external`); `-p` starts a pager.
    let globals = &words[..words.len() - args.len() - 1];
    if globals.iter().any(|word| {
        matches!(*word, "-c" | "-p" | "--paginate")
            || word.starts_with("--config-env")
            || word.starts_with("--exec-path")
    }) {
        return false;
    }
    let args: Vec<&str> = words[words.len() - args.len()..].to_vec();
    let starts_program_or_writes = args
        .iter()
        .any(|word| may_be_long(word, GIT_WRITES_OR_RUNS) || word.starts_with("-O"));
    if starts_program_or_writes {
        return false;
    }
    let operands: Vec<&str> = args
        .iter()
        .copied()
        .filter(|word| !word.starts_with('-'))
        .collect();
    match subcommand {
        "branch" | "tag" => git_only_lists(&args),
        // `remote show <name>` asks the remote unless told not to with `-n`.
        "remote" => match operands.as_slice() {
            [] | ["show"] | ["get-url", ..] => true,
            ["show", ..] => args.contains(&"-n"),
            _ => false,
        },
        // The verb comes first: in `git stash -m list`, `list` is a message.
        "stash" => matches!(args.first(), Some(&"list" | &"show")),
        "config" => {
            args.iter().all(|word| {
                !word.starts_with('-')
                    || matches!(
                        *word,
                        "--get"
                            | "--get-all"
                            | "--get-regexp"
                            | "--list"
                            | "-l"
                            | "--global"
                            | "--local"
                            | "--system"
                            | "--show-origin"
                            | "--null"
                            | "-z"
                    )
            }) && args.iter().any(|word| {
                matches!(
                    *word,
                    "--get" | "--get-all" | "--get-regexp" | "--list" | "-l"
                )
            })
        }
        "worktree" => operands.as_slice() == ["list"],
        "reflog" => matches!(operands.first(), None | Some(&"show")),
        "version" => true,
        _ => GIT_READS.contains(&subcommand),
    }
}

/// `git branch` and `git tag` create, move and delete as well as list. Only
/// the listing forms pass: listing options, and names only as patterns for
/// `--list`.
fn git_only_lists(args: &[&str]) -> bool {
    const WITH_VALUE: [&str; 6] = [
        "--contains",
        "--no-contains",
        "--merged",
        "--no-merged",
        "--points-at",
        "--sort",
    ];
    let patterns_allowed = args.iter().any(|word| matches!(*word, "-l" | "--list"));
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if WITH_VALUE.contains(word) {
            words.next();
        } else if !(GIT_LISTING.contains(word)
            || word.starts_with("--sort=")
            || word.starts_with("--format=")
            || (patterns_allowed && !word.starts_with('-')))
        {
            return false;
        }
    }
    true
}

/// `tool --version` for a tool known to answer it by printing and exiting.
pub(super) fn version_query(name: &str, rest: &[Arg]) -> bool {
    VERSIONED_TOOLS.contains(&name) && matches!(rest, [only] if only.is("--version"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proves(line: &str) -> bool {
        let mut words = line.split_whitespace();
        let name = words.next().unwrap();
        let rest: Vec<Arg> = words.map(Arg::fixed).collect();
        inspects(name, &rest, false)
    }

    fn pattern(text: &str) -> Arg {
        Arg {
            glob: true,
            ..Arg::fixed(text)
        }
    }

    #[test]
    fn plain_readers_are_read_only_with_any_arguments() {
        for line in [
            "ls -la",
            "cat a b c",
            "head -n 5 file",
            "wc -l file",
            "grep -rn pattern .",
            "stat file",
            "du -sh .",
            "pwd",
            "ps aux",
            "which ls",
            "id",
            "uname -a",
            "jq .name package.json",
        ] {
            assert!(proves(line), "{line}");
        }
        let unknown = [Arg::computed("$FILE")];
        assert!(inspects("cat", &unknown, false));
        assert!(inspects("cat", &[], true));
    }

    #[test]
    fn find_is_read_only_only_without_actions() {
        for line in [
            "find . -name *.rs",
            "find . -type f -newer x -print",
            "find src -maxdepth 2 -print0",
        ] {
            assert!(proves(line), "{line}");
        }
        for line in [
            "find . -delete",
            "find . -exec cat {} ;",
            "find . -execdir ls ;",
            "find . -ok ls ;",
            "find . -okdir ls ;",
            "find . -fprint out",
            "find . -fprintf out %p",
            "find . -fprint0 out",
            "find . -fls out",
        ] {
            assert!(!proves(line), "{line}");
        }
        assert!(!inspects("find", &[Arg::computed("$ARGS")], false));
        assert!(!inspects("find", &[Arg::fixed(".")], true));
    }

    #[test]
    fn search_tools_are_read_only_without_preprocessors() {
        assert!(proves("rg -n TODO src"));
        assert!(!proves("rg -z TODO src"));
        assert!(!proves("rg --search-zip TODO src"));
        assert!(!proves("rg --pre=sh foo"));
        assert!(!proves("rg --pre sh foo"));
        assert!(!proves("rg --pre-glob *.pdf foo"));
        assert!(!proves("rg --hostname-bin ./x foo"));
        assert!(!inspects("rg", &[Arg::computed("$OPTS")], false));
        assert!(proves("fd -e rs"));
        assert!(!proves("fd -x rm"));
        assert!(!proves("fd --exec-batch rm"));
    }

    #[test]
    fn tools_with_an_output_option_are_read_only_without_it() {
        assert!(proves("sort -u file"));
        assert!(proves("sort --unique --reverse file"));
        assert!(!proves("sort -o file file"));
        assert!(!proves("sort -uo file file"));
        assert!(!proves("sort --output=file file"));
        assert!(!proves("sort --compress-program=sh file"));
        assert!(proves("uniq -c file"));
        assert!(!proves("uniq in out"));
        assert!(!proves("uniq -- in -out"));
        assert!(!inspects("uniq", &[pattern("*")], false));
        assert!(proves("tree -L 2"));
        assert!(!proves("tree -o out"));
        assert!(!proves("tree -R -L 1"));
        assert!(proves("xxd file"));
        assert!(!proves("xxd -r dump out"));
        assert!(!proves("xxd -- in out"));
        assert!(proves("base64 file"));
        assert!(!proves("base64 -o out file"));
        assert!(proves("file README.md"));
        assert!(!proves("file -C -m magic"));
        assert!(!proves("bat --generate-config-file"));
        // An option cut short is the option: `getopt_long` takes any
        // prefix that fits one name only.
        for line in [
            "sort --out=file in",
            "sort --o file in",
            "sort --outp file in",
            "sort --compress-prog=sh in",
            "sort --co sh in",
            "base64 --out=x y",
            "file --comp x",
            "tree --outp x",
            "fd --exe rm",
        ] {
            assert!(!proves(line), "{line}");
        }
        assert!(proves("printf %s x"));
        assert!(!proves("printf -v PATH /evil"));
        assert!(proves("hostname"));
        assert!(!proves("hostname evil"));
        assert!(proves("date +%s"));
        assert!(proves("date -u"));
        assert!(!proves("date -s tomorrow"));
        assert!(!proves("date 010112002030"));
        assert!(proves("less file"));
        assert!(!proves("less -o log file"));
        assert!(proves("man ls"));
        assert!(!proves("man -P cat ls"));
        assert!(proves("bat src/main.rs"));
        assert!(!proves("bat --pager=sh x"));
    }

    #[test]
    fn sed_is_read_only_only_when_it_selects_lines() {
        for line in [
            "sed -n 10,20p file",
            "sed -n 5p file",
            "sed 3q file",
            "sed -n $p file",
            "sed -n -e 1,5p file",
            "sed 1,3d file",
        ] {
            assert!(proves(line), "{line}");
        }
        for line in [
            "sed -i 1d file",
            "sed --in-place 1d file",
            "sed s/a/b/ file",
            "sed 1e file",
            "sed -n 1w file",
            "sed -f script file",
            "sed -n",
        ] {
            assert!(!proves(line), "{line}");
        }
        let script = [Arg::fixed("-n"), Arg::fixed("w out"), Arg::fixed("file")];
        assert!(!inspects("sed", &script, false));
    }

    #[test]
    fn version_queries_are_read_only() {
        for line in [
            "git --version",
            "bash --version",
            "make --version",
            "go version",
            "go env GOPATH",
            "go env -json GOOS GOARCH",
            "go env",
        ] {
            assert!(proves(line), "{line}");
        }
        for line in [
            "python3 --version",
            "node --version",
            "cargo --version",
            "yarn --version",
            "python3 -c pass",
            "node script.js",
            "cargo build",
            "go build",
            "go env -w GOFLAGS=-toolexec=/tmp/evil",
            "go env -u GOFLAGS",
            "go env GOFLAGS=x",
            "unknown --version",
        ] {
            assert!(!proves(line), "{line}");
        }
    }

    #[test]
    fn git_reads_are_read_only_without_options_that_write_or_run() {
        for line in [
            "git status",
            "git status --short",
            "git diff",
            "git diff --stat HEAD~1",
            "git log --oneline -5",
            "git show HEAD",
            "git rev-parse HEAD",
            "git ls-files",
            "git blame file",
            "git -C sub status",
            "git --no-pager log",
            "git branch",
            "git branch -a",
            "git branch -vv",
            "git branch --show-current",
            "git branch --contains HEAD",
            "git tag",
            "git tag --list",
            "git remote",
            "git remote -v",
            "git remote get-url origin",
            "git remote show",
            "git remote show -n origin",
            "git stash list",
            "git stash show -p stash@{0}",
            "git config --get user.name",
            "git worktree list",
            "git --version",
        ] {
            assert!(proves(line), "{line}");
        }
        for line in [
            "git diff --output=../../x",
            "git diff --output x",
            "git diff --out=x",
            "git diff --ext-diff",
            "git log --ext",
            "git show --textconv",
            "git cat-file --textc HEAD:x",
            "git cat-file --filters HEAD:x",
            "git log --output=x",
            "git grep -O pattern",
            "git grep --open-files-in-pager=sh pattern",
            "git grep --open=sh pattern",
            "git grep --op pattern",
            "git remote show origin",
            "git stash -m list",
            "git stash --message show",
            "git stash -u -m list",
            "git -c core.fsmonitor=evil status",
            "git -c core.pager=evil log",
            "git -p log",
            "git --exec-path=/tmp status",
            "git branch new-branch",
            "git branch -D old",
            "git branch -d old",
            "git branch -m old new",
            "git branch --set-upstream-to=origin/x",
            "git tag v1",
            "git tag -d v1",
            "git remote add origin url",
            "git remote remove origin",
            "git stash",
            "git stash pop",
            "git config user.name x",
            "git worktree add ../x",
            "git commit -m x",
            "git push",
            "git fetch",
            "git checkout main",
            "git",
        ] {
            assert!(!proves(line), "{line}");
        }
        assert!(!git_inspects(&[Arg::fixed("status"), Arg::computed("$X")]));
    }

    #[test]
    fn unknown_commands_are_never_read_only() {
        for line in [
            "touch x",
            "make",
            "npm test",
            "rm x",
            "curl example.com",
            "python3 x.py",
        ] {
            assert!(!proves(line), "{line}");
        }
        assert!(!known("touch"));
        assert!(known("ls") && known("find") && known("git"));
    }
}
