//! The process environment as a value.
//!
//! Nothing below the binary reads `std::env` directly: the environment is
//! passed in, so settings, paths and redaction behave the same under test.

use std::collections::BTreeMap;

pub trait Env: Send + Sync {
    /// The raw value of a variable; `None` when it is unset or not Unicode.
    fn var(&self, name: &str) -> Option<String>;

    /// Every variable that has a Unicode name and value.
    fn vars(&self) -> Vec<(String, String)>;

    /// The value of a variable, treating an empty value as unset (as 3.x did
    /// for every setting).
    fn get(&self, name: &str) -> Option<String> {
        self.var(name).filter(|value| !value.is_empty())
    }
}

/// The environment of this process.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn vars(&self) -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect()
    }
}

/// A fixed set of variables, for tests and for callers that build an
/// environment by hand.
#[derive(Debug, Clone, Default)]
pub struct MapEnv(BTreeMap<String, String>);

impl MapEnv {
    pub fn new() -> Self {
        MapEnv::default()
    }

    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.0.insert(name.into(), value.into());
        self
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for MapEnv {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(vars: I) -> Self {
        MapEnv(
            vars.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}

impl Env for MapEnv {
    fn var(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }

    fn vars(&self) -> Vec<(String, String)> {
        self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_value_counts_as_unset() {
        let env = MapEnv::new().with("EMPTY", "").with("SET", "x");
        assert_eq!(env.var("EMPTY"), Some(String::new()));
        assert_eq!(env.get("EMPTY"), None);
        assert_eq!(env.get("SET"), Some("x".into()));
        assert_eq!(env.get("MISSING"), None);
    }

    #[test]
    fn the_process_environment_lists_what_it_can_look_up() {
        let env = ProcessEnv;
        for (name, value) in env.vars().into_iter().take(5) {
            assert_eq!(env.var(&name), Some(value));
        }
    }
}
