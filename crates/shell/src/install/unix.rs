//! Install, uninstall and the Unix half of the status report.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_core::Env;
use gpterminal_core::fsutil::{self, Access};
use gpterminal_exec::{Program, Stdin, Termination};
use gpterminal_ui::Term;
use gpterminal_ui::components::{ChoicePrompt, CommandCard, Heading, KeyValues, Spinner, Status};
use serde_json::Value;

use super::{InstallError, System, import, startup_check};
use crate::engine::{NAME, quote_word};
use crate::startup::PREVIOUS_SHELL_KEY;

/// How long a lookup in the account database may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// One command of a plan, as an argument list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step(Vec<OsString>);

impl Step {
    fn new<I, S>(words: I) -> Step
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Step(words.into_iter().map(Into::into).collect())
    }

    /// The step run as root.
    fn with(self, sudo: Option<&Path>) -> Step {
        match sudo {
            Some(sudo) => Step(
                std::iter::once(sudo.as_os_str().to_owned())
                    .chain(self.0)
                    .collect(),
            ),
            None => self,
        }
    }

    /// The command as a line a shell reads back as these words.
    fn shown(&self) -> String {
        self.0
            .iter()
            .map(|word| quote_word(&word.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Runs the command on this terminal, so it can ask for a password.
    fn run(&self, runtime: &tokio::runtime::Runtime) -> Result<i32, String> {
        let (program, arguments) = self.0.split_first().ok_or("an empty command")?;
        runtime
            .block_on(
                Program::new(program)
                    .args(arguments)
                    .stdin(Stdin::Inherit)
                    .status(),
            )
            .map(|exit| exit.shell_code())
            .map_err(|error| error.to_string())
    }
}

/// What `shell install` did, as `shell/state.json` keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    /// The login shell that was replaced. A login shell that cannot start
    /// hands over to it.
    previous_shell: PathBuf,
    /// The link the login shell is.
    current: Placed,
    /// Links that installs from other places made and that are still to be
    /// undone: a reinstall from elsewhere takes them over.
    earlier: Vec<Placed>,
}

/// A `gptsh` link and what an install did for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Placed {
    link: PathBuf,
    /// Whether an install made the link; one that was there already is
    /// not removed.
    created_link: bool,
    /// Whether an install added the link to the list of shells.
    added_to_shells: bool,
}

impl Placed {
    fn unchanged(link: PathBuf) -> Placed {
        Placed {
            link,
            created_link: false,
            added_to_shells: false,
        }
    }

    fn read(object: &Value, file: &Path, within: &str) -> Result<Placed, InstallError> {
        let flag = |key: &str| match object.get(key) {
            None => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(bad_record(
                file,
                format!("{within}`{key}` is not true or false"),
            )),
        };
        Ok(Placed {
            link: path_in(object, Record::LINK, file, within)?,
            created_link: flag(Record::CREATED_LINK)?,
            added_to_shells: flag(Record::ADDED_TO_SHELLS)?,
        })
    }

    fn to_json(&self) -> serde_json::Map<String, Value> {
        let mut object = serde_json::Map::new();
        object.insert(
            Record::LINK.to_owned(),
            Value::from(self.link.to_string_lossy()),
        );
        object.insert(
            Record::CREATED_LINK.to_owned(),
            Value::from(self.created_link),
        );
        object.insert(
            Record::ADDED_TO_SHELLS.to_owned(),
            Value::from(self.added_to_shells),
        );
        object
    }
}

/// The path under `key` of `object`, which is `within` the record.
fn path_in(object: &Value, key: &str, file: &Path, within: &str) -> Result<PathBuf, InstallError> {
    match object.get(key) {
        Some(Value::String(path)) if !path.is_empty() => Ok(PathBuf::from(path)),
        Some(_) => Err(bad_record(file, format!("{within}`{key}` is not a path"))),
        None => Err(bad_record(file, format!("{within}`{key}` is missing"))),
    }
}

impl Record {
    const LINK: &'static str = "link";
    const CREATED_LINK: &'static str = "created_link";
    const ADDED_TO_SHELLS: &'static str = "added_to_shells";
    const EARLIER: &'static str = "earlier";

    fn read(file: &Path) -> Result<Option<Record>, InstallError> {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(bad_record(file, error.to_string())),
        };
        let state: Value =
            serde_json::from_str(&text).map_err(|error| bad_record(file, error.to_string()))?;
        if !state.is_object() {
            return Err(bad_record(file, String::from("it holds no JSON object")));
        }
        let earlier = match state.get(Record::EARLIER) {
            None => Vec::new(),
            Some(Value::Array(earlier)) => earlier
                .iter()
                .map(|placed| Placed::read(placed, file, "an entry of `earlier`: "))
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(bad_record(
                    file,
                    format!("`{}` is not a list", Record::EARLIER),
                ));
            }
        };
        Ok(Some(Record {
            previous_shell: path_in(&state, PREVIOUS_SHELL_KEY, file, "")?,
            current: Placed::read(&state, file, "")?,
            earlier,
        }))
    }

    /// The record of an install of `previous_shell` and `link` that has done
    /// nothing yet. What an earlier install did is kept: for the same link,
    /// as its flags; for another, among the links still to be undone.
    fn of_install(previous_shell: PathBuf, link: PathBuf, before: Option<Record>) -> Record {
        let mut record = Record {
            previous_shell,
            current: Placed::unchanged(link),
            earlier: Vec::new(),
        };
        let done = before
            .into_iter()
            .flat_map(|before| std::iter::once(before.current).chain(before.earlier));
        for placed in done {
            if placed.link == record.current.link {
                record.current.created_link |= placed.created_link;
                record.current.added_to_shells |= placed.added_to_shells;
            } else if placed.created_link || placed.added_to_shells {
                record.earlier.push(placed);
            }
        }
        record
    }

    /// Every link on record, the login shell's first.
    fn links(&self) -> impl Iterator<Item = &Placed> {
        std::iter::once(&self.current).chain(&self.earlier)
    }

    fn write(&self, file: &Path) -> Result<(), InstallError> {
        let mut state = serde_json::Map::new();
        state.insert(
            PREVIOUS_SHELL_KEY.to_owned(),
            Value::from(self.previous_shell.to_string_lossy()),
        );
        state.extend(self.current.to_json());
        if !self.earlier.is_empty() {
            state.insert(
                Record::EARLIER.to_owned(),
                Value::Array(
                    self.earlier
                        .iter()
                        .map(|placed| Value::Object(placed.to_json()))
                        .collect(),
                ),
            );
        }
        let state = Value::Object(state);
        let text = format!("{state:#}\n");
        let written = file
            .parent()
            .map_or(Ok(()), fsutil::create_private_dir)
            .and_then(|()| fsutil::write_atomic(file, text.as_bytes(), Access::Private));
        written.map_err(|source| InstallError::Write {
            path: file.to_owned(),
            source,
        })
    }
}

fn bad_record(file: &Path, reason: String) -> InstallError {
    InstallError::BadRecord {
        path: file.to_owned(),
        reason,
    }
}

/// The login shell of the account running this program, from the account
/// database: Directory Services on macOS, `getent` or `/etc/passwd`
/// elsewhere. `$SHELL` only when none of them answers; it says what the
/// session was started with, which `chsh` may have changed since.
pub(super) fn login_shell_of_this_account(env: &dyn Env) -> Option<PathBuf> {
    let answer = |program: Program| {
        let output = program.timeout(LOOKUP_TIMEOUT).output_blocking().ok()?;
        output.success().then(|| output.stdout_text())
    };
    let recorded = answer(Program::new("id").arg("-un")).and_then(|user| {
        let user = user.trim().to_owned();
        if cfg!(target_os = "macos") {
            let record = format!("/Users/{user}");
            answer(Program::new("dscl").args([".", "-read", &record, "UserShell"]))
                .and_then(|line| line.trim().strip_prefix("UserShell:").map(str::to_owned))
        } else {
            answer(Program::new("getent").args(["passwd", &user]))
                .or_else(|| std::fs::read_to_string("/etc/passwd").ok())
                .and_then(|accounts| shell_in_passwd(&accounts, &user))
        }
    });
    recorded
        .map(|shell| shell.trim().to_owned())
        .filter(|shell| !shell.is_empty())
        .or_else(|| env.get("SHELL"))
        .map(PathBuf::from)
}

/// The last field of `user`'s line in `passwd(5)` text.
pub(super) fn shell_in_passwd(accounts: &str, user: &str) -> Option<String> {
    accounts.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(user))
            .then(|| fields.next_back().map(str::to_owned))
            .flatten()
    })
}

/// Whether `link` leads to `executable`.
fn leads_to(link: &Path, executable: &Path) -> bool {
    match (
        std::fs::canonicalize(link),
        std::fs::canonicalize(executable),
    ) {
        (Ok(target), Ok(executable)) => target == executable,
        _ => false,
    }
}

/// Whether the list of shells names `shell` on a line of its own.
fn lists(shells_file: &Path, shell: &Path) -> bool {
    std::fs::read_to_string(shells_file)
        .is_ok_and(|text| text.lines().any(|line| Path::new(line.trim()) == shell))
}

/// Whether this process may create and remove entries in `dir`. Found out
/// by doing it: the permission bits do not tell about ACLs, read-only
/// mounts or system protection.
fn can_change(dir: &Path) -> bool {
    let probe = dir.join(format!(".{NAME}-{}", std::process::id()));
    match std::fs::File::create_new(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn can_append(file: &Path) -> bool {
    std::fs::OpenOptions::new().append(true).open(file).is_ok()
}

impl System {
    /// `sudo` when changing `dir` takes it.
    fn sudo_for_dir(&self, dir: &Path) -> Option<&Path> {
        (!can_change(dir)).then_some(self.sudo.as_path())
    }

    fn sudo_for_shells_file(&self) -> Option<&Path> {
        let writable = if self.shells_file.exists() {
            can_append(&self.shells_file)
        } else {
            self.shells_file.parent().is_some_and(can_change)
        };
        (!writable).then_some(self.sudo.as_path())
    }

    fn link_dir(&self) -> PathBuf {
        self.link()
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }

    /// The command that adds `link` to the list of shells.
    fn list_step(&self, link: &Path) -> Step {
        // A list that does not end its last line would get the new entry
        // glued to it.
        let ends_its_line = std::fs::read(&self.shells_file)
            .map_or(true, |bytes| bytes.is_empty() || bytes.ends_with(b"\n"));
        let (link, file) = (shown(link), shown(&self.shells_file));
        let script = if ends_its_line {
            format!("echo {link} >> {file}")
        } else {
            format!("printf '\\n%s\\n' {link} >> {file}")
        };
        Step::new(["sh", "-c", script.as_str()]).with(self.sudo_for_shells_file())
    }

    /// The command that takes `link` off the list of shells. The list is
    /// rewritten in place, so it keeps its owner and mode, and only when
    /// `grep` could read it: status 1 is a list with nothing else on it.
    fn unlist_step(&self, link: &Path) -> Step {
        let (link, file) = (shown(link), shown(&self.shells_file));
        let spare = format!("{file}.{NAME}");
        let script = format!(
            "grep -vxF {link} {file} > {spare}; [ $? -le 1 ] && cat {spare} > {file}; rm -f {spare}"
        );
        Step::new(["sh", "-c", script.as_str()]).with(self.sudo_for_shells_file())
    }
}

fn shown(path: &Path) -> String {
    quote_word(&path.to_string_lossy())
}

/// What an install will do.
struct Plan {
    previous_shell: PathBuf,
    link: PathBuf,
    make_link: Option<Step>,
    list: Option<Step>,
    change: Step,
    /// The starter files that will be written: the ones not there yet.
    starters: Vec<PathBuf>,
}

impl Plan {
    fn steps(&self) -> impl Iterator<Item = &Step> {
        self.make_link
            .iter()
            .chain(&self.list)
            .chain(std::iter::once(&self.change))
    }
}

fn plan(system: &System, current: &Path) -> Result<Plan, InstallError> {
    let link = system.link();
    let make_link = if leads_to(&link, &system.executable) {
        None
    } else if link
        .symlink_metadata()
        .is_ok_and(|entry| !entry.is_symlink())
    {
        return Err(InstallError::LinkTaken(link));
    } else {
        // `-f` replaces a link that leads nowhere or somewhere else.
        Some(
            Step::new([
                OsString::from("ln"),
                "-sf".into(),
                system.executable.clone().into(),
                link.clone().into(),
            ])
            .with(system.sudo_for_dir(&system.link_dir())),
        )
    };
    let list = (!lists(&system.shells_file, &link)).then(|| system.list_step(&link));
    let change = Step::new([
        system.chsh.clone().into_os_string(),
        "-s".into(),
        link.clone().into(),
    ]);
    let paths = &system.paths;
    let starters = [paths.shell_profile_file(), paths.shell_rc_file()]
        .into_iter()
        .filter(|file| !file.exists())
        .collect();
    Ok(Plan {
        previous_shell: current.to_owned(),
        link,
        make_link,
        list,
        change,
        starters,
    })
}

fn is_gptsh(shell: &Path) -> bool {
    shell.file_name().is_some_and(|name| name == NAME)
}

/// The record of an earlier install, when it is needed or can be read. The
/// account logging in with a `gptsh` needs it, for the shell to return to;
/// otherwise one that cannot be read is replaced, and said so.
fn earlier_record(
    system: &System,
    current: &Path,
) -> Result<(Option<Record>, Option<InstallError>), InstallError> {
    match Record::read(&system.paths.shell_state_file()) {
        Ok(record) => Ok((record, None)),
        Err(error) if is_gptsh(current) => Err(error),
        Err(error) => Ok((None, Some(error))),
    }
}

/// The shell a login that cannot start hands over to: the one being
/// replaced, unless that is a `gptsh` of another install. That one reads
/// this same record when it cannot start either, so the shell the earlier
/// install replaced is the one to keep. It has to be there: a login falls
/// back to it, and `chsh` returns to it.
fn shell_to_return_to(current: &Path, before: Option<&Record>) -> Result<PathBuf, InstallError> {
    if !is_gptsh(current) {
        return if current.is_file() {
            Ok(current.to_owned())
        } else {
            Err(InstallError::LoginShellGone(current.to_owned()))
        };
    }
    match before {
        Some(record) if !is_gptsh(&record.previous_shell) => {
            if record.previous_shell.is_file() {
                Ok(record.previous_shell.clone())
            } else {
                Err(InstallError::PreviousShellGone(
                    record.previous_shell.clone(),
                ))
            }
        }
        _ => Err(InstallError::NoShellToReturnTo(current.to_owned())),
    }
}

fn show_steps<'s>(term: &Term, steps: impl IntoIterator<Item = &'s Step>) {
    let err = term.err();
    for step in steps {
        let _ = err.show(&CommandCard::new(step.shown()));
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, InstallError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| InstallError::NotRun {
            command: String::from("the commands of the plan"),
            reason: error.to_string(),
        })
}

/// Waits for `work` unless the install is asked to end first; `work` is
/// then dropped, and what it started stopped with it.
async fn unless_stopped<T>(
    system: &System,
    work: impl Future<Output = T>,
) -> Result<T, Termination> {
    tokio::pin!(work);
    tokio::select! {
        done = &mut work => Ok(done),
        stopped = (system.stop)() => match stopped {
            Ok(termination) => Err(termination),
            // The signals could not be listened for: the work runs on alone.
            Err(_) => Ok(work.await),
        },
    }
}

/// Runs `step`, shown first. `next` is what the user is told to do should
/// it fail.
fn carry_out(
    term: &Term,
    runtime: &tokio::runtime::Runtime,
    step: &Step,
    next: &str,
) -> Result<(), InstallError> {
    let command = step.shown();
    let _ = term.err().show(&CommandCard::new(command.clone()));
    match step.run(runtime) {
        Ok(0) => Ok(()),
        Ok(status) => Err(InstallError::StepFailed {
            command,
            status,
            next: next.to_owned(),
        }),
        Err(reason) => Err(InstallError::NotRun { command, reason }),
    }
}

/// `shell install`. Returns the exit status: 1 when the user said no.
pub fn install(system: &System, term: &Term) -> Result<u8, InstallError> {
    let err = term.err();
    let current = (system.login_shell)().ok_or(InstallError::UnknownLoginShell)?;
    let link = system.link();
    if current == link && leads_to(&link, &system.executable) {
        let _ = err.show(&Status::success(format!(
            "{NAME} is already the login shell of this account"
        )));
        return Ok(0);
    }
    let (before, unreadable) = earlier_record(system, &current)?;
    let plan = plan(system, &shell_to_return_to(&current, before.as_ref())?)?;

    let record_file = system.paths.shell_state_file();
    let _ = err.show(&Heading::new(format!("Make {NAME} the login shell")));
    let _ = err.show(&Status::info(format!(
        "first {NAME} is started once as a login shell, with your startup files, to check that it works"
    )));
    show_steps(term, plan.steps());
    let _ = err.show(&Status::info(format!(
        "a login that cannot start becomes {}, as recorded in {}",
        plan.previous_shell.display(),
        record_file.display()
    )));
    if let Some(error) = &unreadable {
        let _ = err.show(&Status::caution(format!("{error}; it is replaced")));
    }
    for starter in &plan.starters {
        let _ = err.show(&Status::info(format!(
            "{} is written from the environment of {}",
            starter.display(),
            plan.previous_shell.display()
        )));
    }
    if !ChoicePrompt::new(format!("Make {NAME} your login shell?"))
        .ask(term)
        .is_yes()
    {
        let _ = err.show(&Status::info("nothing was changed"));
        return Ok(1);
    }

    {
        let _checking = Spinner::start(term, format!("checking that {NAME} starts"));
        startup_check::run(system)?;
    }

    let binary = gpterminal_core::integration::BINARY;
    let undo = format!("to go back, run `{binary} shell uninstall`");
    let again = format!(
        "nothing was changed; run `{binary} shell install` again once that command can succeed"
    );
    let runtime = runtime()?;
    let mut record = Record::of_install(plan.previous_shell.clone(), plan.link.clone(), before);
    // Whether this install changed anything yet, and so whether there is
    // something to go back from.
    let mut changed = false;
    if let Some(step) = &plan.make_link {
        carry_out(term, &runtime, step, &again)?;
        record.current.created_link = true;
        changed = true;
        record.write(&record_file)?;
    }
    if let Some(step) = &plan.list {
        carry_out(term, &runtime, step, if changed { &undo } else { &again })?;
        record.current.added_to_shells = true;
    }
    // Before the login shell changes: a login shell that cannot start
    // reads this to know what to become.
    record.write(&record_file)?;
    carry_out(term, &runtime, &plan.change, &undo)?;

    // The old shell runs the user's startup files, which can take long
    // enough for the user to give up.
    let importing = import::starters(system, &plan.previous_shell, &plan.starters);
    let imported = match runtime.block_on(unless_stopped(system, importing)) {
        Ok(imported) => imported?,
        Err(termination) => {
            return Err(InstallError::StoppedImporting {
                termination,
                previous: plan.previous_shell,
            });
        }
    };
    for file in &imported.written {
        let _ = err.show(&Status::success(format!("wrote {}", file.display())));
    }
    if !imported.asked && !imported.written.is_empty() {
        let _ = err.show(&Status::caution(format!(
            "{} could not be asked what it exports, so nothing was copied from it; {NAME} reads ~/.profile at login, and {} is yours to add to",
            plan.previous_shell.display(),
            system.paths.shell_profile_file().display()
        )));
    }
    if !imported.withheld.is_empty() {
        let _ = err.show(&Status::caution(format!(
            "not copied, because the names look like credentials: {}; add the ones you need to {} yourself",
            imported.withheld.join(", "),
            system.paths.shell_profile_file().display()
        )));
    }

    let _ = err.show(&Status::success(format!(
        "{NAME} is the login shell of this account from the next login on"
    )));
    let mut after = KeyValues::new();
    after.entry("to undo", format!("{binary} shell uninstall"));
    after.entry(
        "if a login fails",
        format!(
            "from another terminal: chsh -s {}",
            shown(&plan.previous_shell)
        ),
    );
    let _ = err.show(&after);
    Ok(0)
}

/// `shell uninstall`: the recorded steps, backwards. Returns the exit
/// status: 1 when the user said no.
pub fn uninstall(system: &System, term: &Term) -> Result<u8, InstallError> {
    let err = term.err();
    let record_file = system.paths.shell_state_file();
    let record = Record::read(&record_file)?
        .ok_or_else(|| InstallError::NotInstalled(record_file.clone()))?;
    let current = (system.login_shell)();

    let mut steps = Vec::new();
    if record
        .links()
        .any(|placed| current.as_deref() == Some(placed.link.as_path()))
    {
        if !record.previous_shell.is_file() {
            return Err(InstallError::PreviousShellGone(record.previous_shell));
        }
        steps.push(Step::new([
            system.chsh.clone().into_os_string(),
            "-s".into(),
            record.previous_shell.clone().into(),
        ]));
    }
    for placed in record.links() {
        if placed.added_to_shells && lists(&system.shells_file, &placed.link) {
            steps.push(system.unlist_step(&placed.link));
        }
    }
    for placed in record.links() {
        if placed.created_link && placed.link.is_symlink() {
            let dir = placed
                .link
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            steps.push(
                Step::new([OsString::from("rm"), placed.link.clone().into()])
                    .with(system.sudo_for_dir(&dir)),
            );
        }
    }

    if !steps.is_empty() {
        let _ = err.show(&Heading::new(format!(
            "Restore {} as the login shell",
            record.previous_shell.display()
        )));
        show_steps(term, &steps);
        if !ChoicePrompt::new(format!("Undo the install of {NAME}?"))
            .ask(term)
            .is_yes()
        {
            let _ = err.show(&Status::info("nothing was changed"));
            return Ok(1);
        }
        let again = format!(
            "run `{} shell uninstall` again once that is sorted out",
            gpterminal_core::integration::BINARY
        );
        let runtime = runtime()?;
        for step in &steps {
            carry_out(term, &runtime, step, &again)?;
        }
    }
    std::fs::remove_file(&record_file).map_err(|source| InstallError::Write {
        path: record_file.clone(),
        source,
    })?;
    let _ = err.show(&Status::success(format!(
        "{NAME} is no longer installed; {} is the login shell",
        (system.login_shell)()
            .unwrap_or(record.previous_shell)
            .display()
    )));
    let _ = err.show(&Status::info(format!(
        "your files in {} were left alone",
        system.paths.shell_dir().display()
    )));
    Ok(0)
}

/// The Unix lines of the status report. Returns whether the install's
/// record could be read; one that cannot is described in its row.
pub(super) fn describe(system: &System, report: &mut KeyValues) -> bool {
    let link = system.link();
    let login_shell = (system.login_shell)();
    report.entry(
        "login shell",
        match &login_shell {
            Some(shell) if *shell == link => format!("{} ({NAME})", shell.display()),
            Some(shell) => shell.display().to_string(),
            None => String::from("not known"),
        },
    );
    report.entry(
        "link",
        match std::fs::read_link(&link) {
            Ok(target) => format!("{} -> {}", link.display(), target.display()),
            Err(_) if link.exists() => format!("{} (not a link)", link.display()),
            Err(_) => format!("{} (not there)", link.display()),
        },
    );
    let shells_file = system.shells_file.display();
    report.entry(
        "listed",
        if lists(&system.shells_file, &link) {
            format!("yes, in {shells_file}")
        } else {
            format!("no, not in {shells_file}")
        },
    );
    let (replaced, readable) = match Record::read(&system.paths.shell_state_file()) {
        Ok(Some(record)) => (record.previous_shell.display().to_string(), true),
        Ok(None) => (String::from("none recorded"), true),
        Err(error) => (format!("not known: {error}"), false),
    };
    report.entry("replaced shell", replaced);
    readable
}
