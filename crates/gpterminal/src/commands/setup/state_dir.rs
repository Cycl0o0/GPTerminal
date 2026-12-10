//! Whether the state directory can take a file.
//!
//! `doctor` reports it. `setup` asks before its first question, because
//! everything it goes on to ask ends in one write there.

use std::io;
use std::path::{Path, PathBuf};

/// What trying the directory came to.
#[derive(Debug)]
pub(in crate::commands) enum Probe {
    /// The directory took a file, which is gone again.
    Writable,
    /// The directory is not there yet; the nearest one above it that is
    /// took a file.
    Creatable,
    /// What stands at the path, or at one above it, is no directory.
    NotADirectory(PathBuf),
    /// `at`, the directory or the nearest one above it that exists, took
    /// no file.
    Refused { at: PathBuf, error: io::Error },
}

pub(in crate::commands) fn probe(dir: &Path) -> Probe {
    // Not `exists`, which follows links: a link that leads nowhere is in
    // the way of the directory all the same.
    let Some(existing) = dir
        .ancestors()
        .find(|ancestor| ancestor.symlink_metadata().is_ok())
    else {
        return Probe::Refused {
            at: dir.to_path_buf(),
            error: io::ErrorKind::NotFound.into(),
        };
    };
    if !existing.is_dir() {
        return Probe::NotADirectory(existing.to_path_buf());
    }
    match tempfile::tempfile_in(existing) {
        Ok(_) if existing == dir => Probe::Writable,
        Ok(_) => Probe::Creatable,
        Err(error) => Probe::Refused {
            at: existing.to_path_buf(),
            error,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_that_is_there_or_can_be_made_takes_a_file_and_keeps_none() {
        let home = tempfile::tempdir().expect("tempdir");
        assert!(matches!(probe(home.path()), Probe::Writable));
        assert!(matches!(
            probe(&home.path().join("not").join("yet")),
            Probe::Creatable
        ));
        assert_eq!(
            std::fs::read_dir(home.path()).expect("list").count(),
            0,
            "nothing is left behind and nothing was created"
        );
    }

    #[test]
    fn a_file_in_the_place_of_the_directory_or_above_it_is_found() {
        let home = tempfile::tempdir().expect("tempdir");
        let file = home.path().join("afile");
        std::fs::write(&file, "").expect("write");
        for dir in [file.clone(), file.join("state")] {
            match probe(&dir) {
                Probe::NotADirectory(found) => assert_eq!(found, file),
                other => panic!("{dir:?}: {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_nothing_is_in_the_way_and_a_read_only_directory_refuses() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("tempdir");
        let link = home.path().join("link");
        std::os::unix::fs::symlink(home.path().join("gone"), &link).expect("link");
        assert!(matches!(probe(&link), Probe::NotADirectory(found) if found == link));

        let closed = home.path().join("closed");
        std::fs::create_dir(&closed).expect("mkdir");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o500)).expect("chmod");
        let probed = probe(&closed.join("state"));
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        match probed {
            Probe::Refused { at, error } => {
                assert_eq!(at, closed);
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
            // Root writes wherever it likes.
            Probe::Creatable => {}
            other => panic!("{other:?}"),
        }
    }
}
