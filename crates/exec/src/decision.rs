//! What the local policy concluded about a command line, and the right to
//! run one that can only be obtained from that conclusion.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The three outcomes of classification. The serialised names are part of the
/// `eval` fixture format and of every `--json` report that carries a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allowed,
    NeedsConfirm,
    Denied,
}

impl Decision {
    pub const ALL: [Decision; 3] = [Decision::Allowed, Decision::NeedsConfirm, Decision::Denied];

    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Allowed => "allowed",
            Decision::NeedsConfirm => "needs_confirm",
            Decision::Denied => "denied",
        }
    }

    pub fn parse(name: &str) -> Option<Decision> {
        Decision::ALL.into_iter().find(|d| d.as_str() == name)
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which grammar a command line is written in, and so which rule set reads
/// it and which kind of interpreter may run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    /// bash, zsh, sh, dash and ksh.
    Posix,
    PowerShell,
    Cmd,
}

impl Dialect {
    /// The grammar of the shell `name` names, a program name or path
    /// without its extension: PowerShell's for `pwsh` and `powershell`,
    /// cmd's for `cmd`, and the POSIX shells' for every other.
    pub fn of_shell(name: &str) -> Dialect {
        match name {
            "pwsh" | "powershell" => Dialect::PowerShell,
            "cmd" => Dialect::Cmd,
            _ => Dialect::Posix,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Dialect::Posix => "posix",
            Dialect::PowerShell => "powershell",
            Dialect::Cmd => "cmd",
        }
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The policy's decision about one command line, with the reasons behind it.
///
/// A verdict is the only thing an authorisation to run can be obtained from,
/// so it cannot be made up: only the policy in this crate builds one, it
/// cannot be read back from JSON, and it carries the line it was reached for
/// and the grammar that line was read in, so the verdict for `ls` authorises
/// `ls` under a POSIX shell and nothing else.
///
/// It serialises to `{decision, reasons, read_only}` for reports; the command
/// line is not part of that shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    #[serde(skip)]
    command: String,
    #[serde(skip)]
    dialect: Dialect,
    decision: Decision,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reasons: Vec<String>,
    read_only: bool,
    #[serde(skip)]
    outside: Vec<String>,
}

impl Verdict {
    /// `read_only` is kept only for an allowed line: nothing that needs a
    /// confirmation or is refused may read as safe to run unasked.
    pub(crate) fn new(
        command: impl Into<String>,
        dialect: Dialect,
        decision: Decision,
        reasons: Vec<String>,
        read_only: bool,
    ) -> Self {
        Verdict {
            command: command.into(),
            dialect,
            decision,
            reasons,
            read_only: read_only && decision == Decision::Allowed,
            outside: Vec::new(),
        }
    }

    /// Adds the paths the policy saw the line reach outside its working
    /// directory.
    pub(crate) fn naming(mut self, outside: Vec<String>) -> Self {
        self.outside = outside;
        self
    }

    /// `GPTERMINAL_EXEC_POLICY=0`: what needed a confirmation runs without
    /// one. The reasons stay, so a prompt can still show them; a denial is
    /// untouched.
    pub(crate) fn relaxed(mut self) -> Self {
        if self.decision == Decision::NeedsConfirm {
            self.decision = Decision::Allowed;
        }
        self
    }

    /// The command line this verdict is about, exactly as it was classified.
    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    pub fn decision(&self) -> Decision {
        self.decision
    }

    pub fn reasons(&self) -> &[String] {
        &self.reasons
    }

    /// True only when the line is allowed and the policy proved that all of
    /// it merely inspects state.
    pub fn is_read_only(&self) -> bool {
        self.read_only && self.decision == Decision::Allowed
    }

    pub fn is_allowed(&self) -> bool {
        self.decision == Decision::Allowed
    }

    pub fn is_denied(&self) -> bool {
        self.decision == Decision::Denied
    }

    /// The paths the policy recognised in the line that do not stay under
    /// its working directory, as written: absolute, under a home directory
    /// or climbing out with `..`. They are the targets of redirections and
    /// of the commands whose operands the policy knows to be files (`rm`,
    /// `cp`, `mv`, `chmod`, `tee`, `cd` and the like); the arguments of
    /// other commands are not guessed at. An approval prompt names them
    /// after dropping the ones the caller's workspace contains.
    pub fn outside_paths(&self) -> &[String] {
        &self.outside
    }

    /// The reasons as the single line 3.3 printed: joined with `"; "`.
    pub fn reason_line(&self) -> String {
        self.reasons.join("; ")
    }

    /// Turns the verdict into the right to run its command line. A denied
    /// line is refused whatever the consent; a line that needs confirmation
    /// is refused without one.
    pub fn authorize(&self, consent: Consent) -> Result<Authorized, Refusal> {
        match (self.decision, consent) {
            (Decision::Denied, _) => Err(Refusal::Denied {
                reasons: self.reason_line(),
            }),
            (Decision::NeedsConfirm, Consent::None) => Err(Refusal::ConfirmationRequired),
            (Decision::Allowed, _) | (Decision::NeedsConfirm, Consent::User | Consent::Flag) => {
                Ok(Authorized {
                    command: self.command.clone(),
                    dialect: Some(self.dialect),
                })
            }
        }
    }
}

/// What stands behind a request to run a command that needs confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// Nobody was asked.
    None,
    /// The user answered yes to a prompt that showed this command.
    User,
    /// `--yes`, or an approval mode that runs without asking.
    Flag,
}

/// A command line that may be handed to the runner.
///
/// There are two ways to get one, and no third: [`Verdict::authorize`] for
/// anything a model produced, and [`Authorized::user_issued`] for a line the
/// user wrote themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorized {
    command: String,
    /// The grammar the line was classified in; `None` when it was never
    /// classified because the user wrote it.
    dialect: Option<Dialect>,
}

impl Authorized {
    /// For a line that comes from the user's own configuration (a hook) or
    /// keyboard. It skips the policy, so it must never be reached by text a
    /// model, a file or a server produced: every call site is a place where
    /// that has to hold.
    pub fn user_issued(command: impl Into<String>) -> Self {
        Authorized {
            command: command.into(),
            dialect: None,
        }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    /// The grammar the policy read the line in, when it was classified.
    pub fn classified_as(&self) -> Option<Dialect> {
        self.dialect
    }
}

/// Why a command line may not run. The texts are the ones 3.3 printed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("command denied by local policy: {reasons}")]
    Denied { reasons: String },
    #[error("command requires confirmation")]
    ConfirmationRequired,
    /// Never returned by [`Verdict::authorize`]: for the caller that asked
    /// the user and was told no.
    #[error("command confirmation declined")]
    ConfirmationDeclined,
}

impl Refusal {
    /// The status a workflow reports for a command it did not run: 126 for a
    /// policy refusal, 130 when the user declined or could not be asked.
    pub fn exit_code(&self) -> i32 {
        match self {
            Refusal::Denied { .. } => 126,
            Refusal::ConfirmationRequired | Refusal::ConfirmationDeclined => 130,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(command: &str, decision: Decision, reasons: &[&str], read_only: bool) -> Verdict {
        Verdict::new(
            command,
            Dialect::Posix,
            decision,
            reasons.iter().map(|reason| reason.to_string()).collect(),
            read_only,
        )
    }

    #[test]
    fn decision_names_match_the_report_format() {
        for (decision, name) in [
            (Decision::Allowed, "allowed"),
            (Decision::NeedsConfirm, "needs_confirm"),
            (Decision::Denied, "denied"),
        ] {
            assert_eq!(decision.to_string(), name);
            assert_eq!(
                serde_json::to_string(&decision).unwrap(),
                format!("\"{name}\"")
            );
            assert_eq!(Decision::parse(name), Some(decision));
            assert_eq!(
                serde_json::from_str::<Decision>(&format!("\"{name}\"")).unwrap(),
                decision
            );
        }
        assert_eq!(Decision::parse("Allowed"), None);
        assert_eq!(Decision::parse(""), None);
        for spelling in ["\"Allowed\"", "\"needsConfirm\"", "\"needs-confirm\""] {
            assert!(serde_json::from_str::<Decision>(spelling).is_err());
        }
    }

    #[test]
    fn a_verdict_reports_decision_reasons_and_read_only_but_not_the_command() {
        let json = serde_json::to_value(verdict("ls -la", Decision::Allowed, &[], true)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"decision": "allowed", "read_only": true})
        );

        let denied = verdict(
            "sudo rm -rf /",
            Decision::Denied,
            &["recursive delete of /", "runs as root"],
            false,
        );
        let json = serde_json::to_value(&denied).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "decision": "denied",
                "reasons": ["recursive delete of /", "runs as root"],
                "read_only": false
            })
        );
        assert_eq!(denied.reason_line(), "recursive delete of /; runs as root");
        assert_eq!(denied.reasons().len(), 2);
    }

    #[test]
    fn a_verdict_is_bound_to_the_line_and_the_grammar_it_was_reached_for() {
        let push = verdict(
            "git push --force",
            Decision::NeedsConfirm,
            &["rewrites remote history"],
            false,
        );
        assert_eq!(push.command(), "git push --force");
        assert_eq!(push.decision(), Decision::NeedsConfirm);
        assert_eq!(push.dialect(), Dialect::Posix);
        assert_ne!(
            push,
            verdict(
                "git push",
                Decision::NeedsConfirm,
                &["rewrites remote history"],
                false
            )
        );

        let authorized = push.authorize(Consent::User).unwrap();
        assert_eq!(authorized.command(), "git push --force");
        assert_eq!(authorized.classified_as(), Some(Dialect::Posix));
    }

    #[test]
    fn only_an_allowed_verdict_can_be_read_only() {
        assert!(verdict("ls", Decision::Allowed, &[], true).is_read_only());
        assert!(verdict("ls", Decision::Allowed, &[], true).is_allowed());
        assert!(!verdict("touch x", Decision::Allowed, &[], false).is_read_only());
        assert!(verdict("x", Decision::Denied, &["y"], false).is_denied());

        // Whatever the policy passes in, a line that is not allowed never
        // reads as safe, neither through the accessor nor in a report.
        for decision in [Decision::NeedsConfirm, Decision::Denied] {
            let claimed = verdict("rm -rf /", decision, &["recursive delete of /"], true);
            assert!(!claimed.is_read_only());
            assert_eq!(serde_json::to_value(&claimed).unwrap()["read_only"], false);
        }
    }

    #[test]
    fn a_denied_command_is_refused_whatever_the_consent() {
        let denied = verdict("rm -rf /", Decision::Denied, &["a", "b"], false);
        for consent in [Consent::None, Consent::User, Consent::Flag] {
            let refusal = denied.authorize(consent).unwrap_err();
            assert_eq!(
                refusal,
                Refusal::Denied {
                    reasons: "a; b".into()
                }
            );
            assert_eq!(refusal.to_string(), "command denied by local policy: a; b");
            assert_eq!(refusal.exit_code(), 126);
        }
    }

    #[test]
    fn a_command_that_needs_confirmation_runs_only_with_consent() {
        let risky = verdict("git clean -fdx", Decision::NeedsConfirm, &["x"], false);
        let refusal = risky.authorize(Consent::None).unwrap_err();
        assert_eq!(refusal, Refusal::ConfirmationRequired);
        assert_eq!(refusal.to_string(), "command requires confirmation");
        assert_eq!(refusal.exit_code(), 130);
        assert!(risky.authorize(Consent::User).is_ok());
        assert!(risky.authorize(Consent::Flag).is_ok());

        assert_eq!(
            Refusal::ConfirmationDeclined.to_string(),
            "command confirmation declined"
        );
        assert_eq!(Refusal::ConfirmationDeclined.exit_code(), 130);
    }

    #[test]
    fn an_allowed_command_needs_no_consent() {
        let allowed = verdict("ls", Decision::Allowed, &[], true);
        assert_eq!(
            allowed.authorize(Consent::None).unwrap().command(),
            allowed.command()
        );
    }

    #[test]
    fn the_policy_switch_relaxes_confirmation_and_nothing_else() {
        let risky = verdict("git clean -fdx", Decision::NeedsConfirm, &["x"], false).relaxed();
        assert_eq!(risky.decision(), Decision::Allowed);
        assert_eq!(risky.reasons(), ["x"]);
        assert!(!risky.is_read_only());
        assert!(risky.authorize(Consent::None).is_ok());

        let denied = verdict("rm -rf /", Decision::Denied, &["y"], false).relaxed();
        assert!(denied.is_denied());
        assert!(denied.authorize(Consent::Flag).is_err());

        let plain = verdict("ls", Decision::Allowed, &[], true).relaxed();
        assert!(plain.is_read_only());
    }

    #[test]
    fn a_line_the_user_wrote_is_not_tied_to_a_grammar() {
        let hook = Authorized::user_issued("notify-send done");
        assert_eq!(hook.command(), "notify-send done");
        assert_eq!(hook.classified_as(), None);
    }

    #[test]
    fn dialect_names_are_the_fixture_spelling() {
        for (dialect, name) in [
            (Dialect::Posix, "posix"),
            (Dialect::PowerShell, "powershell"),
            (Dialect::Cmd, "cmd"),
        ] {
            assert_eq!(dialect.to_string(), name);
            assert_eq!(
                serde_json::from_str::<Dialect>(&format!("\"{name}\"")).unwrap(),
                dialect
            );
        }
    }
}
