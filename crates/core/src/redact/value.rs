//! Telling a credential from code: which key names hold secrets, and which
//! values under such a key are a secret rather than a variable, a type, a
//! path, a placeholder or the name of a mechanism.
//!
//! The same line means different things in different places. `KEY=value`
//! with an upper-case key is data and nearly always a secret; `key: value`
//! may be YAML or a struct field; `f(key=value)` is code. The rules here ask
//! for more evidence the more a place looks like code.

use std::sync::LazyLock;

use regex::Regex;

use super::{MASK, pattern};

/// What kind of secret a key name announces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyClass {
    /// Chosen by a person: short, wordy, possibly with spaces.
    Password,
    /// `auth` alone, which names a mechanism (`AUTH=CRAM-MD5`, `auth:
    /// oauth2`) more often than it holds a credential.
    Auth,
    /// Issued by a machine: a key, a token, a client secret.
    Token,
}

/// How an assignment was written.
#[derive(Debug, Clone, Copy)]
pub(super) struct Written<'a> {
    pub key: &'a str,
    pub class: KeyClass,
    /// The value is a string literal.
    pub quoted: bool,
    /// Environment style: an upper-case key directly followed by `=` or `:`.
    pub data: bool,
    /// The place is code for certain: a member, a keyword argument, a
    /// statement that goes on after the value.
    pub code: bool,
    /// The key starts its line and the value ends it, as a YAML mapping
    /// (`password: value`) or an INI or `.properties` entry
    /// (`spring.datasource.password=value`) is written: configuration,
    /// which holds data.
    pub line: bool,
    pub separator: Separator,
}

/// What stands between key and value, which says how likely the place is to
/// hold data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Separator {
    /// `key=value` with nothing around the equals sign: an option, a query
    /// parameter, a connection string.
    Tight,
    /// `key: value`: YAML, a header, or a field with its type.
    Colon,
    /// `key = value`, `key := value`, `key => value`: a configuration file
    /// or a statement.
    Spaced,
}

/// Words in front of the secret word that turn the key into a setting about
/// secrets (`SHOW_PASSWORD`, `USE_SECRET`, `HEADER_AUTH`), a limit
/// (`max_tokens`) or a token of another trade (`next_token`, `pad_token`).
const NOT_A_SECRET_AFTER: [&str; 32] = [
    "max",
    "min",
    "num",
    "ask",
    "show",
    "use",
    "enable",
    "disable",
    "allow",
    "require",
    "has",
    "is",
    "no",
    "with",
    "skip",
    "prompt",
    "save",
    "remember",
    "hide",
    "header",
    "next",
    "page",
    "continuation",
    "pad",
    "eos",
    "bos",
    "unk",
    "cls",
    "mask",
    "cancel",
    "cancellation",
    "public",
];

/// What makes a `key` a credential outside environment files.
const KEY_QUALIFIERS: [&str; 17] = [
    "api",
    "access",
    "secret",
    "private",
    "encryption",
    "signing",
    "master",
    "account",
    "storage",
    "session",
    "app",
    "hmac",
    "shared",
    "auth",
    "client",
    "license",
    "consumer",
];

/// Upper-case names ending in `_KEY` that are identifiers of data, not
/// credentials.
const KEY_OF_DATA: [&str; 11] = [
    "public",
    "primary",
    "foreign",
    "sort",
    "partition",
    "cache",
    "index",
    "hash",
    "range",
    "row",
    "group",
];

/// What a `pass` belongs to when it is a password.
const PASS_OWNERS: [&str; 18] = [
    "db", "database", "smtp", "redis", "mysql", "postgres", "pg", "mongo", "admin", "user", "root",
    "ftp", "proxy", "mail", "email", "http", "login", "auth",
];

/// The words of a name, lower-cased: split at punctuation and where
/// camelCase starts a word (`clientSecret`, `APIKey`).
fn words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous = index.checked_sub(1).map(|i| chars[i]);
        let next = chars.get(index + 1);
        let starts_word = c.is_uppercase()
            && previous.is_some_and(|p| {
                p.is_lowercase() || (p.is_uppercase() && next.is_some_and(|n| n.is_lowercase()))
            });
        if starts_word && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The last component of a dotted name: `settings.api_key` is about
/// `api_key`.
fn own_name(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

/// An upper-case name as environment variables have them.
pub(super) fn is_env_style(key: &str) -> bool {
    let name = own_name(key);
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether a name ends the way names of secrets end, and which kind. The
/// secret word must be the last word of the name (`max_tokens`,
/// `token_type` and `password_file` are not secrets), a word of its own or
/// glued to what it belongs to (`PGPASSWORD`, `authtoken`); `auth` glued to
/// something is another word (`oauth`, `HASPAUTH`).
pub(super) fn key_class(key: &str) -> Option<KeyClass> {
    let name = own_name(key);
    let words = words(name);
    let (last, before) = words.split_last()?;
    if before
        .iter()
        .any(|word| NOT_A_SECRET_AFTER.contains(&word.as_str()))
    {
        return None;
    }
    let previous = before.last().map(String::as_str);
    if last == "base" {
        let secret_key_base =
            previous == Some("key") && before.len() >= 2 && before[before.len() - 2] == "secret";
        return secret_key_base.then_some(KeyClass::Token);
    }
    if ["password", "passwd", "passphrase"]
        .iter()
        .any(|word| last.ends_with(word))
        || last == "pwd"
    {
        return Some(KeyClass::Password);
    }
    if last == "pass" {
        // Also the pass of a compiler and what a filter lets pass: a
        // password only by itself, in an environment name, or behind the
        // name of a service or an account.
        let password = match previous {
            None => true,
            Some(word) => is_env_style(name) || PASS_OWNERS.contains(&word),
        };
        return password.then_some(KeyClass::Password);
    }
    if last == "auth" {
        return Some(KeyClass::Auth);
    }
    if [
        "secret",
        "token",
        "apikey",
        "secretkey",
        "privatekey",
        "accesskey",
    ]
    .iter()
    .any(|word| last.ends_with(word))
        || matches!(
            last.as_str(),
            "credential" | "credentials" | "authorization"
        )
    {
        return Some(KeyClass::Token);
    }
    if last == "key" {
        let credential = match previous {
            Some(word) if is_env_style(name) => !KEY_OF_DATA.contains(&word),
            Some(word) => KEY_QUALIFIERS.contains(&word),
            None => false,
        };
        return credential.then_some(KeyClass::Token);
    }
    None
}

/// `1.2.3`, `^8.0.0-next.1`, `v2.1`.
static VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\^~<>=v]{0,2}\d+\.\d+"));

/// The start of a member access: `config.apiKey`, `this.token`.
static MEMBER_ACCESS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[A-Za-z_$][A-Za-z0-9_$]*\.[A-Za-z_$]"));

static DOTTED_PATH: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+[!?]?$"));

static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z_][A-Za-z0-9_]*$"));

static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[^@\s]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+$"));

/// Integer and float literals of the common languages: `0x11a1`,
/// `0b1010`, `1_000`, `3.5f`, `0xC000006AUL`.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^[+-]?(?:0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|[0-9][0-9_]*(?:\.[0-9_]+)?(?:[eE][+-]?[0-9]+)?)[uUlLfF]{0,3}$",
    )
});

/// Names of built-in types: what stands after `password:` in a struct.
static BUILT_IN_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"^(?i:u?int(?:8|16|32|64|128|256)?(?:_t)?|bytes[0-9]*|str|string|bool|boolean",
        r"|float[0-9]*|double|char|text|varchar|number|any|object|buffer|usize|isize",
        r"|[ui](?:8|16|32|64|128)|f(?:32|64))$",
    ))
});

/// Names that split into capitalised words (`SecretStr`, `Sha256Hash`): a
/// type in code, though a password may be written the same way.
static COMPOUND_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:[A-Z][a-z]+[0-9]*){2,}$"));

/// The last word of a compound name that only a type ends with, even on a
/// line that reads as configuration: a pydantic `password: SecretStr`.
static TYPE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:Str|String|Hash|Field|Type|Bytes)$"));

/// A caption rather than a password: `"password": "Passwort"`,
/// `"Enter password"`, `"Forgot your password"`.
static LABEL: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\p{Lu}\p{Ll}+(?: \p{L}+)*$"));

/// One part of a name: a word, a word with a number (`sha256`, `auth2`,
/// `AWS4`), or a number.
static NAME_PART: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:[A-Za-z]+[0-9]*|[0-9]+)$"));

static FILE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^[A-Za-z0-9._@-]+\.(?:json|pem|key|crt|cer|p12|pfx|jks|txt|ya?ml|env|pub|asc|gpg|ini|conf|cfg|toml|xml|db|sqlite|kdbx|keystore)$",
    )
});

/// One directory or file name: all of one case, or capitalised.
static PATH_PART: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:[A-Z]?[a-z0-9._@-]*|[A-Z0-9._@-]+)$"));

/// Whether `value`, assigned to a secret-named key the way `written` says,
/// is a credential.
pub(super) fn is_secret(value: &str, written: &Written<'_>) -> bool {
    let min_chars = match written.class {
        // Passwords are often short.
        KeyClass::Password => 6,
        KeyClass::Auth => 12,
        KeyClass::Token => 8,
    };
    if value.chars().count() < min_chars
        || is_placeholder(value)
        || is_template(value)
        || is_keyword(value)
        || NUMBER.is_match(value)
        || value.parse::<f64>().is_ok()
    {
        return false;
    }
    // `API_KEY_HEADER = "x-api-key"`, `"sharedSecret": "sharedSecret"`: a
    // value that repeats the name of its key is a name, not a secret.
    let key_name = alphanumerics(written.key);
    let value_name = alphanumerics(value);
    if key_name.contains(&value_name) || value_name.contains(&key_name) {
        return false;
    }
    // A password inside a URL has already been masked by the time an
    // assignment is looked at.
    if is_path(value) || VERSION.is_match(value) || EMAIL.is_match(value) {
        return false;
    }
    if !written.quoted && !is_bare_value(value, written) {
        return false;
    }
    if !value.chars().any(char::is_alphabetic) {
        // Versions, addresses, dates, object identifiers.
        return false;
    }
    let spaced = value.contains(char::is_whitespace);
    match (written.data, written.class, written.quoted) {
        (true, KeyClass::Password, _) => true,
        // A password in configuration may be any word, letters only
        // included.
        (false, KeyClass::Password, false) if written.line => true,
        (true, _, _) => spaced || !(is_wordy(value) || is_key_file_name(value)),
        // A caption is not a password, and neither is a sentence: a
        // passphrase has a handful of words, a description has more.
        (false, KeyClass::Password, true) => {
            !LABEL.is_match(value.trim_end_matches(['*', '?', ':', '.', '!', ' ']))
                && value.split_whitespace().count() <= 6
        }
        // Outside environment files a phrase under `token` or `secret` is a
        // description.
        (false, _, true) => !spaced && credential_shaped(value),
        (false, class, false) if IDENTIFIER.is_match(value) => {
            bare_identifier(value, class, written)
        }
        (false, _, false) => credential_shaped(value),
    }
}

/// A bare word after a secret-named key is a variable or a type unless the
/// place says data or the word reads like generated characters.
fn bare_identifier(value: &str, class: KeyClass, written: &Written<'_>) -> bool {
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    if written.code {
        return looks_generated(value);
    }
    match (class, written.separator) {
        (KeyClass::Password, Separator::Tight) => true,
        (KeyClass::Password, _) => digits >= 1 || looks_generated(value),
        (_, Separator::Tight) => digits >= 2 || looks_generated(value),
        // A long word with several digits at the end of a `key: value` line
        // is a value; after ` = ` it may as well be a variable.
        (_, Separator::Colon) => (digits >= 2 && value.len() >= 12) || looks_generated(value),
        (_, Separator::Spaced) => looks_generated(value),
    }
}

/// Whether an unquoted value can be a value at all, rather than the start of
/// an expression.
fn is_bare_value(value: &str, written: &Written<'_>) -> bool {
    // Brackets mean code. A line of configuration holds no type, so there a
    // name of capitalised words is a password like any other.
    let configuration = written.line && written.class == KeyClass::Password;
    if value.contains(|c: char| "()[]{}<>".contains(c))
        || BUILT_IN_TYPE.is_match(value)
        || (COMPOUND_NAME.is_match(value) && (!configuration || TYPE_SUFFIX.is_match(value)))
    {
        return false;
    }
    let data = written.data || configuration;
    // One or two `=` at the end are base64 padding; anything else that looks
    // like an operator makes the value an expression.
    let unpadded = value.strip_suffix('=').unwrap_or(value);
    let unpadded = unpadded.strip_suffix('=').unwrap_or(unpadded);
    const OPERATORS: [&str; 9] = ["::", "->", "=>", "==", "!=", "&&", "||", "?.", ".."];
    if DOTTED_PATH.is_match(unpadded) || OPERATORS.iter().any(|op| unpadded.contains(op)) {
        return false;
    }
    // `a.token=b.token=void 0`, `x.auth=x.user+":"+x.password`, and the
    // colon of a URN, a selector or a time. An environment value may hold
    // any of these (`user:password`, a connection string).
    data || !(unpadded.contains('=') || value.contains(':') || MEMBER_ACCESS.is_match(value))
}

/// A value that has what names lack: unusual punctuation, several digits,
/// or the look of generated characters. Names of mechanisms and resources
/// (`rsa-sha256`, `postgres-credentials-v2`) are words joined by dashes
/// however many digits they carry.
fn credential_shaped(value: &str) -> bool {
    if is_name_like(value) {
        return false;
    }
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let punctuated = value
        .chars()
        .any(|c| !c.is_alphanumeric() && !"_-.:".contains(c));
    let joined = value.contains(['-', '_', '.']);
    punctuated || digits >= 2 || (digits == 1 && !joined) || looks_generated(value)
}

fn alphanumerics(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Lower-case, upper-case or digit; anything else is `None`.
fn character_class(c: char) -> Option<u8> {
    match c {
        'a'..='z' => Some(0),
        'A'..='Z' => Some(1),
        '0'..='9' => Some(2),
        _ => None,
    }
}

/// How many of lower-case, upper-case and digit occur.
pub(super) fn character_classes(value: &str) -> usize {
    (0..3)
        .filter(|class| value.chars().any(|c| character_class(c) == Some(*class)))
        .count()
}

/// Whether `value` reads like characters a generator produced rather than a
/// word, a name or an identifier. Generated text changes between lower-case,
/// upper-case and digits at nearly every step; `test1024Key` and
/// `Sha256Hash` change two or three times in all.
pub(super) fn looks_generated(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let len = chars.len();
    if len < 12 || value.contains(char::is_whitespace) || value.contains(MASK) {
        return false;
    }
    let digits = chars.iter().filter(|c| c.is_ascii_digit()).count();
    let letters = chars.iter().filter(|c| c.is_ascii_alphabetic()).count();
    let changes = chars
        .windows(2)
        .filter(
            |pair| match (character_class(pair[0]), character_class(pair[1])) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            },
        )
        .count();
    let change_rate = changes * 100 / (len - 1);
    let hex = chars.iter().all(char::is_ascii_hexdigit);
    (digits >= 2 && change_rate >= 45)
        || (len >= 16 && hex && digits >= 4 && letters >= 4)
        || (len >= 20 && digits >= 4 && letters >= 4 && !is_name_like(value))
        || (len >= 20 && digits == 0 && change_rate >= 50)
}

/// What stands where a credential would in a header, a cookie, a query
/// parameter or after a flag: it has a digit among its letters, or looks
/// generated. A scheme name, a word and `YOUR_TOKEN` have neither.
pub(super) fn token_shaped(value: &str) -> bool {
    if is_placeholder(value) || is_template(value) {
        return false;
    }
    let digit = value.bytes().any(|b| b.is_ascii_digit());
    let letter = value.bytes().any(|b| b.is_ascii_alphabetic());
    (digit && letter) || looks_generated(value)
}

/// Words joined by `-`, `_`, `.`, `:`, `/` or `@`, each a word, a word with
/// a number, or a number, and mostly letters overall.
fn is_name_like(value: &str) -> bool {
    let parts: Vec<&str> = value.split(['-', '_', '.', ':', '/', '@']).collect();
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    parts.len() >= 2
        && parts.iter().all(|part| NAME_PART.is_match(part))
        && digits * 100 <= value.len() * 40
}

/// Letters and the punctuation of names only: a word, a placeholder
/// (`your_api_key_here`, `changeme`, `sk-...`), the name of a mechanism.
fn is_wordy(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_alphabetic() || matches!(c, '-' | '_' | '.'))
        // Forty letters in a row are no word, whatever they spell.
        && value.split(['-', '_', '.']).all(|part| {
            part.len() <= 24 || part.bytes().all(|b| Some(b) == part.bytes().next())
        })
        && !looks_generated(value)
}

/// The conventional names of private key files, which is what
/// `SSH_PRIVATE_KEY=id_ed25519` holds.
fn is_key_file_name(value: &str) -> bool {
    let name = value.strip_suffix(".pub").unwrap_or(value);
    matches!(name, "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519")
}

/// A path, a URL or a file name. Base64 contains `/` too, but its parts mix
/// upper and lower case, which directory names do not.
pub(super) fn is_path(value: &str) -> bool {
    let drive = value.as_bytes().get(1) == Some(&b':') && value.as_bytes().get(2) == Some(&b'\\');
    value.starts_with(['/', '~', '.'])
        || value.contains("://")
        || drive
        || FILE_NAME.is_match(value)
        || (value.contains('/') && value.split('/').all(|part| PATH_PART.is_match(part)))
}

/// References to a value rather than the value: `$TOKEN`, `${TOKEN}`,
/// `{{ token }}`, `<token>`, `%TOKEN%`, `&token`, or filler such as `********`.
pub(super) fn is_placeholder(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return true;
    };
    if "$%{<[(&*!@#~|?:=\\`".contains(first) || value.contains(MASK) {
        return true;
    }
    value.chars().count() >= 3 && value.chars().all(|c| c == first)
}

/// A format string or a template: `X-%s-Key`, `Bearer {token}`.
fn is_template(value: &str) -> bool {
    ["%s", "%d", "%v", "{}", "{0}", "${", "{{", "#{"]
        .iter()
        .any(|marker| value.contains(marker))
        || (value.contains('<') && value.contains('>'))
}

/// The password position of a URL in documentation: `user:pass@host`,
/// `USER:PASSWORD@HOST`, `abc:xyz@example.com`.
pub(super) fn is_url_placeholder(password: &str) -> bool {
    is_placeholder(password)
        || password.chars().count() <= 3
        || matches!(
            password.to_ascii_lowercase().as_str(),
            "pass" | "password" | "passwd" | "pwd" | "secret"
        )
}

fn is_keyword(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "false" | "null" | "none" | "nil" | "undefined"
    )
}

/// Whether a configured or environment secret is masked wherever it occurs.
/// A value without a digit and shorter than sixteen characters reads like a
/// word (`lm-studio`, `anything`, `password`); masking every occurrence of
/// a word would shred text that has nothing to do with the secret.
pub(super) fn worth_remembering(value: &str) -> bool {
    let chars = value.chars().count();
    chars >= 8
        && !is_keyword(value)
        && !NUMBER.is_match(value)
        && !is_path(value)
        && (value.bytes().any(|b| b.is_ascii_digit()) || chars >= 16 || looks_generated(value))
}
