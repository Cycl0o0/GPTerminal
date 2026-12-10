//! Prompt templates: YAML files in the templates directory, each of which
//! becomes a command.
//!
//! The directory is read only when a template could matter (template
//! commands, top-level help, an unknown command name), never on every start,
//! and a file that cannot be used is reported there and nowhere else.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use gpterminal_core::Failure;
use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::system::single_spaced;
use serde_yaml_ng::Value as Yaml;

/// The longest name a template may have.
const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    /// The command name: the file's `name`, or else its stem.
    pub name: String,
    /// One line, shown in listings and as the command's help.
    pub description: String,
    /// The system prompt, with `{{variable}}` placeholders.
    pub system_prompt: String,
    pub input_mode: InputMode,
    /// The variables and their defaults.
    pub variables: BTreeMap<String, String>,
    pub stream: bool,
    pub use_tools: bool,
    pub path: PathBuf,
}

impl Template {
    /// The system prompt with each `{{name}}` of a variable replaced by its
    /// value: the one `given` on the command line, an empty one included,
    /// else the template's default.
    ///
    /// One pass from left to right, so a value that holds a placeholder is
    /// taken as it is and the result does not depend on the order of the
    /// variables (3.x replaced them in random order, one after the other).
    /// Only the exact `{{name}}` is a placeholder; one no variable has
    /// stays as it is written.
    pub fn instructions(&self, given: &BTreeMap<String, String>) -> String {
        let value_of = |name: &str| {
            given
                .get(name)
                .or_else(|| self.variables.get(name))
                .map(String::as_str)
        };
        let mut filled = String::with_capacity(self.system_prompt.len());
        let mut rest = self.system_prompt.as_str();
        while let Some(open) = rest.find("{{") {
            filled.push_str(&rest[..open]);
            let after = &rest[open + 2..];
            match after
                .find("}}")
                .and_then(|close| Some((close, value_of(&after[..close])?)))
            {
                Some((close, value)) => {
                    filled.push_str(value);
                    rest = &after[close + 2..];
                }
                None => {
                    filled.push_str("{{");
                    rest = after;
                }
            }
        }
        filled.push_str(rest);
        filled
    }
}

/// Where a template's input comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    /// The words on the command line.
    #[default]
    Args,
    /// Piped input.
    Stdin,
    /// The words, with piped input added as context.
    ArgsAndStdin,
}

impl InputMode {
    const NAMES: [(&'static str, InputMode); 3] = [
        ("args", InputMode::Args),
        ("stdin", InputMode::Stdin),
        ("args+stdin", InputMode::ArgsAndStdin),
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            InputMode::Args => "args",
            InputMode::Stdin => "stdin",
            InputMode::ArgsAndStdin => "args+stdin",
        }
    }

    pub fn reads_stdin(self) -> bool {
        matches!(self, InputMode::Stdin | InputMode::ArgsAndStdin)
    }
}

/// A file in the templates directory that is not a usable template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: PathBuf,
    pub reason: String,
}

/// What the templates directory holds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Templates {
    /// In file-name order, each name once.
    pub usable: Vec<Template>,
    pub skipped: Vec<Skipped>,
}

impl Templates {
    /// Reads every `.yaml` and `.yml` file of `dir`. A missing directory
    /// holds no templates.
    pub fn load(dir: &Path) -> io::Result<Templates> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Templates::default());
            }
            Err(error) => return Err(error),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let is_template = path
                .extension()
                .is_some_and(|extension| extension == "yaml" || extension == "yml");
            if is_template && path.is_file() {
                files.push(path);
            }
        }
        files.sort();

        let mut templates = Templates::default();
        for path in files {
            let parsed = fsutil::read_text(&path)
                .map_err(|error| error.to_string())
                .and_then(|text| parse(&text, &path));
            match parsed {
                Ok(template) => match templates.find(&template.name) {
                    Some(first) => templates.skipped.push(Skipped {
                        reason: format!(
                            "{} already defines a template named {}",
                            first.path.display(),
                            template.name
                        ),
                        path,
                    }),
                    None => templates.usable.push(template),
                },
                Err(reason) => templates.skipped.push(Skipped { path, reason }),
            }
        }
        Ok(templates)
    }

    pub fn find(&self, name: &str) -> Option<&Template> {
        self.usable.iter().find(|template| template.name == name)
    }

    /// The skipped file that would have been the template `name`, going by
    /// its file name.
    pub fn skipped_file_of(&self, name: &str) -> Option<&Skipped> {
        self.skipped.iter().find(|file| {
            file.path
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy() == name)
        })
    }
}

/// Checks that `name` can be a file name and a command name: letters, digits,
/// `.`, `_` and `-`, starting with a letter or digit. 3.x took any text,
/// so `../x` wrote outside the directory and `a: b` produced a file that no
/// longer parsed.
pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let starts_well = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let continues_well = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !starts_well || !continues_well {
        return Err(
            "a template name starts with a letter or digit and continues with letters, digits, `.`, `_` or `-`"
                .to_string(),
        );
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "a template name has at most {MAX_NAME_CHARS} characters"
        ));
    }
    Ok(())
}

/// Writes the starter template `<dir>/<name>.yaml` and returns its path.
pub fn create(dir: &Path, config_dir: &Path, name: &str) -> Result<PathBuf, Failure> {
    validate_name(name).map_err(|reason| {
        Failure::usage(format!("{name:?} cannot be a template name")).with_hint(reason)
    })?;
    for extension in ["yaml", "yml"] {
        let existing = dir.join(format!("{name}.{extension}"));
        if existing.exists() {
            return Err(Failure::new(format!(
                "template {name} already exists at {}",
                existing.display()
            ))
            .with_hint("edit that file, or choose another name"));
        }
    }
    let path = dir.join(format!("{name}.yaml"));
    let write_failure = |error: io::Error| {
        Failure::new(format!("cannot write {}", path.display())).with_source(error)
    };
    // The state directory holds keys and conversations: it is created for
    // its owner only even when a template is the first thing written to it.
    fsutil::create_private_dir(config_dir).map_err(write_failure)?;
    fsutil::write_atomic(&path, starter(name).as_bytes(), Access::Shared).map_err(write_failure)?;
    Ok(path)
}

/// The file `template create` writes: the 3.x starter, with the name written
/// as YAML reads it back (`true` and `123` are quoted).
fn starter(name: &str) -> String {
    let name = serde_yaml_ng::to_string(name).unwrap_or_else(|_| name.to_string());
    format!(
        "name: {}\n\
         description: \"A custom template\"\n\
         system_prompt: |\n\
         \x20 You are a helpful assistant.\n\
         \x20 Respond clearly and concisely.\n\
         input_mode: args\n\
         variables:\n\
         \x20 style: \"concise\"\n\
         stream: true\n\
         use_tools: false\n",
        name.trim_end()
    )
}

/// Reads one template file. Scalars are taken as leniently as 3.x's YAML
/// decoder took them (a number or a boolean where text is expected, `yes`
/// and `on` for a boolean); unknown keys are ignored.
fn parse(text: &str, path: &Path) -> Result<Template, String> {
    let document: Yaml = serde_yaml_ng::from_str(text).map_err(|error| error.to_string())?;
    let fields = match &document {
        Yaml::Mapping(fields) => fields,
        _ => return Err("expected `key: value` lines at the top level".to_string()),
    };
    let field = |name: &str| fields.get(name).filter(|value| !value.is_null());

    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match field("name") {
        Some(value) => scalar(value).ok_or("name must be text")?,
        None => stem,
    };
    validate_name(&name).map_err(|reason| format!("the name {name:?} cannot be used: {reason}"))?;

    let description = match field("description") {
        Some(value) => single_spaced(&scalar(value).ok_or("description must be text")?),
        None => String::new(),
    };
    let system_prompt = match field("system_prompt") {
        Some(value) => scalar(value).ok_or("system_prompt must be text")?,
        None => String::new(),
    };
    let input_mode = match field("input_mode") {
        Some(value) => {
            let spelled = scalar(value).unwrap_or_default();
            InputMode::NAMES
                .iter()
                .find(|(name, _)| *name == spelled.trim())
                .map(|(_, mode)| *mode)
                .ok_or("input_mode must be args, stdin or args+stdin")?
        }
        None => InputMode::default(),
    };
    let mut variables = BTreeMap::new();
    if let Some(value) = field("variables") {
        let entries = value
            .as_mapping()
            .ok_or("variables must be a list of `name: value` lines")?;
        for (key, value) in entries {
            let key = scalar(key).ok_or("a variable name must be text")?;
            let value = match value {
                Yaml::Null => String::new(),
                value => {
                    scalar(value).ok_or(format!("the variable {key} must have a text value"))?
                }
            };
            variables.insert(key, value);
        }
    }
    let flag = |name: &str| match field(name) {
        Some(value) => boolean(value).ok_or(format!("{name} must be true or false")),
        None => Ok(false),
    };

    Ok(Template {
        name,
        description,
        system_prompt,
        input_mode,
        variables,
        stream: flag("stream")?,
        use_tools: flag("use_tools")?,
        path: path.to_path_buf(),
    })
}

fn scalar(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(text) => Some(text.clone()),
        Yaml::Number(number) => Some(number.to_string()),
        Yaml::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn boolean(value: &Yaml) -> Option<bool> {
    match value {
        Yaml::Bool(flag) => Some(*flag),
        Yaml::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "y" => Some(true),
            "false" | "no" | "off" | "n" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).expect("write template");
    }

    #[test]
    fn a_missing_directory_holds_no_templates() {
        let home = tempfile::tempdir().expect("tempdir");
        let templates = Templates::load(&home.path().join("templates")).expect("load");
        assert_eq!(templates, Templates::default());
    }

    #[test]
    fn the_documented_format_loads_with_every_field() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "explain.yaml",
            "name: explain\n\
             description: \"Explain a concept simply\"\n\
             system_prompt: |\n\
             \x20 You are a patient teacher.\n\
             \x20 Target audience: {{audience}}.\n\
             input_mode: args+stdin\n\
             variables:\n\
             \x20 audience: \"developers\"\n\
             stream: true\n\
             use_tools: false\n",
        );
        let templates = Templates::load(dir.path()).expect("load");
        assert_eq!(templates.skipped, []);
        let explain = templates.find("explain").expect("explain is loaded");
        assert_eq!(explain.description, "Explain a concept simply");
        assert_eq!(
            explain.system_prompt,
            "You are a patient teacher.\nTarget audience: {{audience}}.\n"
        );
        assert_eq!(explain.input_mode, InputMode::ArgsAndStdin);
        assert_eq!(
            explain.variables,
            BTreeMap::from([("audience".to_string(), "developers".to_string())])
        );
        assert!(explain.stream);
        assert!(!explain.use_tools);
        assert_eq!(explain.path, dir.path().join("explain.yaml"));
    }

    #[test]
    fn the_name_defaults_to_the_file_stem_and_fields_to_their_3x_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "tldr.yml", "system_prompt: Summarise.\n");
        let templates = Templates::load(dir.path()).expect("load");
        let tldr = templates.find("tldr").expect("named after its file");
        assert_eq!(tldr.input_mode, InputMode::Args);
        assert!(!tldr.stream);
        assert!(tldr.variables.is_empty());
    }

    #[test]
    fn scalars_are_read_as_leniently_as_3x_read_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "n.yaml",
            "name: 42\nvariables: {count: 3, flag: true, empty: }\nstream: \"yes\"\nuse_tools: off\nextra: ignored\n",
        );
        let templates = Templates::load(dir.path()).expect("load");
        assert_eq!(templates.skipped, []);
        let template = templates.find("42").expect("a numeric name is text");
        assert_eq!(template.variables["count"], "3");
        assert_eq!(template.variables["flag"], "true");
        assert_eq!(template.variables["empty"], "");
        assert!(template.stream);
        assert!(!template.use_tools);
    }

    #[test]
    fn unusable_files_are_skipped_with_the_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a-broken.yaml", "name: [unclosed\n");
        write(dir.path(), "b-mode.yaml", "input_mode: file\n");
        write(dir.path(), "c-name.yaml", "name: \"two words\"\n");
        write(dir.path(), "d-ok.yaml", "description: fine\n");
        write(dir.path(), "notes.txt", "not a template\n");
        let templates = Templates::load(dir.path()).expect("load");

        let usable: Vec<_> = templates.usable.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(usable, ["d-ok"]);
        let skipped: Vec<_> = templates
            .skipped
            .iter()
            .map(|skipped| {
                skipped
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(skipped, ["a-broken.yaml", "b-mode.yaml", "c-name.yaml"]);
        assert_eq!(
            templates.skipped[1].reason,
            "input_mode must be args, stdin or args+stdin"
        );
        assert!(templates.skipped[2].reason.contains("two words"));
    }

    #[test]
    fn the_first_file_keeps_a_name_two_files_claim() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a.yaml", "name: same\ndescription: first\n");
        write(dir.path(), "b.yaml", "name: same\ndescription: second\n");
        let templates = Templates::load(dir.path()).expect("load");
        assert_eq!(templates.usable.len(), 1);
        assert_eq!(templates.usable[0].description, "first");
        assert_eq!(templates.skipped.len(), 1);
        assert!(templates.skipped[0].reason.contains("already defines"));
    }

    #[test]
    fn a_description_is_flattened_to_one_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "x.yaml",
            "description: \"two\\nlines \\e[31mred\"\n",
        );
        let templates = Templates::load(dir.path()).expect("load");
        assert_eq!(templates.usable[0].description, "two lines [31mred");
    }

    fn with_prompt(system_prompt: &str, variables: &[(&str, &str)]) -> Template {
        Template {
            name: "t".to_string(),
            description: String::new(),
            system_prompt: system_prompt.to_string(),
            input_mode: InputMode::Args,
            variables: variables
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            stream: true,
            use_tools: false,
            path: PathBuf::from("t.yaml"),
        }
    }

    fn given(values: &[(&str, &str)]) -> BTreeMap<String, String> {
        values
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn variables_take_the_given_value_else_their_default() {
        let template = with_prompt(
            "Explain for {{audience}} in a {{style}} way. {{audience}} again.",
            &[("audience", "developers"), ("style", "concise")],
        );
        assert_eq!(
            template.instructions(&given(&[])),
            "Explain for developers in a concise way. developers again."
        );
        assert_eq!(
            template.instructions(&given(&[("audience", "beginners")])),
            "Explain for beginners in a concise way. beginners again."
        );
        // An empty value given on the command line is a value (3.x could
        // not tell it from none).
        assert_eq!(
            template.instructions(&given(&[("style", "")])),
            "Explain for developers in a  way. developers again."
        );
    }

    #[test]
    fn a_value_is_not_read_again_for_placeholders() {
        let template = with_prompt("{{a}} and {{b}}", &[("a", "{{b}}"), ("b", "B")]);
        assert_eq!(template.instructions(&given(&[])), "{{b}} and B");
        let template = with_prompt("{{b}} and {{a}}", &[("a", "{{b}}"), ("b", "B")]);
        assert_eq!(template.instructions(&given(&[])), "B and {{b}}");
    }

    #[test]
    fn what_is_no_exact_placeholder_of_a_variable_stays() {
        let template = with_prompt(
            "{{ audience }} {{unknown}} {{audience}} {{ {{{{audience}}}} {{audience",
            &[("audience", "x")],
        );
        assert_eq!(
            template.instructions(&given(&[])),
            "{{ audience }} {{unknown}} x {{ {{x}} {{audience"
        );
    }

    #[test]
    fn names_that_could_leave_the_directory_or_break_yaml_are_refused() {
        for bad in ["", "../outside", "a: b", "-flag", ".hidden", "a/b", "né"] {
            assert!(validate_name(bad).is_err(), "{bad:?} must be refused");
        }
        for good in ["explain", "tl.dr", "to_do-2", "42"] {
            assert_eq!(validate_name(good), Ok(()), "{good:?} must be accepted");
        }
        assert!(validate_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn create_writes_the_3x_starter_and_loads_back() {
        let home = tempfile::tempdir().expect("tempdir");
        let config_dir = home.path().join("gpterminal");
        let dir = config_dir.join("templates");
        let path = create(&dir, &config_dir, "explain").expect("create");

        assert_eq!(path, dir.join("explain.yaml"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            "name: explain\n\
             description: \"A custom template\"\n\
             system_prompt: |\n\
             \x20 You are a helpful assistant.\n\
             \x20 Respond clearly and concisely.\n\
             input_mode: args\n\
             variables:\n\
             \x20 style: \"concise\"\n\
             stream: true\n\
             use_tools: false\n"
        );
        let templates = Templates::load(&dir).expect("load");
        assert_eq!(templates.skipped, []);
        assert_eq!(templates.usable[0].name, "explain");
        assert_eq!(templates.usable[0].variables["style"], "concise");
    }

    #[test]
    fn create_quotes_a_name_yaml_would_read_as_something_else() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("templates");
        for name in ["true", "123", "null"] {
            create(&dir, home.path(), name).expect("create");
        }
        let templates = Templates::load(&dir).expect("load");
        assert_eq!(templates.skipped, []);
        let names: Vec<_> = templates.usable.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["123", "null", "true"]);
    }

    #[test]
    fn create_refuses_an_existing_template_and_a_bad_name() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("templates");
        std::fs::create_dir_all(&dir).expect("mkdir");
        write(&dir, "explain.yml", "description: mine\n");

        let exists = create(&dir, home.path(), "explain").expect_err("must not overwrite");
        assert!(exists.message().contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(dir.join("explain.yml")).expect("untouched"),
            "description: mine\n"
        );
        assert!(!dir.join("explain.yaml").exists());

        let escape = create(&dir, home.path(), "../outside").expect_err("must not escape");
        assert_eq!(escape.exit_code(), 2);
        assert!(!home.path().join("outside.yaml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_makes_a_missing_state_directory_private() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("tempdir");
        let config_dir = home.path().join("gpterminal");
        create(&config_dir.join("templates"), &config_dir, "explain").expect("create");
        let mode = std::fs::metadata(&config_dir)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
