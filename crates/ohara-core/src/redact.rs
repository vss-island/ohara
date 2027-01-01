//! Best-effort removal of secret values from history text, before it is
//! stored or embedded and again before it is returned.
//!
//! High precision over recall: ordinary code must survive unchanged. The
//! `regex` crate guarantees matching without backtracking, and line breaks
//! and diff prefixes are kept so excerpts still line up.

use regex::{Captures, Regex};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

/// What a removed secret is replaced with.
const MARK: &str = "[REDACTED]";

/// Last part of a key name that marks its value as secret.
const SECRET_KEY: &str = "(?:api[_-]?key|secret(?:[_-]?(?:access[_-]?)?key)?|passw(?:or)?d|\
                          passphrase|token|private[_-]?key|access[_-]?key(?:[_-]?id)?|\
                          credentials?)(?:_?[0-9]+)?";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("invariant: redaction patterns are valid regexes")
}

/// Token formats that are recognisable without any context.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?x)(?P<v>
          \b(?:AKIA|ASIA)[0-9A-Z]{16}\b
        | \bgh[pousr]_[A-Za-z0-9]{36,}
        | \bgithub_pat_[A-Za-z0-9_]{22,}
        | \bglpat-[A-Za-z0-9_-]{20,}
        | \bxox[abeoprs]-[A-Za-z0-9-]{10,}
        | \bxapp-[0-9]-[A-Za-z0-9-]{10,}
        | \b[sr]k_live_[A-Za-z0-9]{16,}
        | \bAIza[0-9A-Za-z_-]{35}
        | \bsk-(?:proj|ant|svcacct|admin)-[A-Za-z0-9_-]{20,}
        | \bsk-[A-Za-z0-9]{32,}
        | \bnpm_[A-Za-z0-9]{36}
        | eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+
        )",
    )
});

/// The password in `scheme://user:password@host`.
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"[A-Za-z0-9+.-]://[^/\s:@"'`<>?#]*:(?P<v>[^/\s"'`<>?#]+)@"#));

/// The credential in an `Authorization: Bearer ...` header.
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\b[Bb]earer[ \t]+(?P<v>[A-Za-z0-9._~+/=-]{16,})"));

/// From a secret-named key to where its value starts: an optional type
/// annotation and the assignment.
const ASSIGNMENT: &str = r#"(?:\\?["'])?\]?(?:[ \t]*:[ \t]*&?(?:'[a-z_]+[ \t]+)?[a-z_][a-z0-9_<>]{0,40})?[ \t]*(?:=>|:=|=|:)[ \t]*"#;

/// `secret_name = "literal"` in code, JSON, YAML and friends.
static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r#"(?i)(?P<k>{SECRET_KEY}){ASSIGNMENT}(?:"(?P<v>(?:\\.|[^"\\\n])*)"|'(?P<s>(?:\\.|[^'\\\n])*)'|`(?P<b>[^`\n]*)`)"#
    ))
});

/// [`QUOTED`] without its closing quote: git repeats an earlier line of the
/// file in the hunk header and cuts it short.
static CUT_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r#"(?im)^@@ [^@\n]*@@ [^\n]*?(?P<k>{SECRET_KEY}){ASSIGNMENT}["'`](?P<v>[^"'`\r\n]+)\r?$"#
    ))
});

/// `SECRET_NAME=literal` anywhere: dotenv, shell, Dockerfile, CI files.
static ENVIRONMENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?:SECRET(?:_ACCESS)?(?:_KEY)?|PASSWORD|PASSWD|PASSPHRASE|TOKEN|API_?KEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIALS)(?:_?[0-9]+)?=(?P<v>[^\s"'`&;|,()\[\]{}<>=][^\s"'`&;|,()\[\]{}<>]{3,})"#,
    )
});

/// A whole `secret_name: literal` line, as in YAML, INI and properties, also
/// where a hunk header repeats it.
static CONFIG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r#"(?im)^(?:@@ [^@\n]*@@ )?[+ -]?[ \t]*(?:- )?(?:export )?[a-z0-9_.-]*{SECRET_KEY}(?:[ \t]*=[ \t]*|:[ \t]+)(?P<v>[^\s"'`()\[\]{{}}<>,;]{{8,}})[ \t]*(?:#.*)?\r?$"#
    ))
});

static BEGIN_KEY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"-----BEGIN [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----"));
static END_KEY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"-----END [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----"));
/// Key material following a BEGIN marker on the same line (escaped newlines).
static INLINE_KEY: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:\\[rn]|[A-Za-z0-9+/=])+"));

/// Replace secret values in `text` with `[REDACTED]`.
///
/// Best effort: it knows private key blocks, common token formats, URL
/// passwords and literals assigned to secret-named keys. Works on source
/// text and on diffs, and is idempotent.
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut out = redact_key_blocks(text);
    out = replace(out, &TOKENS, |_, _| true);
    out = replace(out, &URL_PASSWORD, |_, value| {
        is_percent_encoded(value) || !is_placeholder(value)
    });
    out = replace(out, &BEARER, |_, value| has_letter_and_digit(value));
    out = replace(out, &QUOTED, |captures, value| {
        is_quoted_secret(&captures["k"], value)
    });
    out = replace(out, &CUT_QUOTED, |captures, value| {
        is_quoted_secret(&captures["k"], value)
    });
    out = redact_environment(out);
    replace(out, &CONFIG_LINE, |_, value| {
        is_literal(value) && has_letter_and_digit(value)
    })
}

/// Apply [`ENVIRONMENT`], leaving `TOKEN=next_token()` alone.
fn redact_environment(text: Cow<'_, str>) -> Cow<'_, str> {
    let source = text.clone();
    replace(text, &ENVIRONMENT, |captures, value| {
        let end = captures.get(0).map_or(0, |m| m.end());
        !source[end..].starts_with(['(', '[', '{']) && is_literal(value)
    })
}

/// [`redact`] for an owned string, without copying when nothing matches.
pub(crate) fn redact_owned(text: String) -> String {
    match redact(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(redacted) => redacted,
    }
}

/// Replace the value group of every match that `accept` approves. The value is
/// whichever of the groups `v`, `s` or `b` took part.
fn replace<'a>(
    text: Cow<'a, str>,
    regex: &Regex,
    accept: impl Fn(&Captures<'_>, &str) -> bool,
) -> Cow<'a, str> {
    let spans: Vec<Range<usize>> = regex
        .captures_iter(&text)
        .filter_map(|captures| {
            let value = ["v", "s", "b"]
                .iter()
                .find_map(|name| captures.name(name))?;
            accept(&captures, value.as_str()).then(|| value.range())
        })
        .collect();
    if spans.is_empty() {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for span in spans {
        out.push_str(&text[copied..span.start]);
        out.push_str(MARK);
        copied = span.end;
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

fn has_letter_and_digit(value: &str) -> bool {
    value.bytes().any(|b| b.is_ascii_digit()) && value.bytes().any(|b| b.is_ascii_alphabetic())
}

/// A template slot or mask rather than a value.
fn is_placeholder(value: &str) -> bool {
    value.starts_with(['$', '{', '<', '%', '[', '*'])
        || value.contains("${")
        || value.contains("{{")
        || value.contains("{}")
        || value
            .bytes()
            .all(|b| matches!(b, b'x' | b'X' | b'*' | b'.'))
}

/// Whether a URL part starts with an escape such as `%40`, not a `%s` slot.
fn is_percent_encoded(value: &str) -> bool {
    matches!(value.as_bytes(), [b'%', a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
}

/// A word such as `auth_token`, `X-Api-Key` or `CLIENT_SECRET_0` that names
/// a secret rather than being one.
fn is_secret_name(value: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("(?i){SECRET_KEY}")));
    let identifier = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-./:".contains(c));
    let wordy = value.contains('_') || !value.bytes().any(|b| b.is_ascii_digit());
    identifier && wordy && NAME.is_match(value)
}

fn is_quoted_secret(key: &str, value: &str) -> bool {
    // Parsers call their lexemes "token"; real ones are not plain words.
    let lexeme = key.eq_ignore_ascii_case("token") && value.bytes().all(|b| !b.is_ascii_digit());
    value.len() >= 4
        && !lexeme
        && !value.contains(char::is_whitespace)
        && !is_placeholder(value)
        && !is_secret_name(value)
}

/// Whether an unquoted right-hand side is a value, not a reference.
fn is_literal(value: &str) -> bool {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"^[A-Za-z_][A-Za-z0-9_]{0,29}(?:(?:\.|::)[A-Za-z_][A-Za-z0-9_]{0,29})+$")
    });
    let keyword = ["none", "null", "nil", "true", "false", "undefined"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word));
    !keyword
        && !value.bytes().all(|b| b.is_ascii_digit())
        && !is_placeholder(value)
        && !is_secret_name(value)
        && !REFERENCE.is_match(value)
}

/// Redact the bodies of PEM / OpenSSH / PGP private keys, including blocks
/// whose BEGIN or END line is missing because a diff or excerpt was cut.
fn redact_key_blocks(text: &str) -> Cow<'_, str> {
    if !text.contains("PRIVATE KEY") {
        return Cow::Borrowed(text);
    }
    let mut lines: Vec<String> = Vec::new();
    let mut in_key = false;
    for line in text.split_inclusive('\n') {
        if BEGIN_KEY.is_match(line) {
            let (redacted, open) = redact_inline_keys(line);
            in_key = open;
            lines.push(redacted);
        } else if END_KEY.is_match(line) {
            if !in_key {
                redact_tail(&mut lines);
            }
            in_key = false;
            lines.push(line.to_string());
        } else if in_key {
            match redact_key_line(line) {
                Some(redacted) => lines.push(redacted),
                None => {
                    in_key = is_armor_line(line);
                    lines.push(line.to_string());
                }
            }
        } else {
            lines.push(line.to_string());
        }
    }
    Cow::Owned(lines.concat())
}

/// Redact the keys on a line holding BEGIN markers. Also returns whether the
/// last one continues on the next line.
fn redact_inline_keys(line: &str) -> (String, bool) {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(begin) = BEGIN_KEY.find(rest) {
        out.push_str(&rest[..begin.end()]);
        rest = &rest[begin.end()..];
        if let Some(body) = INLINE_KEY.find(rest).filter(|body| body.len() >= 16) {
            out.push_str(MARK);
            rest = &rest[body.end()..];
        }
    }
    out.push_str(rest);
    (out, !END_KEY.is_match(rest))
}

/// Redact the key lines preceding an END marker that had no BEGIN.
fn redact_tail(lines: &mut [String]) {
    for line in lines.iter_mut().rev() {
        let Some(redacted) = redact_key_line(line) else {
            break;
        };
        *line = redacted;
    }
}

/// `line` without its key material, or `None` if it is not part of a key. A
/// hunk header is: the key goes on in the next hunk, and git may repeat a
/// line of it after the `@@`.
fn redact_key_line(line: &str) -> Option<String> {
    if let Some(body) = key_body(line) {
        return Some(mask(line, body));
    }
    let (_, context) = line.strip_prefix("@@ ")?.split_once("@@")?;
    let start = line.len() - context.len();
    Some(match key_body(context) {
        Some(body) => mask(line, start + body.start..start + body.end),
        None => line.to_string(),
    })
}

fn mask(line: &str, body: Range<usize>) -> String {
    format!("{}{MARK}{}", &line[..body.start], &line[body.end..])
}

/// Where the base64 of a key line sits, inside any diff prefix, indentation,
/// quotes or string concatenation.
fn key_body(line: &str) -> Option<Range<usize>> {
    let start = usize::from(line.starts_with(['+', '-', ' ']));
    let wrapping = |c: char| c.is_whitespace() || "\"',+;`".contains(c);
    let body = line[start..].trim_matches(wrapping);
    let base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=\\".contains(&b);
    if body.is_empty() || !body.bytes().all(base64) {
        return None;
    }
    let offset = start + line[start..].find(body)?;
    Some(offset..offset + body.len())
}

/// Lines that may sit inside a key block without being key material.
fn is_armor_line(line: &str) -> bool {
    let body = line[usize::from(line.starts_with(['+', '-', ' ']))..].trim();
    body.is_empty()
        || body.contains(MARK)
        || body.starts_with("\\ No newline")
        || ["Proc-Type:", "DEK-Info:", "Version:", "Comment:"]
            .iter()
            .any(|header| body.starts_with(header))
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
