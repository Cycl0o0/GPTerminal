//! Reading and rewriting `config.yaml`.
//!
//! Only what the user stored in the file is ever written back: values that
//! come from the environment or the command line never reach the disk. A
//! rewrite keeps keys this version does not know, the order of keys and the
//! case of everything below the top level; comments are not preserved.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use serde_yaml_ng::{Mapping, Value as Yaml};

use super::keys::{self, KeyDef, KeyKind, Value};
use super::{SettingsError, shown_secret};
use crate::fsutil::{self, Access, FileLock};
use crate::paths::Paths;

/// The parsed file layer.
#[derive(Clone, Default)]
pub struct ConfigFile {
    path: PathBuf,
    exists: bool,
    mapping: Mapping,
}

impl fmt::Debug for ConfigFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The mapping is the file as stored, keys and passwords included:
        // only the names of its top-level keys are shown.
        let keys: Vec<&str> = self.mapping.keys().filter_map(Yaml::as_str).collect();
        f.debug_struct("ConfigFile")
            .field("path", &self.path)
            .field("exists", &self.exists)
            .field("keys", &keys)
            .finish()
    }
}

impl ConfigFile {
    /// The file this was read from, or would be written to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// False when there was no file to read.
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// The stored value of a top-level key. Names of top-level keys match
    /// without regard to case, as they always have.
    pub fn get(&self, name: &str) -> Option<&Yaml> {
        self.position(name)
            .and_then(|index| self.mapping.iter().nth(index))
            .map(|(_, value)| value)
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.mapping
            .keys()
            .position(|key| key.as_str().is_some_and(|k| k.eq_ignore_ascii_case(name)))
    }

    fn set(&mut self, name: &str, value: Yaml) {
        match self.position(name) {
            // Replacing in place keeps the key's position and its spelling.
            Some(index) => {
                if let Some((_, slot)) = self.mapping.iter_mut().nth(index) {
                    *slot = value;
                }
            }
            None => {
                self.mapping.insert(Yaml::String(name.to_string()), value);
            }
        }
    }

    pub(super) fn remove(&mut self, name: &str) -> bool {
        let mut removed = false;
        while let Some(index) = self.position(name) {
            let key = self.mapping.keys().nth(index).cloned();
            if let Some(key) = key {
                self.mapping.shift_remove(&key);
                removed = true;
            }
        }
        removed
    }
}

/// What a write stored, in the form that may be echoed to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The registry name of the key, whatever spelling was typed.
    pub key: &'static str,
    /// The stored value; masked when the key is a secret.
    pub display: String,
}

#[derive(Debug, Clone)]
pub struct SettingsStore {
    primary: PathBuf,
    alternate: PathBuf,
}

impl SettingsStore {
    pub fn new(paths: &Paths) -> Self {
        SettingsStore {
            primary: paths.config_file(),
            alternate: paths.config_file_alternate(),
        }
    }

    /// The file that is read and written: `config.yaml`, or `config.yml` when
    /// that is the only one there. 3.x read `config.yml` but wrote
    /// `config.yaml`, leaving two files that shadowed each other.
    pub fn path(&self) -> PathBuf {
        if !self.primary.exists() && self.alternate.exists() {
            self.alternate.clone()
        } else {
            self.primary.clone()
        }
    }

    /// Files 3.x would have read instead of `config.yaml` (it tried these
    /// names first). They are not read; their presence explains "my settings
    /// are gone" after an upgrade.
    pub fn ignored_files(&self) -> Vec<PathBuf> {
        ["config.json", "config.toml"]
            .into_iter()
            .map(|name| self.primary.with_file_name(name))
            .filter(|path| path.exists())
            .collect()
    }

    /// Reads the file layer. A missing file is an empty layer; a file that
    /// does not parse is an error, never an empty layer.
    ///
    /// The file is read the way 3.x's parser read it: with or without a
    /// byte-order mark, in UTF-16 when it has one, only the first document
    /// when `---` starts another, and with merge keys (`<<`) applied.
    pub fn read(&self) -> Result<ConfigFile, SettingsError> {
        let path = self.path();
        let text = match fsutil::read_text(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ConfigFile {
                    path,
                    exists: false,
                    mapping: Mapping::new(),
                });
            }
            Err(source) => return Err(SettingsError::Read { path, source }),
        };
        let parse_error = |error: serde_yaml_ng::Error| SettingsError::Parse {
            path: path.clone(),
            line: error.location().map(|location| location.line()),
            message: error.to_string(),
        };
        let mut document = match serde_yaml_ng::Deserializer::from_str(&text).next() {
            Some(first) => Yaml::deserialize(first).map_err(parse_error)?,
            None => Yaml::Null,
        };
        document.apply_merge().map_err(parse_error)?;
        let mapping = match document {
            Yaml::Mapping(mapping) => mapping,
            // An empty file, or one holding only comments.
            Yaml::Null => Mapping::new(),
            _ => {
                return Err(SettingsError::Parse {
                    path,
                    line: None,
                    message: "expected `key: value` lines at the top level".to_string(),
                });
            }
        };
        Ok(ConfigFile {
            path,
            exists: true,
            mapping,
        })
    }

    /// Validates and stores one value.
    pub fn set(&self, key: &str, value: &str) -> Result<Saved, SettingsError> {
        let mut saved = self.set_many(&[(key, value)])?;
        Ok(saved.remove(0))
    }

    /// Validates every value first, then stores them all in a single write.
    pub fn set_many(&self, changes: &[(&str, &str)]) -> Result<Vec<Saved>, SettingsError> {
        let mut parsed: Vec<(&'static KeyDef, Value)> = Vec::with_capacity(changes.len());
        for (name, raw) in changes {
            let def = lookup(name)?;
            let value = def.parse(raw).map_err(|message| SettingsError::Invalid {
                key: def.name,
                origin: super::Origin::Input,
                message,
            })?;
            parsed.push((def, value));
        }
        self.update(|file| {
            for (def, value) in &parsed {
                file.set(def.name, to_yaml(value));
            }
        })?;
        Ok(parsed
            .into_iter()
            .map(|(def, value)| Saved {
                key: def.name,
                display: match def.kind {
                    KeyKind::Secret => shown_secret(def, &value.to_string()),
                    _ => value.to_string(),
                },
            })
            .collect())
    }

    /// Removes a key from the file so the default (or the environment)
    /// applies again. Returns whether the file held it.
    pub fn unset(&self, key: &str) -> Result<bool, SettingsError> {
        let def = lookup(key)?;
        if !self.read()?.exists() {
            return Ok(false);
        }
        let mut removed = false;
        self.update(|file| removed = file.remove(def.name))?;
        Ok(removed)
    }

    /// One read-modify-write cycle under the lock. The read happens inside
    /// it, so a file that does not parse is refused before anything is
    /// written, and two processes cannot lose each other's change.
    fn update(&self, change: impl FnOnce(&mut ConfigFile)) -> Result<(), SettingsError> {
        let path = self.path();
        let write_error = |source| SettingsError::Write {
            path: path.clone(),
            source,
        };
        let _lock = FileLock::acquire(&path).map_err(write_error)?;
        let mut file = self.read()?;
        change(&mut file);
        let text = if file.mapping.is_empty() {
            String::new()
        } else {
            serde_yaml_ng::to_string(&file.mapping)
                .map_err(|error| write_error(io::Error::other(error)))?
        };
        fsutil::write_atomic(&path, text.as_bytes(), Access::Private).map_err(write_error)
    }
}

fn lookup(name: &str) -> Result<&'static KeyDef, SettingsError> {
    keys::lookup(name).ok_or_else(|| SettingsError::UnknownKey {
        key: name.trim().to_string(),
    })
}

fn to_yaml(value: &Value) -> Yaml {
    match value {
        Value::Text(text) => Yaml::String(text.clone()),
        Value::Int(n) => Yaml::Number((*n).into()),
        Value::Float(x) => Yaml::Number((*x).into()),
        Value::Bool(b) => Yaml::Bool(*b),
        Value::List(items) => Yaml::Sequence(items.iter().cloned().map(Yaml::String).collect()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::error::Explain;

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(&Paths::at(dir.path()));
        (dir, store)
    }

    fn contents(store: &SettingsStore) -> String {
        fs::read_to_string(store.path()).unwrap()
    }

    #[test]
    fn set_creates_the_file_with_typed_values() {
        let (_dir, store) = store();
        assert!(!store.read().unwrap().exists());
        store.set("max_tokens", "4096").unwrap();
        store.set("temperature", "0.2").unwrap();
        store.set("auto_compact", "T").unwrap();
        store.set("Provider", " Anthropic ").unwrap();
        store.set("tui", "on").unwrap();
        store.set("mcp_allowlist", "npx, uvx").unwrap();
        assert_eq!(
            contents(&store),
            "max_tokens: 4096\ntemperature: 0.2\nauto_compact: true\nprovider: anthropic\ntui: on\nmcp_allowlist:\n- npx\n- uvx\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_from_the_first_write() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store();
        store.set("api_key", "sk-test-0123456789abcdef").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.path()), 0o600);

        // A file left world-readable by an editor is tightened on rewrite.
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        store.set("model", "gpt-6-luna").unwrap();
        assert_eq!(mode(&store.path()), 0o600);
        drop(dir);
    }

    #[test]
    fn a_rewrite_keeps_unknown_keys_order_and_nested_case() {
        let (_dir, store) = store();
        let original = "\
# my settings
Model: old-model
future_key:
  Nested: [1, two]
mcp_servers:
  GitHub:
    command: npx
    env:
      GITHUB_TOKEN: ghp_EXAMPLE
provider: openai
";
        fs::write(store.path(), original).unwrap();
        store.set("model", "new-model").unwrap();
        store.set("effort", "high").unwrap();
        assert_eq!(
            contents(&store),
            "\
Model: new-model
future_key:
  Nested:
  - 1
  - two
mcp_servers:
  GitHub:
    command: npx
    env:
      GITHUB_TOKEN: ghp_EXAMPLE
provider: openai
effort: high
"
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_never_overwritten() {
        let (_dir, store) = store();
        let broken = "model: [unclosed\napi_key: sk-keep-me\n";
        fs::write(store.path(), broken).unwrap();

        let error = store.set("model", "x").unwrap_err();
        match &error {
            SettingsError::Parse { path, line, .. } => {
                assert_eq!(path, &store.path());
                assert!(line.is_some());
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert!(error.hint().unwrap().contains("nothing is written"));
        assert!(store.unset("model").is_err());
        assert!(store.read().is_err());
        assert_eq!(contents(&store), broken);

        fs::write(store.path(), "- just\n- a list\n").unwrap();
        assert!(matches!(
            store.set("model", "x"),
            Err(SettingsError::Parse { .. })
        ));
        assert_eq!(contents(&store), "- just\n- a list\n");
    }

    #[test]
    fn invalid_values_and_unknown_keys_change_nothing() {
        let (_dir, store) = store();
        store.set("model", "kept").unwrap();

        let error = store.set("temperature", "9").unwrap_err();
        assert_eq!(error.to_string(), "temperature must be between 0 and 2");
        let error = store.set("colour", "blue").unwrap_err();
        assert_eq!(error.to_string(), "unknown setting \"colour\"");
        assert_eq!(
            error.hint().unwrap(),
            "run `gpterminal config list` to see every setting"
        );
        let error = store.set("hooks", "x").unwrap_err();
        assert!(error.to_string().contains("edit it in the config file"));

        // One bad value in a batch stops the whole batch.
        let error = store
            .set_many(&[("model", "changed"), ("effort", "extreme")])
            .unwrap_err();
        assert!(error.to_string().starts_with("effort must be one of"));
        assert_eq!(contents(&store), "model: kept\n");
    }

    #[test]
    fn set_many_writes_once_and_masks_secrets_in_its_report() {
        let (_dir, store) = store();
        let saved = store
            .set_many(&[
                ("provider", "anthropic"),
                ("anthropic_api_key", "sk-ant-api03-0123456789abcdefghij"),
                ("openclaw_token", "short"),
            ])
            .unwrap();
        assert_eq!(
            saved,
            [
                Saved {
                    key: "provider",
                    display: "anthropic".into()
                },
                Saved {
                    key: "anthropic_api_key",
                    display: "sk-a...ghij".into()
                },
                Saved {
                    key: "openclaw_token",
                    display: "****".into()
                },
            ]
        );
        // Nothing of a password is shown, however long it is.
        let saved = store
            .set("openclaw_password", "correct horse battery staple")
            .unwrap();
        assert_eq!(saved.display, "****");
        store.unset("openclaw_password").unwrap();
        assert_eq!(
            contents(&store),
            "provider: anthropic\nanthropic_api_key: sk-ant-api03-0123456789abcdefghij\nopenclaw_token: short\n"
        );
    }

    #[test]
    fn unset_removes_the_key_whatever_its_case() {
        let (_dir, store) = store();
        assert!(!store.unset("model").unwrap(), "no file yet");
        assert!(!store.path().exists(), "unset must not create the file");

        fs::write(store.path(), "MODEL: a\ntheme: dark\nmodel: b\n").unwrap();
        assert!(store.unset("Model").unwrap());
        assert_eq!(contents(&store), "theme: dark\n");
        assert!(!store.unset("model").unwrap());
        assert!(store.unset("theme").unwrap());
        assert_eq!(contents(&store), "");
        assert!(matches!(
            store.unset("nope"),
            Err(SettingsError::UnknownKey { .. })
        ));
    }

    #[test]
    fn config_yml_is_used_only_when_config_yaml_is_absent() {
        let (dir, store) = store();
        let yml = dir.path().join("config.yml");
        fs::write(&yml, "model: from-yml\n").unwrap();
        assert_eq!(store.path(), yml);
        assert_eq!(
            store.read().unwrap().get("model"),
            Some(&Yaml::String("from-yml".into()))
        );

        // Writes go back to the file that was read, not to a second file.
        store.set("effort", "low").unwrap();
        assert_eq!(
            fs::read_to_string(&yml).unwrap(),
            "model: from-yml\neffort: low\n"
        );
        assert!(!dir.path().join("config.yaml").exists());

        fs::write(dir.path().join("config.yaml"), "model: from-yaml\n").unwrap();
        assert_eq!(store.path(), dir.path().join("config.yaml"));
    }

    #[test]
    fn files_3x_would_have_preferred_are_reported() {
        let (dir, store) = store();
        assert!(store.ignored_files().is_empty());
        fs::write(dir.path().join("config.json"), "{}").unwrap();
        assert_eq!(store.ignored_files(), [dir.path().join("config.json")]);
    }

    #[test]
    fn empty_and_comment_only_files_are_an_empty_layer() {
        let (_dir, store) = store();
        for text in ["", "   \n", "# nothing here yet\n"] {
            fs::write(store.path(), text).unwrap();
            let file = store.read().unwrap();
            assert!(file.exists());
            assert_eq!(file.get("model"), None);
        }
    }

    #[test]
    fn files_in_the_encodings_windows_editors_write_are_read() {
        let (_dir, store) = store();
        let text = "provider: anthropic\ntui: on\nmodel: claude-x\n";
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let with_mark = [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat();
        for bytes in [with_mark, utf16] {
            fs::write(store.path(), &bytes).unwrap();
            let file = store.read().unwrap();
            assert_eq!(
                file.get("provider"),
                Some(&Yaml::String("anthropic".into()))
            );
            assert_eq!(file.get("model"), Some(&Yaml::String("claude-x".into())));

            // And repaired by the first write: plain UTF-8 from then on.
            store.set("effort", "low").unwrap();
            assert_eq!(
                contents(&store),
                "provider: anthropic\ntui: on\nmodel: claude-x\neffort: low\n"
            );
        }

        fs::write(store.path(), [0x6D, 0x3A, 0x20, 0xFF, 0x0A]).unwrap();
        let error = store.read().unwrap_err();
        assert!(matches!(error, SettingsError::Read { .. }), "{error:?}");
        assert!(store.set("model", "x").is_err());
    }

    #[test]
    fn only_the_first_document_of_a_file_is_read() {
        let (_dir, store) = store();
        fs::write(
            store.path(),
            "---\nmodel: first\n---\nmodel: second\nextra: 1\n",
        )
        .unwrap();
        let file = store.read().unwrap();
        assert_eq!(file.get("model"), Some(&Yaml::String("first".into())));
        assert_eq!(file.get("extra"), None);
    }

    #[test]
    fn a_merge_key_that_merges_nothing_mergeable_is_a_parse_error() {
        let (_dir, store) = store();
        fs::write(store.path(), "mcp_servers:\n  a:\n    <<: 5\n").unwrap();
        assert!(matches!(store.read(), Err(SettingsError::Parse { .. })));
    }

    #[test]
    fn debug_output_names_the_keys_of_the_file_and_none_of_its_values() {
        let (_dir, store) = store();
        fs::write(
            store.path(),
            "api_key: sk-ZZLEAKZZfile0123456789abcdef\nopenclaw_password: ZZLEAKZZpw\nmcp_servers:\n  gh:\n    command: npx\n    env:\n      GITHUB_TOKEN: ZZLEAKZZenv\n",
        )
        .unwrap();
        let shown = format!("{:?}", store.read().unwrap());
        assert!(!shown.contains("ZZLEAKZZ"), "{shown}");
        assert!(
            shown.ends_with(r#"keys: ["api_key", "openclaw_password", "mcp_servers"] }"#),
            "{shown}"
        );
    }

    #[test]
    fn concurrent_writers_do_not_lose_updates() {
        let (_dir, store) = store();
        let pairs = [
            ("model", "m"),
            ("effort", "high"),
            ("theme", "dark"),
            ("tui", "off"),
            ("image_size", "512x512"),
            ("t2s_voice", "cedar"),
        ];
        std::thread::scope(|scope| {
            for (key, value) in pairs {
                let store = &store;
                scope.spawn(move || store.set(key, value).unwrap());
            }
        });
        let file = store.read().unwrap();
        for (key, value) in pairs {
            assert_eq!(file.get(key), Some(&Yaml::String(value.into())), "{key}");
        }
    }
}
