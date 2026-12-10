//! `gpterminal init <shell>`: the text a shell evaluates at startup.
//!
//! It defines the aliases of [`integration::ALIASES`], binds Ctrl+G to
//! `gpterminal suggest`, and records the last command with its exit status
//! so that `fuck` can hand both to `gpterminal fix`. Standard output carries
//! shell code and nothing else; rc files written for 3.x evaluate it as they
//! always did.
//!
//! What differs from the 3.3 scripts: every fish function forwards its
//! arguments; bash binds the key only where `bind -x` can see the edit
//! buffer (version 4 and later, interactive shells); bash's `PROMPT_COMMAND`
//! is extended once however often the script is evaluated, is not exported,
//! and stays an array when it is one; the PowerShell text is one statement
//! per line with no blank lines, because the documented
//! `| Invoke-Expression` evaluates each line by itself.

use std::cell::LazyCell;
use std::fmt::Write as _;
use std::process::ExitCode;

use clap::CommandFactory as _;
use gpterminal_core::integration::{self, BINARY, ShellAlias};
use gpterminal_core::system::SHELL_VAR;
use gpterminal_ui::Term;

use crate::cli::Cli;
use crate::cli::init::{InitArgs, ShellKind};

/// Set by `fuck` for `gpterminal fix`: the command line that just failed.
pub const LAST_COMMAND_VAR: &str = "GPTERMINAL_LAST_COMMAND";
/// Set by `fuck` for `gpterminal fix`: the exit status of that command, in
/// decimal. `0` means the last command succeeded.
pub const LAST_STATUS_VAR: &str = "GPTERMINAL_LAST_STATUS";

/// The alias whose target needs the last command; every other alias is a
/// plain shorthand.
const FIX: &str = "fix";

const HEADER: &str = "# GPTerminal shell integration";
const FIX_COMMENT: &str = "# `fuck` hands the last command and its exit status to `gpterminal fix`";
const SUGGEST_COMMENT: &str = "# Inline AI suggestion via Ctrl+G";

pub fn run(term: &Term, args: &InitArgs) -> anyhow::Result<ExitCode> {
    // Only fish asks for descriptions; the other shells, which run this at
    // every start, do not pay for building the command tree.
    let tree = LazyCell::new(Cli::command);
    let text = script(args.shell, |subcommand| {
        tree.find_subcommand(subcommand)
            .and_then(clap::Command::get_about)
            .map(ToString::to_string)
            .unwrap_or_default()
    });
    term.out().raw_bytes(text.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

/// The integration for `shell`. `about` gives the one-line description of a
/// subcommand, which fish shows for the functions.
pub fn script(shell: ShellKind, about: impl Fn(&str) -> String) -> String {
    match shell {
        ShellKind::Bash => bash(),
        ShellKind::Zsh => zsh(),
        ShellKind::Fish => fish(about),
        ShellKind::PowerShell => powershell(),
    }
}

fn shorthands() -> impl Iterator<Item = &'static ShellAlias> {
    integration::ALIASES
        .iter()
        .filter(|alias| alias.subcommand != FIX)
}

fn fix_aliases() -> impl Iterator<Item = &'static ShellAlias> {
    integration::ALIASES
        .iter()
        .filter(|alias| alias.subcommand == FIX)
}

/// The `alias` lines bash and zsh share.
fn posix_aliases(script: &mut String) {
    for alias in shorthands() {
        let _ = writeln!(
            script,
            "alias {}='{BINARY} {}'",
            alias.name, alias.subcommand
        );
    }
}

/// `fuck` for bash and zsh. An alias of the same name (3.x defined one)
/// would be expanded where the function is defined, so it goes first; where
/// there is none `unalias` fails, which must not end a shell that evaluates
/// its startup file under `set -e`.
fn posix_fix_functions(script: &mut String) {
    for alias in fix_aliases() {
        let name = alias.name;
        let _ = write!(
            script,
            "unalias {name} 2>/dev/null || true\n\
             function {name} {{\n\
             \x20 {LAST_COMMAND_VAR}=\"${{_gpterminal_last_command-}}\" {LAST_STATUS_VAR}=\"${{_gpterminal_last_status-}}\" {BINARY} {FIX} \"$@\"\n\
             }}\n"
        );
    }
}

fn bash() -> String {
    let mut script = format!("{HEADER}\nexport {SHELL_VAR}=bash\n");
    posix_aliases(&mut script);
    // bash has no hook that sees the command line, so the newest history
    // entry stands in for it (`history 1`; `fc -ln -1` inside a command
    // substitution skips one entry, taking the newest for its own command
    // line). That entry is the command that failed only if the command added
    // it: one kept out of the history (a leading space under `ignorespace`,
    // `HISTIGNORE`, `set +o history`) leaves an older command there, which
    // did not fail and must not be handed to `fix`. So the entry is read at
    // every prompt, number included, and passed on only when it is not the
    // one the previous prompt saw. A repeat that `ignoredups` drops looks the
    // same and is not passed either; `HISTCMD` would spare the subshell but
    // is always 1 here in bash 3.2. What precedes the command in the entry
    // is its number, a `*` or a space, and one space.
    // `$?` is the status of the command typed only while the hook runs
    // first. A startup file that puts something in front of it later (the
    // common `PROMPT_COMMAND="history -a; $PROMPT_COMMAND"`) would hand
    // `fix` that command's status instead, so then neither status nor
    // command is passed on, which sends `fix` to the history file, and the
    // hook moves itself back to the front for the next prompt. In the
    // string form its name elsewhere becomes `:`, which does nothing.
    // `history -a` keeps the history file current for a `fix` that is
    // started without this hook; without a history file it would print an
    // error at every prompt.
    let _ = write!(
        script,
        "\n{FIX_COMMENT}\n\
         _gpterminal_precmd() {{\n\
         \x20 _gpterminal_last_status=$?\n\
         \x20 local entry status=$_gpterminal_last_status\n\
         \x20 entry=\"$(HISTTIMEFORMAT='' builtin history 1 2>/dev/null)\"\n\
         \x20 if [[ \"${{PROMPT_COMMAND[0]-}}\" != _gpterminal_precmd* ]]; then\n\
         \x20   unset _gpterminal_last_status _gpterminal_last_command\n\
         \x20   _gpterminal_first\n\
         \x20 elif [ \"$status\" -ne 0 ] && [ -n \"${{_gpterminal_history_entry+seen}}\" ] && [ \"$entry\" != \"$_gpterminal_history_entry\" ]; then\n\
         \x20   _gpterminal_last_command=\"${{entry#*[0-9][* ] }}\"\n\
         \x20 else\n\
         \x20   _gpterminal_last_command=\n\
         \x20 fi\n\
         \x20 _gpterminal_history_entry=\"$entry\"\n\
         \x20 if [ -n \"${{HISTFILE-}}\" ]; then builtin history -a; fi\n\
         \x20 return \"$status\"\n\
         }}\n\
         _gpterminal_first() {{\n\
         \x20 if [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \"declare -a\"* ]]; then\n\
         \x20   local entry\n\
         \x20   local -a others=()\n\
         \x20   for entry in \"${{PROMPT_COMMAND[@]}}\"; do\n\
         \x20     if [[ \"$entry\" != _gpterminal_precmd ]]; then others+=(\"${{entry//_gpterminal_precmd/:}}\"); fi\n\
         \x20   done\n\
         \x20   PROMPT_COMMAND=(_gpterminal_precmd ${{others[@]+\"${{others[@]}}\"}})\n\
         \x20 else\n\
         \x20   local others=\"${{PROMPT_COMMAND-}}\"\n\
         \x20   others=\"${{others//_gpterminal_precmd/:}}\"\n\
         \x20   PROMPT_COMMAND=\"_gpterminal_precmd${{others:+;$others}}\"\n\
         \x20 fi\n\
         }}\n"
    );
    posix_fix_functions(&mut script);
    script.push_str(
        "if [[ \"${PROMPT_COMMAND[*]-}\" != *_gpterminal_precmd* ]]; then\n\
         \x20 _gpterminal_first\n\
         fi\n",
    );
    // `bind -x` hands the edit buffer over in READLINE_LINE from bash 4 on;
    // in 3.2 (the macOS system bash) the function would see an empty line.
    // Outside an interactive shell `bind` only prints a warning.
    let _ = write!(
        script,
        "\n{SUGGEST_COMMENT}\n\
         _gpterminal_suggest() {{\n\
         \x20 local buf=\"$READLINE_LINE\"\n\
         \x20 if [ -z \"$buf\" ]; then return; fi\n\
         \x20 local result\n\
         \x20 result=\"$({BINARY} suggest \"$buf\" 2>/dev/null)\"\n\
         \x20 if [ -n \"$result\" ]; then\n\
         \x20   READLINE_LINE=\"$result\"\n\
         \x20   READLINE_POINT=${{#result}}\n\
         \x20 fi\n\
         }}\n\
         # Needs bash 4 or later: bash 3.2 cannot hand the line to the function.\n\
         if [[ $- == *i* ]] && [ \"${{BASH_VERSINFO[0]:-0}}\" -ge 4 ]; then\n\
         \x20 bind -x '\"\\C-g\":\"_gpterminal_suggest\"'\n\
         fi\n"
    );
    script
}

fn zsh() -> String {
    let mut script = format!("{HEADER}\nexport {SHELL_VAR}=zsh\n");
    posix_aliases(&mut script);
    // `preexec` also runs for `fuck` itself, before the function does, so
    // the command being started is kept apart and becomes "the last
    // command" only once it has finished.
    let _ = write!(
        script,
        "\n{FIX_COMMENT}\n\
         _gpterminal_preexec() {{\n\
         \x20 _gpterminal_running=\"${{1:-$3}}\"\n\
         }}\n\
         _gpterminal_precmd() {{\n\
         \x20 _gpterminal_last_status=$?\n\
         \x20 _gpterminal_last_command=\"${{_gpterminal_running-}}\"\n\
         }}\n"
    );
    posix_fix_functions(&mut script);
    // The history file is kept current for a `fix` started without the
    // hook. SHARE_HISTORY already writes every command and must not be
    // combined with INC_APPEND_HISTORY.
    script.push_str(
        "autoload -Uz add-zsh-hook\n\
         add-zsh-hook preexec _gpterminal_preexec\n\
         add-zsh-hook precmd _gpterminal_precmd\n\
         [[ -o sharehistory ]] || setopt INC_APPEND_HISTORY\n",
    );
    let _ = write!(
        script,
        "\n{SUGGEST_COMMENT}\n\
         _gpterminal_suggest() {{\n\
         \x20 local buf=\"$BUFFER\"\n\
         \x20 if [[ -z \"$buf\" ]]; then return; fi\n\
         \x20 local result\n\
         \x20 result=\"$({BINARY} suggest \"$buf\" 2>/dev/null)\"\n\
         \x20 if [[ -n \"$result\" ]]; then\n\
         \x20   BUFFER=\"$result\"\n\
         \x20   CURSOR=${{#result}}\n\
         \x20 fi\n\
         }}\n\
         if [[ -o interactive ]]; then\n\
         \x20 zle -N _gpterminal_suggest\n\
         \x20 bindkey '^G' _gpterminal_suggest\n\
         fi\n"
    );
    script
}

fn fish(about: impl Fn(&str) -> String) -> String {
    let mut script = format!("{HEADER}\nset -gx {SHELL_VAR} fish\n");
    for alias in &integration::ALIASES {
        let description = format!("GPTerminal: {}", about(alias.subcommand))
            .replace('\\', "\\\\")
            .replace('\'', "\\'");
        let _ = writeln!(
            script,
            "function {} --description '{description}'",
            alias.name
        );
        if alias.subcommand == FIX {
            let _ = writeln!(
                script,
                "    set -lx {LAST_COMMAND_VAR} $_gpterminal_last_command\n    set -lx {LAST_STATUS_VAR} $_gpterminal_last_status"
            );
        }
        let _ = writeln!(script, "    {BINARY} {} $argv\nend", alias.subcommand);
    }
    let _ = write!(
        script,
        "\n{FIX_COMMENT}\n\
         function _gpterminal_postexec --on-event fish_postexec\n\
         \x20   set -g _gpterminal_last_status $status\n\
         \x20   set -g _gpterminal_last_command $argv[1]\n\
         end\n\
         \n{SUGGEST_COMMENT}\n\
         function _gpterminal_suggest\n\
         \x20   set -l buf (commandline)\n\
         \x20   if test -z \"$buf\"; return; end\n\
         \x20   set -l result ({BINARY} suggest \"$buf\" 2>/dev/null)\n\
         \x20   if test -n \"$result\"\n\
         \x20       commandline -r \"$result\"\n\
         \x20       commandline -C (string length \"$result\")\n\
         \x20   end\n\
         end\n\
         bind \\cg _gpterminal_suggest\n"
    );
    script
}

fn powershell() -> String {
    let mut script = format!("{HEADER}\n$env:{SHELL_VAR} = 'powershell'\n");
    for alias in &integration::ALIASES {
        let name = alias.name;
        if alias.subcommand == FIX {
            // `$?` and `$LASTEXITCODE` still describe the command before
            // this one, and the history does not hold `fuck` itself yet.
            let _ = writeln!(
                script,
                "function {name} {{ $ok = $?; $code = $global:LASTEXITCODE; $last = Get-History -Count 1; \
                 $env:{LAST_COMMAND_VAR} = if ($last) {{ $last.CommandLine }} else {{ '' }}; \
                 $env:{LAST_STATUS_VAR} = if ($ok) {{ '0' }} elseif ($code) {{ \"$code\" }} else {{ '1' }}; \
                 try {{ {BINARY} {FIX} $args }} finally {{ $env:{LAST_COMMAND_VAR} = $null; $env:{LAST_STATUS_VAR} = $null }} }}"
            );
        } else {
            let _ = writeln!(
                script,
                "function {name} {{ {BINARY} {} $args }}",
                alias.subcommand
            );
        }
    }
    let _ = writeln!(
        script,
        "{SUGGEST_COMMENT}\n\
         if (Get-Command Set-PSReadLineKeyHandler -ErrorAction SilentlyContinue) {{ \
         Set-PSReadLineKeyHandler -Chord 'Ctrl+g' -ScriptBlock {{ \
         $line = $null; $cursor = $null; \
         [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor); \
         if ([string]::IsNullOrWhiteSpace($line)) {{ return }}; \
         $result = {BINARY} suggest $line 2>$null; \
         if ($result) {{ \
         [Microsoft.PowerShell.PSConsoleReadLine]::RevertLine(); \
         [Microsoft.PowerShell.PSConsoleReadLine]::Insert(($result | Out-String).Trim()) }} }} }}"
    );
    script
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum as _;

    use super::*;

    fn text(shell: ShellKind) -> String {
        script(shell, |subcommand| format!("about {subcommand}"))
    }

    #[test]
    fn every_shell_defines_every_alias_for_its_subcommand() {
        for &shell in ShellKind::value_variants() {
            let text = text(shell);
            for alias in &integration::ALIASES {
                let ShellAlias { name, subcommand } = *alias;
                let defined = match shell {
                    ShellKind::Bash | ShellKind::Zsh if subcommand == FIX => {
                        text.contains(&format!("function {name} {{\n"))
                            && text.contains("gpterminal fix \"$@\"\n}\n")
                    }
                    ShellKind::Bash | ShellKind::Zsh => {
                        text.contains(&format!("alias {name}='gpterminal {subcommand}'\n"))
                    }
                    ShellKind::Fish => {
                        text.contains(&format!("function {name} --description "))
                            && text.contains(&format!("    gpterminal {subcommand} $argv\nend\n"))
                    }
                    ShellKind::PowerShell if subcommand == FIX => {
                        text.contains(&format!("function {name} {{ $ok = $?;"))
                            && text.contains("try { gpterminal fix $args }")
                    }
                    ShellKind::PowerShell => text.contains(&format!(
                        "function {name} {{ gpterminal {subcommand} $args }}\n"
                    )),
                };
                assert!(defined, "{name} is not defined for {shell:?} in:\n{text}");
            }
        }
    }

    #[test]
    fn every_shell_names_itself_and_keeps_the_suggest_binding() {
        let expectations = [
            (
                ShellKind::Bash,
                "export GPTERMINAL_SHELL=bash\n",
                "bind -x '\"\\C-g\":\"_gpterminal_suggest\"'",
            ),
            (
                ShellKind::Zsh,
                "export GPTERMINAL_SHELL=zsh\n",
                "bindkey '^G' _gpterminal_suggest",
            ),
            (
                ShellKind::Fish,
                "set -gx GPTERMINAL_SHELL fish\n",
                "bind \\cg _gpterminal_suggest",
            ),
            (
                ShellKind::PowerShell,
                "$env:GPTERMINAL_SHELL = 'powershell'\n",
                "Set-PSReadLineKeyHandler -Chord 'Ctrl+g'",
            ),
        ];
        for (shell, names_itself, binding) in expectations {
            let text = text(shell);
            assert!(text.starts_with("# GPTerminal shell integration\n"));
            assert!(text.contains(names_itself), "{shell:?}");
            assert!(text.contains(binding), "{shell:?}");
            assert!(text.contains("_gpterminal_suggest") || shell == ShellKind::PowerShell);
            assert!(text.ends_with('\n') && !text.ends_with("\n\n"));
        }
    }

    #[test]
    fn the_buffer_reaches_suggest_as_one_argument_and_errors_stay_out_of_it() {
        assert!(
            text(ShellKind::Bash).contains("result=\"$(gpterminal suggest \"$buf\" 2>/dev/null)\"")
        );
        assert!(
            text(ShellKind::Zsh).contains("result=\"$(gpterminal suggest \"$buf\" 2>/dev/null)\"")
        );
        assert!(
            text(ShellKind::Fish)
                .contains("set -l result (gpterminal suggest \"$buf\" 2>/dev/null)")
        );
        assert!(text(ShellKind::PowerShell).contains("$result = gpterminal suggest $line 2>$null"));
    }

    #[test]
    fn fix_gets_the_last_command_and_status_in_every_shell() {
        for &shell in ShellKind::value_variants() {
            let text = text(shell);
            assert!(text.contains(LAST_COMMAND_VAR), "{shell:?}");
            assert!(text.contains(LAST_STATUS_VAR), "{shell:?}");
        }
        assert!(text(ShellKind::Fish).contains("--on-event fish_postexec"));
        assert!(text(ShellKind::Zsh).contains("add-zsh-hook precmd _gpterminal_precmd"));
    }

    #[test]
    fn every_fish_function_forwards_its_arguments() {
        let text = text(ShellKind::Fish);
        let bodies = text.matches("$argv\nend\n").count();
        assert_eq!(bodies, integration::ALIASES.len());
        assert!(text.contains("    gpterminal fix $argv\nend\n"));
        assert!(text.contains("    gpterminal chat $argv\nend\n"));
    }

    #[test]
    fn fish_descriptions_are_quoted_safely() {
        let text = script(ShellKind::Fish, |_| "it's a \\ test".to_string());
        assert!(text.contains("--description 'GPTerminal: it\\'s a \\\\ test'\n"));
    }

    #[test]
    fn bash_extends_the_prompt_command_once_and_does_not_export_it() {
        let text = text(ShellKind::Bash);
        assert!(text.contains("if [[ \"${PROMPT_COMMAND[*]-}\" != *_gpterminal_precmd* ]]; then"));
        assert!(!text.contains("export PROMPT_COMMAND"));
        assert!(text.contains("[ \"${BASH_VERSINFO[0]:-0}\" -ge 4 ]"));
    }

    #[test]
    fn powershell_is_one_statement_per_line_without_blank_lines() {
        let text = text(ShellKind::PowerShell);
        for line in text.lines() {
            assert!(!line.trim().is_empty(), "blank line in:\n{text}");
            let opened = line.matches('{').count();
            let closed = line.matches('}').count();
            assert_eq!(opened, closed, "unbalanced braces in: {line}");
        }
        assert_eq!(text.lines().count(), integration::ALIASES.len() + 4);
    }
}
