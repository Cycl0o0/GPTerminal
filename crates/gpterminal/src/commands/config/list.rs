use std::process::ExitCode;

use gpterminal_core::settings::{Entry, Source};
use serde::Serialize;

use super::{UNSET, caution_about_ignored_file};
use crate::cli::config::ListArgs;
use crate::context::Ctx;

/// The widest the value column is padded to. A longer value pushes its own
/// description to the right instead of every other line's.
const MAX_VALUE_COLUMN: usize = 28;

pub fn run(ctx: &Ctx, args: &ListArgs) -> anyhow::Result<ExitCode> {
    caution_about_ignored_file(ctx)?;
    let entries = ctx.settings.entries();
    let out = ctx.term.out();
    if args.json {
        let listed: Vec<Listed> = entries.iter().map(Listed::from).collect();
        crate::json::print(&out, &listed)?;
    } else {
        for line in lines(&entries) {
            out.line(line)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// One line per setting in the shape 3.x printed, which scripts read:
/// `key = value  description [choice|choice]`.
fn lines(entries: &[Entry]) -> Vec<String> {
    let width = |text: &str| text.chars().count();
    let key_column = entries
        .iter()
        .map(|entry| width(entry.key.name))
        .max()
        .unwrap_or(0);
    let value_column = entries
        .iter()
        .map(|entry| width(entry.value.as_deref().unwrap_or(UNSET)))
        .filter(|&value| value <= MAX_VALUE_COLUMN)
        .max()
        .unwrap_or(0);
    entries
        .iter()
        .map(|entry| {
            let value = entry.value.as_deref().unwrap_or(UNSET);
            let mut line = format!(
                "{:<key_column$} = {value:<value_column$}  {}",
                entry.key.name, entry.key.description
            );
            let choices = entry.key.choices();
            if !choices.is_empty() {
                line.push_str(&format!(" [{}]", choices.join("|")));
            }
            line
        })
        .collect()
}

/// A setting in `config list --json`. `key`, `value`, `desc` and `enum` are
/// the fields GUI clients know from the serve protocol's `config_list`;
/// `source` and `secret` are additions.
#[derive(Debug, Serialize)]
struct Listed {
    key: &'static str,
    /// As text, masked for a secret, empty when unset.
    value: String,
    desc: &'static str,
    #[serde(rename = "enum")]
    choices: Option<&'static [&'static str]>,
    /// `default`, `file`, `env:<VARIABLE>`, `flag` or `session`.
    source: String,
    secret: bool,
}

impl From<&Entry> for Listed {
    fn from(entry: &Entry) -> Listed {
        let choices = entry.key.choices();
        Listed {
            key: entry.key.name,
            value: entry.value.clone().unwrap_or_default(),
            desc: entry.key.description,
            choices: (!choices.is_empty()).then_some(choices),
            source: match entry.source {
                Source::Default => "default".to_string(),
                Source::File => "file".to_string(),
                Source::Env(variable) => format!("env:{variable}"),
                Source::Flag => "flag".to_string(),
                Source::Session => "session".to_string(),
            },
            secret: entry.key.is_secret(),
        }
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::{Overrides, Settings};
    use gpterminal_core::{MapEnv, Paths};

    use super::*;

    fn entries(env: MapEnv) -> Vec<Entry> {
        let home = tempfile::tempdir().expect("tempdir");
        Settings::load(&Paths::at(home.path()), &env, &Overrides::default())
            .expect("settings")
            .entries()
    }

    #[test]
    fn lines_keep_the_3x_shape_with_aligned_columns() {
        let lines = lines(&entries(MapEnv::new()));
        // The columns are as wide as the longest key (`anthropic_base_url`)
        // and the longest default (`https://api.openai.com/v1`).
        assert_eq!(
            lines[0],
            format!(
                "{:<18} = {:<25}  AI provider [openai|anthropic|gemini|openclaw]",
                "provider", "openai"
            )
        );
        let equals: Vec<_> = lines.iter().map(|line| line.find(" = ")).collect();
        assert!(equals.iter().all(|at| *at == equals[0]), "{lines:#?}");
    }

    #[test]
    fn an_unset_secret_says_unset_and_a_set_one_is_masked() {
        let unset = lines(&entries(MapEnv::new()));
        let line = unset
            .iter()
            .find(|line| line.starts_with("api_key "))
            .expect("api_key is listed");
        assert!(line.contains("= (unset) "), "{line}");

        let key = "sk-test-0123456789abcdefghij";
        let set = lines(&entries(MapEnv::new().with("OPENAI_API_KEY", key)));
        let line = set
            .iter()
            .find(|line| line.starts_with("api_key "))
            .expect("api_key is listed");
        assert!(line.contains("= sk-t...ghij "), "{line}");
        assert!(!set.join("\n").contains(key));
    }

    #[test]
    fn a_long_value_does_not_widen_the_column_for_the_others() {
        let long = format!("http://{}.example/v1", "a".repeat(60));
        let lines = lines(&entries(MapEnv::new().with("OPENAI_API_BASE_URL", &long)));
        let base_url = lines
            .iter()
            .find(|line| line.starts_with("api_base_url "))
            .expect("listed");
        assert!(
            base_url.contains(&format!("= {long}  Base URL")),
            "{base_url}"
        );
        assert!(lines[0].contains("= openai   "), "{}", lines[0]);
        assert!(lines[0].len() < 110, "{}", lines[0]);
    }

    #[test]
    fn json_entries_carry_the_serve_fields_and_the_source() {
        let entries = entries(MapEnv::new().with("GPTERMINAL_EFFORT", "high"));
        let listed: Vec<Listed> = entries.iter().map(Listed::from).collect();
        let json = serde_json::to_value(&listed).expect("serialise");

        let effort = json
            .as_array()
            .expect("an array")
            .iter()
            .find(|entry| entry["key"] == "effort")
            .expect("effort is listed");
        assert_eq!(
            *effort,
            serde_json::json!({
                "key": "effort",
                "value": "high",
                "desc": "Reasoning effort",
                "enum": ["none", "minimal", "low", "medium", "high", "max"],
                "source": "env:GPTERMINAL_EFFORT",
                "secret": false,
            })
        );
        let api_key = &json[13];
        assert_eq!(api_key["key"], "api_key");
        assert_eq!(api_key["value"], "");
        assert_eq!(api_key["enum"], serde_json::Value::Null);
        assert_eq!(api_key["secret"], true);
        assert_eq!(api_key["source"], "default");
    }
}
