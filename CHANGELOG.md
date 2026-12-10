# Changelog

All notable changes to GPTerminal are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[semantic versioning](https://semver.org/). Notes for 3.x and earlier are on
the [releases page](https://github.com/Cycl0o0/GPTerminal/releases).

## [4.0.0] - 2026-12-10

### Highlights

- GPTerminal is rewritten in Rust: one program for Linux, macOS and Windows on x86_64 and arm64, built from the cargo workspace in `crates/`. Configuration, sessions, memory, usage, templates and shell integration from 3.x carry over.
- `learn` (alias `gptlearn`) teaches a command or a task with a short lesson written for this machine, with exercises you do in a scratch directory and that the lesson checks.
- `gptsh` is a bash-compatible shell with the assistant at the prompt (`?`, `#`, Ctrl+G, `fix`, a guard for dangerous lines), and `gpterminal shell install` makes it the login shell.
- A redesigned interface: one full-screen conversation UI for `chat` and `code`, an inline mode for both, single-key approvals, the same command card everywhere, and colours from the terminal's own palette that respect `NO_COLOR`.
- One local safety policy decides on every command a model proposes, in every command; approval modes mean the same thing everywhere, and a denied command never runs, `--yes` included.
- Providers: OpenAI (Responses API, or Chat Completions on other servers), Anthropic, Gemini and OpenClaw, with current default models, retries, timeouts, reasoning shown as it streams, and usage recorded for every call.

### Breaking changes

- With no terminal to ask on, at end of input or with a closed stdin, every confirmation is answered no unless `--yes` was given. 3.x took end of input as yes in `run`, `vibe`, `fix`, `edit`, `translate` and `commit --apply`.
- `GPTERMINAL_EXEC_POLICY=0` no longer switches the command policy off. It lets commands that need confirmation run without it; denied commands stay denied, and `doctor` warns while it is set.
- `run`, `vibe` and `fix` exit with the status of the command they ran (3.x: 0). A command the policy blocks exits 1 (3.x: 126).
- Declining a confirmation exits 1 in every command (`edit`, `translate`, `commit --apply`, `sessions delete`, `abort`, `memory clear` and the others), and so does `q` in a multi-step run. In `gptdo`, `n` declines one command, the model plans around it, and the run exits 0 if it then completes.
- `gptdo --json` still prints its report, but exits 1 when the run was aborted or a command failed. A command's `exit_code` is the shell's status (128 + n after a signal, 124 at the time limit) instead of -1, and a command that could not start is `ran: false` with an `error`.
- `agent` exits 1 when its plan is declined, when it reaches `--max-steps` without finishing, and when a request needs approval and there is no terminal; 130 when interrupted. 3.x exited 0.
- One-shot `chat` and template runs exit 1 when the answer is incomplete: cut at the token limit, refused, or stopped by the tool-round limit.
- `fix` no longer runs the failed command again by itself. It works from the command and exit status the shell integration records, and asks before running it again (`--rerun` does so without asking). Finding no repair exits 1 (3.x: 0).
- Usage errors exit 2 and suggest the closest command or option: unknown commands, stray arguments, invalid values for `--approval`, `--effort` or `--max-steps` (3.x accepted them silently), `imagine --n` above 10. `setup` and `stats --tui` without a terminal exit 2. `memory delete` of a key that does not exist exits 1.
- Text that starts with a dash needs `--` before it (`gpterminal vibe -- -n ...`); `risk` and `suggest` still take the rest of the line as it is.
- Bare `gpterminal config` shows the configuration, as `config show` does; 3.x printed help.
- `gpterminal shell` (and `gptshell`) is gptsh, which reads each line as bash itself; 3.x ran each line with `$SHELL -c`, so zsh syntax worked there. After a failure gptsh suggests `fix` beside the prompt instead of asking `Apply? [Y/n/i]` after every non-zero exit; `shell_autofix: auto` starts `fix` at once after each failure.
- In gptsh the prefix that asks the model for a command is `#`. 3.x used `!`, which is shell syntax (`! cmd` negates a status, `!x` is history expansion). `?` still asks a question.
- Defaults: `model` is unset and each provider has its own default (`gpt-6.2-sol`, `claude-sonnet-5-5`, `gemini-4-hydrogen`) instead of `gpt-4o-mini` for all. `temperature` (3.x: 0.7) and `max_tokens` (3.x: 8192) are unset unless configured. `image_model` is `gpt-image-2.6-flare` (was `gpt-image-1`), `s2t_model` `gpt-transcribe` (was `gpt-4o-mini-transcribe`), `realtime_model` `gpt-live-transcribe` (was `gpt-realtime`). Values set in config.yaml are kept.
- Commands a model runs stop after 120 seconds (`command_timeout`, 0 for no limit), and the output kept for the model is capped at 60,000 characters. 3.x had no limit.
- MCP tools their server does not mark read-only, saving or deleting a memory, and fetches from this machine or a private network now ask in `default` mode and are refused in `plan` mode. 3.x ran them without asking.
- A switch written `--flag=false` is off but still counts as given for options that conflict: `stats --json=false --tui` is refused.
- `read <file>` is no longer replaced by piped input. A source written like a path that does not exist (`app.log`, `logs/x`) is an error even with piped input; `-` asks about standard input.
- `/revert` is now `/undo` (the old name still works): it puts back the files the assistant last wrote from snapshots taken before each write, instead of running `git checkout`, and takes no path.
- `--session <name>` naming a session of another kind is refused; 3.x overwrote it. `agent --session` also refuses a name that holds a run that can still be resumed, and points to `gpterminal resume`; the name of a finished run can be reused, as in 3.x.
- `translate` into a pipe without `--output` or `--yes` prints the code and writes no file (3.x always asked).
- `update` installs only an archive whose checksum matches the release's `SHA256SUMS`, looks only for the `.tar.gz` asset, and does not replace a development build.
- `serve`: an unknown `approval_mode`, `provider` or `effort` in a prompt is an error (3.x fell back silently); a `chat` session continued through serve stays a chat, with read-only tools (3.x turned it into `code`); `ready.version` is `4.0.0`.
- `sessions show --json` and `resume --export` mask credentials, as every other `--json` output does.
- The agent is no longer asked to end with `[AGENT_DONE]`: a run is complete when the model stops calling tools. The marker is hidden when a resumed 3.x session contains it.
- Most messages are reworded (for example `Error: <path> does not exist` instead of `File not found: <path>`). The lines of `risk`, the report of `eval` and every JSON document keep their 3.x shape.
- `make install` no longer builds: run `make build` first, then `sudo make install`. `make release` is gone; release archives come from the release workflow.

### Added

- `learn` (alias `gptlearn`): a lesson per topic, adapted to the installed tool, the system and the shell; exercises run in a scratch directory after their setup and check commands are shown and approved; `hint`, `skip`, `solution`, `back`, `quit` and `?` questions at the `learn ❯` prompt; `--level`, `--steps`, `--no-practice`, `--list`, `--resume [name]`, `--keep`. Lessons are saved in `learn/` of the configuration directory, with their input history; `--no-practice` only prints the lesson and never saves or replaces one, and a lesson printed into a pipe is saved only where no lesson on the topic is.
- `gptsh` and `gpterminal shell`: a bash-compatible interactive shell, script runner and login shell. `? question` and the `ai` builtin ask the model, `# request` puts a proposed command on the prompt with the policy's verdict, Ctrl+G completes or corrects the line, `fix` repairs the last failed command, `shell_autofix` (`off`, `hint`, `auto`) decides what happens after a failure, and `shell_guard` asks before a typed line the policy would deny. Startup files, history and the prompt are its own, in `shell/` of the configuration directory.
- `gpterminal shell install`, `uninstall` and `status`: make gptsh the login shell after showing every command and trying a login first, undo exactly that, and report the state. A login shell that cannot start becomes the shell it replaced.
- Global options `--provider` and `--color <auto|always|never>`.
- `config get`, `set`, `unset`, `list` and `show` cover every setting; `config set <key>` without a value reads a secret hidden or from standard input; `config show` prints each value's source and the endpoint every provider and media feature uses.
- Settings `anthropic_base_url` (`ANTHROPIC_BASE_URL`), `gemini_base_url` (`GEMINI_BASE_URL`), `openai_api`, `command_timeout`, `mouse`, `shell_guard`, `shell_autofix`, `mcp_allowlist` (beside `GPTERMINAL_MCP_ALLOWLIST`) and `model_prices`. `ANTHROPIC_AUTH_TOKEN` is sent as a bearer token.
- Templates run: `gpterminal <name>` for a template whose name no built-in command has, and `gpterminal template run <name>` for any; `template list` marks the ones a built-in hides.
- `--json` on `risk`, `sessions`, `stats` and `config list`; `update --check --json`; `doctor --online` checks the credential with one model-list request.
- `--yes` on `fix`, `edit`, `translate`, `commit --apply`, one-shot `chat` and `memory clear`; `fix --rerun`; `chat --approval` and `chat --inline`; `code --inline` (`--no-tui` still works).
- Approval prompts offer `?`, which asks the model to explain the command, and `d` to see the whole of a long diff.
- Slash commands shared by the full-screen UI and the inline REPL: `/help`, `/clear`, `/compact`, `/model [id]`, `/effort [level]`, `/approval [mode]`, `/tokens`, `/diff`, `/status`, `/undo`, `/add <path>`, `/save [name]`, `/copy`, `/mcp`, `/quit`.
- Keys in chat and code: Ctrl+O shows what tools were given and returned, Ctrl+T shows the model's reasoning, Ctrl+S saves and Ctrl+N starts a new conversation in both front ends, PgUp/PgDn and the mouse wheel scroll, `@` completes paths, input history for chat (`history_chat`) as for code.
- Chat and code also work on terminals that cannot redraw (`TERM=dumb`, Emacs shell-mode).
- `stats` prints a summary; `stats --tui` opens the dashboard. `resume` without a name offers a list on a terminal.
- `auto_compact` summarises a conversation when it nears the model's context window; `theme` adjusts the few colours that are hard to read on a light or dark background.
- Hooks `pre_tool` and `post_tool` around every tool call (with `GPT_TOOL`), and `GPT_DURATION_MS` after a command.
- MCP: a `timeout` per server (seconds, 120 by default), server error output in `logs/mcp-<server>.log`, protocol revision 2025-06-18 (2024-11-05 and 2025-03-26 accepted).
- `serve`: `approval_request` carries the local `policy` (decision and reasons) and an `action`; `done` carries a `stop_detail` (`max_tokens`, `context_window`, `refusal`, `filtered`, `other`, and `round_cap` for a turn cut by the model-call limit); `usage` and `log` events are sent; `serve --help` lists every request and event; `session_close` ends the conversation the connection keeps for a session.
- `init` output defines `gptlearn` and hands the last command and its exit status to `fix`.
- Ctrl+\ (SIGQUIT) is handled like SIGTERM: the terminal is restored, child processes are stopped, and the exit status is 131.

### Changed

- Every command a model proposes (`run_command`, `execute_code`, `gptdo`, `run`, `vibe`, `fix`, gptsh, `learn`, templates) is classified by one policy before anything else happens. Lines are parsed with a bash grammar (PowerShell and cmd have their own rules), and a line the policy cannot read needs at least confirmation.
- Only a line that provably only inspects state runs without a question in `default` mode. The check reads the arguments: `find` without `-delete` or `-exec`, `rg` without `--pre`, git subcommands that only read, no redirection to a file, no command substitution.
- Approval modes apply in one-shot chat, the conversation UI, code, agent, serve and templates with tools, with one table for all; tools that cannot run in the current mode are not offered to the model.
- Approval prompts take single keys. Enter approves only a command the policy allows as it is; file writes, code, MCP calls, memory changes and fetches of private addresses need `y`. `q` stops the whole run, `n` and Esc decline the one request, Ctrl+C at a prompt is an interruption.
- "Always" is offered only with a stated scope (commands the policy allows, file writes, one MCP tool for the session), never for a command that needs confirmation or a write to a sensitive path.
- No model call is made before an approval prompt: the prompt shows the local verdict and its reasons at once, and `?` asks the model to explain the command when you want it. `risk` keeps its model assessment and adds a `Policy:` line.
- With `--yes`, `agent`, `chat` and `code` still show each approved request, followed by a record such as ``Run it?  yes (`--yes`)``.
- A file write shows its diff before the question; a long diff shows its first 40 rows and `d` shows the rest.
- A turn shows a spinner while the model is awaited, reasoning as one dim line, each tool call as one line with a summary, a running command's current output line, the last lines of a failed command's output, and a closing line with model, tokens, cost and time.
- With standard output not a terminal, only the answer's text goes to standard output, unstyled; prompts read keys from the terminal even when stdin is a pipe.
- Cancelling or failing mid-turn keeps the text that arrived, marked as cancelled or cut off, and the tool rounds that completed.
- Agent commands are shell lines: pipes and globs work, because the policy reads them. The 3.x heuristic that refused arguments looking like paths (it rejected `/api/v1`) is gone; file tools are confined to the working directory after links are resolved.
- Commands for the model run under `$SHELL` when it is bash, zsh, sh, dash or ksh, otherwise bash or sh; on Windows under pwsh, powershell or cmd. The model is told which.
- Secret redaction is redesigned. It no longer rewrites ordinary code and prose (`max_tokens = 4096`, `author: Jane Doe`, `token := getToken()`), and it catches what 3.x missed (`"api_key": "..."` in JSON, `Authorization: Basic ...`). It covers every outbound payload: messages, replayed tool-call arguments, tool results, image and speech prompts. A file write that would put the mask into a file is refused.
- The system context sent to providers no longer includes the host name or user name, names the real operating system and shell, and caches slow probes for a day in `system.json`.
- OpenAI uses the Responses API on api.openai.com and Chat Completions elsewhere (`openai_api` overrides). Anthropic conversations use prompt caching. Reasoning summaries are requested where the API offers them, and reasoning state is sent back to the provider that produced it.
- Every provider retries 408, 409, 429, 5xx and 529 responses and network errors up to 3 times before the first event, honouring `Retry-After` up to 30 s, with a 10 s connect and a 180 s idle timeout. Quick commands (`suggest`, `fix`, `vibe`, `run`, `risk`, `commit`, `explain-diff`) run under a deadline and use at most `low` effort.
- Usage is recorded for failed and cancelled turns, transcription, speech and images, split into input, cached input, cache writes and output. Prices come from a built-in table, `model_prices` adds your own, and a model without a known price is shown as unpriced and does not count toward `cost_limit`. Processes running at once merge their usage instead of overwriting it.
- `setup` is an inline step-by-step flow: provider, server or gateway, credential typed hidden and checked by listing models, model, shell integration. Esc goes back a step, existing values are the defaults, nothing is written before the last step, the rc file is changed only on an explicit `y`, and on macOS bash's line goes to the login file in use.
- `doctor` follows the client's own rules (a keyless local server passes, OpenClaw needs a URL), fails on a config file that does not parse, and adds the checks `endpoints`, `temperature`, `approval_mode`, `permissions`, `state_dir`, `mcp_servers` and `shell_integration`. Its JSON keeps the 3.x shape, check names and exit status.
- `sessions` lists agent runs with their state and step count, names files it cannot read, and `sessions delete` and `abort` are one deletion that asks first (only `y` deletes). `sessions --json rename` and `delete` are usage errors.
- `stats` prints totals, commands, models, days and earlier months in a stable order and marks unpriced calls.
- Costs, token counts and times read the same in every view: `$1.23` with two decimals, and up to six below a dollar for three significant digits (`$0.0123`; 3.x wrote four decimals in `stats` and `config usage`), `12.4k` tokens, `3.4s`, `1m 05s`.
- `memory` keeps at most 200 entries (keys up to 64 characters, values up to 2,000), gives the model at most 8,000 characters of them, refuses an empty key, never overwrites a file it cannot parse, and `memory clear` asks first.
- `update` checks that it can write the install directory before downloading (and prints the `sudo` command to run), takes only the archive member with the exact program name, runs the new program once before installing it, keeps the previous one as `<name>.old`, and renders the release notes.
- `update --check --json` reports `current`, `latest`, `available`, `notes`, `download_url` and `release_url`.
- `resume` of a finished agent or gptdo run says it is complete before printing its summary. Resuming an agent run started with `--yes` runs the commands the policy allows without asking and asks about the rest.
- `read <url>` fetches through the same code as the agent's `fetch_url`: connections go to the addresses that were checked, the same proxy rules apply, the user agent is `GPTerminal (github.com/cycl0o0/GPTerminal)`, and a redirect to another host on this machine or a private network is followed only after you approve that host.
- `read`, `review` and `translate` refuse named pipes, devices and files over 64 MiB; `edit` and `translate` refuse sources over 200,000 characters (or `max_tokens` x 5) before anything is sent.
- `review`, `explain-diff` and `commit` keep git from starting programs a repository's configuration names (filter drivers, external diff, text conversion, the file system monitor).
- `edit` and `translate` replace a symbolic link where the file goes instead of writing through it, and say where it pointed.
- `imagine`, `s2t` and `t2s` check that `--output` can be written before anything is paid for or recorded. Images and speech no longer depend on the chat provider, and work without a key on a custom endpoint.
- `s2t --mic` shows the words not yet final with the elapsed time, keeps what arrived when the last transcript never comes, and uses `--session-model` or `realtime_model`; a 3.x `gpt-realtime` value there is passed over with a note.
- `s2t --translate` says how to switch to the transcribe-then-translate route when OpenAI's translation endpoint is not available.
- `serve`: configuration warnings arrive as `log` events instead of text on standard output; an approval answered before its `approval_request` was sent gets an error; a client that stops reading no longer blocks cancels or signals.
- Unnamed `chat` continues the last unnamed conversation, as 3.x did, and says so (`continuing last chat · ctrl+n for a new one`).
- `/undo` changes nothing when a file the assistant wrote has been edited, deleted or replaced since: it names the files that changed and leaves them as they are, so that what was done to them is not lost.
- `serve` keeps a session's conversation alive between its prompts on a connection, so the model's reasoning state and the provider's cache carry over; a prompt without a `session` is a conversation of its own, as in 3.x.
- `/clear` and Ctrl+N ask before replacing a conversation that has content; `/model <id>` is checked against the provider's model list; `/add` reads regular text files only, up to 500,000 characters.
- The terminal is restored on exit, error, panic and signals, from the full-screen interfaces and the inline front end alike. SIGTERM and SIGHUP save the session first.
- `fix` accepts and ignores extra arguments, which the 3.x PowerShell integration passes.
- `serve --stdio=false` is accepted and ignored, as in 3.x.

### Fixed

- `--model`, `--api-key` and `--api-base-url` take effect; 3.x accepted and ignored them.
- `config`: a config.yaml that does not parse is reported instead of silently replaced by the defaults; an invalid value leaves out only that value, and commands that need no provider still run.
- `config`: a `config.json` or `config.toml` beside config.yaml no longer shadows it; `doctor` warns about them.
- `config`: nested keys keep their case, so an MCP server's `env: {GITHUB_TOKEN: ...}` reaches the server as written.
- `config`: the file is written atomically with mode 0600 from the start, under a lock, keeping unknown keys and key order; a crash or two `config set` at once no longer empties it or loses a change.
- `config set` checks values (ranges, `NaN`, URLs, choices in any letter case), no longer prints secrets back, and shows unset secrets as `(unset)` instead of `****`.
- `config`: an unknown provider name is an error listing the valid ones instead of falling back to OpenAI.
- `config`: `theme`, `auto_compact`, `image_model` and `image_size` take effect.
- Errors are printed once, and progress text and escape codes never go to standard output.
- Cut text no longer splits a UTF-8 character.
- Bare `gpterminal` offers setup only when the selected provider has no usable credential, not whenever the OpenAI key is empty.
- Providers: images given to `read` reach Anthropic and Gemini; 3.x dropped them. OpenClaw, which cannot take images, says so.
- Providers: `temperature` is no longer sent to Anthropic models that reject it, `temperature: 0` is sent where it is accepted, and Anthropic calls with `max_tokens` above 21,333 no longer fail.
- Providers: the Anthropic key is no longer sent to an `api_base_url` left from another provider without a warning; `anthropic_base_url` sets Anthropic's own endpoint.
- Providers: tool schemas reach Anthropic and Gemini whole (enums, nested `required`, schemas without properties); Gemini gets the results of parallel tool calls together and its system prompt as such.
- Providers: model lists report authentication and network errors instead of an empty or invented list, and list chat models only.
- Providers: output cut at the token limit, a refusal or a content filter is shown as such and never stored as the model's text.
- Providers: a stalled request times out instead of freezing the prompt (Ctrl+G included), and retries work for every provider.
- Providers: servers that omit the `index` of streamed tool calls no longer have their calls merged into one, and an empty assistant reply no longer breaks the next request.
- OpenClaw: the token is sent as `auth.token` and the password as `auth.password`; cancel sends `chat.abort`; the session key is kept with the saved session and replaced for a new chat; a silent gateway is detected; one-shot commands and templates put their instructions in the message and say that nothing is to be executed; `config set` no longer prints the token or password back.
- Approvals: answers other than `y` no longer approve a file write or a plan (3.x took anything but `n`), and keys typed before a question appeared no longer answer it, in the full-screen UI, the REPL and gptsh.
- Approvals: `execute_code` shows the code, not a temporary file name; a long command or diff is wrapped and can be scrolled before you answer.
- Tools: commands on the read-only list can no longer delete, write or execute without approval (`find . -name x -delete` ran in `plan` mode in 3.x).
- Tools: `fetch_url` no longer reaches this machine, private networks or link-local metadata addresses without approval, also after a redirect.
- Tools: in `auto-edit`, a write to `.git/config` or another file that configures what gets executed asks, so it cannot be used to run a command unasked.
- Tools: a new file under a linked directory can no longer land outside the working directory, and a dangling link is no longer taken for a new file inside it.
- Tools: a `search_text` pattern that starts with `-` is searched for, not read as an option, and the search no longer leaves the working directory or looks into `.git`.
- Tools: cancelling a turn stops the tool calls still queued in it.
- Tools: `read_file` pages past the first 500,000 bytes and says where it cut; `write_file` can create an empty file; `glob` no longer matches `barfoo.go` for `**/foo.go` and can search `.github/`; Windows paths in commands are no longer mangled.
- Tools: diff headers read `a/<path>` and `b/<path>` (3.x printed `aa/<path>`).
- Policy: `sudo` options, `env`, `command`, `exec`, `nohup`, `nice`, `timeout`, `sh -c`, `bash -c`, `eval` and `ssh host '...'` no longer hide the command they run, and `\shutdown` or a command in `$(...)` is no longer allowed unseen.
- Policy: every stage of a pipeline is checked (`ls | shutdown now`, `curl ... | tee x | sh`).
- Policy: recursive deletes of `~/*`, `$HOME/`, `/Users`, `/usr/local` and spellings such as `/etc/../etc` are denied.
- Policy: secret files are protected from every reader (`grep KEY .env`, `cp .env /tmp/x`, `source .env`, `cat < .env`) and secret variables from `printenv`; names such as `$TOKENIZER` no longer count as secrets.
- Policy: writes to any disk device (`/dev/rdisk0`, `/dev/mmcblk0`), `systemctl reboot`, `newfs`, `diskutil eraseDisk`, `wipefs` and `shred` on a device are denied; `fdisk -l` is allowed.
- Policy: options are read as the program reads them (`chmod --reference=README.md file` is not a recursive chmod; `git -C dir clean -fd` is a clean), and fork bombs are recognised however they are written.
- Policy: lines are read in the grammar of the shell that runs them, with the zsh and ksh expansions bash lacks (`${~x}`, `${(e)x}`, glob qualifiers that run code, `setopt promptsubst`, `${ cmd; }`) judged for the code they run; 3.x read bash and ran under zsh, fish or cmd.
- Runner: a command that could not start (a missing directory or shell) is reported as such instead of as exit -1; a command killed by a signal is told apart from one that never started; output keeps the order it was written in; capture is bounded and a timeout stops the whole process tree.
- Hooks fire for every command a model issues and around every tool call, not only in `gptdo`; they run in the command's directory with `GPT_WORK_DIR` and a 30-second limit, and a failing hook is reported.
- `eval`: a fixture case without a valid `expect` and an empty fixture are errors (exit 2) instead of a pass.
- `risk`: a score of `7.5` or `"7"` is read, and the colour and the level always agree.
- `run`, `vibe`, `fix`: a proposed command in a fenced block of any language is read correctly, and `UNFIXABLE` anywhere in a reply is understood.
- `run`: the output sent back for a correction is capped, so a command with huge output no longer sends all of it.
- `gptdo`: `a` (always) applies only to commands the policy allows, not to ones that need confirmation.
- `gptdo`: a malformed model reply gets one corrective retry instead of ending the run; a batch of blank commands is not taken as progress.
- `gptdo`: progress is saved after each command, so resuming does not run again what already ran; resume returns to the saved directory and keeps the step count and the usage record.
- `gptdo`: a working directory that was removed or cannot be entered is reported for that command, and `cd` works whatever your login shell is (fish included).
- `gptdo --json`: a client that cannot be built still gets a report with the error; a session that could not be saved is reported.
- `fix`: the last command is read correctly from bash history with `HISTFILE` or timestamps, from multi-line zsh entries, from zsh's metafied bytes and from fish's escapes; `HISTFILE`, `ZDOTDIR` and `XDG_DATA_HOME` are honoured; GPTerminal's own commands and aliases are skipped by name, not by prefix.
- `fix`: the request states the real exit status instead of "non-zero".
- `suggest`: a buffer that starts with `-` is completed, not read as options.
- `agent`: a run stopped at its step limit can be resumed, in the directory it was started in; a failed step's completed tool work is saved; an approved plan is saved with the run; the summary is printed once and without the marker; without a terminal the run stops at its first approval instead of spending tokens until the limit.
- `chat`: one-shot chat honours `approval_mode` and has `--approval`.
- `chat`, `code`: the full-screen UI shows its header and can scroll back (3.x's code UI drew two rows past the screen and pinned the view to the bottom), and typing no longer scrolls the transcript.
- `chat`, `code`: text streams as it arrives from every provider, reasoning streams while the model thinks instead of after the answer, and stream events stay in order.
- `chat`, `code`: Ctrl+C and Ctrl+X work while an approval is pending; a resize re-wraps the text; long lines wrap instead of being cut at the edge.
- `chat`, `code`: a rejected command or a command that failed is no longer shown with `✓`.
- `chat`, `code`: `/effort` and `/approval` refuse unknown values instead of reporting them as set; `/compact` summarises the conversation instead of keeping the first 100 bytes of each message.
- `chat`, `code`: MCP servers are available in the interactive chat and in templates, not only in one-shot chat and code.
- `code`: pasted lines and keys after Enter or Ctrl+C are no longer dropped, and Delete and application-mode arrows no longer insert stray characters.
- `code`: the build manifest and the instruction files are found at the repository root, not only in the current directory.
- `edit`: content holding text that looks like a secret is no longer written back as `«REDACTED»`; a reply without content no longer empties the file; a file without a final newline keeps having none.
- `edit`, `translate`, `commit --apply`: with standard output redirected, the diff or message is shown with the question on the terminal.
- `translate`: the file goes where you asked or next to the source, never where the model's reply says, and an existing file is not overwritten without asking.
- `translate`: output into a pipe is byte for byte what `--output` would write.
- `read`: `read <file> <question>` works when stdin is not a terminal; `read <file>` without a question uses a default one; file kind is decided by content, not by the extension.
- `read`, `review`, `explain-diff`: an open but silent stdin no longer hangs them.
- `read`: page text no longer includes scripts and styles, fetches time out, and a PDF extractor that fails is reported with its error instead of as not installed.
- `commit`: standard output holds only the commit message, and the message is no longer damaged by cleaning; large diffs are cut before they are sent.
- `imagine`: image size and model come from the settings, and images count in the usage.
- `s2t`: realtime errors are shown when they happen; the last words are no longer lost when their transcript takes longer than 1.5 s; `--session-model` and `realtime_model` take effect; status text no longer goes to standard output; `--output` is not truncated before recording can start.
- `s2t`: `--format json` and `verbose_json` print the server's JSON, valid whatever the transcript holds; a transcript that could not be saved to `--output` is printed rather than lost.
- `s2t`: `--device` works with sox; a `realtime_url` with a query string works; failed transcription of a turn is reported; a keyless custom `realtime_url` works; handshake errors keep the HTTP status; `--recorder` accepts any letter case, as 3.x did.
- `s2t`, `t2s`: audio spend is recorded and counts toward `cost_limit`; an empty model or voice in the config falls back to the default; the uploaded file name no longer reveals your directories.
- `t2s`: a `gpt-realtime` model refuses an `--output` named for another format and suggests the right extension.
- MCP: responses are matched to their requests, so a notification from the server no longer breaks a call; a failing tool is no longer run twice with a server restart in between.
- MCP: calls time out and can be cancelled; servers start in parallel and one failing server no longer leaks or hides the others.
- MCP: tool names that collide with a built-in or with another server's become `<server>__<tool>`, names are made acceptable to providers, and the tool order is stable.
- MCP: server error output and reconnect notices go to a log file instead of over the full-screen UI or into serve's protocol stream; servers are stopped with their child processes.
- MCP: results that are not text (structured content, resources) and paginated tool lists are handled.
- `sessions`: previews no longer split characters; rows are named after their file, not the name stored inside it; agent sessions show their objective and state; a corrupt file is reported, not skipped silently.
- `resume`: a resumed agent or gptdo run is counted under its command in `stats`.
- `memory`: a corrupt `memory.json` is never overwritten; concurrent writes no longer lose entries; updating a key keeps its creation time and the order is stable.
- `stats`: every model is priced from a table or marked unpriced (3.x charged every unknown model at `gpt-4o-mini` prices); the monthly budget rolls over in a long-running process; the cost warning is no longer printed after every agent step or over full-screen interfaces.
- `stats --tui`: the dashboard scrolls and keeps its title on small terminals; labels are readable on light backgrounds; ties come out in a stable order.
- `doctor`: a keyless OpenAI-compatible server (Ollama) no longer fails; OpenClaw without a URL fails; a config file that does not parse or is shadowed is no longer `ok`.
- `update`: the downloaded program is verified, validated and backed up before it replaces the old one.
- `init`: fish's `fuck` and `gptchat` pass their arguments; the bash Ctrl+G binding is left out in bash 3.2 (the macOS system bash), whose `bind -x` functions can neither read nor set the line, instead of being bound to a key that did nothing; `PROMPT_COMMAND` is no longer extended each time the rc file is read.
- `setup`: choosing a model no longer freezes the later fields, a late model list no longer takes over another step, the existing configuration is loaded, providers no longer get OpenAI's URL or model prefilled, bad keys are no longer hidden behind a fallback model list, and a commented-out integration line no longer counts as installed.
- `serve`: end of input lets the running prompt finish; sessions keep their transcript and kind; a GUI that sends no `session` keeps its conversation; per-request `model`, `provider` and `effort` no longer leak into later requests; a `cwd` that cannot be entered is refused instead of running in the previous directory; `auto_approve` is honoured.
- `serve`: prompts get the project context; a busy prompt gets `done`; `shutdown` cancels and saves the running turn and closes MCP servers; MCP servers are no longer started for every prompt; `config_set` echoes the stored value and masks secrets; errors carry the `request_id`; empty text is refused.
- gptsh (3.x `gpterminal shell`): commands proposed by the model run only when you press Enter on them; `cd build && make`, quoted paths and `cd -` work; a failed `grep` or `test` (status 1) does not offer a fix; your own commands are no longer refused by the model policy; hooks fire for the model's commands you run unchanged.

### Removed

- The Go implementation. GPTerminal is built with cargo from the `crates/` workspace; the 3.3 sources stay in the history at commit `57403d9`.
- The model risk score shown before approval prompts in `run`, `gptdo` and the conversation tools: the local verdict is shown instead, and `?` asks the model on demand.
- `make release`.
