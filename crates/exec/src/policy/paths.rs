//! Paths and names as written in a command, judged without touching the
//! file system: the policy has to be deterministic and must not depend on
//! what happens to exist where it runs.

use crate::workspace::{Sensitive, sensitive_names};

/// Where a path starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Anchor {
    /// `/`.
    Root,
    /// `~`, `$HOME`.
    Home,
    /// `~/..`: the directory that holds every home.
    AboveHome,
    /// `~name`: another user's home directory.
    OtherHome,
    /// The working directory.
    Here,
    /// A variable or a directory-stack entry: not known before the shell
    /// runs.
    Unknown,
}

/// A path reduced the way reading it would: `.` and empty components
/// dropped, `..` applied, the home directory recognised however it is
/// written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lexical {
    pub anchor: Anchor,
    pub parts: Vec<String>,
}

/// What kind of device a path under `/dev` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Device {
    /// Writing to it loses nothing: `/dev/null`, a terminal, a descriptor.
    Harmless,
    /// A disk, a partition, or the machine's memory.
    Storage,
    /// Anything else: not known to be safe to write to.
    Other,
}

/// Directories directly under the root whose loss breaks the system or
/// takes every user's data with it. Compared in lower case: the default
/// macOS file system ignores case.
const SYSTEM_TOP: &[&str] = &[
    "applications",
    "bin",
    "boot",
    "cores",
    "dev",
    "etc",
    "home",
    "lib",
    "lib32",
    "lib64",
    "libx32",
    "library",
    "media",
    "mnt",
    "opt",
    "private",
    "proc",
    "root",
    "run",
    "sbin",
    "srv",
    "sys",
    "system",
    "users",
    "usr",
    "var",
    "volumes",
];

impl Lexical {
    pub fn of(shown: &str) -> Self {
        let text = shown.trim();
        let home = ["$HOME", "${HOME}", "~"].into_iter().find_map(|prefix| {
            text.strip_prefix(prefix)
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        let (mut anchor, rest) = match home {
            Some(rest) => (Anchor::Home, rest),
            None if text.starts_with('/') => (Anchor::Root, text),
            None if text.starts_with('~') => {
                let (user, rest) =
                    text[1..].split_at(text[1..].find('/').unwrap_or(text.len() - 1));
                // `~+`, `~-` and `~2` are the working directory and entries
                // of the directory stack.
                if user.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                    (Anchor::OtherHome, rest)
                } else {
                    (Anchor::Unknown, text)
                }
            }
            None if text.starts_with('$') => (Anchor::Unknown, text),
            None => (Anchor::Here, text),
        };
        let mut parts: Vec<String> = Vec::new();
        for part in rest.split('/') {
            match part {
                "" | "." => {}
                ".." => match parts.last().map(String::as_str) {
                    Some("..") => parts.push(part.to_owned()),
                    Some(_) => {
                        parts.pop();
                    }
                    None => match anchor {
                        Anchor::Root | Anchor::AboveHome => {}
                        Anchor::Home | Anchor::OtherHome => anchor = Anchor::AboveHome,
                        Anchor::Here | Anchor::Unknown => parts.push(part.to_owned()),
                    },
                },
                name => parts.push(name.to_owned()),
            }
        }
        Lexical { anchor, parts }
    }

    fn lower(&self, index: usize) -> Option<String> {
        self.parts.get(index).map(|part| part.to_ascii_lowercase())
    }

    /// Deleting, moving or re-owning this would take the system, a home
    /// directory, or all of either's contents.
    pub fn is_critical(&self) -> bool {
        // The directory itself, or everything in it.
        let whole = |depth: usize| match &self.parts[depth..] {
            [] => true,
            [pattern] => matches_everything(pattern),
            _ => false,
        };
        match self.anchor {
            Anchor::AboveHome => true,
            Anchor::Home | Anchor::OtherHome => whole(0),
            Anchor::Here | Anchor::Unknown => false,
            Anchor::Root => {
                if whole(0) {
                    return true;
                }
                let Some(top) = self.lower(0) else {
                    return false;
                };
                if !SYSTEM_TOP.contains(&top.as_str()) {
                    return false;
                }
                if whole(1) {
                    return true;
                }
                let second = self.lower(1).unwrap_or_default();
                let below = match top.as_str() {
                    // Any one user's home directory.
                    "home" | "users" => true,
                    "system" | "library" => true,
                    "usr" => matches!(
                        second.as_str(),
                        "bin"
                            | "include"
                            | "lib"
                            | "lib32"
                            | "lib64"
                            | "libexec"
                            | "local"
                            | "sbin"
                            | "share"
                    ),
                    "var" => matches!(second.as_str(), "db" | "lib" | "log" | "root" | "spool"),
                    "private" => matches!(second.as_str(), "etc" | "var"),
                    _ => false,
                };
                below && whole(2)
            }
        }
    }

    /// Whether the path, as written, leaves the working directory: it is
    /// absolute, starts at a home directory, or climbs out with `..`.
    pub fn leaves_working_directory(&self) -> bool {
        match self.anchor {
            Anchor::Root | Anchor::Home | Anchor::AboveHome | Anchor::OtherHome => true,
            Anchor::Here => self.parts.first().is_some_and(|part| part == ".."),
            Anchor::Unknown => false,
        }
    }

    /// `*` or `.*` in the working directory.
    pub fn is_bare_wildcard(&self) -> bool {
        self.anchor == Anchor::Here
            && matches!(self.parts.as_slice(), [pattern] if matches_everything(pattern))
    }

    pub fn device(&self) -> Option<Device> {
        if self.anchor != Anchor::Root || self.lower(0).as_deref() != Some("dev") {
            return None;
        }
        let name = self.parts.get(1)?.as_str();
        let harmless = matches!(
            name,
            "null"
                | "zero"
                | "full"
                | "random"
                | "urandom"
                | "stdin"
                | "stdout"
                | "stderr"
                | "console"
                | "ptmx"
                | "fd"
                | "pts"
                | "shm"
                | "mqueue"
        ) || name.starts_with("tty")
            || name.starts_with("pty")
            || name.starts_with("cu.");
        if harmless {
            return Some(Device::Harmless);
        }
        let storage = matches!(
            name,
            "mem" | "kmem" | "port" | "mapper" | "disk" | "md" | "block" | "dsk" | "rdsk"
        ) || names_storage(name);
        Some(if storage {
            Device::Storage
        } else {
            Device::Other
        })
    }

    /// A place that belongs to the operating system rather than to a user
    /// or a project.
    pub fn is_system(&self) -> bool {
        if self.anchor != Anchor::Root {
            return false;
        }
        let (Some(top), second) = (self.lower(0), self.lower(1).unwrap_or_default()) else {
            return false;
        };
        match top.as_str() {
            "bin" | "boot" | "etc" | "lib" | "lib32" | "lib64" | "libx32" | "sbin" | "sys"
            | "proc" | "system" | "library" => true,
            "usr" => second != "local",
            "private" => second == "etc",
            "var" => matches!(second.as_str(), "db" | "lib" | "root" | "spool"),
            _ => false,
        }
    }

    /// Set when writing the path changes what will be executed later.
    pub fn sensitive(&self) -> Option<Sensitive> {
        let names: Vec<&str> = self.parts.iter().map(String::as_str).collect();
        sensitive_names(&names)
    }
}

/// A pattern that matches every name, or every hidden name: `*`, `.*`,
/// `**`, `.[!.]*`.
fn matches_everything(pattern: &str) -> bool {
    pattern.contains('*')
        && pattern
            .chars()
            .all(|c| matches!(c, '*' | '.' | '?' | '[' | ']' | '!' | '^'))
}

/// Disk and partition device names on Linux, macOS and the BSDs.
fn names_storage(name: &str) -> bool {
    // `sda`, `sdb1`, `xvdf`, `vdaa2`: letters, then a partition number.
    const LETTERED: [&str; 4] = ["xvd", "sd", "hd", "vd"];
    // `nvme0n1p2`, `disk0s1`, `mmcblk0p1`, `dm-0`: a number first.
    const NUMBERED: [&str; 16] = [
        "nvme", "mmcblk", "rdisk", "disk", "loop", "dm-", "md", "sr", "nbd", "zram", "zd", "ram",
        "mtdblock", "mtd", "ada", "da",
    ];
    // A pattern names every device it can match: `sd*`, `nvme?n1`, `*`.
    if let Some(pattern) = name.find(['*', '?', '[']) {
        let literal = &name[..pattern];
        return LETTERED
            .iter()
            .chain(&NUMBERED)
            .any(|family| family.starts_with(literal) || literal.starts_with(family));
    }
    let lettered = LETTERED.iter().any(|family| {
        name.strip_prefix(family).is_some_and(|rest| {
            let letters = rest.chars().take_while(char::is_ascii_lowercase).count();
            (1..=3).contains(&letters) && rest[letters..].chars().all(|c| c.is_ascii_digit())
        })
    });
    lettered
        || NUMBERED.iter().any(|family| {
            name.strip_prefix(family).is_some_and(|rest| {
                rest.starts_with(|c: char| c.is_ascii_digit())
                    && rest.chars().all(|c| c.is_ascii_alphanumeric())
            })
        })
}

/// Files that hold credentials, by exact name.
const SECRET_FILES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".pgpass",
    ".my.cnf",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".dockercfg",
    ".htpasswd",
    ".vault-token",
    "credentials",
    ".credentials",
];

/// Stems that hold credentials whatever the data format.
const SECRET_STEMS: &[&str] = &["credentials", "secrets"];
const DATA_FORMATS: &[&str] = &[
    "json", "yaml", "yml", "toml", "ini", "xml", "csv", "db", "env",
];

const PRIVATE_KEY_NAMES: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
const KEY_EXTENSIONS: &[&str] = &[
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".keychain",
    ".keychain-db",
];

/// Suffixes of files that document an environment file instead of being one.
const EXAMPLE_SUFFIXES: &[&str] = &[
    ".example",
    ".sample",
    ".template",
    ".tmpl",
    ".dist",
    ".default",
    ".defaults",
    ".schema",
];

/// Says whether a command word names a file that holds secrets. Also sees
/// the file in `--option=file`, `key=file` and curl's `@file`.
pub(super) fn secret_file(word: &str) -> bool {
    let value = word.split_once('=').map(|(_, value)| value);
    [Some(word), value]
        .into_iter()
        .flatten()
        .any(|candidate| names_secret(candidate.trim_start_matches('@')))
}

fn names_secret(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let Some((last, parents)) = parts.split_last() else {
        return false;
    };
    // `.env*` is as good as `.env` once the shell has expanded it.
    let file = last.trim_end_matches(['*', '?']);
    let parent = parents.last().copied();
    let within = |dir: &str| parts.contains(&dir);

    if within(".ssh") {
        let public = file.starts_with("known_hosts")
            || file.starts_with("authorized_keys")
            || file.ends_with(".pub");
        return !public;
    }
    if within(".gnupg") {
        return true;
    }
    let by_location = matches!(
        (parent, file),
        (Some(".kube"), "config")
            | (Some(".docker"), "config.json")
            | (Some("gpterminal"), "config.yaml" | "config.yml")
            | (Some("etc"), "shadow" | "gshadow")
    ) || (parts.first() == Some(&"proc") && file == "environ");
    if by_location {
        return true;
    }

    let environment = file == ".env"
        || file == ".envrc"
        || (file.starts_with(".env.") && !EXAMPLE_SUFFIXES.iter().any(|s| file.ends_with(s)))
        || (file.len() > ".env".len() && file.ends_with(".env"));
    let private_key = !file.ends_with(".pub")
        && (PRIVATE_KEY_NAMES.iter().any(|name| file.contains(name))
            || KEY_EXTENSIONS.iter().any(|ext| file.ends_with(ext)));
    let named = SECRET_FILES.contains(&file)
        || file.split_once('.').is_some_and(|(stem, format)| {
            SECRET_STEMS.contains(&stem) && DATA_FORMATS.contains(&format)
        });
    environment || private_key || named
}

/// Words that mark a variable as holding a secret when they end one of the
/// `_`-separated parts of its name.
const SECRET_WORDS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIAL",
    "APIKEY",
];

/// Says whether a variable name reads as a credential: `OPENAI_API_KEY`,
/// `GH_TOKEN`, `PGPASSWORD`. A name that only contains such a word inside
/// another (`TOKENIZER`) or that points at a location (`PASSWORD_FILE`) does
/// not.
pub(super) fn secret_variable(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let parts: Vec<&str> = upper.split('_').filter(|part| !part.is_empty()).collect();
    if matches!(parts.last(), Some(&"FILE" | &"PATH" | &"DIR")) {
        return false;
    }
    let single = parts.iter().any(|part| {
        let singular = part.strip_suffix('S').unwrap_or(part);
        SECRET_WORDS
            .iter()
            .any(|word| part.ends_with(word) || singular.ends_with(word))
    });
    let paired = parts.windows(2).any(|pair| {
        matches!(pair[0], "API" | "PRIVATE" | "ACCESS") && matches!(pair[1], "KEY" | "KEYS")
    });
    single || paired
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_reduced_as_if_read() {
        for (written, anchor, parts) in [
            ("/", Anchor::Root, vec![]),
            ("//", Anchor::Root, vec![]),
            ("/etc/../etc/.", Anchor::Root, vec!["etc"]),
            ("/usr//local/", Anchor::Root, vec!["usr", "local"]),
            ("/..", Anchor::Root, vec![]),
            ("~", Anchor::Home, vec![]),
            ("~/", Anchor::Home, vec![]),
            ("$HOME/x", Anchor::Home, vec!["x"]),
            ("${HOME}", Anchor::Home, vec![]),
            ("~/..", Anchor::AboveHome, vec![]),
            ("~/a/../..", Anchor::AboveHome, vec![]),
            ("~root", Anchor::OtherHome, vec![]),
            ("~root/x", Anchor::OtherHome, vec!["x"]),
            ("~root/..", Anchor::AboveHome, vec![]),
            ("~+/x", Anchor::Unknown, vec!["~+", "x"]),
            ("~-", Anchor::Unknown, vec!["~-"]),
            ("$DIR/x", Anchor::Unknown, vec!["$DIR", "x"]),
            ("$HOMEWORK", Anchor::Unknown, vec!["$HOMEWORK"]),
            ("a/./b/../c", Anchor::Here, vec!["a", "c"]),
            ("../..", Anchor::Here, vec!["..", ".."]),
            ("a/../../b", Anchor::Here, vec!["..", "b"]),
            (".", Anchor::Here, vec![]),
        ] {
            let lexical = Lexical::of(written);
            assert_eq!(lexical.anchor, anchor, "{written}");
            assert_eq!(lexical.parts, parts, "{written}");
        }
    }

    #[test]
    fn roots_homes_and_system_directories_are_critical() {
        for critical in [
            "/",
            "/*",
            "//",
            "/*/",
            "/.*",
            "/etc",
            "/etc/",
            "/etc/*",
            "/etc/.",
            "/etc/../etc",
            "/usr/",
            "/proc/*",
            "/home",
            "/Users",
            "/root",
            "/opt",
            "/usr/local",
            "/usr/local/*",
            "/var/log",
            "/home/alice",
            "/Users/alice/*",
            "/System/Library",
            "/private/etc",
            "/ETC",
            "~",
            "~/",
            "~/*",
            "~/.*",
            "$HOME",
            "$HOME/",
            "$HOME/*",
            "${HOME}",
            "~/..",
            "~root",
            "~alice/*",
            "~alice/..",
        ] {
            assert!(Lexical::of(critical).is_critical(), "{critical}");
        }
    }

    #[test]
    fn project_and_temporary_paths_are_not_critical() {
        for ordinary in [
            ".",
            "..",
            "*",
            ".*",
            "build",
            "./target/debug",
            "/tmp/build",
            "/tmp/*",
            "/etc/nginx/sites-enabled/old",
            "/usr/local/share/app",
            "/home/alice/project",
            "/var/tmp/x",
            "/opt/app/cache",
            "~/project",
            "~/.cache/*",
            "$DIR",
            "$DIR/*",
            "~other/project",
            "~+",
            "~-/*",
            "/srv/www/site",
        ] {
            assert!(!Lexical::of(ordinary).is_critical(), "{ordinary}");
        }
        for (path, leaves) in [
            ("/etc/hosts", true),
            ("~/notes", true),
            ("$HOME", true),
            ("~root/x", true),
            ("../sibling", true),
            ("a/../../b", true),
            ("src/main.rs", false),
            ("a/../b", false),
            (".", false),
            ("$DIR/x", false),
        ] {
            assert_eq!(
                Lexical::of(path).leaves_working_directory(),
                leaves,
                "{path}"
            );
        }
        assert!(Lexical::of("*").is_bare_wildcard());
        assert!(Lexical::of("./.*").is_bare_wildcard());
        assert!(!Lexical::of("*.log").is_bare_wildcard());
        assert!(!Lexical::of("/tmp/*").is_bare_wildcard());
    }

    #[test]
    fn storage_devices_are_told_from_harmless_ones() {
        for storage in [
            "/dev/sda",
            "/dev/sda1",
            "/dev/sdaa",
            "/dev/hda",
            "/dev/vda2",
            "/dev/xvdf",
            "/dev/nvme0",
            "/dev/nvme0n1p2",
            "/dev/mmcblk0",
            "/dev/mmcblk0p1",
            "/dev/disk0",
            "/dev/disk2s1",
            "/dev/rdisk0",
            "/dev/loop3",
            "/dev/dm-0",
            "/dev/md0",
            "/dev/mapper/root",
            "/dev/disk/by-id/ata-x",
            "/dev/mem",
            "/dev/kmem",
        ] {
            assert_eq!(
                Lexical::of(storage).device(),
                Some(Device::Storage),
                "{storage}"
            );
        }
        for harmless in [
            "/dev/null",
            "/dev/zero",
            "/dev/stdout",
            "/dev/stderr",
            "/dev/tty",
            "/dev/fd/3",
            "/dev/pts/2",
            "/dev/ttyUSB0",
            "/dev/shm/cache",
        ] {
            assert_eq!(
                Lexical::of(harmless).device(),
                Some(Device::Harmless),
                "{harmless}"
            );
        }
        for other in [
            "/dev/sdcard-notes",
            "/dev/diskarbitration",
            "/dev/random-thing",
            "/dev/loop-control",
            "/dev/data",
        ] {
            assert_eq!(Lexical::of(other).device(), Some(Device::Other), "{other}");
        }
        for not_a_device in ["/dev", "dev/sda", "/devices/sda", "~/dev/sda"] {
            assert_eq!(Lexical::of(not_a_device).device(), None, "{not_a_device}");
        }
    }

    #[test]
    fn system_locations_are_recognised() {
        for system in [
            "/etc/passwd",
            "/etc/hosts",
            "/usr/bin/env",
            "/boot/grub/grub.cfg",
            "/proc/sys/vm/drop_caches",
            "/sys/power/state",
            "/Library/LaunchDaemons/x.plist",
            "/private/etc/hosts",
            "/var/spool/cron/root",
        ] {
            assert!(Lexical::of(system).is_system(), "{system}");
        }
        for ordinary in [
            "/usr/local/bin/tool",
            "/tmp/x",
            "/var/tmp/x",
            "/var/log/app.log",
            "/home/alice/x",
            "etc/passwd",
            "~/etc/passwd",
            "/opt/app/x",
        ] {
            assert!(!Lexical::of(ordinary).is_system(), "{ordinary}");
        }
    }

    #[test]
    fn files_that_hold_secrets_are_recognised_by_name() {
        for secret in [
            ".env",
            ".env.local",
            "config/.env",
            "$HOME/.env",
            "*/.env",
            ".env*",
            ".ENV",
            ".envrc",
            "prod.env",
            "x.env",
            "~/.ssh/id_rsa",
            "~/.ssh/id_ed25519",
            "./id_rsa",
            "ID_RSA",
            "myid_rsa",
            "id_rsa.bak",
            "~/.ssh/config",
            "~/.ssh/",
            "~/.ssh",
            "server.pem",
            "tls/server.key",
            ".netrc",
            "~/.aws/credentials",
            "credentials.json",
            "secrets.yaml",
            "~/.kube/config",
            "~/.docker/config.json",
            "~/.config/gpterminal/config.yaml",
            "/etc/shadow",
            "/proc/self/environ",
            "~/.gnupg/private-keys-v1.d/x",
            "--env-file=.env",
            "if=.env",
            "@.env",
            "file=@id_rsa",
        ] {
            assert!(secret_file(secret), "{secret}");
        }
    }

    #[test]
    fn look_alikes_are_not_secret_files() {
        for public in [
            ".env.example",
            ".env.sample",
            "config/.env.template",
            ".environment",
            "id_rsa.pub",
            "~/.ssh/id_ed25519.pub",
            "~/.ssh/known_hosts",
            ".ssh/authorized_keys",
            "credentials_test.go",
            "docs/credentials-howto.md",
            "src/credentials.rs",
            "a/.pem/b",
            "environment.md",
            "config.yaml",
            "kube/config.md",
            "update .env handling",
            "token.txt",
            "README.md",
            "",
            "/",
        ] {
            assert!(!secret_file(public), "{public}");
        }
    }

    #[test]
    fn credential_variables_are_recognised_by_name() {
        for secret in [
            "OPENAI_API_KEY",
            "API_KEY",
            "api_key",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "TOKEN",
            "MY_TOKEN",
            "A_TOKEN",
            "MY_PASSWORD",
            "DB_PASSWORD",
            "PGPASSWORD",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "SSH_PRIVATE_KEY",
            "CLIENT_SECRET",
            "APP_SECRETS",
            "DOCKER_CREDENTIALS",
            "GPG_PASSPHRASE",
        ] {
            assert!(secret_variable(secret), "{secret}");
        }
        for plain in [
            "PATH",
            "HOME",
            "KEY",
            "SSH_KEY",
            "KEY_FILE",
            "SSH_AUTH_SOCK",
            "TOKENIZER",
            "SECRETARY",
            "PASSWORD_FILE",
            "CREDENTIALS_DIR",
            "PRIVATE_KEY_PATH",
            "PWD",
            "OLDPWD",
            "x",
            "",
        ] {
            assert!(!secret_variable(plain), "{plain}");
        }
    }
}
