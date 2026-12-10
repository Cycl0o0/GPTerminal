use clap::Args;
use clap::builder::BoolishValueParser;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Serve the agent to a GUI client as NDJSON over stdin and stdout",
    long_about = "Run as a long-lived agent for a GUI client, speaking newline-delimited JSON \
                  (schema version 1) over standard input and output. Diagnostics go to standard \
                  error and never into the protocol stream.\n\n\
                  Requests: prompt (text, session, model, provider, effort, approval_mode, cwd, and \
                  risk: true for the model's risk assessment in approval requests; prompts naming \
                  a session continue it, and a prompt without one is a conversation of its own), \
                  approval_response (approval_id, approved, auto_approve), cancel, config_get (key), \
                  config_set (key, value), config_list, sessions_list, session_resume (session), \
                  session_close (session), models_list, ping, shutdown. The request_id of a request \
                  comes back on every event it leads to.\n\n\
                  Events: ready, session_started, content, thinking, tool_call, tool_result (status \
                  ok, error, denied or canceled), log (a tool's live output, or a notice with level \
                  info, warn or error), approval_request, usage, done (stop_reason complete, \
                  canceled, error or shutdown; stop_detail when the turn ended early: max_tokens, \
                  context_window, refusal, filtered, other or round_cap), error, result, pong.",
    after_help = examples(&["gpterminal serve", "gpterminal serve --stdio"])
)]
pub struct ServeArgs {
    /// Speak over standard input and output, the only transport. GUI
    /// clients pass it; `--stdio=false` is accepted and ignored, as in 3.x.
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_value_t = true,
        default_missing_value = "true",
        hide_possible_values = true,
        value_parser = BoolishValueParser::new()
    )]
    pub stdio: bool,
}
