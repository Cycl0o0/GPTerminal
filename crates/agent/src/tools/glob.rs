//! `glob`: find files by a path pattern.
//!
//! A pattern is matched part by part against a path: `*`, `?` and `[...]`
//! stay within one name, `**` stands for any number of directories, and
//! `{a,b}` is written out into separate patterns first. A hidden directory
//! is entered only by a part that names it with its leading dot, so
//! `**/*.yml` leaves `.git` and `.venv` alone while `.github/**/*.yml`
//! finds the workflows. The search starts in the directory the pattern
//! names before its first wildcard, which is how a directory that
//! `.gitignore` excludes can still be listed by naming it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::search::{Stopped, walk};
use super::{Call, Flow, Reply, Tools, blocking, parse, shown_from};

/// Paths one `glob` call returns.
const MAX_GLOB_RESULTS: usize = 200;

/// Bytes a pattern may have, which is more than a path has. A longer one
/// was not written to find files.
const MAX_PATTERN_BYTES: usize = 4096;

/// `{a,b}` groups a pattern may hold, nested ones included. Each one is
/// written out in a pass over the whole pattern.
const MAX_GROUPS: usize = 32;

/// Patterns a single one may expand to through its `{a,b}` groups.
const MAX_ALTERNATIVES: usize = 256;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

impl Tools {
    pub(super) async fn glob(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let args: GlobArgs = parse(arguments)?;
        let pattern = args.pattern.trim();
        if pattern.is_empty() {
            return Err(Reply::error("pattern cannot be empty"));
        }
        let patterns = Pattern::parse_all(pattern)
            .map_err(|error| Reply::error(format!("invalid glob pattern: {error}")))?;
        let root = self.resolve(args.path.as_deref().unwrap_or_default())?;

        // Each pattern is searched from the directory it names outright;
        // that directory has to lie in the workspace like any other path.
        let mut searches: BTreeMap<PathBuf, Vec<Pattern>> = BTreeMap::new();
        for pattern in patterns {
            let base = self.confined(&root, &pattern.base)?;
            searches.entry(base).or_default().push(pattern);
        }

        let cwd = self.cwd();
        let cancel = call.cancel.clone();
        let mut found = match blocking(move || find(&root, searches, &cwd, &cancel)).await? {
            Ok(found) => found,
            Err(Stopped::Cancelled) => return Err(Reply::cancelled()),
            Err(Stopped::Unsearchable(why)) => return Err(Reply::error(format!("glob: {why}"))),
        };
        if found.is_empty() {
            return Ok(Reply::ok("No files matched."));
        }
        let more = found.len() > MAX_GLOB_RESULTS;
        if more {
            found.pop_last();
        }
        let mut text = found.into_iter().collect::<Vec<_>>().join("\n");
        if more {
            text.push_str(&format!(
                "\n... and more (showing the first {MAX_GLOB_RESULTS}; narrow the pattern to \
                 see the rest)"
            ));
        }
        Ok(Reply::ok(text))
    }
}

/// The paths that match, as results show them, sorted. One more than
/// [`MAX_GLOB_RESULTS`] means there are others.
///
/// `root` is the directory the call names and has to be one that can be
/// listed. A directory a pattern names is another matter, since of
/// `{src,lib}/**` one may well be missing: it is an error only when nothing
/// was found, where "no files matched" would hide a mistyped name.
fn find(
    root: &Path,
    searches: BTreeMap<PathBuf, Vec<Pattern>>,
    cwd: &Path,
    cancel: &CancellationToken,
) -> Result<BTreeSet<String>, Stopped> {
    let unsearchable = |dir: &Path, error: std::io::Error| format!("{}: {error}", dir.display());
    if let Err(error) = fs::read_dir(root) {
        return Err(Stopped::Unsearchable(unsearchable(root, error)));
    }
    let mut found = BTreeSet::new();
    let mut unsearched = None;
    for (base, patterns) in searches {
        if patterns.iter().any(|pattern| pattern.parts.is_empty()) && base.is_file() {
            found.insert(shown_from(cwd, &base));
        }
        let patterns: Vec<Pattern> = patterns
            .into_iter()
            .filter(|pattern| !pattern.parts.is_empty())
            .collect();
        if patterns.is_empty() {
            continue;
        }
        if let Err(error) = fs::read_dir(&base) {
            unsearched.get_or_insert_with(|| unsearchable(&base, error));
            continue;
        }
        let named_hidden: Arc<Vec<GlobMatcher>> = Arc::new(
            patterns
                .iter()
                .flat_map(|pattern| &pattern.parts)
                .filter_map(|part| match part {
                    Part::Name {
                        matcher,
                        names_hidden: true,
                    } => Some(matcher.clone()),
                    _ => None,
                })
                .collect(),
        );
        let entries = walk(&base)
            .filter_entry(move |entry| {
                let name = entry.file_name().to_string_lossy();
                entry.depth() == 0
                    || !entry.file_type().is_some_and(|kind| kind.is_dir())
                    || !name.starts_with('.')
                    || named_hidden.iter().any(|matcher| matcher.is_match(&*name))
            })
            .build();
        for entry in entries {
            if cancel.is_cancelled() {
                return Err(Stopped::Cancelled);
            }
            // What cannot be read further down is passed over: the search
            // covers what it can.
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0 || entry.file_type().is_some_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(&base) else {
                continue;
            };
            let names: Vec<_> = relative.iter().map(|name| name.to_string_lossy()).collect();
            let names: Vec<&str> = names.iter().map(|name| &**name).collect();
            if patterns
                .iter()
                .any(|pattern| matches(&pattern.parts, &names))
            {
                found.insert(shown_from(cwd, entry.path()));
                if found.len() > MAX_GLOB_RESULTS {
                    return Ok(found);
                }
            }
        }
    }
    // A list that was cut short by the cancellation is not the answer.
    if cancel.is_cancelled() {
        return Err(Stopped::Cancelled);
    }
    match unsearched {
        Some(why) if found.is_empty() => Err(Stopped::Unsearchable(why)),
        _ => Ok(found),
    }
}

/// One pattern without `{a,b}` groups.
#[derive(Debug)]
struct Pattern {
    /// The directories it names before its first wildcard, or the whole
    /// path when it has no wildcard at all.
    base: PathBuf,
    /// What must match below `base`. Empty when the pattern names one file.
    parts: Vec<Part>,
}

#[derive(Debug)]
enum Part {
    /// `**`: any number of directories that are not hidden, and at the end
    /// of a pattern any file below them.
    AnyDepth,
    /// One name.
    Name {
        matcher: GlobMatcher,
        /// The part starts with a dot, so it may match a hidden directory.
        names_hidden: bool,
    },
}

impl Pattern {
    fn parse_all(pattern: &str) -> Result<Vec<Pattern>, String> {
        // Patterns are written with `/`. On Windows a backslash is a
        // separator too, and so cannot be an escape there.
        let pattern = if cfg!(windows) {
            pattern.replace('\\', "/")
        } else {
            pattern.to_owned()
        };
        expand(&pattern)?
            .iter()
            .map(|pattern| Pattern::parse(pattern))
            .collect()
    }

    fn parse(pattern: &str) -> Result<Pattern, String> {
        let mut base = PathBuf::new();
        if pattern.starts_with('/') {
            base.push("/");
        }
        let mut names = pattern
            .split('/')
            .filter(|name| !name.is_empty())
            .peekable();
        while let Some(name) = names.next_if(|name| !name.contains(['*', '?', '[', '\\'])) {
            base.push(name);
        }
        let mut parts = Vec::new();
        for name in names {
            if name == "**" {
                // A second one in a row says nothing the first did not.
                if !matches!(parts.last(), Some(Part::AnyDepth)) {
                    parts.push(Part::AnyDepth);
                }
                continue;
            }
            let glob = GlobBuilder::new(name)
                .literal_separator(true)
                .backslash_escape(!cfg!(windows))
                .build()
                .map_err(|error| error.kind().to_string())?;
            parts.push(Part::Name {
                matcher: glob.compile_matcher(),
                names_hidden: name.starts_with('.'),
            });
        }
        Ok(Pattern { base, parts })
    }
}

/// Writes out the `{a,b}` groups of `pattern`, nested ones included, in the
/// order their alternatives are written.
///
/// A pattern comes from a model and may be anything, so its size and the
/// number of its groups are limited before any work is done. The work is a
/// loop and not a function that calls itself for each group: running out
/// of stack cannot be caught and ends the whole program.
fn expand(pattern: &str) -> Result<Vec<String>, String> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(format!(
            "the pattern is longer than {MAX_PATTERN_BYTES} bytes"
        ));
    }
    if group_count(pattern) > MAX_GROUPS {
        return Err(format!(
            "the pattern has more than {MAX_GROUPS} {{a,b}} groups"
        ));
    }
    let mut expanded = Vec::new();
    // Patterns that may still hold a group; the one to look at next is last.
    let mut pending = vec![pattern.to_owned()];
    while let Some(pattern) = pending.pop() {
        let Some((open, close, commas)) = first_group(&pattern)? else {
            if expanded.len() == MAX_ALTERNATIVES {
                return Err(format!(
                    "the pattern expands to more than {MAX_ALTERNATIVES} alternatives"
                ));
            }
            expanded.push(pattern);
            continue;
        };
        let (before, after) = (&pattern[..open], &pattern[close + 1..]);
        let first_alternative = pending.len();
        let mut start = open + 1;
        for end in commas.into_iter().chain([close]) {
            pending.push(format!("{before}{}{after}", &pattern[start..end]));
            start = end + 1;
        }
        pending[first_alternative..].reverse();
    }
    Ok(expanded)
}

/// How many `{` open a group in `pattern`.
fn group_count(pattern: &str) -> usize {
    let mut count = 0;
    let mut escaped = false;
    for c in pattern.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !cfg!(windows) => escaped = true,
            '{' => count += 1,
            _ => {}
        }
    }
    count
}

/// The positions of the first `{`, of the `}` that closes it and of the
/// commas between them that belong to this group.
fn first_group(pattern: &str) -> Result<Option<(usize, usize, Vec<usize>)>, String> {
    let mut open = None;
    let mut depth = 0;
    let mut commas = Vec::new();
    let mut escaped = false;
    for (index, c) in pattern.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !cfg!(windows) => escaped = true,
            '{' => {
                depth += 1;
                open.get_or_insert(index);
            }
            ',' if depth == 1 => commas.push(index),
            '}' if depth > 0 => {
                depth -= 1;
                if let (0, Some(open)) = (depth, open) {
                    return Ok(Some((open, index, commas)));
                }
            }
            _ => {}
        }
    }
    match open {
        Some(_) => Err("unbalanced '{' in pattern".to_owned()),
        None => Ok(None),
    }
}

/// Whether the names of a path, directories first and the file last, match
/// the parts of a pattern.
///
/// The parts are gone through once, keeping for each count of names whether
/// the parts so far can match that many. The work is parts times names
/// however many `**` there are; trying each way to share the names out
/// among them takes time that multiplies with every `**`.
fn matches(parts: &[Part], names: &[&str]) -> bool {
    // The last name is the file; a hidden directory is one before it.
    let hidden_directory = |index: usize| index + 1 < names.len() && names[index].starts_with('.');
    let mut reached = vec![false; names.len() + 1];
    reached[0] = true;
    for part in parts {
        let mut next = vec![false; names.len() + 1];
        match part {
            Part::AnyDepth => {
                // Goes on from any count reached, over names that are not
                // hidden directories.
                let mut open = false;
                for index in 0..=names.len() {
                    open |= reached[index];
                    next[index] = open;
                    if hidden_directory(index) {
                        open = false;
                    }
                }
            }
            Part::Name {
                matcher,
                names_hidden,
            } => {
                for (index, name) in names.iter().enumerate() {
                    next[index + 1] = reached[index]
                        && (*names_hidden || !hidden_directory(index))
                        && matcher.is_match(name);
                }
            }
        }
        if !next.contains(&true) {
            return false;
        }
        reached = next;
    }
    reached[names.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matching(pattern: &str, path: &str) -> bool {
        let names: Vec<&str> = path.split('/').collect();
        Pattern::parse_all(pattern).unwrap().iter().any(|pattern| {
            let base: Vec<_> = pattern
                .base
                .iter()
                .map(|name| name.to_string_lossy())
                .collect();
            names.len() >= base.len()
                && names.iter().zip(&base).all(|(name, base)| name == base)
                && matches(&pattern.parts, &names[base.len()..])
        })
    }

    #[test]
    fn a_star_stays_within_one_name_and_two_stars_span_directories() {
        assert!(matching("*.go", "a.go"));
        assert!(!matching("*.go", "b.txt"));
        assert!(!matching("*.go", "sub/c.go"));
        assert!(matching("**/*.go", "a.go"));
        assert!(matching("**/*.go", "sub/c.go"));
        assert!(matching("**/*.go", "sub/deeper/c.go"));
        assert!(matching("src/**", "src/a/b/c.rs"));
        assert!(matching("src/**/main.rs", "src/main.rs"));
        assert!(!matching("src/**/main.rs", "lib/main.rs"));
        assert!(matching("a?c.[ch]", "abc.h"));
        assert!(!matching("a?c.[ch]", "abc.o"));
    }

    #[test]
    fn two_stars_match_whole_names_only() {
        assert!(matching("**/foo.go", "foo.go"));
        assert!(matching("**/foo.go", "pkg/foo.go"));
        assert!(!matching("**/foo.go", "barfoo.go"));
        assert!(!matching("**/foo.go", "pkg/barfoo.go"));
    }

    #[test]
    fn groups_are_written_out_before_matching() {
        assert!(matching("src/**/*.{ts,tsx}", "src/ui/app.tsx"));
        assert!(!matching("src/**/*.{ts,tsx}", "src/ui/app.js"));
        assert!(matching("{src,lib/core}/*.rs", "lib/core/mod.rs"));
        assert!(matching("*.{a,{b,c}}", "x.c"));
        assert!(matching("{only}.txt", "only.txt"));
        assert_eq!(
            Pattern::parse_all("a{b,c").unwrap_err(),
            "unbalanced '{' in pattern"
        );
        let wide = "{a,b}".repeat(9);
        assert!(
            Pattern::parse_all(&wide)
                .unwrap_err()
                .contains("more than 256 alternatives")
        );
    }

    #[test]
    fn alternatives_come_out_in_the_order_they_are_written() {
        assert_eq!(expand("{b,a}{1,2}").unwrap(), ["b1", "b2", "a1", "a2"]);
        assert_eq!(expand("x{,y{1,2}}z").unwrap(), ["xz", "xy1z", "xy2z"]);
    }

    #[test]
    fn a_pattern_too_long_or_with_too_many_groups_is_refused_before_any_work() {
        let long = format!("src/{}/*.rs", "{a}".repeat(2500));
        assert_eq!(
            Pattern::parse_all(&long).unwrap_err(),
            "the pattern is longer than 4096 bytes"
        );
        assert_eq!(
            Pattern::parse_all(&"{a}".repeat(MAX_GROUPS + 1)).unwrap_err(),
            "the pattern has more than 32 {a,b} groups"
        );
        let most = format!("{}.rs", "{a}".repeat(MAX_GROUPS));
        assert!(matching(&most, &format!("{}.rs", "a".repeat(MAX_GROUPS))));
    }

    #[test]
    fn many_double_stars_cost_no_more_than_one() {
        // Sharing sixty names out among twenty-five `**` one way after
        // another would not end.
        let pattern = format!("{}b", "**/a/".repeat(25));
        let below = "a/".repeat(60);
        assert!(matching(&pattern, &format!("{below}b")));
        assert!(!matching(&pattern, &format!("{below}c")));
        assert!(!matching(&pattern, &format!("{}b", "a/".repeat(24))));
        assert_eq!(Pattern::parse("**/**/**/x").unwrap().parts.len(), 2);
        assert!(matching("**/**/x", "x"));
    }

    #[test]
    fn a_hidden_directory_is_entered_only_by_a_part_that_names_it() {
        assert!(!matching("**/*.yml", ".github/workflows/ci.yml"));
        assert!(!matching("*/config", ".git/config"));
        assert!(matching(".github/**/*.yml", ".github/workflows/ci.yml"));
        assert!(matching("**/.config/*.toml", "home/.config/app.toml"));
        assert!(!matching(".github/**", ".github/.cache/x"));
        assert!(matching(".*/config", ".git/config"));
    }

    #[test]
    fn hidden_files_are_matched_like_any_other() {
        assert!(matching("*", ".gitignore"));
        assert!(matching("**/.env*", "services/api/.env.local"));
        assert!(matching("src/**", "src/.eslintrc"));
    }

    #[test]
    fn the_search_starts_where_the_wildcards_begin() {
        let pattern = Pattern::parse("docs/guide/**/*.md").unwrap();
        assert_eq!(pattern.base, Path::new("docs/guide"));
        assert_eq!(pattern.parts.len(), 2);
        let literal = Pattern::parse("README.md").unwrap();
        assert_eq!(literal.base, Path::new("README.md"));
        assert!(literal.parts.is_empty());
        assert_eq!(
            Pattern::parse("/etc/*.conf").unwrap().base,
            Path::new("/etc")
        );
    }

    #[test]
    fn a_malformed_pattern_is_an_error() {
        assert!(Pattern::parse_all("a[").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_backslash_takes_the_next_character_literally() {
        assert!(matching("\\{a,b\\}.txt", "{a,b}.txt"));
        assert!(matching("lit\\*.txt", "lit*.txt"));
        assert!(!matching("lit\\*.txt", "literal.txt"));
    }
}
