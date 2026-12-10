//! Release versions and their order.
//!
//! 3.x compared the dot-separated parts as integers and read whatever did
//! not parse as zero, which put `4.0.0-rc.1` after `4.0.0` and made a tag it
//! could not read look like version 0. Here a version is ordered as semantic
//! versioning orders it, and a tag that is no version is not one.

use std::cmp::Ordering;
use std::fmt;

/// One dot-separated part of a pre-release (`rc`, `1`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Ord for Identifier {
    /// Numbers by value and before any text; text by its bytes.
    fn cmp(&self, other: &Identifier) -> Ordering {
        match (self, other) {
            (Identifier::Number(a), Identifier::Number(b)) => a.cmp(b),
            (Identifier::Number(_), Identifier::Text(_)) => Ordering::Less,
            (Identifier::Text(_), Identifier::Number(_)) => Ordering::Greater,
            (Identifier::Text(a), Identifier::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Identifier {
    fn partial_cmp(&self, other: &Identifier) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Version {
    numbers: [u64; 3],
    /// Empty for a release.
    pre_release: Vec<Identifier>,
}

impl Version {
    /// Reads `4.0.1`, `v4.0.1`, `4.1.0-rc.1` and `4.0.1+build.5`. One to
    /// three numbers are taken, missing ones being zero, since 3.x tags and
    /// its comparison allowed that; build metadata does not take part in
    /// the order and is dropped.
    pub(super) fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (core, pre_release) = match text.split_once('-') {
            Some((core, pre_release)) => (core, Some(pre_release)),
            None => (text, None),
        };

        let mut numbers = [0; 3];
        let mut parts = core.split('.');
        for number in &mut numbers {
            match parts.next() {
                Some(part) => *number = plain_number(part)?,
                None => break,
            }
        }
        if parts.next().is_some() || core.is_empty() {
            return None;
        }

        let pre_release = match pre_release {
            None => Vec::new(),
            Some(pre_release) => pre_release
                .split('.')
                .map(|part| {
                    let valid = !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
                    valid.then(|| match plain_number(part) {
                        Some(number) => Identifier::Number(number),
                        None => Identifier::Text(part.to_string()),
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Version {
            numbers,
            pre_release,
        })
    }
}

/// Digits only: `u64::from_str` would also take a sign.
fn plain_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (self.pre_release.is_empty(), other.pre_release.is_empty()) {
                (true, true) => Ordering::Equal,
                // A release comes after its own pre-releases.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre_release.cmp(&other.pre_release),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        for (index, part) in self.pre_release.iter().enumerate() {
            f.write_str(if index == 0 { "-" } else { "." })?;
            match part {
                Identifier::Number(number) => write!(f, "{number}")?,
                Identifier::Text(text) => f.write_str(text)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text} is a version"))
    }

    #[test]
    fn versions_are_ordered_as_semantic_versioning_orders_them() {
        let ascending = [
            "3.3.0",
            "3.10.0",
            "4.0.0-alpha",
            "4.0.0-alpha.1",
            "4.0.0-alpha.beta",
            "4.0.0-rc.1",
            "4.0.0-rc.2",
            "4.0.0-rc.10",
            "4.0.0",
            "4.0.1",
            "4.1.0",
            "10.0.0",
        ];
        for pair in ascending.windows(2) {
            assert!(
                version(pair[0]) < version(pair[1]),
                "{} < {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn tags_are_read_with_their_prefix_and_without_build_metadata() {
        assert_eq!(version("v4.0.1"), version("4.0.1"));
        assert_eq!(version(" v4.0.1\n"), version("4.0.1"));
        assert_eq!(version("4.0.1+build.5"), version("4.0.1"));
        assert_eq!(version("4.1"), version("4.1.0"));
        assert_eq!(version("4"), version("4.0.0"));
        assert_eq!(version("v4.1.0-rc.1").to_string(), "4.1.0-rc.1");
        assert_eq!(version("2.3").to_string(), "2.3.0");
    }

    #[test]
    fn what_is_no_version_is_not_read_as_version_zero() {
        for text in [
            "",
            "v",
            "dev",
            "latest",
            "4.x",
            "4.0.0.1",
            "4..0",
            "-1.0.0",
            "+1.0.0",
            "4.0.0-",
            "4.0.0-rc..1",
            "4.0.0-rc_1",
            "nightly-2026-12-09",
        ] {
            assert_eq!(Version::parse(text), None, "{text:?}");
        }
    }
}
