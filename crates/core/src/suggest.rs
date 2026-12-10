//! Which known name a mistyped one most likely stands for.

/// The one of `names` that `typed` most likely stands for: at most two
/// edits away, as 3.x suggested them, and never a name with nothing in
/// common with what was typed. The first of equally close names wins.
pub fn closest<'n>(names: impl IntoIterator<Item = &'n str>, typed: &str) -> Option<&'n str> {
    let typed = typed.to_lowercase();
    names
        .into_iter()
        .map(|name| (edits_between(&typed, name), name))
        .filter(|(edits, name)| {
            *edits <= 2 && *edits < typed.chars().count().max(name.chars().count())
        })
        .min_by_key(|(edits, _)| *edits)
        .map(|(_, name)| name)
}

/// The number of single-character edits between two names: insertions,
/// deletions, substitutions, and swaps of two neighbours.
fn edits_between(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    // rows[i][j]: the edits between the first i characters of `a` and the
    // first j of `b`.
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    rows[0] = (0..=b.len()).collect();
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let substitution = usize::from(a[i - 1] != b[j - 1]);
            let mut edits = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + substitution);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                edits = edits.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = edits;
        }
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 5] = ["fix", "run", "model", "mode", "quit"];

    #[test]
    fn edits_count_a_swap_of_neighbours_as_one() {
        assert_eq!(edits_between("fix", "fix"), 0);
        assert_eq!(edits_between("fxi", "fix"), 1);
        assert_eq!(edits_between("rnu", "run"), 1);
        assert_eq!(edits_between("fx", "fix"), 1);
        assert_eq!(edits_between("fiix", "fix"), 1);
        assert_eq!(edits_between("fax", "fix"), 1);
        assert_eq!(edits_between("abc", "run"), 3);
        assert_eq!(edits_between("", "run"), 3);
    }

    #[test]
    fn the_nearest_name_within_two_edits_is_the_one_meant() {
        for (typed, meant) in [
            ("fxi", "fix"),
            ("rnu", "run"),
            ("modle", "model"),
            ("QUITE", "quit"),
            ("mdl", "model"),
        ] {
            assert_eq!(closest(NAMES, typed), Some(meant), "{typed}");
        }
        // Equally far from two names: the one listed first.
        assert_eq!(closest(NAMES, "modet"), Some("model"));
        assert_eq!(closest(["mode", "model"], "modet"), Some("mode"));
    }

    #[test]
    fn a_name_that_resembles_none_gets_no_suggestion() {
        // Two edits from `run` would be every two-letter word, and three
        // letters with nothing of it would be all of them replaced.
        for typed in ["zz", "qqq", "", "conversation"] {
            assert_eq!(closest(NAMES, typed), None, "{typed:?}");
        }
    }
}
