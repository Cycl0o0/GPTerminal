//! Keeping credentials out of everything that leaves the process: requests to
//! a model, logs, JSON reports, error messages.
//!
//! 3.x masked by key name alone and so rewrote ordinary code on its way to
//! the model (`max_tokens: 8192`, `token := parseToken(x)`, `author: "Jane
//! Doe"`); the model then failed exact-match edits or wrote the mask back
//! into files. This redactor masks only what is very likely a credential:
//!
//! 1. values it was told are secret (configured keys, secret-named
//!    environment variables), wherever they appear;
//! 2. private-key blocks, where key material follows the BEGIN line;
//! 3. tokens in a vendor's recognisable format, and secret webhook URLs;
//! 4. JSON Web Tokens;
//! 5. the credential of an `Authorization` header or after `Bearer`, and
//!    the values of cookies;
//! 6. the password, or a token used as the user name, inside a URL, and
//!    secret query parameters;
//! 7. passwords given to a command as an argument;
//! 8. the value assigned to a secret-named key, when that value looks like
//!    a credential and not like code ([`value`] holds that judgement).
//!
//! Key names, header names and URL structure are kept so the text stays
//! readable, no rule reaches across a line end, and redacting twice changes
//! nothing.

mod value;

use std::borrow::Cow;
use std::fmt;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::env::Env;
use crate::settings::Settings;
use value::{KeyClass, Separator, Written};

/// What a credential is replaced with. Unchanged from 3.x: saved sessions and
/// user scripts already contain it.
pub const MASK: &str = "«REDACTED»";

/// Literal secrets shorter than this are not masked verbatim: replacing every
/// occurrence of a short string would shred unrelated text.
const MIN_LITERAL_CHARS: usize = 8;

pub fn contains_mask(text: &str) -> bool {
    text.contains(MASK)
}

/// True when `updated` carries the mask in more places than `original` did.
/// A file write for which this holds would store the mask in place of a
/// secret the model never saw, and must be refused.
pub fn adds_mask(original: &str, updated: &str) -> bool {
    updated.matches(MASK).count() > original.matches(MASK).count()
}

/// Whether a setting, variable or parameter of this name holds a credential.
fn is_secret_name(name: &str) -> bool {
    value::key_class(name).is_some()
}

/// Masks credentials in text. Build one per process and share it.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Known secret values, longest first so that a secret containing another
    /// is masked whole.
    literals: Vec<String>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("known_secrets", &self.literals.len())
            .finish()
    }
}

impl Redactor {
    /// Recognises credentials by their shape only.
    pub fn new() -> Self {
        Redactor::default()
    }

    /// Also masks the configured credentials, the values of secret-named
    /// environment variables and of secret-named variables handed to MCP
    /// servers, wherever they appear verbatim.
    ///
    /// A value that reads like a word is left out: the dummy key of a local
    /// server (`lm-studio`, `anything`) would otherwise be cut out of every
    /// sentence and URL that happens to contain it.
    pub fn for_session(env: &dyn Env, settings: &Settings) -> Self {
        let from_env = env.vars().into_iter();
        let from_mcp = settings
            .mcp_servers()
            .values()
            .flat_map(|server| server.env.iter())
            .map(|(name, value)| (name.clone(), value.clone()));
        let named = from_env
            .chain(from_mcp)
            .filter(|(name, _)| is_secret_name(name))
            .map(|(_, value)| value);
        let configured = settings.secret_values().into_iter().map(str::to_string);
        Redactor::new().with_secrets(
            configured
                .chain(named)
                .filter(|value| value::worth_remembering(value)),
        )
    }

    /// Adds values to mask verbatim.
    pub fn with_secrets<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for value in values {
            let value = value.into();
            if value.chars().count() >= MIN_LITERAL_CHARS && !self.literals.contains(&value) {
                self.literals.push(value);
            }
        }
        self.literals
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        self
    }

    /// Returns `text` with every credential replaced by [`MASK`]. Text
    /// without credentials is returned borrowed.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for literal in &self.literals {
            if out.contains(literal.as_str()) {
                out = Cow::Owned(out.replace(literal.as_str(), MASK));
            }
        }
        out = mask_key_blocks(out);
        out = rewrite(out, &VENDOR_TOKEN, vendor_token);
        out = rewrite(out, &SECRET_URL, |_, caps| Some(keep_and_mask(caps)));
        out = rewrite(out, &JWT, |_, _| Some(MASK.to_string()));
        out = rewrite(out, &AUTH_HEADER, auth_header);
        out = rewrite(out, &COOKIE_HEADER, cookie_header);
        out = rewrite(out, &BEARER, bearer);
        out = rewrite(out, &URL_USERINFO, url_userinfo);
        out = rewrite(out, &URL_QUERY, url_query);
        for pattern in COMMAND_ARGUMENTS.iter() {
            out = rewrite(out, pattern, command_argument);
        }
        out = rewrite(out, &SPACED_PASSWORD, spaced_password);
        out = rewrite(out, &ENV_PHRASE, env_phrase);
        out = rewrite(out, &PHP_DEFINE, |_, caps| named_literal(caps));
        out = rewrite(out, &KEY_VALUE_ATTRIBUTES, |_, caps| named_literal(caps));
        out = rewrite(out, &XML_ELEMENT, xml_element);
        rewrite(out, &ASSIGNMENT, assignment)
    }

    /// [`redact`](Self::redact) for a text known to be one URL. What the URL
    /// holds as password, and under a secret-named query parameter, is
    /// masked whatever it looks like: here there is no code to mistake it
    /// for.
    pub fn redact_url(&self, url: &str) -> String {
        let shown = rewrite(Cow::Borrowed(url), &URL_USERINFO, |_, caps| {
            let password = caps.name("password")?.as_str();
            (!password.is_empty() && !password.contains(MASK))
                .then(|| format!("{}{}:{MASK}@", &caps["scheme"], &caps["user"]))
        });
        let shown = rewrite(shown, &ANY_QUERY_PARAMETER, |_, caps| {
            let secret = is_secret_name(&caps["name"]) || is_query_secret(&caps["name"]);
            (secret && !caps["value"].contains(MASK)).then(|| keep_and_mask(caps))
        });
        self.redact(&shown).into_owned()
    }
}

fn pattern(source: &str) -> Regex {
    // Every pattern is a constant of this file; the tests run them all.
    Regex::new(source).expect("redaction pattern compiles")
}

/// The first line of a block of private key material: PEM (PKCS#1, PKCS#8,
/// OpenSSH, PGP), the SSH2 format, and the private part of a PuTTY key file.
static KEY_BLOCK_START: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
        r"|---- BEGIN SSH2 ENCRYPTED PRIVATE KEY ----",
        r"|(?P<putty>Private-Lines: [0-9]+)",
    ))
});

static KEY_BLOCK_END: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"^(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
        r"|---- END SSH2 ENCRYPTED PRIVATE KEY ----)",
    ))
});

/// Header lines that may stand between the BEGIN line and the key material.
static KEY_BLOCK_HEADER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:Proc-Type|DEK-Info|Version|Comment|Charset|Hash|Subject): "));

/// Masks private-key blocks. A block is a BEGIN line followed by lines of
/// key material, up to its END line or, for a block cut short (`head` of a
/// key file), up to the first line that is not key material. A BEGIN line
/// with nothing of the kind after it is a mention in code or prose and stays:
/// masking from there to the end of the text deleted whole source files.
fn mask_key_blocks(text: Cow<'_, str>) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    for start in KEY_BLOCK_START.captures_iter(&text) {
        let header = start.get_match();
        if header.start() < copied {
            continue;
        }
        let Some(end) = key_block_end(&text, header.end()) else {
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        // A PuTTY file keeps its header line: it says nothing secret, and
        // the line count is what makes the file readable.
        let keep_until = match start.name("putty") {
            Some(putty) => {
                line_break_len(&text[putty.end()..]).map_or(putty.end(), |n| putty.end() + n)
            }
            None => header.start(),
        };
        buf.push_str(&text[copied..keep_until]);
        buf.push_str(MASK);
        copied = end;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => text,
    }
}

/// Where the key material that starts after `from` ends, or `None` when no
/// key material follows.
fn key_block_end(text: &str, from: usize) -> Option<usize> {
    let mut end = None;
    let mut cursor = from;
    while let Some(break_len) = line_break_len(&text[cursor..]) {
        let line_start = cursor + break_len;
        let rest = &text[line_start..];
        let indent = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let line = &rest[indent..];
        let line = &line[..line_end(line)];
        if let Some(marker) = KEY_BLOCK_END.find(line) {
            // Only material followed by its END line, or material alone,
            // makes a block; an END line right after BEGIN holds nothing.
            return end.map(|_| line_start + indent + marker.end());
        }
        let material = !line.is_empty()
            && line
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
        if material {
            end = Some(line_start + indent + line.len());
        } else if !(line.is_empty() || KEY_BLOCK_HEADER.is_match(line)) {
            break;
        }
        cursor = line_start + indent + line.len();
    }
    end
}

/// The length of the line break `text` starts with: a real one, or the
/// escaped form a key has inside a JSON string (`\n`, `\r\n`).
fn line_break_len(text: &str) -> Option<usize> {
    ["\r\n", "\n", "\\r\\n", "\\n"]
        .into_iter()
        .find(|line_break| text.starts_with(line_break))
        .map(str::len)
}

/// Where the line `text` starts with ends: at a line break of either kind,
/// or at the quote that closes the string it sits in.
fn line_end(text: &str) -> usize {
    text.char_indices()
        .find(|(index, c)| {
            matches!(c, '\r' | '\n' | '"' | '\'')
                || text[*index..].starts_with("\\n")
                || text[*index..].starts_with("\\r")
        })
        .map_or(text.len(), |(index, _)| index)
}

/// Formats that announce themselves with a prefix. The leading group keeps a
/// token from being found in the middle of an identifier
/// (`task-force-sk-...`).
static VENDOR_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(?P<pre>^|[^A-Za-z0-9_-])(?P<token>",
        r"sk-[A-Za-z0-9_-]{16,}",           // OpenAI, Anthropic, OpenRouter
        r"|AIza[A-Za-z0-9_-]{35,}",         // Google API key
        r"|ya29\.[A-Za-z0-9_-]{20,}",       // Google OAuth access token
        r"|1//0[A-Za-z0-9_-]{30,}",         // Google OAuth refresh token
        r"|GOCSPX-[A-Za-z0-9_-]{20,}",      // Google OAuth client secret
        r"|gh[pousr]_[A-Za-z0-9]{36,}",     // GitHub
        r"|github_pat_[A-Za-z0-9_]{22,}",   // GitHub fine-grained
        r"|glpat-[A-Za-z0-9_-]{20,}",       // GitLab
        r"|xox[abeoprs]-[A-Za-z0-9-]{10,}", // Slack
        r"|xapp-[A-Za-z0-9-]{10,}",         // Slack app-level
        r"|(?:AKIA|ASIA)[0-9A-Z]{16}",      // AWS access key id
        r"|[sr]k_(?:live|test)_[A-Za-z0-9]{16,}", // Stripe
        r"|whsec_[A-Za-z0-9]{16,}",         // Stripe webhook secret
        r"|npm_[A-Za-z0-9]{36,}",           // npm
        r"|pypi-AgE[A-Za-z0-9_-]{30,}",     // PyPI
        r"|hf_[A-Za-z0-9]{30,}",            // Hugging Face
        r"|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}", // SendGrid
        r"|xai-[A-Za-z0-9]{40,}",           // xAI
        r"|gsk_[A-Za-z0-9]{40,}",           // Groq
        r"|r8_[A-Za-z0-9]{30,}",            // Replicate
        r"|do[opr]_v1_[a-f0-9]{40,}",       // DigitalOcean
        r"|dckr_pat_[A-Za-z0-9_-]{20,}",    // Docker Hub
        r"|sbp_[a-f0-9]{40}",               // Supabase
        r"|shp(?:at|ca|pa|ss)_[a-fA-F0-9]{32}", // Shopify
        r"|sntrys_[A-Za-z0-9_+/=-]{20,}",   // Sentry
        r"|tskey-[a-z]+-[A-Za-z0-9]+-[A-Za-z0-9]{20,}", // Tailscale
        r"|AGE-SECRET-KEY-1[A-Z0-9]{50,}",  // age
        r"|[MNO][A-Za-z0-9_-]{23,25}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}", // Discord
        r"|[0-9]{8,10}:AA[A-Za-z0-9_-]{33}", // Telegram bot
        r")",
    ))
});

/// URLs that are credentials themselves: whoever has the address may post.
static SECRET_URL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(?P<keep>https://hooks\.slack\.com/services/T[A-Z0-9]+/B[A-Z0-9]+/",
        r"|https://discord(?:app)?\.com/api/webhooks/[0-9]+/",
        r"|https://api\.telegram\.org/bot)",
        r"(?P<value>[A-Za-z0-9:_-]{16,})",
    ))
});

/// A JWT is three base64 parts of which the first two encode a JSON object,
/// hence `eyJ` twice; an encrypted one (JWE) has five parts and only the
/// first is JSON.
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"\beyJ[A-Za-z0-9_-]{8,}\.(?:eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{6,}",
        r"|[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})",
    ))
});

/// `Authorization: <scheme> <credential>`, whatever the scheme, or with none.
/// Only blanks separate the parts: a header name at the end of a comment
/// must not pull in the line below.
static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>(?i:\b(?:proxy-)?authorization)["']?[ \t]*[:=][ \t]*["']?(?:[A-Za-z][A-Za-z0-9_-]*[ \t]+)?)(?P<value>[A-Za-z0-9._~+/=%:,-]{8,})"#,
    )
});

static COOKIE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>(?i:\b(?:set-)?cookie)[ \t]*:[ \t]*)(?P<pairs>[A-Za-z0-9_.-]+=[^\r\n"'\\]+)"#,
    )
});

static BEARER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?P<keep>(?i:\bbearer)[ \t]+)(?P<value>[A-Za-z0-9._~+/=%-]{12,})"));

/// `scheme://user:password@`. The password runs to the last `@` before the
/// path, because passwords contain `@` more often than host names do.
static URL_USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?P<scheme>\b[A-Za-z][A-Za-z0-9+.-]*://)(?P<user>[^\s/:@]*)(?::(?P<password>[^\s/]*))?@",
    )
});

/// Query parameters that carry a credential or a signature.
static URL_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>[?&](?P<name>(?i:key|sig|signature|code|x-amz-signature|x-amz-security-token|api[_-]?key|access[_-]?token|token|secret|password))=)(?P<value>[^&#\s"'<>)]+)"#,
    )
});

static ANY_QUERY_PARAMETER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?P<keep>[?&](?P<name>[A-Za-z0-9_.~-]+)=)(?P<value>[^&#\s]+)"));

/// Passwords handed to a program on its command line.
static COMMAND_ARGUMENTS: LazyLock<[Regex; 5]> = LazyLock::new(|| {
    [
        pattern(
            r#"(?P<keep>--(?:[a-z0-9]+-)*(?P<name>password|passwd|passphrase|token|api-key|apikey|secret-key|client-secret)[ \t]+["']?)(?P<value>[^\s"']+)"#,
        ),
        pattern(r#"(?P<keep>\bsshpass[ \t]+-p[ \t]*["']?)(?P<value>[^\s"']+)"#),
        pattern(
            r#"(?P<keep>\b(?:mysql|mysqldump|mysqladmin|mariadb)\b[^\n|;&]*?[ \t]-p)(?P<value>[^\s"'-][^\s"']*)"#,
        ),
        pattern(
            r#"(?P<keep>\bdocker[ \t]+login\b[^\n|;&]*?[ \t]-p[ \t]+["']?)(?P<value>[^\s"']+)"#,
        ),
        pattern(
            r#"(?P<keep>\bcurl\b[^\n|;&]*?[ \t](?:-u|--user)[ \t]+["']?[^\s:"']+:)(?P<value>[^\s"']+)"#,
        ),
    ]
});

/// A password after a blank instead of a separator: `.netrc`, `redis.conf`,
/// `aws configure set`.
static SPACED_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>\b(?:password|passwd|requirepass|masterauth|aws_secret_access_key|aws_session_token)[ \t]+["']?)(?P<value>[^\s"']+)"#,
    )
});

/// An unquoted passphrase of several words in an environment file.
static ENV_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?m)^(?P<keep>[ \t]*(?:export[ \t]+)?(?P<key>[A-Z][A-Z0-9_]*)=)(?P<value>[a-z]+(?: [a-z]+)+)[ \t]*\r?$",
    )
});

static PHP_DEFINE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>\bdefine\([ \t]*["'](?P<key>[A-Za-z0-9_]+)["'][ \t]*,[ \t]*["'])(?P<value>[^"'\n]*)"#,
    )
});

/// `key="ApiKey" value="..."`, the appSettings form of .NET configuration.
static KEY_VALUE_ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<keep>\bkey=["'](?P<key>[A-Za-z0-9_.:-]+)["'][ \t]+value=["'])(?P<value>[^"'\n]*)"#,
    )
});

static XML_ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?P<keep><(?P<key>[A-Za-z][A-Za-z0-9_.-]*)>)(?P<value>[^<>\n]+)(?P<close></(?P<closing>[A-Za-z][A-Za-z0-9_.-]*)>)",
    )
});

/// `key = value`, `key: value`, `"key": "value"`, `key := "value"`,
/// `key => "value"`, `env["KEY"] = "value"`, where the key ends in a word
/// that may name a secret. Whether it does, and whether the value is one, is
/// decided in [`assignment`]; this pattern only finds the candidates, and its
/// separators hold no line break.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<key>\b[A-Za-z0-9_.-]*?(?i:password|passwd|passphrase|pwd|pass|secret|token|credentials?|authorization|auth|key|base))(?P<kq>(?:["']\]?)?)(?P<sep>[ \t]*(?::=|=>|[:=])[ \t]*)(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|(?P<bare>[^\s"'`,;&\\)\]}>]+))"#,
    )
});

/// Applies `replace` to every match; `None` keeps the match as it is.
fn rewrite<'a>(
    text: Cow<'a, str>,
    regex: &Regex,
    replace: impl Fn(&str, &Captures<'_>) -> Option<String>,
) -> Cow<'a, str> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    for caps in regex.captures_iter(&text) {
        let whole = caps.get_match();
        if let Some(replacement) = replace(&text, &caps) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[copied..whole.start()]);
            buf.push_str(&replacement);
            copied = whole.end();
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => text,
    }
}

fn keep_and_mask(caps: &Captures<'_>) -> String {
    format!("{}{MASK}", &caps["keep"])
}

fn vendor_token(text: &str, caps: &Captures<'_>) -> Option<String> {
    let token = caps.name("token")?;
    let value = token.as_str();
    // `sk-` also starts ordinary kebab-case names, among them the OpenSSH
    // key types (`sk-ecdsa-sha2-nistp256`). A key mixes character classes and
    // has a long run without a dash; a name has neither.
    if let Some(body) = value.strip_prefix("sk-") {
        let longest_run = body.split('-').map(str::len).max().unwrap_or(0);
        if value::character_classes(body) < 2 || longest_run < 16 {
            return None;
        }
    }
    if (value.starts_with("xox") || value.starts_with("xapp-"))
        && !value.bytes().any(|b| b.is_ascii_digit())
    {
        return None;
    }
    // An AWS key id is exactly twenty characters.
    if (value.starts_with("AKIA") || value.starts_with("ASIA"))
        && text[token.end()..].starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("{}{MASK}", &caps["pre"]))
}

/// `Authorization: Bearer <credential>` keeps everything but the credential.
/// A scheme name alone (`Authorization: Negotiate`), a placeholder
/// (`Bearer YOUR_TOKEN`) and a function call (`Basic base64(...)`) are told
/// apart by their shape.
fn auth_header(text: &str, caps: &Captures<'_>) -> Option<String> {
    let value = caps.name("value")?;
    let call = text[value.end()..].starts_with('(');
    (!call && value::token_shaped(value.as_str())).then(|| keep_and_mask(caps))
}

/// Prose such as "Bearer authentication/authorization is used" has no digit
/// in the word after `Bearer`; punctuation alone proves nothing.
fn bearer(_: &str, caps: &Captures<'_>) -> Option<String> {
    value::token_shaped(&caps["value"]).then(|| keep_and_mask(caps))
}

/// Masks the cookie values that look like session identifiers and keeps
/// names, attributes (`Path=/`, `Max-Age=3600`) and plain preferences.
fn cookie_header(_: &str, caps: &Captures<'_>) -> Option<String> {
    let mut changed = false;
    let pairs: Vec<String> = caps["pairs"]
        .split(';')
        .map(|pair| match pair.split_once('=') {
            Some((name, value))
                if value.trim().chars().count() >= 8 && value::token_shaped(value.trim()) =>
            {
                changed = true;
                format!("{name}={MASK}")
            }
            _ => pair.to_string(),
        })
        .collect();
    changed.then(|| format!("{}{}", &caps["keep"], pairs.join(";")))
}

fn url_userinfo(_: &str, caps: &Captures<'_>) -> Option<String> {
    let user = &caps["user"];
    let password = caps.name("password").map(|m| m.as_str());
    // A token in the user position (`https://<token>@dev.azure.com/`,
    // `https://<token>:x-oauth-basic@github.com/`).
    let secret_user = value::looks_generated(user);
    let secret_password = password.is_some_and(|p| !value::is_url_placeholder(p));
    if !secret_user && !secret_password {
        return None;
    }
    let user = if secret_user { MASK } else { user };
    Some(match password {
        Some(_) => format!("{}{user}:{MASK}@", &caps["scheme"]),
        None => format!("{}{user}@", &caps["scheme"]),
    })
}

fn is_query_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "key" | "sig" | "signature" | "code" | "x-amz-signature" | "x-amz-security-token"
    )
}

fn url_query(text: &str, caps: &Captures<'_>) -> Option<String> {
    let value = &caps["value"];
    let start = caps.get_match().start();
    let secret = value.chars().count() >= 8
        && value::token_shaped(value)
        && !value::is_placeholder(value)
        && !in_badge_url(text, start);
    secret.then(|| keep_and_mask(caps))
}

/// Whether the text before `at` is the address of a status badge. Their
/// `token` parameter is published in every README that shows the badge.
fn in_badge_url(text: &str, at: usize) -> bool {
    let url_start = text[..at]
        .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | '"' | '\'' | '<'))
        .map_or(0, |index| index + 1);
    let url = &text[url_start..at];
    url.contains("badge") || url.ends_with(".svg") || url.contains("shields.io")
}

fn command_argument(_: &str, caps: &Captures<'_>) -> Option<String> {
    let value = &caps["value"];
    if value.starts_with('-') || value::is_placeholder(value) {
        return None;
    }
    // A flag that names a token says less than one that names a password:
    // `--token` also takes file names and words.
    let secret = match caps.name("name").map(|name| name.as_str()) {
        Some("password" | "passwd" | "passphrase") | None => true,
        Some(_) => value::token_shaped(value),
    };
    secret.then(|| keep_and_mask(caps))
}

fn spaced_password(text: &str, caps: &Captures<'_>) -> Option<String> {
    let value = &caps["value"];
    // `/etc/passwd HTTP/1.1` and `--password value` are other things.
    let part_of_a_name = text[..caps.get_match().start()].ends_with(['/', '.', '-', '_']);
    let secret = !part_of_a_name
        && value.chars().count() >= 6
        && value.bytes().any(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b.is_ascii_alphabetic())
        && !value::is_placeholder(value)
        && !value::is_path(value);
    secret.then(|| keep_and_mask(caps))
}

fn env_phrase(_: &str, caps: &Captures<'_>) -> Option<String> {
    (value::key_class(&caps["key"]) == Some(KeyClass::Password)).then(|| keep_and_mask(caps))
}

/// A string literal that another literal names: `define('KEY', 'value')`,
/// `key="Key" value="value"`.
fn named_literal(caps: &Captures<'_>) -> Option<String> {
    let class = value::key_class(&caps["key"])?;
    let written = Written {
        key: &caps["key"],
        class,
        quoted: true,
        data: true,
        code: false,
        line: false,
        separator: Separator::Tight,
    };
    value::is_secret(&caps["value"], &written).then(|| keep_and_mask(caps))
}

fn xml_element(_: &str, caps: &Captures<'_>) -> Option<String> {
    if caps["key"] != caps["closing"] {
        return None;
    }
    let class = value::key_class(&caps["key"])?;
    let written = Written {
        key: &caps["key"],
        class,
        quoted: true,
        data: true,
        code: false,
        line: false,
        separator: Separator::Tight,
    };
    value::is_secret(caps["value"].trim(), &written)
        .then(|| format!("{}{MASK}{}", &caps["keep"], &caps["close"]))
}

/// A key as INI and `.properties` files write one: a name, or lower-case
/// names joined by dots (`mail.smtp.password`). A member of a one-letter or
/// self-referring object (`x.password`, `this.password`) is code.
fn is_configuration_key(key: &str) -> bool {
    let Some((owner, _)) = key.rsplit_once('.') else {
        return true;
    };
    let first = owner.split('.').next().unwrap_or_default();
    first.len() >= 2
        && !matches!(first, "this" | "self")
        && owner.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_lowercase())
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
        })
}

fn assignment(text: &str, caps: &Captures<'_>) -> Option<String> {
    let key = caps.name("key")?;
    let class = value::key_class(key.as_str())?;
    let separator = &caps["sep"];
    let (value, quote) = if let Some(value) = caps.name("dq") {
        (value.as_str(), "\"")
    } else if let Some(value) = caps.name("sq") {
        (value.as_str(), "'")
    } else {
        (caps.name("bare")?.as_str(), "")
    };
    let operator = separator.trim();
    // `:=` and `=>` assign in code; only a string literal after them can be
    // told from an expression.
    if quote.is_empty() && operator.len() > 1 {
        return None;
    }
    let before = text[..key.start()].trim_end_matches([' ', '\t']);
    // `${PASSWORD:-default}` and `${ZFTP_PWD:s!a!b!}` expand a variable;
    // nothing is assigned.
    if before.ends_with("${") || in_badge_url(text, key.start()) {
        return None;
    }
    let form = match operator {
        "=" if separator == "=" => Separator::Tight,
        ":" => Separator::Colon,
        _ => Separator::Spaced,
    };
    let after = &text[caps.get_match().end()..];
    let rest_of_line = after.split('\n').next().unwrap_or_default().trim();
    let line = (before.is_empty() || before.ends_with('\n'))
        && (rest_of_line.is_empty() || rest_of_line.starts_with('#'))
        && caps["kq"].is_empty()
        && match form {
            Separator::Colon => key.as_str().starts_with(|c: char| c.is_ascii_lowercase()),
            Separator::Tight => is_configuration_key(key.as_str()),
            Separator::Spaced => false,
        };
    let written = Written {
        key: key.as_str(),
        class,
        quoted: !quote.is_empty(),
        // `KEY=value` with an upper-case key is how environment files and
        // `export` lines look, `KEY: value` how the environment block of a
        // compose file or a workflow looks. Both hold data.
        data: value::is_env_style(key.as_str()) && form != Separator::Spaced,
        // A member (`x.password=`), a keyword argument (`f(a, key=b)`) and a
        // statement that goes on after the value (`token: next,`) are code
        // for certain. A connection string goes on after `;` as well, but
        // is written without blanks.
        code: !line
            && (key.as_str().contains('.')
                || before.ends_with(['(', ','])
                || (form != Separator::Tight && after.starts_with([',', ';']))),
        line,
        separator: form,
    };
    value::is_secret(value, &written).then(|| {
        format!(
            "{}{}{separator}{quote}{MASK}{quote}",
            key.as_str(),
            &caps["kq"]
        )
    })
}

#[cfg(test)]
mod tests;
