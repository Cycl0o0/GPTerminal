//! The walk over a parsed POSIX command line.
//!
//! Three levels are walked: the syntax tree; every word in it, which the
//! tree holds as raw text; and every piece of shell source inside a word
//! (a command substitution) or handed to a command as an argument, which is
//! parsed and walked in turn.

use brush_parser::ParserOptions;
use brush_parser::ast;

use super::command::{Context, program_name};
use super::paths::{Anchor, Device, Lexical, secret_file, secret_variable};
use super::word::{self, Arg, Scan};
use super::{Findings, TOO_DEEP, Unread, WORD_TOO_DEEP, parse, unparseable};

/// How deep the walk follows a line, counting together shell source inside
/// shell source, compound commands inside compound commands and wrappers
/// around wrappers. Each level is a few frames of recursion; past this
/// many the rest is not read and the line needs confirmation.
pub(super) const MAX_DEPTH: usize = 32;

/// Variables that only change how output looks. A command prefixed with one
/// of these can still be proved to inspect state; any other assignment
/// could change which program a name resolves to or what it loads.
const PRESENTATION_VARIABLES: &[&str] = &[
    "LANG",
    "LANGUAGE",
    "TZ",
    "NO_COLOR",
    "FORCE_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "TERM",
    "COLUMNS",
    "LINES",
];

/// zsh ties these lower-case names to `PATH` and its relatives, so a loop
/// over one of them changes which programs later commands find.
const ZSH_TIED_PARAMETERS: &[&str] = &[
    "path",
    "fpath",
    "cdpath",
    "manpath",
    "mailpath",
    "module_path",
    "psvar",
    "prompt",
    "watch",
    "histchars",
    "argv",
];

/// What a command's standard input carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Feed {
    /// A terminal, a file, or the output of something that is not a fetch.
    Unknown,
    /// What this network fetcher downloaded (its name as written).
    Fetched(String),
    /// This text: a here-document, a here-string, or `echo` upstream.
    Text(String),
    /// Whatever this command wrote into the pipe: text the policy cannot
    /// read.
    Piped(String),
}

/// What judging one command established, beyond the findings.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    /// Proved to only inspect state.
    pub inspects: bool,
    /// Its output is, or carries, what this fetcher downloaded.
    pub fetch: Option<String>,
    /// Its output is this text.
    pub text: Option<String>,
    /// Its arguments were judged as a command of their own, so they are not
    /// file names to check.
    pub judged_arguments: bool,
}

impl Outcome {
    /// A command proved to only inspect state.
    pub fn inspecting() -> Self {
        Outcome {
            inspects: true,
            ..Outcome::default()
        }
    }

    /// A command the policy allows without knowing what it changes.
    pub fn opaque() -> Self {
        Outcome::default()
    }

    /// A command that ran other commands the policy has judged.
    pub fn delegated(inspects: bool) -> Self {
        Outcome {
            inspects,
            judged_arguments: true,
            ..Outcome::default()
        }
    }
}

pub(super) struct Walker<'a> {
    pub options: &'a ParserOptions,
    pub findings: Findings,
    /// Findings about what a command's words and redirections contain, held
    /// back until the command itself has been judged: 3.3 gave its reasons
    /// in that order.
    pub deferred: Findings,
    /// Every stage that put fetched data on its output, in order.
    pub fetchers: Vec<String>,
    /// Files the line has written or downloaded so far.
    pub created: Vec<String>,
    /// Where an earlier `cd` on the line went, when that is known: relative
    /// paths that follow are judged from there, so that `cd / && rm -rf *`
    /// is read as what it is.
    pub cwd: Option<String>,
    /// Set while a tail of words is tried as a command to see whether an
    /// unknown program might be a wrapper; such a trial does not start
    /// trials of its own.
    pub probing: bool,
    /// How many levels of [`MAX_DEPTH`] are in use.
    pub depth: usize,
    /// Functions whose bodies are being walked.
    defining: Vec<String>,
    /// What the command being read has on standard input. The
    /// substitutions in its words run with the same input.
    inherited: Feed,
    /// A `/dev/tcp` or `/dev/udp` name the line opened on a descriptor of
    /// its own, which a later `<&3` may read from.
    connection: Option<String>,
    /// An earlier command changed how zsh expands words (`setopt
    /// promptsubst`, `emulate`): text the line quotes may be expanded after
    /// all, so every word is also read for the code its text would run.
    pub rereads: bool,
}

impl<'a> Walker<'a> {
    /// A walker for source that is already `depth` levels inside a line.
    pub fn at_depth(options: &'a ParserOptions, depth: usize) -> Self {
        Walker {
            options,
            findings: Findings::default(),
            deferred: Findings::default(),
            fetchers: Vec::new(),
            created: Vec::new(),
            cwd: None,
            probing: false,
            depth,
            defining: Vec::new(),
            inherited: Feed::Unknown,
            connection: None,
            rereads: false,
        }
    }

    /// A walker for source found inside this one's line.
    pub fn nested(&self) -> Walker<'a> {
        Walker {
            created: self.created.clone(),
            cwd: self.cwd.clone(),
            probing: self.probing,
            defining: self.defining.clone(),
            connection: self.connection.clone(),
            rereads: self.rereads,
            ..Walker::at_depth(self.options, self.depth + 1)
        }
    }

    /// Parses and judges a piece of shell source.
    pub fn read(&mut self, code: &str, stdin: &Feed) {
        if self.depth > MAX_DEPTH {
            self.findings.too_deep(TOO_DEEP);
            return;
        }
        match parse(code, self.options) {
            Ok(program) => self.program(&program, stdin),
            Err(Unread::TooDeep(what)) => self.findings.too_deep(what),
            Err(Unread::Unparseable(error)) => self.findings.confirm(unparseable(&error)),
        }
    }

    /// Does `walk` one level further down, unless that is further than
    /// the walk goes; then the line is denied instead.
    pub fn deeper<T>(&mut self, walk: impl FnOnce(&mut Self) -> T) -> Option<T> {
        if self.depth >= MAX_DEPTH {
            self.findings.too_deep(TOO_DEEP);
            return None;
        }
        self.depth += 1;
        let result = walk(self);
        self.depth -= 1;
        Some(result)
    }

    /// Parses and judges shell source found inside the line. Returns what
    /// was found and the fetcher it runs, if any.
    pub fn nested_code(&mut self, code: &str, stdin: &Feed) -> (Findings, Option<String>) {
        let mut inner = self.nested();
        inner.read(code, stdin);
        self.created = inner.created;
        (inner.findings, inner.fetchers.into_iter().next())
    }

    pub fn program(&mut self, program: &ast::Program, stdin: &Feed) {
        for list in &program.complete_commands {
            self.list(list, stdin);
        }
    }

    fn list(&mut self, list: &ast::CompoundList, stdin: &Feed) {
        for ast::CompoundListItem(and_or, separator) in &list.0 {
            let background = matches!(separator, ast::SeparatorOperator::Async);
            self.pipeline(&and_or.first, stdin, background);
            for next in &and_or.additional {
                let (ast::AndOr::And(pipeline) | ast::AndOr::Or(pipeline)) = next;
                self.pipeline(pipeline, stdin, background);
            }
        }
    }

    fn pipeline(&mut self, pipeline: &ast::Pipeline, stdin: &Feed, background: bool) {
        // A function that pipes itself into itself, or calls itself in the
        // background, multiplies without bound.
        for name in &self.defining {
            let calls = pipeline
                .seq
                .iter()
                .filter(|command| {
                    matches!(command, ast::Command::Simple(simple)
                        if simple.word_or_name.as_ref().is_some_and(|word| word.value == *name))
                })
                .count();
            if calls >= 2 || (calls == 1 && background) {
                self.findings.deny("fork bomb");
            }
        }

        let mut feed = stdin.clone();
        for command in &pipeline.seq {
            feed = match (self.command(command, &feed), feed) {
                (Feed::Fetched(fetcher), _) => Feed::Fetched(fetcher),
                // Fetched data stays fetched data through `tee`, `cat` and
                // whatever else stands between the fetch and its reader.
                (_, Feed::Fetched(fetcher)) => Feed::Fetched(fetcher),
                (produced, _) => produced,
            };
        }
    }

    fn command(&mut self, command: &ast::Command, stdin: &Feed) -> Feed {
        match command {
            ast::Command::Simple(simple) => self.simple(simple, stdin),
            ast::Command::Compound(compound, redirects) => {
                let seen = self.fetchers.len();
                self.inherited = stdin.clone();
                let plumbing = self.redirects(redirects.iter().flat_map(|list| &list.0), stdin);
                self.flush();
                self.compound(compound, &plumbing.stdin);
                let produced = match self.fetchers.get(seen) {
                    Some(fetcher) => Feed::Fetched(fetcher.clone()),
                    None => Feed::Piped("a compound command".to_owned()),
                };
                self.feed(&plumbing.fed, &produced);
                produced
            }
            ast::Command::Function(definition) => {
                // A function can stand in for any command that follows.
                self.findings.mutates();
                let ast::FunctionBody(body, redirects) = &definition.body;
                self.inherited = Feed::Unknown;
                let plumbing =
                    self.redirects(redirects.iter().flat_map(|list| &list.0), &Feed::Unknown);
                self.flush();
                self.defining.push(definition.fname.value.clone());
                self.compound(body, &plumbing.stdin);
                self.defining.pop();
                self.feed(&plumbing.fed, &Feed::Piped("a function".to_owned()));
                Feed::Unknown
            }
        }
    }

    fn compound(&mut self, compound: &ast::CompoundCommand, stdin: &Feed) {
        self.deeper(|walker| walker.compound_body(compound, stdin));
    }

    fn compound_body(&mut self, compound: &ast::CompoundCommand, stdin: &Feed) {
        use ast::CompoundCommand as C;
        // The words of the command itself (a loop's list, the word of a
        // `case`) are expanded with the command's input.
        self.inherited = stdin.clone();
        match compound {
            C::BraceGroup(group) => self.list(&group.list, stdin),
            C::Subshell(subshell) => {
                // A `cd` inside the parentheses ends with them.
                let outside = self.cwd.clone();
                self.list(&subshell.list, stdin);
                self.cwd = outside;
            }
            C::ForClause(clause) => {
                let name = clause.variable_name.as_str();
                if name.chars().any(|c| c.is_ascii_uppercase())
                    || ZSH_TIED_PARAMETERS.contains(&name)
                {
                    self.findings.mutates();
                }
                for value in clause.values.iter().flatten() {
                    self.words(&value.value);
                }
                self.flush();
                self.list(&clause.body.list, stdin);
            }
            C::ArithmeticForClause(clause) => {
                for expression in [&clause.initializer, &clause.condition, &clause.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&expression.value);
                }
                self.flush();
                self.list(&clause.body.list, stdin);
            }
            C::CaseClause(clause) => {
                self.word(&clause.value.value);
                for case in &clause.cases {
                    for pattern in &case.patterns {
                        self.word(&pattern.value);
                    }
                }
                self.flush();
                for body in clause.cases.iter().filter_map(|case| case.cmd.as_ref()) {
                    self.list(body, stdin);
                }
            }
            C::IfClause(clause) => {
                self.list(&clause.condition, stdin);
                self.list(&clause.then, stdin);
                for branch in clause.elses.iter().flatten() {
                    if let Some(condition) = &branch.condition {
                        self.list(condition, stdin);
                    }
                    self.list(&branch.body, stdin);
                }
            }
            C::WhileClause(clause) | C::UntilClause(clause) => {
                self.list(&clause.0, stdin);
                self.list(&clause.1.list, stdin);
            }
            C::Arithmetic(command) => {
                self.arithmetic(&command.expr.value);
                self.flush();
            }
            C::Coprocess(coprocess) => {
                self.findings.mutates();
                self.command(&coprocess.body, &Feed::Unknown);
            }
            C::ExtendedTest(test) => {
                self.test(&test.expr);
                self.flush();
            }
        }
    }

    fn test(&mut self, expression: &ast::ExtendedTestExpr) {
        use ast::ExtendedTestExpr as T;
        match expression {
            T::And(left, right) | T::Or(left, right) => {
                self.test(left);
                self.test(right);
            }
            T::Not(inner) | T::Parenthesized(inner) => self.test(inner),
            T::UnaryTest(predicate, operand) => {
                use ast::UnaryPredicate as U;
                let operand = self.word(&operand.value);
                // `-v` and `-R` take a variable name and evaluate the
                // subscript in it: `[[ -v 'a[$(cmd)]' ]]` runs `cmd`.
                let names_variable = matches!(
                    predicate,
                    U::ShellVariableIsSetAndAssigned | U::ShellVariableIsSetAndNameRef
                );
                let plain_name = operand.literal().is_some_and(|name| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                });
                if names_variable && !plain_name {
                    self.deferred.mutates();
                }
            }
            T::BinaryTest(predicate, left, right) => {
                use ast::BinaryPredicate as B;
                let left = self.word(&left.value);
                let right = self.word(&right.value);
                // Both sides of a numeric comparison are evaluated as
                // arithmetic, and so is whatever a variable in them holds.
                let numeric = matches!(
                    predicate,
                    B::ArithmeticEqualTo
                        | B::ArithmeticNotEqualTo
                        | B::ArithmeticLessThan
                        | B::ArithmeticLessThanOrEqualTo
                        | B::ArithmeticGreaterThan
                        | B::ArithmeticGreaterThanOrEqualTo
                );
                if numeric && !(is_integer(&left) && is_integer(&right)) {
                    self.deferred.mutates();
                }
            }
        }
    }

    fn simple(&mut self, simple: &ast::SimpleCommand, stdin: &Feed) -> Feed {
        let mut args: Vec<Arg> = Vec::new();
        let mut redirects: Vec<&ast::IoRedirect> = Vec::new();
        let mut assigned: Vec<Arg> = Vec::new();
        let mut assigns = false;
        let mut presentation_only = true;
        // The `>(list)` among the words: each list reads what the command
        // writes, which is known once the command has been judged.
        let mut fed: Vec<&ast::SubshellCommand> = Vec::new();
        // Words are expanded before the command's own redirections apply.
        self.inherited = stdin.clone();

        let prefix = simple.prefix.iter().flat_map(|prefix| &prefix.0);
        let suffix = simple.suffix.iter().flat_map(|suffix| &suffix.0);
        for item in prefix {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => redirects.push(redirect),
                ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) => {
                    assigns = true;
                    let name = match &assignment.name {
                        ast::AssignmentName::VariableName(name) => name,
                        ast::AssignmentName::ArrayElementName(name, index) => {
                            // A subscript is evaluated: `a[$(cmd)]=1` runs `cmd`.
                            self.arithmetic(index);
                            name
                        }
                    };
                    presentation_only &=
                        name.starts_with("LC_") || PRESENTATION_VARIABLES.contains(&name.as_str());
                    match &assignment.value {
                        ast::AssignmentValue::Scalar(value) => {
                            assigned.push(self.word(&value.value));
                        }
                        ast::AssignmentValue::Array(elements) => {
                            for (key, value) in elements {
                                if let Some(key) = key {
                                    assigned.push(self.word(&key.value));
                                }
                                assigned.push(self.word(&value.value));
                            }
                        }
                    }
                }
                ast::CommandPrefixOrSuffixItem::Word(word) => args.extend(self.words(&word.value)),
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(kind, subshell) => {
                    args.push(self.process_substitution(kind, subshell, stdin, &mut fed));
                }
            }
        }
        if let Some(name) = &simple.word_or_name {
            args.extend(self.words(&name.value));
        }
        for item in suffix {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) => redirects.push(redirect),
                // After the command word an assignment is an argument that
                // looks like one: `env A=1 cmd`, `dd if=/dev/zero`.
                ast::CommandPrefixOrSuffixItem::Word(word)
                | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                    args.extend(self.words(&word.value));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(kind, subshell) => {
                    args.push(self.process_substitution(kind, subshell, stdin, &mut fed));
                }
            }
        }

        let plumbing = self.redirects(redirects.into_iter(), stdin);
        fed.extend(&plumbing.fed);
        let context = Context {
            stdin: &plumbing.stdin,
            appended: false,
            placeholder: None,
        };
        let outcome = self.argv(&args, &context);
        if changes_expansion(&args) {
            self.rereads = true;
            self.findings.mutates();
            self.findings.confirm(format!(
                "changes how zsh expands what follows: {}",
                args.iter()
                    .map(|arg| arg.shown.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
        // An assignment with no command changes the shell that runs the
        // rest of the line; one in front of a command changes that command.
        let harmless_assignments = if args.is_empty() {
            !assigns
        } else {
            presentation_only
        };
        if !outcome.inspects || !harmless_assignments {
            self.findings.mutates();
        }
        self.flush();

        let fetched = outcome.fetch.or_else(|| {
            args.iter()
                .chain(&assigned)
                .find_map(|arg| arg.fetched_by.clone())
        });
        // A file the line writes may be run further along the line.
        self.created.extend(plumbing.outputs);
        let produced = if let Some(fetcher) = fetched {
            self.fetchers.push(fetcher.clone());
            Feed::Fetched(fetcher)
        } else if let Some(text) = outcome.text {
            Feed::Text(text)
        } else {
            match args
                .first()
                .map(|first| program_name(&first.shown))
                .as_deref()
            {
                None => Feed::Unknown,
                // `cat` writes the files it is given, which may be run as
                // they are (`cat script | sh`); without any, like `tee`,
                // it hands on what it reads.
                Some("cat") if args[1..].iter().any(|arg| !arg.shown.starts_with('-')) => {
                    Feed::Unknown
                }
                Some("cat" | "tee") => plumbing.stdin,
                // Whatever read fetched data may be writing it out again.
                Some(_) if matches!(plumbing.stdin, Feed::Fetched(_)) => plumbing.stdin,
                Some(_) => Feed::Piped(args[0].shown.clone()),
            }
        };
        self.feed(&fed, &produced);
        produced
    }

    /// Judges the lists of `>(list)` substitutions, which read `written`.
    fn feed(&mut self, lists: &[&ast::SubshellCommand], written: &Feed) {
        for list in lists {
            let (findings, _) = self.substituted(list, written);
            self.findings.absorb(findings);
        }
    }

    /// Moves what was held back about a command's words behind what was
    /// found about the command.
    fn flush(&mut self) {
        let deferred = std::mem::take(&mut self.deferred);
        self.findings.absorb(deferred);
    }

    /// The words one source word stands for once braces are expanded.
    fn words(&mut self, raw: &str) -> Vec<Arg> {
        match word::brace_expand(raw, self.options) {
            Some(expanded) => expanded.iter().map(|raw| self.word(raw)).collect(),
            None => {
                let mut arg = self.word(raw);
                arg.fixed = false;
                vec![arg]
            }
        }
    }

    /// Reads one word and records, for later, what was found inside it.
    fn word(&mut self, raw: &str) -> Arg {
        let scan = word::scan(raw, self.options);
        self.contents(scan)
    }

    fn arithmetic(&mut self, expression: &str) {
        self.word(&format!("$(({expression}))"));
    }

    fn contents(&mut self, scan: Scan) -> Arg {
        let mut arg = scan.arg;
        if scan.too_deep {
            self.deferred.too_deep(WORD_TOO_DEEP);
        } else if let Some(error) = &scan.error {
            self.deferred.confirm(unparseable(error));
        }
        for name in &scan.parameters {
            if secret_variable(name) {
                self.deferred
                    .confirm(format!("references secret environment variable ${name}"));
            }
        }
        if scan.assigns || scan.evaluates || arg.substitution || arg.group {
            self.deferred.mutates();
        }
        let mut code = scan.code;
        if scan.foreign {
            self.deferred.mutates();
            self.deferred.confirm(format!(
                "expansion that zsh or ksh may turn into code: {}",
                arg.shown
            ));
        }
        if scan.foreign || self.rereads {
            // zsh's `(e)` and `promptsubst` read the text once more as a
            // word, so doing the same finds the substitutions the line hid
            // in quotes.
            for reading in arg.readings() {
                code.extend(word::scan(reading, self.options).code);
                code.extend(ksh_substitutions(reading));
            }
        }
        if arg.group || scan.foreign || self.rereads {
            let qualified: Vec<String> = arg.readings().flat_map(glob_qualifier_code).collect();
            if !qualified.is_empty() {
                self.deferred.confirm(format!(
                    "glob qualifier may run code under zsh: {}",
                    arg.shown
                ));
            }
            code.extend(qualified);
        }
        for source in &code {
            let stdin = self.inherited.clone();
            let (findings, fetcher) = self.nested_code(source, &stdin);
            self.deferred.absorb(findings);
            if arg.fetched_by.is_none() {
                arg.fetched_by = fetcher;
            }
        }
        arg
    }

    /// `<(list)` and `>(list)`: the list runs with one end of a pipe.
    /// `<(list)` is judged here, with the input of the command it stands
    /// in; `>(list)` is put on `fed`, to be judged when it is known what
    /// the command writes into it.
    fn process_substitution<'s>(
        &mut self,
        kind: &ast::ProcessSubstitutionKind,
        subshell: &'s ast::SubshellCommand,
        stdin: &Feed,
        fed: &mut Vec<&'s ast::SubshellCommand>,
    ) -> Arg {
        self.deferred.mutates();
        match kind {
            ast::ProcessSubstitutionKind::Read => {
                let (findings, fetcher) = self.substituted(subshell, stdin);
                self.deferred.absorb(findings);
                Arg {
                    shown: "<(...)".to_owned(),
                    substitution: true,
                    fetched_by: fetcher,
                    ..Arg::default()
                }
            }
            ast::ProcessSubstitutionKind::Write => {
                fed.push(subshell);
                Arg {
                    shown: ">(...)".to_owned(),
                    substitution: true,
                    ..Arg::default()
                }
            }
        }
    }

    /// Judges the list of a process substitution whose standard input is
    /// `stdin`. Returns what was found and the fetcher the list runs.
    fn substituted(
        &mut self,
        subshell: &ast::SubshellCommand,
        stdin: &Feed,
    ) -> (Findings, Option<String>) {
        let mut inner = self.nested();
        if inner.depth > MAX_DEPTH {
            inner.findings.too_deep(TOO_DEEP);
        } else {
            inner.list(&subshell.list, stdin);
        }
        self.created = inner.created;
        (inner.findings, inner.fetchers.into_iter().next())
    }

    /// Judges redirections and says what they make of standard input and
    /// which files they write.
    fn redirects<'r>(
        &mut self,
        redirects: impl Iterator<Item = &'r ast::IoRedirect>,
        stdin: &Feed,
    ) -> Plumbing<'r> {
        use ast::IoFileRedirectKind as Kind;
        use ast::IoFileRedirectTarget as Target;

        let mut plumbing = Plumbing {
            stdin: stdin.clone(),
            outputs: Vec::new(),
            fed: Vec::new(),
        };
        let is_stdin = |fd: &Option<ast::IoFd>| matches!(fd, None | Some(0));
        for redirect in redirects {
            match redirect {
                ast::IoRedirect::File(fd, kind, target) => {
                    let reads = matches!(kind, Kind::Read | Kind::DuplicateInput);
                    // `<&3` on standard input, after the line opened a
                    // connection on a descriptor of its own.
                    let from_connection = self
                        .connection
                        .clone()
                        .filter(|_| reads && is_stdin(fd))
                        .map(Feed::Fetched);
                    match target {
                        Target::Fd(_) => plumbing.stdin = from_connection.unwrap_or(plumbing.stdin),
                        Target::Filename(word) => {
                            let arg = self.word(&word.value);
                            // bash and ksh open a connection for these
                            // names: what is read from one was fetched.
                            let connects = ["/dev/tcp/", "/dev/udp/"]
                                .iter()
                                .any(|prefix| arg.shown.starts_with(prefix));
                            if connects {
                                self.deferred.mutates();
                                if !is_stdin(fd) {
                                    self.connection = Some(arg.shown.clone());
                                }
                            }
                            if reads {
                                self.read_from(&arg);
                                if is_stdin(fd) {
                                    plumbing.stdin = if connects {
                                        Feed::Fetched(arg.shown.clone())
                                    } else {
                                        Feed::Unknown
                                    };
                                }
                            } else {
                                self.write_to(&arg, "redirect");
                                plumbing.outputs.extend(written_file(&arg));
                            }
                        }
                        Target::Duplicate(word) => {
                            // `2>&1`, `<&3`, `>&-`. With anything but a
                            // descriptor, `>&file` writes the file.
                            let arg = self.word(&word.value);
                            let descriptor = arg.literal().is_some_and(|text| {
                                let number = text.strip_suffix('-').unwrap_or(text);
                                number.chars().all(|c| c.is_ascii_digit())
                            });
                            if !descriptor && !reads {
                                self.write_to(&arg, "redirect");
                            }
                            plumbing.stdin = from_connection.unwrap_or(plumbing.stdin);
                        }
                        Target::ProcessSubstitution(substitution, subshell) => {
                            let before = plumbing.stdin.clone();
                            let arg = self.process_substitution(
                                substitution,
                                subshell,
                                &before,
                                &mut plumbing.fed,
                            );
                            if reads && is_stdin(fd) {
                                plumbing.stdin =
                                    arg.fetched_by.map_or(Feed::Unknown, Feed::Fetched);
                            }
                        }
                    }
                }
                ast::IoRedirect::HereDocument(fd, document) => {
                    if document.requires_expansion {
                        let scan = word::scan_heredoc(&document.doc.value, self.options);
                        self.contents(scan);
                    }
                    if is_stdin(fd) {
                        plumbing.stdin = Feed::Text(document.doc.value.clone());
                    }
                }
                ast::IoRedirect::HereString(fd, word) => {
                    let arg = self.word(&word.value);
                    if is_stdin(fd) {
                        plumbing.stdin = match (&arg.fetched_by, arg.literal()) {
                            (Some(fetcher), _) => Feed::Fetched(fetcher.clone()),
                            (None, Some(text)) => Feed::Text(text.to_owned()),
                            (None, None) => Feed::Unknown,
                        };
                    }
                }
                ast::IoRedirect::OutputAndError(word, _) => {
                    let arg = self.word(&word.value);
                    self.write_to(&arg, "redirect");
                    plumbing.outputs.extend(written_file(&arg));
                }
            }
        }
        plumbing
    }

    fn read_from(&mut self, source: &Arg) {
        for reading in source.readings() {
            if secret_file(reading) {
                self.deferred
                    .confirm(format!("reads secret file: {reading}"));
            }
        }
        self.place(&source.shown);
    }

    /// Judges a file some part of the line writes. `writer` is `redirect`
    /// or the name of the command that writes.
    pub fn write_to(&mut self, target: &Arg, writer: &str) {
        let shown = &target.shown;
        let to = if writer == "redirect" {
            "redirect to".to_owned()
        } else {
            format!("{writer} writing to")
        };
        if !target.fixed && shown.starts_with("/dev/") {
            self.deferred
                .confirm(format!("{to} a device computed at run time: {shown}"));
            return;
        }
        if !target.fixed && shown.starts_with('$') {
            self.deferred
                .confirm(format!("{to} a target computed at run time: {shown}"));
            return;
        }
        let (path, shown) = self.place(shown);
        match path.device() {
            // Writing to `/dev/null` or a descriptor changes nothing.
            Some(Device::Harmless) => return,
            Some(Device::Storage) => {
                self.deferred.deny(format!("{to} block device: {shown}"));
                return;
            }
            Some(Device::Other) => {
                self.deferred.confirm(format!("{to} device: {shown}"));
                return;
            }
            None => {}
        }
        self.deferred.mutates();
        if path.is_system() {
            self.deferred
                .confirm(format!("{writer} writes to system file: {shown}"));
        } else if let Some(kind) = path.sensitive() {
            self.deferred
                .confirm(format!("{writer} writes {shown}, {kind}"));
        } else if secret_file(&target.shown) {
            self.deferred
                .confirm(format!("{writer} writes secret file: {shown}"));
        }
    }

    /// Whether the line wrote or downloaded this file earlier.
    pub fn was_created(&self, path: &str) -> bool {
        let name = path.strip_prefix("./").unwrap_or(path);
        self.created
            .iter()
            .any(|saved| saved.strip_prefix("./").unwrap_or(saved) == name)
    }

    /// The path a word names, taken from where an earlier `cd` on the line
    /// went, and the text to show for it. A path that leaves the working
    /// directory is noted for the verdict.
    pub fn place(&mut self, shown: &str) -> (Lexical, String) {
        let path = Lexical::of(shown);
        let (path, shown) = match &self.cwd {
            Some(cwd) if path.anchor == Anchor::Here => (
                Lexical::of(&format!("{cwd}/{shown}")),
                format!("{shown} (in {cwd})"),
            ),
            _ => (path, shown.to_owned()),
        };
        if path.leaves_working_directory()
            && path.device() != Some(Device::Harmless)
            && !self.findings.outside.contains(&shown)
        {
            self.findings.outside.push(shown.clone());
        }
        (path, shown)
    }

    /// Notes where a `cd` goes, when its words say.
    pub fn change_directory(&mut self, rest: &[Arg]) {
        let operands: Vec<&Arg> = rest
            .iter()
            .filter(|arg| !matches!(arg.literal(), Some("-L" | "-P" | "-e" | "--")))
            .collect();
        self.cwd = match operands.as_slice() {
            [] => Some("~".to_owned()),
            [target] if !target.glob && !target.is("-") => {
                self.place(&target.shown);
                match (Lexical::of(&target.shown).anchor, &self.cwd) {
                    (Anchor::Root | Anchor::Home | Anchor::AboveHome | Anchor::OtherHome, _) => {
                        Some(target.shown.clone())
                    }
                    (Anchor::Here, Some(cwd)) => Some(format!("{cwd}/{}", target.shown)),
                    _ => None,
                }
            }
            _ => None,
        };
    }
}

/// What a set of redirections does to a command.
struct Plumbing<'r> {
    stdin: Feed,
    /// The files written, where their names are fixed.
    outputs: Vec<String>,
    /// The lists of `>(list)` targets, which read what the command writes.
    fed: Vec<&'r ast::SubshellCommand>,
}

/// The name of a file a redirection creates, when it is fixed and a file.
fn written_file(target: &Arg) -> Option<String> {
    target
        .literal()
        .filter(|path| !path.starts_with("/dev/"))
        .map(str::to_owned)
}

pub(super) fn is_integer(arg: &Arg) -> bool {
    arg.literal().is_some_and(|text| {
        let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
    })
}

/// The code zsh's glob qualifiers in `word` run for every match: `e` takes
/// a delimited string (`*(e:'rm x':)`, `*(e{rm x})`), `+` the name of a
/// command (`*(+cleanup)`). Every parenthesis is tried as the start of the
/// qualifier list, since the code inside one may hold another.
fn glob_qualifier_code(word: &str) -> Vec<String> {
    let mut code = Vec::new();
    for (open, _) in word.match_indices('(') {
        let qualifiers: Vec<char> = word[open + 1..].chars().collect();
        let mut at = 0;
        while let [this, next, ..] = qualifiers[at..] {
            match this {
                'e' if !(next.is_ascii_alphanumeric() || matches!(next, '|' | ')')) => {
                    let close = match next {
                        '(' => ')',
                        '[' => ']',
                        '{' => '}',
                        '<' => '>',
                        other => other,
                    };
                    let body: String = qualifiers[at + 2..]
                        .iter()
                        .take_while(|c| **c != close)
                        .collect();
                    at += 3 + body.chars().count();
                    code.push(body);
                }
                '+' if next.is_ascii_alphanumeric() || next == '_' => {
                    let name: String = qualifiers[at + 1..]
                        .iter()
                        .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                        .collect();
                    at += 1 + name.len();
                    code.push(name);
                }
                ')' => break,
                _ => at += 1,
            }
        }
    }
    code
}

/// Whether `args` change how zsh expands the words after them: `setopt`,
/// `unsetopt` and `emulate` can turn on `globsubst` (a value becomes a glob,
/// whose qualifiers run code) and `promptsubst` (`print -P` runs the
/// substitutions in its text); `set -o` names the same options.
fn changes_expansion(args: &[Arg]) -> bool {
    let Some(program) = args.first().map(|first| program_name(&first.shown)) else {
        return false;
    };
    match program.as_str() {
        "setopt" | "unsetopt" | "emulate" => true,
        "set" => sets_expansion_options(&args[1..]),
        _ => false,
    }
}

/// Whether the options in `args`, as `set` and the shells take them, turn
/// on or off one that changes how zsh expands words: `-o globsubst`,
/// `+o PROMPT_SUBST`, `--emulate`.
pub(super) fn sets_expansion_options(args: &[Arg]) -> bool {
    let changes = |name: &str| {
        let name: String = name
            .chars()
            .filter(|c| !matches!(c, '_' | '-'))
            .flat_map(char::to_lowercase)
            .collect();
        let name = name.strip_prefix("no").unwrap_or(&name);
        name.starts_with("emulate")
            || matches!(
                name,
                "globsubst" | "promptsubst" | "extendedglob" | "magicequalsubst"
            )
    };
    args.iter()
        .enumerate()
        .any(|(index, arg)| match arg.shown.as_str() {
            "-o" | "+o" => args.get(index + 1).is_some_and(|name| changes(&name.shown)),
            option => ["--", "-o", "+o"]
                .iter()
                .any(|prefix| option.strip_prefix(prefix).is_some_and(changes)),
        })
}

/// ksh93 and mksh run the list in `${ list; }` and `${|list;}` in the
/// current shell and put what it prints in place.
fn ksh_substitutions(text: &str) -> Vec<String> {
    text.match_indices("${")
        .filter_map(|(at, _)| {
            let after = &text[at + 2..];
            let list = match after.strip_prefix('|') {
                Some(list) => list,
                None if after.starts_with(char::is_whitespace) => after,
                None => return None,
            };
            list.rfind('}').map(|end| list[..end].to_owned())
        })
        .collect()
}
