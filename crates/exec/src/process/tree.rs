//! The members of a process tree that a group signal does not reach.
//!
//! Killing the process group stops everything a command started, unless a
//! descendant left the group: `timeout(1)` and every job of a shell with job
//! control make their own group, a daemonising program makes its own session.
//! Those are found here through the process table, by following parent links
//! from the child while it is still alive, and signalled one by one.
//!
//! A process that was re-parented before the first look (its parent exited)
//! cannot be found this way; nothing short of a container can.

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

/// One row of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    /// When the process started, in whatever unit the system reports. With
    /// the pid it identifies a process for good: a pid is reused, a pid with
    /// the same start time is not.
    started: u64,
}

/// The descendants of one child, remembered across the polite signal and the
/// kill so that they can still be reached once their parents are gone.
#[derive(Debug)]
pub(super) struct Descendants {
    root: i32,
    /// The group the child leads, when it leads one. Its members get the
    /// group signal and are not signalled a second time here.
    group: Option<i32>,
    known: Vec<Process>,
}

impl Descendants {
    pub(super) fn of(root: u32, leads_group: bool) -> Option<Descendants> {
        let root = i32::try_from(root).ok()?;
        Some(Descendants {
            root,
            group: leads_group.then_some(root),
            known: Vec::new(),
        })
    }

    /// Looks at the process table again. `root_alive` says whether the child
    /// itself has not been reaped yet; after that its pid means nothing.
    pub(super) fn refresh(&mut self, root_alive: bool) {
        self.known = descendants(&process_table(), self.root, root_alive, &self.known);
    }

    /// Signals every known descendant outside the child's group.
    pub(super) fn signal(&self, signal: Signal) {
        for process in &self.known {
            if Some(process.group) != self.group {
                // Fails only for a process that is already gone.
                let _ = kill(Pid::from_raw(process.pid), signal);
            }
        }
    }
}

/// Everything in `table` that descends from `root` (when it is alive) or from
/// a process of `known` that is still the same process.
fn descendants(table: &[Process], root: i32, root_alive: bool, known: &[Process]) -> Vec<Process> {
    let mut found: Vec<Process> = table
        .iter()
        .filter(|process| {
            known
                .iter()
                .any(|old| old.pid == process.pid && old.started == process.started)
        })
        .copied()
        .collect();
    let mut parents: Vec<i32> = found.iter().map(|process| process.pid).collect();
    if root_alive {
        parents.push(root);
    }
    while let Some(parent) = parents.pop() {
        for process in table {
            let new = process.parent == parent
                && process.pid != root
                && found.iter().all(|seen| seen.pid != process.pid);
            if new {
                found.push(*process);
                parents.push(process.pid);
            }
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn process_table() -> Vec<Process> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            parse_stat(pid, &stat)
        })
        .collect()
}

/// Reads one `/proc/<pid>/stat` line (proc(5)). The command name sits in
/// parentheses and may itself contain spaces and parentheses, so the fields
/// are counted from the last `)`: state, parent, group, ..., and the start
/// time as the twentieth.
#[cfg(any(target_os = "linux", test))]
fn parse_stat(pid: i32, stat: &str) -> Option<Process> {
    let (_, after_name) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = after_name.split_ascii_whitespace().collect();
    Some(Process {
        pid,
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS has no /proc; the process table is read through libproc"
)]
fn process_table() -> Vec<Process> {
    use nix::libc;

    // SAFETY: a null buffer of size zero only asks how many processes exist.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    // Room for the processes that start between the two calls.
    let mut pids: Vec<libc::pid_t> = vec![0; count + 64];
    let Ok(bytes) = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice())) else {
        return Vec::new();
    };
    // SAFETY: the buffer is valid for writes of `bytes` bytes and the call
    // writes no more than that.
    let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(filled).unwrap_or(0).min(pids.len()));

    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    let Ok(size_arg) = libc::c_int::try_from(size) else {
        return Vec::new();
    };
    pids.into_iter()
        .filter_map(|pid| {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
            // SAFETY: `info` is valid for writes of `size` bytes and the call
            // writes no more than that.
            let written = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size_arg,
                )
            };
            // Another user's process, or one that exited meanwhile.
            if usize::try_from(written) != Ok(size) {
                return None;
            }
            // SAFETY: the structure is plain integers and byte arrays, was
            // zeroed, and the call reported that it filled all of it.
            let info = unsafe { info.assume_init() };
            Some(Process {
                pid,
                parent: i32::try_from(info.pbi_ppid).ok()?,
                group: i32::try_from(info.pbi_pgid).ok()?,
                started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            })
        })
        .collect()
}

/// No process table is read on the other Unix systems: the group signal is
/// all a tree gets there.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_table() -> Vec<Process> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, parent: i32, group: i32) -> Process {
        Process {
            pid,
            parent,
            group,
            started: u64::try_from(pid).unwrap() * 10,
        }
    }

    #[test]
    fn descendants_are_found_through_parent_links_whatever_their_group() {
        let table = [
            process(1, 0, 1),
            process(100, 1, 100),
            process(101, 100, 100),
            process(102, 101, 102),
            process(103, 102, 102),
            process(200, 1, 200),
            process(201, 200, 200),
        ];
        let mut found = descendants(&table, 100, true, &[]);
        found.sort_by_key(|process| process.pid);
        let pids: Vec<i32> = found.iter().map(|process| process.pid).collect();
        assert_eq!(pids, [101, 102, 103]);
    }

    #[test]
    fn known_descendants_are_followed_after_the_root_is_gone() {
        let before = [
            process(100, 1, 100),
            process(101, 100, 101),
            process(102, 101, 101),
        ];
        let known = descendants(&before, 100, true, &[]);
        assert_eq!(known.len(), 2);

        // The root was reaped and 101 exited: 102 now belongs to init, and a
        // new, unrelated process got the pid 101 and a child of its own.
        let reused = Process {
            started: 999_999,
            ..process(101, 1, 101)
        };
        let after = [
            reused,
            process(102, 1, 101),
            process(103, 101, 103),
            process(104, 102, 101),
        ];
        let mut found = descendants(&after, 100, false, &known);
        found.sort_by_key(|process| process.pid);
        let pids: Vec<i32> = found.iter().map(|process| process.pid).collect();
        assert_eq!(
            pids,
            [102, 104],
            "the reused pid and its child are not ours"
        );
    }

    #[test]
    fn a_reaped_root_without_known_descendants_finds_nothing() {
        let table = [process(100, 1, 100), process(101, 100, 100)];
        assert!(descendants(&table, 100, false, &[]).is_empty());
    }

    #[test]
    fn stat_lines_are_read_past_a_command_name_with_spaces_and_parentheses() {
        let line = "4242 (tmux: server (1)) S 1 4242 4242 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 987654 1000 200";
        assert_eq!(
            parse_stat(4242, line),
            Some(Process {
                pid: 4242,
                parent: 1,
                group: 4242,
                started: 987_654,
            })
        );
        assert_eq!(parse_stat(1, "1 (init) S 0"), None);
        assert_eq!(parse_stat(1, "garbage"), None);
    }

    #[test]
    fn the_process_table_holds_this_process() {
        let table = process_table();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let own = i32::try_from(std::process::id()).unwrap();
            assert!(table.iter().any(|process| process.pid == own));
        } else {
            assert!(table.is_empty());
        }
    }
}
