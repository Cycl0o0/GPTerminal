# gpterminal-shell

`gptsh`: GPTerminal as a shell. A bash-compatible interpreter with its own
line editor, in the same executable as the rest of GPTerminal, able to be a
login shell.

The interpreter is [brush](https://github.com/reubeno/brush) (`brush-core`,
`brush-parser`, `brush-builtins`), taken unmodified. The line editor is
[reedline](https://github.com/nushell/reedline). Everything between them is
this crate.

## Starting it

| Invocation | What runs |
| --- | --- |
| `gptsh`, `gpterminal shell` | the interactive shell, when standard input and standard error are terminals |
| `gptsh -c 'command' [name [argument ...]]` | the command, with `$0` and `$1` and on |
| `gptsh script [argument ...]` | the script |
| `gptsh` with commands on standard input, `gptsh -s [argument ...]` | the commands |

Options, as in bash: `-l` / `--login` (also a leading `-` in `argv[0]`), `-i`,
`--norc`, `--noprofile`, and the `set` flags `-e -u -x -v -f -n`. Single
letters combine (`-lc`).

A shell that reads no terminal loads no settings and prints nothing of its
own.

## Startup files

- A login shell reads `/etc/profile`, then the first of `~/.bash_profile`,
  `~/.bash_login`, `~/.profile`, then `<config dir>/shell/profile`.
- An interactive shell reads `<config dir>/shell/rc`. It does not read
  `~/.bashrc` unless that file sources it.
- A shell that is neither reads the file `BASH_ENV` names, as bash does.
- History is kept in `<config dir>/shell/history`, written after every line,
  readable by its owner only. A `HISTFILE` inherited from another shell is
  not used by an interactive shell (it is that shell's file); one set in a
  startup file is. A shell that reads no terminal passes `HISTFILE` on
  untouched.
- `--noprofile` and `--norc` skip the respective files. A file that fails
  says so and the shell goes on. A file with a syntax error applies up to
  the error. Ctrl-C abandons a file that hangs.
- Under macOS Terminal.app, `/etc/profile` would move the history to one
  file per window. The shell sets `SHELL_SESSION_HISTORY=0`, that file's own
  switch, unless the variable is already set.

`<config dir>` is `~/.config/gpterminal`, or `GPTERMINAL_CONFIG_DIR`.

## The prompt

Without a `PS1` of the user's own: the working directory, the git branch,
and `❯`, which is red after a failed command. On the right, the duration of a
command that took two seconds or more and the status of one that failed.

A `PS1` set in the user's startup files or at the prompt is used instead,
with `PS0`, `PS2` and `PROMPT_COMMAND`. What the system-wide profile assigns
(macOS gives every bash `\h:\W \u\$`) does not count as the user's. If `PS1`
cannot be expanded the shell says why once and shows its own prompt.

## At the prompt

- Aliases expand as in bash, while the line is read: values with pipes and
  lists, aliases of aliases, a trailing blank, and inside `$( )`, backticks
  and `<( )`. Inside a function defined elsewhere, an `eval` or a sourced
  file they are substituted when the command runs, as plain words. A line
  that names an alias in quotes or with a backslash (`\ls`) runs without
  that alias, in the functions it calls too.
- `!!` and `!$` are replaced on Enter and the line is shown again before it
  runs. Not inside single quotes or after a backslash; when a line has
  both a quoted and an unquoted one, neither is replaced.
- Ctrl-C stops the whole line: loops, lists, functions, a pipeline with all
  its stages, a `read`.
- Terminal modes a line set on purpose stay (`stty -ixon`); modes a program
  left behind by dying do not. The rule: after a line that succeeded and
  left the terminal with canonical input, echo and the signal keys, its
  modes are kept; after any other line the earlier ones are put back.
- `quit` is an alias of `exit`.
- A terminal that hangs up ends the shell with status 129, after the
  history is saved and SIGHUP has gone to every job and program the shell
  started.

## Extending a session

`run` and `run_as_gptsh` take a function that builds an `Extensions` value
for a session on a terminal:

- `Extensions::line_hook`: a `LineHook` sees each typed line before it runs,
  as typed and with its aliases written out, and may let it run, put other
  text in the edit buffer instead, or deal with the line itself, with or
  without an exit status for it. `LineHook::claims` says which lines are
  the hook's own and not shell code, so that `? what's this` is handed over
  on Enter instead of waiting for a closing quote. The hook is told what
  each line did afterwards, except the line that ends the shell.
- `Extensions::builtin`: a `HostBuiltin` is a builtin like the engine's own.
- `Extensions::key`: a key at the prompt that may replace the text being
  edited.

`Session` gives them the lines that ran with their statuses, the working
directory, a way to fill the next prompt's buffer, a note for the right
prompt, and notice of Ctrl-C. `examples/gptsh.rs` uses one of each.

`run` may be called from anywhere, inside an async runtime too: the shell
runs on a thread of its own and the call returns when it has ended.

## What the engine does not do

These are limits of the interpreter, not choices. Scripts with a `#!` line
are unaffected: the kernel runs them with their own interpreter.

Jobs and signals:

- A job started with `&` runs inside the shell process. `$!` is empty, the
  job is announced as `<pid unknown>`, and `kill %n`, `fg` and `wait <pid>`
  do not work on it. Ctrl-Z followed by `bg` does work, because that job is a
  real process.
- A shell that reads no terminal therefore treats its `&` jobs in two ways
  when it ends. A job that is one program, or programs joined by pipes
  (`server &`), is left running, as under bash. Any other job
  (`(sleep 1; touch done) &`, a function, a loop) lives in the shell, which
  waits for it: `gptsh -c 'while :; do work; done &'` does not return.
- Signal traps are stored but never delivered: `trap '...' INT` has no
  effect. `EXIT`, `ERR` and `DEBUG` traps work.
- A subshell is a copy inside the same process: `umask` and `ulimit` set in
  `( ... )` leak out, and `$BASHPID` equals `$$`.
- A stage of a pipeline that is shell code ignores a reader that has gone:
  `while :; do echo x; done | head -n 1` prints its line and then spins
  until it is interrupted, where bash ends the loop with SIGPIPE.
- A here-document or here-string larger than a pipe holds (64 KiB on Linux
  and macOS) blocks the shell for good: the body is written before the
  command that would read it has started. Ctrl-C does not get it back.
- `break` or `continue` outside a loop ends the script that contains it,
  and the scripts that sourced it, silently and with status 0.

The language:

- Namerefs (`declare -n`), `select`, `coproc`, `exec {fd}>file` and recursive
  `**` are missing, as are a few builtin options (`wait -n`, `disown`,
  `read -e`, `history -r`) and `printf '%(...)T'`.
- Text is Unicode. `${#s}` counts bytes, not characters. A command
  substitution whose output is not UTF-8 fails (`invalid utf-8`), a script
  file with such a byte is refused, and an environment variable whose name
  or value is not UTF-8 is not passed on.
- Commands nest 1000 levels deep at most (`( ( ( ... ) ) )`, `if` in `if`),
  and substitutions 32. Deeper text is refused with a message; text that
  reaches the engine through `eval` or `source` is only held by the size of
  the stack.
- A `set -u` failure exits with status 1, not 127. Assigning `SECONDS` has
  no effect. `bind` has no effect. `\!` in `PS1` is not supported.

At the prompt:

- A line is stopped by Ctrl-C through a hook the shell runs before every
  command (the DEBUG trap). A command that exits with status 130 without
  having been interrupted therefore also ends the line it is on. `set -x`
  shows the hook as `+ __gptsh_tick` before each command, `trap -p DEBUG`
  shows it around the user's own trap, and a function that reads
  `PIPESTATUS` in its first command finds the hook's status there.
- After a line that ended with status 130, `PIPESTATUS` reads `0` on the
  next line. `$?` is kept.
- `COLUMNS` and `LINES` follow the window, but a resize while a program has
  the terminal reaches them one command late: the first command after the
  program is expanded with the old size.
- A completion function that waits for a program or for input is given up
  after five seconds, and what it started is ended. One that loops without
  ever starting a program cannot be stopped: the engine runs no trap inside
  a completion function.
- Keys typed ahead while a command runs go through the terminal's own line
  editing, and the line editor drops what follows a Ctrl-C in the same
  burst of input.

On Windows the shell is a preview: no job control, no `exec`, and no
`kill`, `suspend`, `ulimit` or `umask` builtins. It has only been
type-checked there.

When a login shell cannot start it becomes the shell it replaced (recorded
by `shell install`), or `/bin/sh`: the process is replaced, so whatever
started the login shell waits for and signals that other shell. On Windows,
where a process cannot be replaced, the other shell runs as a child and its
status is returned.

## Layout

- `engine.rs` and `engine/`: the only code that names an engine type.
- `startup.rs`: options, startup files, `-c`, scripts, standard input, and
  what a login shell does when it cannot start.
- `interactive/`: the loop, the editor and its helpers, the prompt, alias
  expansion, interruption, the terminal and signals.
- `builtins.rs`: the shell's own builtins.
