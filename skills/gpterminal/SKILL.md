# GPTerminal — OpenClaw Skill

GPTerminal is an AI assistant for the terminal. Deployed as an OpenClaw skill,
it gives the agent commands it can run on the user's machine. Every command a
model proposes through GPTerminal is checked by GPTerminal's local safety
policy first, and a command the policy denies never runs.

## Available Commands

These work without a terminal, which is how an agent runs them:

| Command | What it does |
|---------|--------------|
| `gpterminal chat "<question>"` | Answers once; piped input is added as context: `cat file \| gpterminal chat "summarize"` |
| `gpterminal vibe "<description>"` | Prints one shell command for the description; with `--yes` it also runs it, unless the policy denies it |
| `gpterminal gptdo --json "<request>"` | Carries out a request as a sequence of commands (also `do`) and prints a JSON report; without `--yes` it runs only the commands the policy allows |
| `gpterminal risk --json <command>` | The policy's decision (`allowed`, `needs_confirm`, `denied`) with its reasons, and the model's advisory assessment; nothing is run |
| `gpterminal review [file]` | Reviews the working tree's git diff, `--staged`, a file, or a piped diff; never writes or runs anything |
| `gpterminal explain-diff [path...]` | Explains the git diff in plain language |
| `gpterminal commit [--conventional]` | Prints a commit message for the staged changes |
| `gpterminal read <file or url> "<question>"` | Answers a question about a text file, an image, a PDF or a web page |
| `gpterminal suggest <command line>` | Prints the command line completed or corrected |
| `gpterminal doctor --json` | Checks the configuration and the safety switches |

`gpterminal code`, `chat` without a question, `learn`, `shell` and `setup`
are interactive and need a terminal.

## Usage Notes

- Commands work in the current directory.
- Without a terminal, every confirmation is answered no unless `--yes` is
  given; `--yes` never runs a denied command.
- Results go to standard output; progress and errors go to standard error.
  With `--json`, the JSON document is the only thing on standard output.
- Exit status: 0 success, 1 failure or a declined confirmation, 2 usage error.
  `vibe --yes` exits with the status of the command it ran; `gptdo --json`
  exits 1 when the run was aborted or a command failed; `doctor` exits 1 when a
  required check fails.
- Configuration is stored in `~/.config/gpterminal/config.yaml`
  (`GPTERMINAL_CONFIG_DIR` moves it); `gpterminal config show` prints what is
  in effect.

## Deployment

Copy this directory (`skills/gpterminal/`) to your OpenClaw server's skills
directory, or reference it from your agent configuration. Ensure `gpterminal`
is installed and accessible in `$PATH` on the machine where the skill runs.
