# GPTerminal

An AI assistant for the terminal: ask, run and fix commands, write and review code.

GPTerminal answers questions about your work, turns a description into a shell
command, repairs the command that just failed, carries out tasks that take
several commands, edits and reviews code, and teaches commands with hands-on
lessons. It also comes as a shell, `gptsh`, with the assistant at the prompt.
A model only ever proposes: every command it writes is checked by a local
policy before anything runs. GPTerminal talks to OpenAI, Anthropic, Google
Gemini, an OpenClaw gateway, or any server with the OpenAI API (Ollama, LM
Studio, a gateway). It runs on Linux, macOS and Windows, on x86_64 and arm64.

## Install

### Release archives

Every release has one archive per system and a `SHA256SUMS` file:

| System | Archive |
| --- | --- |
| Linux x86_64 | `gpterminal-linux-amd64.tar.gz` |
| Linux arm64 | `gpterminal-linux-arm64.tar.gz` |
| macOS Intel | `gpterminal-darwin-amd64.tar.gz` |
| macOS Apple silicon | `gpterminal-darwin-arm64.tar.gz` |
| Windows x86_64 | `gpterminal-windows-amd64.tar.gz` |
| Windows arm64 | `gpterminal-windows-arm64.tar.gz` |

Linux (use the name of your archive):

```sh
curl -LO https://github.com/Cycl0o0/GPTerminal/releases/latest/download/gpterminal-linux-amd64.tar.gz
curl -LO https://github.com/Cycl0o0/GPTerminal/releases/latest/download/SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS
tar xzf gpterminal-linux-amd64.tar.gz
sudo install -m 755 gpterminal-linux-amd64 /usr/local/bin/gpterminal
```

macOS: the same, with `shasum -a 256 --ignore-missing -c SHA256SUMS` for the
check. Without `sudo`, install into `~/.local/bin/gpterminal` and make sure that
directory is on your `PATH`.

Windows (PowerShell): compare the output of
`Get-FileHash gpterminal-windows-amd64.tar.gz` with the archive's line in
`SHA256SUMS`, extract with `tar -xzf gpterminal-windows-amd64.tar.gz`, and move
`gpterminal-windows-amd64.exe` to a directory on your `PATH` as
`gpterminal.exe`.

Already installed, 3.x included: `gpterminal update`. It checks the archive
against the release's `SHA256SUMS`, keeps the previous program as
`<name>.old`, and prints the `sudo` command to run when it cannot write to the
install directory. `gpterminal update --check` only reports whether there is a
newer release.

### From source

Rust 1.95 or later:

```sh
git clone https://github.com/Cycl0o0/GPTerminal.git
cd GPTerminal
cargo install --path crates/gpterminal --locked
```

Or `make build && sudo make install`, which installs
`/usr/local/bin/gpterminal` (set `PREFIX` for another place).

## Set up

```sh
gpterminal setup
```

Setup asks for the provider, the server, the credential (typed hidden and
checked by listing the models), the model, and whether to add the shell
integration to your startup file (the default is no). Esc goes back a step;
nothing is saved before the last one.

The same with `config set`. A key left out of the command line is asked for
without echoing it:

```sh
# OpenAI
gpterminal config set provider openai
gpterminal config set api_key

# Anthropic
gpterminal config set provider anthropic
gpterminal config set anthropic_api_key

# Google Gemini
gpterminal config set provider gemini
gpterminal config set gemini_api_key

# OpenClaw gateway
gpterminal config set provider openclaw
gpterminal config set openclaw_url wss://gateway.example.com
gpterminal config set openclaw_token        # or openclaw_password
gpterminal config set openclaw_agent main   # optional

# A local OpenAI-compatible server, such as Ollama: no key needed
gpterminal config set provider openai
gpterminal config set api_base_url http://localhost:11434/v1
gpterminal config models                    # the models the server offers
gpterminal config set model <id>
```

Keys can also come from `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` and
`GEMINI_API_KEY`. With `model` unset, each provider uses its own default:
`gpt-6.2-sol`, `claude-sonnet-5-5`, `gemini-4-hydrogen`. `model` is one setting
for every provider, so after switching providers run
`gpterminal config unset model` or set a model of the new one.
`gpterminal config show` prints what is in effect and where each value comes
from; `gpterminal doctor` checks that it works.

### Shell integration

```sh
eval "$(gpterminal init bash)"                      # in ~/.bashrc
eval "$(gpterminal init zsh)"                       # in ~/.zshrc
gpterminal init fish | source                       # in ~/.config/fish/config.fish
gpterminal init powershell | Out-String | Invoke-Expression   # in $PROFILE
```

It defines short aliases (`gptchat`, `gptdo`, `vibe`, `risk`, `gptlearn` and
others), `fuck`, which hands the last command and its exit status to
`gpterminal fix`, and Ctrl+G, which completes or corrects the line being typed.
In bash, Ctrl+G needs bash 4 or later: bash 3.2, the system bash of macOS,
cannot hand the line to it, so it is not bound there.
`gpterminal completion <shell>` prints a completion script.

## Use

`gpterminal --help` lists the commands by group, and
`gpterminal <command> --help` shows a command's options with examples
(`gpterminal help suggest` for `suggest`, which reads everything after its
name as the line to complete). The
sections below follow the same groups and show only what is needed to start.

### Ask

**chat** opens a conversation, or answers once when given a question or piped
input:

```sh
gpterminal chat
gpterminal chat "summarize this stack trace"
cat server.log | gpterminal chat "what are the recurring failures?"
```

On a terminal the conversation is full screen; `--inline` (or `tui: off`)
keeps it in the scrollback instead. The assistant can read the working
directory; anything that changes a file or runs a command follows the approval
mode (`--approval`, see [Safety model](#safety-model)). An unnamed chat
continues the last unnamed one; `--session <name>` keeps a named one.

In the conversation, chat and `code` alike: Enter sends, Alt+Enter or Ctrl+J
starts a new line, Esc cancels the running turn and keeps what arrived, Ctrl+C
cancels, then clears the input, then quits on a second press. PgUp and PgDn
scroll, Ctrl+O shows what tools were given and returned, Ctrl+T shows the
model's reasoning, Ctrl+S saves the session and Ctrl+N starts a new one. `@`
completes paths. `/` opens the commands: `/help`, `/clear`, `/compact`,
`/model`, `/effort`, `/approval`, `/tokens`, `/diff`, `/status`, `/undo` (puts
back the files the assistant last wrote), `/add`, `/save`, `/copy`, `/mcp`,
`/quit`. `/model` and `/effort` change the session only.

**learn** (also `gptlearn`) teaches a command or a task with a short lesson
written for this machine: the installed version of the tool, this system and
this shell. Each step explains, shows an example and gives an exercise that
you do in a scratch directory, and the lesson checks it:

```text
$ gpterminal learn tar
using local docs: man tar · macOS 26.3 · zsh · brew

Pack and unpack files with tar
  You will put a directory into a compressed archive, list what is inside, and get it back out.

Step 1 of 2 · Create an archive

  -c creates an archive, -z compresses it with gzip, and -f names the file. -f takes the next word
  as the name, so it comes last.

  $ tar -czf notes.tar.gz notes/
  notes/ packed into notes.tar.gz

· the exercise is set up with
  $ mkdir -p docs
  $ printf 'hello\n' > docs/readme.txt
· an attempt is checked with
  $ tar -tzf backup.tar.gz | grep -q 'docs/readme.txt'
  Run them in the practice directory?  yes

Try it  Create a gzip archive named backup.tar.gz that holds the docs directory.
        hint · skip · solution · ? ask a question · quit

learn ❯ tar -czf docs backup.tar.gz
tar: Failed to open 'docs'
· exit status 1
✗ not yet
  `-f` takes the next word as the archive name, so put it right before backup.tar.gz.
learn ❯ ? why -z

  -z runs the archive through gzip, so the file is smaller. Leave it out and you get a plain .tar.

learn ❯ tar -czf backup.tar.gz docs
✓ correct
· press enter for the next step
```

At the `learn ❯` prompt, what you type runs in the practice directory, except
the lesson's own words: `hint`, `skip`, `solution`, `back`, `quit` (or `exit`),
and `?` followed by a question for the tutor. Commands that set up or check an
exercise are shown and run only after you agree, and never when they would
reach outside the practice directory or the safety policy blocks them. The
directory is removed at the end unless you pass `--keep`.

Lessons are saved in `~/.config/gpterminal/learn/`. `quit` keeps your place:

```text
learn ❯ quit
· progress saved; continue with `gpterminal learn --resume gzip`
```

`gpterminal learn --list` shows the saved lessons and their progress, and
`gpterminal learn --resume` continues the latest unfinished one. `--level`
(beginner, intermediate, advanced) and `--steps` shape the lesson;
`--no-practice` prints it as a document.

### Run commands

**vibe** turns a description into one command, shows it with the policy's
verdict and runs it once you agree. Into a pipe it only prints the command.

```text
$ gpterminal vibe "find files larger than 100 MB"
  Lists files under the working directory larger than 100 MB.
  $ find . -type f -size +100M
  risk  allowed, read-only
  Run it?  [Y] yes  [n] no  [e] edit  [?] explain
```

```sh
cmd=$(gpterminal vibe "count lines of Rust code")
```

**run** does the same for a request, then offers a corrected command if the
first one fails. It exits with the status of the command that ran.

**fix** (`fuck` with the shell integration) repairs the last command that
failed. It does not run the failed command again unless you agree or pass
`--rerun`:

```text
$ fuck
· last command, exit status 128
  $ git push
  risk  allowed
  Run it again to see the error?  no
  The branch had no upstream to push to.
  $ git push --set-upstream origin main
  risk  allowed
  Run it?  [Y] yes  [n] no  [e] edit  [?] explain
```

**gptdo** (also `do`) carries out a request as a sequence of commands and asks
before each one: `y` runs it, `n` skips it and the model plans another way,
`a` runs the allowed commands of this run without asking, `?` explains the
command, `q` stops the run. `--session <name>` lets an interrupted run be
resumed. `--json` asks nothing: it runs what the policy allows, leaves out
what needs confirmation (unless `--yes` is given too) and prints a report.

```sh
gpterminal gptdo "set up a Python virtualenv and install requests"
gpterminal gptdo --json "list the five largest files" > report.json
```

**agent** works on an objective with tools (reading, searching, editing files,
running commands) until it is done. `--plan` writes a plan and asks before
doing anything, `--max-steps` caps the model calls (50 by default),
`--session <name>` makes the run resumable.

```sh
gpterminal agent --plan --session migrate "move the config loader to serde"
```

**risk** shows what the local policy decides about a command and the model's
advisory assessment of it. Nothing is run.

```text
$ gpterminal risk rm -rf ./build
Evaluating risk of: rm -rf ./build
Policy: needs_confirm (recursive force delete: rm -rf ./build)

Risk Score: 8/10 [DANGER]
Deletes the build directory and everything in it, without asking.

Risks:
  • files cannot be recovered
  • a wrong path deletes the wrong tree
```

**suggest** completes or corrects a command line; it is what Ctrl+G calls.

**shell** starts `gptsh`, described next.

### The shell: gptsh

`gptsh` is a bash-compatible shell with the assistant at the prompt. It reads
bash syntax, runs your scripts and startup files, keeps its own history, and
can be your login shell. It is the same program as `gpterminal`, under another
name.

```text
~/project main ❯ ? how do I list what is in a tar file
tar -t lists an archive's members; add -v for sizes and dates.
~/project main ❯ # pack the logs directory
Packs the logs directory into logs.tar.gz.
allowed
~/project main ❯ tar -czf logs.tar.gz logs
~/project main ❯ gti status
gptsh: command not found: gti
~/project main ❯ fix                                                                      ✗ 127  fix
gti is a misspelling of git.
allowed, read-only
~/project main ❯ git status
```

- `? question` asks the model and shows the answer. `ai question` does the
  same as a command, so it can be piped or redirected.
- `# request` asks for one command and puts it on the prompt with the policy's
  verdict. Nothing runs until you press Enter on it; you can edit it first.
- Ctrl+G completes or corrects the line being typed.
- `fix` repairs the last command that failed. After a failure, the
  `shell_autofix` setting decides whether `fix` is suggested on the right of
  the prompt (`hint`, the default), run at once (`auto`), or not mentioned
  (`off`).
- The guard: a line you type that the policy would never let a model run is
  shown with the reason and runs only if you answer `y`. Turn it off with
  `gpterminal config set shell_guard false`. It never applies to `-c`, scripts
  or piped input.

```text
~/project main ❯ mkfs.ext4 /dev/sdz9
! this line is one a model would never be allowed to run: disk-formatting command: mkfs.ext4
  /dev/sdz9
  Run it anyway?  no
```

Try it with `gpterminal shell`; `exit` (or `quit`) returns to your shell.
`gpterminal shell -c 'command'` and `gpterminal shell script.sh` run like
`bash -c` and `bash script.sh`.

**As the login shell.** `gpterminal shell install` shows every command it will
run, then asks `Make gptsh your login shell?`. With `<dir>` the directory your
`PATH` finds `gpterminal` in, the commands are:

```text
  $ ln -sf <dir>/gpterminal <dir>/gptsh
  $ sudo sh -c 'echo <dir>/gptsh >> /etc/shells'
  $ chsh -s <dir>/gptsh
```

Before changing anything it starts `gptsh` once as a login shell with your
startup files, and it stops if that fails. It records the shell it replaces in
`~/.config/gpterminal/shell/state.json`, and writes
`~/.config/gpterminal/shell/profile` and `shell/rc` from what your current
shell exports and its aliases, leaving out names that look like credentials.

`gpterminal shell uninstall` undoes exactly what the install did and restores
the previous login shell. `gpterminal shell status` reports the login shell,
the link and the startup files in use. If `gptsh` cannot start at login, it
becomes the shell it replaced (or `/bin/sh`), so you can still log in. From
another terminal, `chsh -s /bin/zsh` (your previous shell) puts things back by
hand.

**Startup files.** A login shell reads `/etc/profile`, then the first of
`~/.bash_profile`, `~/.bash_login`, `~/.profile`, then
`~/.config/gpterminal/shell/profile`. An interactive shell reads
`~/.config/gpterminal/shell/rc`, and `~/.bashrc` only if that file sources it.
History is kept in `~/.config/gpterminal/shell/history`.

**Limitations.** The interpreter is [brush](https://github.com/reubeno/brush),
and it does not yet do everything bash does. Scripts with a `#!` line are not
affected: the kernel runs them with their own interpreter. The main gaps:

- A job started with `&` runs inside the shell: `$!` is empty and `kill %n`,
  `fg` and `wait <pid>` do not work on it. Ctrl+Z followed by `bg` does work.
- Signal traps such as `trap '...' INT` are never delivered. `EXIT`, `ERR` and
  `DEBUG` traps work.
- A subshell runs inside the same process: `umask` and `ulimit` set in
  `( ... )` leak out, and `$BASHPID` equals `$$`.
- `while :; do echo x; done | head -n 1` spins until interrupted instead of
  ending on SIGPIPE.
- A here-document larger than 64 KiB blocks the shell.
- Missing: namerefs (`declare -n`), `select`, `coproc`, `exec {fd}>file`,
  recursive `**`, `wait -n`, `disown`, `read -e`, `history -r` and
  `printf '%(...)T'`. `${#s}` counts bytes, and a command substitution whose
  output is not UTF-8 fails.
- On Windows the shell is a preview: no job control and no `exec`.

The complete list is in [crates/shell/README.md](crates/shell/README.md).

### Code

**code** opens a coding session in the current project, in the same interface
as chat. The assistant is told about the repository, the build manifest and
the project's instructions for assistants (the first of `AGENTS.md`,
`CLAUDE.md`, `GPTERMINAL.md`, `.cursorrules`, `.windsurfrules`), reads and
searches the code, proposes edits as diffs and runs commands, within the
approval mode.

```sh
gpterminal code --session myproject
gpterminal code --approval auto-edit --effort high
```

The other commands work on one thing at a time:

```sh
gpterminal edit src/config.rs "read the port from the PORT variable"   # shows the diff, then asks
gpterminal review                                  # the working tree's diff; --staged, or a file
git diff main...feature | gpterminal review
gpterminal commit --conventional --apply           # writes the message, asks, commits
git commit -m "$(gpterminal commit)"
gpterminal explain-diff --staged src/
gpterminal translate utils.go rust --output utils.rs
```

`review` never writes to disk, changes git or runs a command.

### Files and media

```sh
gpterminal read ./server.log "summarize the main errors"
gpterminal read ./diagram.png "describe this image"
gpterminal read https://example.com/docs "summarize this page"
cat server.log | gpterminal read "summarize the main failures"
gpterminal imagine --n 2 --size 1536x1024 --output art/ a tidy desk seen from above
gpterminal s2t interview.mp3 --format srt --output interview.srt
gpterminal s2t --mic --output notes.txt
gpterminal t2s --voice cedar --format wav --output hello.wav hello there
```

`read` takes text files, images and PDFs, and asks before following a
redirect to another host on this machine or a private network. Images and
speech use `api_key` and the `image_base_url`, `s2t_base_url`, `t2s_base_url`
and `realtime_url` settings, whatever the chat provider is. `s2t --mic` records
through a program it finds: `pw-record`, `parec`, `arecord`, `ffmpeg` or `sox`
on Linux, `sox` or `ffmpeg` on macOS, `ffmpeg` on Windows; `--recorder` picks
one.

### Sessions and memory

Chat, code, agent and gptdo runs given a `--session <name>` are saved, and so
is the last unnamed chat.

```sh
gpterminal sessions                     # the saved sessions; --json for scripts
gpterminal sessions show refactor-logging --markdown
gpterminal resume                       # pick from a list
gpterminal resume refactor-logging --export > session.json
gpterminal abort refactor-logging       # delete it so it cannot be resumed
gpterminal memory set editor I use neovim with the default keymap
gpterminal stats                        # this month's usage and cost; --tui for the dashboard
```

What `memory` holds is given to chat, code and agent in every conversation.

### Setup and maintenance

`setup`, `config`, `doctor`, `init` and `completion` are described above.

**template** turns a prompt into a command of your own.
`gpterminal template create explain` writes a starter file,
`~/.config/gpterminal/templates/explain.yaml`, to edit:

```yaml
name: explain
description: "A custom template"
system_prompt: |
  You are a helpful assistant.
  Respond clearly and concisely.
input_mode: args
variables:
  style: "concise"
stream: true
use_tools: false
```

`gpterminal explain recursion` runs it; `gpterminal template run <name>` runs
one whose name a built-in command takes, and `template list` marks those.

**eval** runs the safety policy against its regression suite, or against your
own cases with `--fixture`. **serve** speaks to GUI clients (see
[Scripting](#scripting)). **update** and **version** do what they say.

## Safety model

The model proposes; a local policy decides. Every command a model writes, in
every command, the shell and the serve protocol included, is parsed and
classified before anything happens:

- `allowed`: may run. A line that provably only inspects state (`ls`,
  `git status`, `find` without `-delete` or `-exec`, no redirection to a file)
  is also `read-only`.
- `needs_confirm`: runs only after you say yes, or with `--yes`.
- `denied`: never runs, whatever the mode, `--yes` included. `rm -rf /`,
  `curl ... | sh`, writes to a disk device, disk formatting, shutdown, fork
  bombs.

A line the policy cannot read is at least `needs_confirm`. Prompts take a
single key, and Enter never approves a file write or a command that needs
confirmation. End of input, a closed stdin, or no terminal to ask on answers
no unless you passed `--yes`.

The approval mode (`approval_mode`, or `--approval` on chat, code and agent)
says what tools may do without asking:

| Action | `plan` | `default` | `auto-edit` | `yolo` |
| --- | --- | --- | --- | --- |
| Read and search files, web search, fetch a public page | runs | runs | runs | runs |
| Read-only command | runs | runs | runs | runs |
| Other allowed command | refused | asks | asks | runs |
| Command that needs confirmation | refused | asks (default no) | asks (default no) | runs |
| Denied command | refused | refused | refused | refused |
| Write or edit a file | refused | asks | runs | runs |
| Write to `.git/`, `.env*`, shell startup files and similar | refused | asks | asks | runs |
| Run code (`execute_code`) | refused | asks, showing the code | asks, showing the code | runs |
| MCP tool its server marks read-only | runs | runs | runs | runs |
| Other MCP tool | refused | asks | asks | runs |
| Save or delete a memory | refused | asks | runs | runs |
| Fetch from this machine or a private network | refused | asks, per host | asks, per host | runs |

"Always" is offered only with a stated scope: allowed commands, file writes,
one MCP tool. `--yes` turns "asks" into "runs" for one invocation and never
touches `denied`.

Also:

- Secrets (API keys, tokens, private keys, credentials in URLs and
  assignments) are masked before text is sent to a provider and in JSON output
  and logs. What you see in your own terminal is not masked. A file write that
  would put the mask into a file is refused.
- File tools stay inside the working directory, after following links, and
  never write through a link.
- Commands a model runs stop after 120 seconds (`command_timeout`), with the
  whole process tree; their output is capped at 60,000 characters.
- Hooks run your own commands around each command and tool call (see
  [Configuration](#configuration)).
- `gpterminal doctor` checks the configuration and these switches;
  `gpterminal eval` runs the policy's regression suite (243 cases).

Environment switches:

| Variable | Effect |
| --- | --- |
| `GPTERMINAL_EXEC_POLICY=0` | Commands that need confirmation run without it. Denied commands stay denied. `doctor` warns. |
| `GPTERMINAL_REDACT=0` | Secrets reach the provider unmasked. `doctor` warns. |
| `GPTERMINAL_MCP_ALLOWLIST` | Comma-separated commands MCP servers may be started with (also the `mcp_allowlist` setting). |
| `GPTERMINAL_CONFIG_DIR` | Use another directory than `~/.config/gpterminal`. |
| `NO_COLOR`, `CLICOLOR_FORCE=1` | No colour; colour even into a pipe. `--color` does the same per command. |

`0`, `false`, `off` and `no` all switch the first two off.

## Configuration

Settings live in `~/.config/gpterminal/config.yaml` on every system (mode
0600; `GPTERMINAL_CONFIG_DIR` moves the whole directory). A command-line
option wins over the environment, which wins over the file.
`gpterminal config list` shows every setting:

| Key | Default | Environment | Meaning |
| --- | --- | --- | --- |
| `provider` | `openai` | `GPTERMINAL_PROVIDER` | `openai`, `anthropic`, `gemini` or `openclaw` |
| `model` | by provider | `GPTERMINAL_MODEL`, `OPENAI_MODEL` | Chat model |
| `temperature` | unset | | 0 to 2, sent only where the model accepts it |
| `max_tokens` | unset | | Cap on visible output tokens per reply |
| `effort` | `none` | `GPTERMINAL_EFFORT` | Reasoning effort: `none`, `minimal`, `low`, `medium`, `high`, `max` |
| `approval_mode` | `default` | `GPTERMINAL_APPROVAL_MODE` | `plan`, `default`, `auto-edit`, `yolo` |
| `theme` | `auto` | `GPTERMINAL_THEME` | Terminal background the colours are tuned for: `auto`, `dark`, `light` |
| `tui` | `auto` | `GPTERMINAL_TUI` | Full-screen interface for chat and code: `auto`, `on`, `off` |
| `max_tool_rounds` | `0` | `GPTERMINAL_MAX_TOOL_ROUNDS` | Tool rounds per turn (0 = 200) |
| `auto_compact` | `false` | | Summarise the conversation when the context window fills up |
| `cost_limit` | `0` | | Monthly cost limit in USD (0 = none) |
| `warn_threshold` | `80` | | Warn at this percentage of the cost limit |
| `api_base_url` | `https://api.openai.com/v1` | `OPENAI_API_BASE_URL` | OpenAI or OpenAI-compatible API |
| `api_key` | | `OPENAI_API_KEY` | OpenAI API key |
| `anthropic_api_key` | | `ANTHROPIC_API_KEY` | Anthropic API key |
| `gemini_api_key` | | `GEMINI_API_KEY` | Gemini API key |
| `image_model` | `gpt-image-2.6-flare` | | Image generation model |
| `image_size` | `1024x1024` | | Image size |
| `anthropic_base_url` | | `ANTHROPIC_BASE_URL` | Anthropic API or a compatible gateway |
| `gemini_base_url` | | `GEMINI_BASE_URL` | Gemini API |
| `openai_api` | `auto` | | `responses`, `chat`, or `auto` (Responses for api.openai.com, Chat Completions elsewhere) |
| `image_base_url` | `api_base_url` | | Image generation endpoint |
| `s2t_model` | `gpt-transcribe` | | Speech-to-text model |
| `s2t_base_url` | `api_base_url` | | Speech-to-text endpoint |
| `t2s_model` | `gpt-4o-mini-tts` | | Text-to-speech model |
| `t2s_voice` | `marin` | | Text-to-speech voice |
| `t2s_base_url` | `api_base_url` | | Text-to-speech endpoint |
| `realtime_model` | `gpt-live-transcribe` | | Live transcription model |
| `realtime_url` | from `api_base_url` | | WebSocket URL for live transcription |
| `openclaw_url` | | `OPENCLAW_URL` | OpenClaw gateway URL |
| `openclaw_token` | | `OPENCLAW_TOKEN` | OpenClaw gateway token |
| `openclaw_agent` | | `OPENCLAW_AGENT` | OpenClaw agent name |
| `openclaw_password` | | `OPENCLAW_PASSWORD` | OpenClaw password |
| `command_timeout` | `120` | | Seconds a command run for the model may take (0 = no limit) |
| `mouse` | `true` | | Scroll the full-screen interface with the mouse wheel |
| `shell_guard` | `true` | | Ask before gptsh runs a typed command the policy would deny |
| `shell_autofix` | `hint` | | What gptsh does when a command fails: `off`, `hint`, `auto` |
| `mcp_allowlist` | | `GPTERMINAL_MCP_ALLOWLIST` | Commands MCP servers may be started with (empty = any) |
| `mcp_servers` | | | MCP servers to start |
| `hooks` | | | Commands to run around commands and tools |
| `model_prices` | | | Prices per million tokens for models missing from the built-in table |

`ANTHROPIC_AUTH_TOKEN` is sent as a bearer token to Anthropic or a gateway in
front of it.

Files in `~/.config/gpterminal`: `config.yaml`, `sessions/`, `memory.json`,
`usage.json`, `templates/`, `learn/`, `shell/` (gptsh's rc, profile and
history), `chat_history.json` (the unnamed chat), `history_chat` and
`history_code` (input history), `logs/` (MCP servers' error output) and
`system.json` (a cache of system details, refreshed daily).

**MCP servers** give chat, code and agent more tools:

```yaml
mcp_servers:
  filesystem:
    command: npx
    args: ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    timeout: 60          # seconds per call; 120 when left out
  github:
    command: npx
    args: ["-y", "@modelcontextprotocol/server-github"]
    env:
      GITHUB_TOKEN: "ghp_..."
mcp_allowlist: [npx, uvx]
```

**Hooks** run around every command a model issues (`pre_command`,
`post_command`) and every tool call (`pre_tool`, `post_tool`), in the
command's directory, for at most 30 seconds. They cannot block anything; a
failing hook is reported.

```yaml
hooks:
  pre_command:
    - command: 'echo "running: $GPT_COMMAND" >> ~/gpt-commands.log'
  post_command:
    - command: 'echo "done: exit $GPT_EXIT_CODE in $GPT_DURATION_MS ms" >> ~/gpt-commands.log'
```

Hooks get `GPT_EVENT`, `GPT_COMMAND`, `GPT_WORK_DIR`, `GPT_TOOL` (tool hooks),
and after the command `GPT_EXIT_CODE` and `GPT_DURATION_MS`.

**Templates** are YAML files in `~/.config/gpterminal/templates/` (see
[template](#setup-and-maintenance)).

## Scripting

Results go to standard output; progress, prompts and diagnostics go to
standard error. Into a pipe there is no colour, no spinner and no prompt, and
`--json` output is the only thing on standard output.

`--json` is available on `doctor`, `eval`, `gptdo`, `risk`, `sessions` (the
list), `sessions show`, `stats`, `config list` and `update --check`, and
`resume --export` prints a session as JSON. Credentials are masked in all of
them. `s2t --format json` prints the transcript as the server's JSON.

```text
$ gpterminal risk --json rm -rf ./build
{
  "command": "rm -rf ./build",
  "policy": {
    "decision": "needs_confirm",
    "reasons": [
      "recursive force delete: rm -rf ./build"
    ]
  },
  "risk": {
    "score": 8,
    "level": "danger",
    "summary": "Deletes the build directory and everything in it, without asking.",
    "risks": [
      "files cannot be recovered",
      "a wrong path deletes the wrong tree"
    ]
  }
}
```

Exit status:

| Status | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Failure, a declined confirmation, or `q` in a multi-step run |
| 2 | Usage error: unknown command or option, missing argument |
| 130 | Interrupted with Ctrl+C (128 + the signal number for other signals) |
| the command's | `run`, `vibe` and `fix` exit with the status of the command they ran |

`doctor` exits 1 when a required check fails (warnings do not count); `eval`
exits 1 when a case fails and 2 when the fixture cannot be used; `gptdo --json`
exits 1 when the run was aborted or a command failed.

Piped input is read as context by `chat`, `read`, `review`, `explain-diff`,
`risk`, `vibe` and templates; a file or a question given on the command line
wins. Text that starts with a dash needs `--` before it
(`gpterminal vibe -- -n ...`), except after `risk` and `suggest`, which take
the rest of the line as it is.

`gpterminal serve` runs the agent for a GUI client: newline-delimited JSON
over standard input and output, with requests for prompts, approvals,
cancellation, settings and sessions. `gpterminal serve --help` lists every
request and event.

```text
$ printf '{"type":"ping","request_id":"1"}\n' | gpterminal serve
{"type":"ready","schema_version":1,"version":"4.0.0"}
{"type":"pong","request_id":"1"}
```

## Upgrading from 3.x

Carried over as they are: `config.yaml` (unknown keys are kept, and a
`config.yml` is read when there is no `config.yaml`), saved sessions,
`memory.json`, `usage.json`, templates, and the `gpterminal init` lines in your
startup files. Completion scripts installed by 3.x keep working until you
regenerate them. Sessions written by 4.0 stay readable by 3.x.

What can surprise you:

- Without a terminal, end of input or a closed stdin answers no. Pass `--yes`
  where a script relied on 3.x taking that as yes.
- `GPTERMINAL_EXEC_POLICY=0` no longer switches the policy off; denied
  commands stay denied.
- `run`, `vibe` and `fix` exit with the status of the command they ran;
  declining exits 1; `gptdo --json` exits 1 when the run was aborted or a
  command failed; usage errors exit 2.
- In gptsh, `#` asks for a command (3.x used `!`, which is shell syntax).
- `model` now defaults by provider, and `temperature` and `max_tokens` are
  unset by default. Values in your `config.yaml` are kept.
- MCP tools and memory changes ask in `default` mode, like file writes.
- `/revert` is now `/undo`, which puts back the files from snapshots taken
  before each write instead of running `git checkout`.
- A switch given as `--flag=false` is off, but still counts as given where two
  options conflict.

The full list is in [CHANGELOG.md](CHANGELOG.md).

## Author

Made by [@Cycl0o0](https://github.com/cycl0o0)

## License

GNU Affero General Public License v3.0; see [LICENSE](LICENSE).
