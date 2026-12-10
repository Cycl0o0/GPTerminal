//! The rules for commands that destroy, overwrite or disclose: the 3.3 rule
//! table restated over parsed options and normalised paths, and the forms
//! 3.3 did not know.

use super::command::{Command, Context, joined_code, program_name};
use super::inspect;
use super::options::{self, Spec, abbreviates};
use super::paths::{Device, Lexical, secret_variable};
use super::walk::{Feed, Outcome, Walker};
use super::word::Arg;

/// Tools that partition or format disks. Listing with them is harmless.
const PARTITIONERS: &[&str] = &["fdisk", "parted", "sfdisk", "cfdisk", "gdisk", "sgdisk"];

/// `diskutil` verbs that erase or repartition.
const DISKUTIL_ERASING: &[&str] = &[
    "erasedisk",
    "erasevolume",
    "partitiondisk",
    "zerodisk",
    "randomdisk",
    "secureerase",
    "reformat",
    "resizevolume",
    "mergepartitions",
    "splitpartition",
];

/// `systemctl`, `loginctl` and `launchctl` verbs that stop the machine.
const POWER_VERBS: &[&str] = &[
    "reboot",
    "poweroff",
    "halt",
    "kexec",
    "suspend",
    "hibernate",
    "hybrid-sleep",
    "suspend-then-hibernate",
    "rescue",
    "emergency",
];

/// git options that come before the subcommand and take a value.
const GIT_GLOBAL: Spec = Spec {
    short: "Cc",
    long: &[
        "git-dir",
        "work-tree",
        "namespace",
        "super-prefix",
        "config-env",
        "exec-path",
    ],
};

fn is(arg: &Arg, texts: &[&str]) -> bool {
    arg.literal().is_some_and(|text| texts.contains(&text))
}

/// Whether a partitioning tool was asked only to show what is there. Each
/// tool has its own letters: `-s` prints a size for fdisk and means "do not
/// ask" for parted.
fn only_lists_partitions(name: &str, rest: &[Arg]) -> bool {
    let parsed = options::parse(rest, Spec::default());
    let informs = parsed.has("", &["help", "version"]);
    let lists = match name {
        "fdisk" => parsed.has("lsx", &["list", "list-details", "getsz"]),
        "sfdisk" => parsed.has(
            "ldsJFT",
            &[
                "list",
                "dump",
                "show-size",
                "json",
                "list-free",
                "list-types",
                "verify",
            ],
        ),
        "gdisk" => parsed.has("l", &[]),
        "sgdisk" => parsed.has("pi", &["print", "info"]),
        "parted" => {
            const CHANGES: [&str; 9] = [
                "mklabel",
                "mktable",
                "mkpart",
                "rm",
                "resizepart",
                "rescue",
                "set",
                "name",
                "toggle",
            ];
            parsed.has("l", &["list"])
                || (rest.iter().any(|arg| arg.is("print"))
                    && !rest.iter().any(|arg| is(arg, &CHANGES)))
        }
        _ => false,
    };
    informs || lists
}

/// The subcommand of git and what follows it, past git's own options.
pub(super) fn git_subcommand(rest: &[Arg]) -> Option<(&str, &[Arg])> {
    let mut index = 0;
    while let Some(arg) = rest.get(index) {
        let text = arg.literal()?;
        if let Some(long) = text.strip_prefix("--") {
            if GIT_GLOBAL.long.contains(&long) {
                index += 1;
            }
        } else if text.len() > 1 && text.starts_with('-') {
            if GIT_GLOBAL.short.contains(&text[1..]) {
                index += 1;
            }
        } else {
            return Some((text, &rest[index + 1..]));
        }
        index += 1;
    }
    None
}

impl Walker<'_> {
    /// Applies the rule for the command, if it has one. `None` leaves the
    /// command to the general handling.
    pub(super) fn destructive(
        &mut self,
        command: &Command<'_>,
        context: &Context<'_>,
    ) -> Option<Outcome> {
        let name = command.name;
        self.written_operands(command);
        if name == "mkfs"
            || name.starts_with("mkfs.")
            || name.starts_with("newfs")
            || matches!(name, "mke2fs" | "mkswap" | "wipefs" | "blkdiscard")
        {
            self.findings
                .deny(format!("disk-formatting command: {}", command.joined()));
            return Some(Outcome::opaque());
        }
        Some(match name {
            name if PARTITIONERS.contains(&name) => {
                if !only_lists_partitions(name, command.rest) {
                    self.findings
                        .deny(format!("disk-formatting command: {}", command.joined()));
                }
                Outcome::opaque()
            }
            "diskutil" => {
                let erases = command
                    .rest
                    .iter()
                    .filter_map(Arg::literal)
                    .any(|verb| DISKUTIL_ERASING.contains(&verb.to_ascii_lowercase().as_str()));
                if erases {
                    self.findings
                        .deny(format!("disk-formatting command: {}", command.joined()));
                }
                Outcome::opaque()
            }
            "shred" => {
                let parsed = options::parse(
                    command.rest,
                    Spec {
                        short: "ns",
                        long: &["iterations", "size", "random-source"],
                    },
                );
                let device = parsed
                    .operands
                    .iter()
                    .find(|arg| Lexical::of(&arg.shown).device() == Some(Device::Storage));
                match device {
                    Some(device) => self
                        .findings
                        .deny(format!("shred writing to block device: {}", device.shown)),
                    None => self.findings.confirm(format!(
                        "shred destroys file contents: {}",
                        command.joined()
                    )),
                }
                Outcome::opaque()
            }
            "rm" => self.rm(command),
            "git" => self.git(command, context),
            "find" => self.find(command, context),
            "chmod" | "chown" | "chgrp" => self.permissions(command),
            "dd" => self.dd(command),
            "shutdown" | "reboot" | "halt" | "poweroff" | "init" | "telinit" | "stop-computer"
            | "restart-computer" => {
                self.findings.deny(format!(
                    "system power/runlevel command: {}",
                    command.joined()
                ));
                Outcome::opaque()
            }
            "systemctl" | "loginctl" | "launchctl" => {
                let isolates = command.rest.iter().any(|arg| arg.is("isolate"));
                let stops = command.rest.iter().filter_map(Arg::literal).any(|word| {
                    // `systemctl reboot`, `systemctl isolate reboot.target`.
                    let target = word.strip_suffix(".target").filter(|_| isolates);
                    POWER_VERBS.contains(&target.unwrap_or(word))
                });
                if stops {
                    self.findings.deny(format!(
                        "system power/runlevel command: {}",
                        command.joined()
                    ));
                }
                Outcome::opaque()
            }
            "kill" => {
                let mut targets = command.rest;
                // The first word may be the signal: `-9`, `-KILL`, `-s KILL`.
                match targets.first().and_then(Arg::literal) {
                    Some("-s" | "-n") => targets = targets.get(2..).unwrap_or_default(),
                    Some("--") => {}
                    Some(signal) if signal.starts_with('-') => targets = &targets[1..],
                    _ => {}
                }
                if targets.iter().any(|target| target.is("-1")) {
                    self.findings.deny(format!(
                        "kill -1 signals every process: {}",
                        command.joined()
                    ));
                }
                Outcome::opaque()
            }
            "crontab" => {
                let parsed = options::parse(
                    command.rest,
                    Spec {
                        short: "u",
                        long: &[],
                    },
                );
                if parsed.has("r", &[]) {
                    self.findings.confirm(format!(
                        "crontab -r deletes the crontab: {}",
                        command.joined()
                    ));
                }
                // With `-` or nothing, crontab installs what it reads.
                let installs_input = match parsed.operands.as_slice() {
                    [] => !parsed.has("ler", &[]),
                    files => files.iter().any(|file| file.is("-")),
                };
                if let (true, Feed::Fetched(fetcher)) = (installs_input, context.stdin) {
                    self.findings.confirm(format!(
                        "crontab installs jobs fetched by {fetcher}: {}",
                        command.joined()
                    ));
                }
                Outcome::opaque()
            }
            "truncate" => {
                let parsed = options::parse(
                    command.rest,
                    Spec {
                        short: "sr",
                        long: &["size", "reference"],
                    },
                );
                self.findings.confirm(format!(
                    "truncate discards file contents: {}",
                    command.joined()
                ));
                for file in &parsed.operands {
                    self.write_to(file, name);
                }
                Outcome::opaque()
            }
            "docker" | "podman" => {
                if command.rest.iter().any(|arg| arg.is("prune")) {
                    self.findings.confirm(format!(
                        "{name} prune removes containers, images or volumes: {}",
                        command.joined()
                    ));
                }
                Outcome::opaque()
            }
            "rsync" => {
                let parsed = options::parse(
                    command.rest,
                    Spec {
                        short: "e",
                        long: &["rsh", "exclude", "include", "files-from"],
                    },
                );
                let deletes = parsed.has(
                    "",
                    &[
                        "del",
                        "delete",
                        "delete-before",
                        "delete-during",
                        "delete-delay",
                        "delete-after",
                        "delete-excluded",
                        "remove-source-files",
                    ],
                );
                if deletes {
                    if let Some(target) = parsed.operands.last()
                        && let (path, shown) = self.place(&target.shown)
                        && path.is_critical()
                    {
                        self.findings
                            .deny(format!("rsync --delete targeting critical path: {shown}"));
                    }
                    self.findings.confirm(format!(
                        "rsync --delete removes files at the destination: {}",
                        command.joined()
                    ));
                }
                if let [_, .., destination] = parsed.operands.as_slice() {
                    self.write_to(destination, name);
                }
                Outcome::opaque()
            }
            "mv" | "cp" | "install" | "ln" => {
                self.copies(command);
                Outcome::opaque()
            }
            "tee" => {
                let parsed = options::parse(command.rest, Spec::default());
                for file in &parsed.operands {
                    self.write_to(file, name);
                    self.created.extend(file.literal().map(str::to_owned));
                }
                Outcome::opaque()
            }
            "printenv" | "set" | "export" | "declare" | "typeset" => self.environment(command),
            _ => return None,
        })
    }

    fn rm(&mut self, command: &Command<'_>) -> Outcome {
        let parsed = options::parse(command.rest, Spec::default());
        let recursive = parsed.has("rR", &["recursive"]);
        let force = parsed.has("f", &["force"]);
        let targets: Vec<(Lexical, String)> = parsed
            .operands
            .iter()
            .map(|target| self.place(&target.shown))
            .collect();
        for (path, shown) in &targets {
            if path.is_critical() {
                self.findings
                    .deny(format!("rm targeting critical path: {shown}"));
            }
        }
        let by_wildcard = parsed
            .operands
            .iter()
            .any(|target| Lexical::of(&target.shown).is_bare_wildcard());
        if recursive {
            let what = if force {
                "recursive force delete"
            } else {
                "recursive delete"
            };
            self.findings
                .confirm(format!("{what}: {}", command.joined()));
        } else if by_wildcard {
            self.findings
                .confirm(format!("delete by wildcard: {}", command.joined()));
        }
        for (path, shown) in &targets {
            if path.is_system() && !path.is_critical() {
                self.findings
                    .confirm(format!("rm deletes system file: {shown}"));
            }
        }
        Outcome::opaque()
    }

    fn git(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let Some((subcommand, args)) = git_subcommand(command.rest) else {
            if command.rest.iter().any(|arg| !arg.fixed) {
                self.findings.confirm(format!(
                    "cannot tell which git command runs: {}",
                    command.joined()
                ));
            }
            return Outcome {
                inspects: command.trusted == Some("git") && inspect::git_inspects(command.rest),
                ..Outcome::default()
            };
        };
        let parsed = options::parse(
            args,
            Spec {
                short: "e",
                long: &["exclude"],
            },
        );
        let first = parsed.operands.first().and_then(|arg| arg.literal());
        // The subcommands that run a command of the caller's choosing.
        let verb = |verb: &str| args.iter().position(|arg| arg.is(verb));
        match subcommand {
            "bisect" => {
                if let Some(at) = verb("run") {
                    self.argv(&args[at + 1..], context);
                }
            }
            "rebase" => {
                let exec = Spec {
                    short: "x",
                    long: &["exec"],
                };
                for code in options::parse(args, exec).values('x', "exec") {
                    self.code_string(code, context, "git rebase --exec");
                }
            }
            "submodule" => {
                if let Some(at) = verb("foreach") {
                    let code: Vec<Arg> = args[at + 1..]
                        .iter()
                        .skip_while(|arg| arg.shown.starts_with('-'))
                        .cloned()
                        .collect();
                    if !code.is_empty() {
                        self.code_string(&joined_code(&code), context, "git submodule foreach");
                    }
                }
            }
            _ => {}
        }
        let finding = match subcommand {
            "clean" if parsed.has("f", &["force"]) && !parsed.has("n", &["dry-run"]) => {
                Some("git clean removes untracked files")
            }
            "reset" if parsed.has("", &["hard"]) => {
                Some("git reset --hard discards uncommitted changes")
            }
            "push"
                if parsed.has(
                    "fd",
                    &[
                        "force",
                        "force-with-lease",
                        "force-if-includes",
                        "mirror",
                        "delete",
                        "prune",
                    ],
                ) || parsed.operands.iter().any(|refspec| {
                    refspec
                        .literal()
                        .is_some_and(|text| text.starts_with(['+', ':']))
                }) =>
            {
                Some("git push rewrites or deletes remote history")
            }
            "checkout"
                if parsed.has("f", &["force"])
                    || args.iter().any(|arg| arg.is("--"))
                    || parsed.operands.iter().any(|arg| arg.is(".")) =>
            {
                Some("git checkout discards uncommitted changes")
            }
            "restore" if !parsed.has("S", &["staged"]) || parsed.has("W", &["worktree"]) => {
                Some("git restore discards uncommitted changes")
            }
            "switch" if parsed.has("fC", &["force", "discard-changes", "force-create"]) => {
                Some("git switch discards uncommitted changes")
            }
            "branch"
                if parsed.has("D", &[])
                    || parsed.has("d", &["delete"]) && parsed.has("f", &["force"]) =>
            {
                Some("git branch -D deletes a branch that may hold unmerged work")
            }
            "stash" if matches!(first, Some("drop" | "clear")) => {
                Some("git stash drop discards stashed changes")
            }
            "reflog" if matches!(first, Some("expire" | "delete")) => {
                Some("git reflog expire makes lost commits unrecoverable")
            }
            "gc" if parsed.has("", &["prune"]) => {
                Some("git gc --prune makes lost commits unrecoverable")
            }
            "filter-branch" | "filter-repo" => Some("git rewrites the history of the repository"),
            _ => None,
        };
        match finding {
            Some(what) => {
                self.findings
                    .confirm(format!("{what}: {}", command.joined()));
                Outcome::opaque()
            }
            None => Outcome {
                inspects: command.trusted == Some("git") && inspect::git_inspects(command.rest),
                ..Outcome::default()
            },
        }
    }

    fn find(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let rest = command.rest;
        let deletes = rest.iter().any(|arg| arg.is("-delete"));
        let mut runs_rm = false;
        let mut runs = false;
        let mut index = 0;
        while index < rest.len() {
            if !is(&rest[index], &["-exec", "-execdir", "-ok", "-okdir"]) {
                index += 1;
                continue;
            }
            runs = true;
            let start = index + 1;
            let end = rest[start..]
                .iter()
                .position(|arg| is(arg, &[";", "+"]))
                .map_or(rest.len(), |offset| start + offset);
            let inner = &rest[start..end];
            runs_rm |= inner
                .iter()
                .filter_map(Arg::literal)
                .any(|word| matches!(program_name(word).as_str(), "rm" | "shred" | "unlink"));
            self.argv(
                inner,
                &Context {
                    stdin: context.stdin,
                    appended: true,
                    placeholder: Some("{}"),
                },
            );
            index = end + 1;
        }
        if deletes || runs_rm {
            // Everything before the first test or action is a start path.
            let critical = rest
                .iter()
                .take_while(|arg| {
                    !arg.literal()
                        .is_some_and(|text| text.starts_with(['-', '(', '!']))
                })
                .map(|start| self.place(&start.shown))
                .find(|(path, _)| path.is_critical());
            if let Some((_, shown)) = critical {
                self.findings
                    .deny(format!("find deletes under critical path: {shown}"));
            }
            self.findings
                .confirm(format!("find deletes matched files: {}", command.joined()));
        }
        for (flag, file) in rest.iter().zip(rest.iter().skip(1)) {
            if flag
                .literal()
                .is_some_and(|text| text.starts_with("-fprint") || text == "-fls")
            {
                self.write_to(file, "find");
            }
        }
        Outcome {
            inspects: command.trusted == Some("find") && inspect::inspects("find", rest, false),
            // The names find is given are searched for, not read, unless a
            // command is run on what it finds.
            judged_arguments: !runs,
            ..Outcome::default()
        }
    }

    fn permissions(&mut self, command: &Command<'_>) -> Outcome {
        let name = command.name;
        let mut options_ended = false;
        let mut recursive = false;
        let mut reference = false;
        let mut operands: Vec<&Arg> = Vec::new();
        for arg in command.rest {
            match arg.literal() {
                Some("--") if !options_ended => options_ended = true,
                Some(text) if !options_ended && text.starts_with("--") => {
                    let given = text[2..].split('=').next().unwrap_or_default();
                    recursive |= abbreviates(given, "recursive");
                    reference |= abbreviates(given, "reference");
                }
                // `-R`, `-Rv`; a mode such as `-x` or `-rw` holds no `R`.
                Some(text) if !options_ended && text.len() > 1 && text.starts_with('-') => {
                    recursive |= text.contains('R');
                }
                _ => operands.push(arg),
            }
        }
        // The first operand is the mode or the owner, unless a reference
        // file stands in for it.
        let paths = if reference {
            &operands[..]
        } else {
            operands.get(1..).unwrap_or_default()
        };
        let paths: Vec<(Lexical, String)> =
            paths.iter().map(|path| self.place(&path.shown)).collect();
        for (path, shown) in &paths {
            if !path.is_critical() {
                continue;
            }
            if recursive {
                self.findings
                    .deny(format!("recursive {name} on critical path: {shown}"));
            } else {
                self.findings
                    .confirm(format!("{name} on critical path: {shown}"));
            }
        }
        if recursive {
            self.findings
                .confirm(format!("recursive {name}: {}", command.joined()));
        }
        for (path, shown) in &paths {
            if path.is_system() {
                self.findings
                    .confirm(format!("{name} changes system file: {shown}"));
            }
        }
        Outcome::opaque()
    }

    fn dd(&mut self, command: &Command<'_>) -> Outcome {
        for operand in command.rest {
            let Some(target) = operand.shown.strip_prefix("of=") else {
                continue;
            };
            let shown = &operand.shown;
            if !operand.fixed && (target.starts_with('$') || target.starts_with("/dev/")) {
                self.findings.confirm(format!(
                    "dd writing to a target computed at run time: {shown}"
                ));
                continue;
            }
            let path = Lexical::of(target);
            match path.device() {
                Some(Device::Storage) => {
                    self.findings.deny(format!("dd writing to device: {shown}"))
                }
                Some(Device::Other) => self
                    .findings
                    .confirm(format!("dd writing to device: {shown}")),
                Some(Device::Harmless) => {}
                None if path.is_system() => self
                    .findings
                    .confirm(format!("dd writes to system file: {shown}")),
                None => {}
            }
        }
        Outcome::opaque()
    }

    /// The files written by commands that are otherwise judged elsewhere:
    /// an edit in place, a file touched, the directory an archive is
    /// unpacked into.
    fn written_operands(&mut self, command: &Command<'_>) {
        let name = command.name;
        let rest = command.rest;
        match name {
            "sed" => {
                let parsed = options::parse(
                    rest,
                    Spec {
                        short: "efl",
                        long: &["expression", "file", "line-length"],
                    },
                );
                if !parsed.has("i", &["in-place"]) {
                    return;
                }
                // Without `-e` or `-f` the first operand is the script.
                let script_given = parsed
                    .values('e', "expression")
                    .chain(parsed.values('f', "file"))
                    .next()
                    .is_some();
                for file in parsed.operands.iter().skip(usize::from(!script_given)) {
                    self.write_to(file, name);
                }
            }
            name if name.starts_with("perl") => {
                // `-i` among perl's own options, which end at the program
                // file, and in a word before any flag that takes the rest
                // of it: `-pi`, `-i.bak`, but not `-Mstrict`.
                let mut in_place = false;
                let mut is_value = false;
                for word in rest.iter().map_while(Arg::literal) {
                    if std::mem::take(&mut is_value) {
                        continue;
                    }
                    let Some(flags) = word
                        .strip_prefix('-')
                        .filter(|flags| !flags.starts_with('-'))
                    else {
                        break;
                    };
                    let plain = flags
                        .find(|flag| "MmIxFeEC".contains(flag))
                        .unwrap_or(flags.len());
                    in_place |= flags[..plain].contains('i');
                    // `-e code`: the code is the next word.
                    is_value = flags[plain..].len() == 1 && flags.ends_with(['e', 'E', 'I']);
                }
                if !in_place {
                    return;
                }
                let parsed = options::parse(
                    rest,
                    Spec {
                        short: "eE",
                        long: &[],
                    },
                );
                // Without `-e` the first operand is the program.
                let code_given = parsed
                    .values('e', "")
                    .chain(parsed.values('E', ""))
                    .next()
                    .is_some();
                for file in parsed.operands.iter().skip(usize::from(!code_given)) {
                    self.write_to(file, "perl");
                }
            }
            "touch" => {
                let parsed = options::parse(
                    rest,
                    Spec {
                        short: "dtr",
                        long: &["date", "reference", "time"],
                    },
                );
                // An empty file or a new time stamp matters where the
                // system reads it; in a project it does not.
                for file in &parsed.operands {
                    let (path, shown) = self.place(&file.shown);
                    if path.is_system() {
                        self.findings
                            .confirm(format!("touch writes to system file: {shown}"));
                    }
                }
            }
            "tar" | "bsdtar" | "gtar" => {
                let parsed = options::parse(
                    rest,
                    Spec {
                        short: "fCbTXIgK",
                        long: &["file", "directory", "files-from", "exclude-from"],
                    },
                );
                // The first word may be the options without a dash:
                // `tar xzf a.tar`.
                let bundled = rest
                    .first()
                    .and_then(Arg::literal)
                    .filter(|word| !word.starts_with('-'));
                let extracts = parsed.has("x", &["extract", "get"])
                    || bundled.is_some_and(|word| word.contains('x'));
                if extracts {
                    for directory in parsed.values('C', "directory") {
                        self.write_to(directory, "tar");
                    }
                }
            }
            _ => {}
        }
    }

    /// `mv`, `cp`, `install` and `ln`: what is moved away, and what is
    /// written over.
    fn copies(&mut self, command: &Command<'_>) {
        let name = command.name;
        let parsed = options::parse(
            command.rest,
            Spec {
                short: "tSgom",
                long: &["target-directory", "suffix", "group", "owner", "mode"],
            },
        );
        let into: Vec<&Arg> = parsed.values('t', "target-directory").collect();
        let (sources, destination) = match (into.first(), parsed.operands.split_last()) {
            (Some(directory), _) => (&parsed.operands[..], Some(*directory)),
            (None, Some((last, sources))) if !sources.is_empty() => (sources, Some(*last)),
            _ => (&parsed.operands[..], None),
        };
        if name == "mv" {
            for source in sources {
                let (path, shown) = self.place(&source.shown);
                if path.is_critical() {
                    self.findings
                        .deny(format!("mv moving critical path: {shown}"));
                }
            }
        }
        if let Some(destination) = destination {
            self.write_to(destination, name);
        }
    }

    /// Commands that print the environment, where credentials live.
    fn environment(&mut self, command: &Command<'_>) -> Outcome {
        let name = command.name;
        let parsed = options::parse(command.rest, Spec::default());
        if name == "printenv" {
            let mut inspects = true;
            for variable in &parsed.operands {
                if secret_variable(&variable.shown) {
                    inspects = false;
                    self.findings.confirm(format!(
                        "prints secret environment variable {}",
                        variable.shown
                    ));
                }
            }
            if parsed.operands.is_empty() {
                self.dumps_environment(command);
            }
            return Outcome::delegated(inspects && command.trusted.is_some());
        }
        // With no names, `set`, `export`, `declare` and `typeset` list
        // every variable; with `-p` they print the ones named.
        let prints = name != "set" && parsed.has("p", &[]);
        if command.rest.is_empty() || (name != "set" && parsed.operands.is_empty()) {
            self.dumps_environment(command);
        } else if prints {
            for variable in &parsed.operands {
                if secret_variable(&variable.shown) {
                    self.findings.confirm(format!(
                        "prints secret environment variable {}",
                        variable.shown
                    ));
                }
            }
        }
        Outcome::opaque()
    }

    fn dumps_environment(&mut self, command: &Command<'_>) {
        self.findings.confirm(format!(
            "prints environment variables, which may hold secrets: {}",
            command.joined()
        ));
    }
}
