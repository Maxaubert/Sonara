//! Secret masking for log lines (#219): a log may carry hook payloads and
//! protocol messages, and those may hold a command line with a key in it.
//!
//! - `secret_key(name)`: a field whose name says it holds a secret
//!   (`api_key`, `password`, `Authorization`, `Ocp-Apim-Subscription-Key`, ...). Its whole value is
//!   masked by the caller.
//! - `mask(text)`: masks credential-looking words inside free text: known
//!   token prefixes (`sk-`, `sk_` for ElevenLabs and Cartesia, `ghp_`,
//!   `github_pat_`, `AKIA`, `xoxb-`, JWTs), the word after `Bearer`/`Basic`,
//!   and the value of an assignment whose name is a `secret_key`
//!   (`PASSWORD=...`, `"api_key": "..."`): the whole of a quoted value.
//!
//! Best effort: it catches the common shapes, not every secret.
use std::borrow::Cow;

/// What a masked value becomes.
pub const MASK: &str = "[redacted]";

/// Name fragments (lower case) of a field that holds a secret.
const SECRET_NAMES: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "cookie",
    "credential",
    "private_key",
    "access_key",
    "client_secret",
    // Speech providers' key headers (external engines, #224).
    "xi-api-key",
    "subscription-key",
    "x-goog-api-key",
];

/// Prefixes of well-known credential formats (case sensitive).
const TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    // ElevenLabs (`sk_<hex>`) and Cartesia (`sk_car_`).
    "sk_",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "AKIA",
    "ASIA",
    "AIza",
    "eyJ",
];

/// A credential-looking word is at least this long.
const MIN_TOKEN: usize = 16;

/// Whether a field named `name` holds a secret.
pub fn secret_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|s| lower.contains(s))
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '+' | '=' | '~')
}

fn looks_like_token(w: &str) -> bool {
    w.len() >= MIN_TOKEN && TOKEN_PREFIXES.iter().any(|p| w.starts_with(p))
}

#[derive(Clone, Copy)]
enum Next {
    No,
    Loose,
    Strict,
}

/// A character that may stand between a secret name and its value.
fn quiet_char(c: char) -> bool {
    matches!(c, '"' | '\'' | '\\' | ':' | '=' | ' ' | '\t')
}

/// Where the quoted value starts and ends in `text`, the text after a secret
/// name: after its opening quote (`"`, `'` or an escaped `\"`, JSON in a
/// shell command) and before the closing one. `bound`: the name ended in
/// `=`; else a `:`, a `=` (`strict`: only those) or a space comes before the
/// quote, so one that closes the name is not taken for it. `None` without a
/// quote, or when nothing closes it.
fn quoted_value(text: &str, strict: bool, bound: bool) -> Option<(usize, usize)> {
    let slashes = |s: &str| s.len() - s.trim_end_matches('\\').len();
    let lead = &text[..text.find(|c| !quiet_char(c)).unwrap_or(text.len())];
    // Spaces after the quote belong to the value.
    let open = lead.trim_end_matches([' ', '\t']);
    let quote = open.chars().last().filter(|c| matches!(c, '"' | '\''))?;
    let before = &open[..open.len() - 1];
    let depth = slashes(before);
    let before = &before[..before.len() - depth];
    // A quote right before it: an empty value.
    if before.ends_with(['"', '\''])
        || !(bound || before.contains([':', '=']) || !strict && before.contains([' ', '\t']))
    {
        return None;
    }
    let rest = &text[open.len()..];
    rest.char_indices()
        .filter(|(_, c)| *c == quote)
        .map(|(i, _)| (i, slashes(&rest[..i])))
        // Unescaped, an even run of backslashes stands for itself.
        .find(|(_, n)| *n == depth || (depth == 0 && n % 2 == 0))
        .map(|(i, _)| (open.len(), open.len() + i - depth))
}

/// `text` with credential-looking words masked (module docs).
pub fn mask(text: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    // How the next word is masked: `Loose` after `Bearer` or a `--password`
    // flag (spaces may separate it), `Strict` after a secret name only when
    // `:` or `=` follows it (`"api_key": "abc"`, not "the token count").
    let mut next = Next::No;
    let mut rest = text;
    while !rest.is_empty() {
        // A quoted value is masked whole, spaces and all.
        let quoted = match next {
            Next::No => None,
            Next::Loose => quoted_value(rest, false, out.ends_with('=')),
            Next::Strict => quoted_value(rest, true, false),
        };
        if let Some((from, to)) = quoted.filter(|(from, to)| from < to) {
            out.push_str(&rest[..from]);
            out.push_str(MASK);
            changed = true;
            rest = &rest[to..];
            next = Next::No;
            continue;
        }
        let start = rest.find(word_char).unwrap_or(rest.len());
        let gap = &rest[..start];
        out.push_str(gap);
        rest = &rest[start..];
        if rest.is_empty() {
            break;
        }
        let quiet = gap.chars().all(quiet_char);
        let follows = match next {
            Next::No => false,
            Next::Loose => quiet,
            Next::Strict => quiet && gap.contains([':', '=']),
        };
        next = Next::No;
        let end = rest.find(|c| !word_char(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        rest = &rest[end..];
        if word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic") {
            out.push_str(word);
            next = Next::Loose;
            continue;
        }
        // An assignment written as one word: `PASSWORD=hunter2`, `K=sk-...`.
        if let Some((name, value)) = word.split_once('=') {
            if !value.is_empty() && (secret_key(name) || looks_like_token(value)) {
                out.push_str(name);
                out.push('=');
                out.push_str(MASK);
                changed = true;
                continue;
            }
        }
        if follows || looks_like_token(word) {
            out.push_str(MASK);
            changed = true;
            continue;
        }
        out.push_str(word);
        if secret_key(word) {
            // `PASSWORD="..."`: the `=` is part of the word.
            next = if word.starts_with('-') || word.ends_with('=') {
                Next::Loose
            } else {
                Next::Strict
            };
        }
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_field_names_are_recognised() {
        for n in [
            "api_key",
            "OPENAI_API_KEY",
            "Authorization",
            "password",
            "x-auth-token",
        ] {
            assert!(secret_key(n), "{n}");
        }
        for n in ["session_id", "tool_use_id", "prompt_id", "message", "cwd"] {
            assert!(!secret_key(n), "{n}");
        }
    }

    #[test]
    fn credential_looking_words_are_masked() {
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
        assert_eq!(mask(&format!("export K={key}")), "export K=[redacted]");
        assert_eq!(mask(&format!("use {key} here")), "use [redacted] here");
        assert_eq!(
            mask("curl -H 'Authorization: Bearer abc.def.ghi' x"),
            "curl -H 'Authorization: Bearer [redacted]' x"
        );
        assert_eq!(
            mask("GITHUB_TOKEN=ghp_1234567890abcdef1234 gh pr list"),
            "GITHUB_TOKEN=[redacted] gh pr list"
        );
        assert_eq!(
            mask("set PASSWORD=hunter2 now"),
            "set PASSWORD=[redacted] now"
        );
        assert_eq!(
            mask(r#"{"api_key": "abc123"}"#),
            r#"{"api_key": "[redacted]"}"#
        );
        assert_eq!(
            mask("login --password hunter2"),
            "login --password [redacted]"
        );
    }

    #[test]
    fn speech_provider_keys_and_headers_are_masked() {
        // Keys and auth headers never reach the log.
        for n in [
            "secret",
            "xi-api-key",
            "Ocp-Apim-Subscription-Key",
            "X-Goog-Api-Key",
        ] {
            assert!(secret_key(n), "{n}");
        }
        assert_eq!(
            mask("cartesia key sk_car_abcdefghijklmnop1234 here"),
            "cartesia key [redacted] here"
        );
        assert_eq!(
            mask("Ocp-Apim-Subscription-Key: 0123456789abcdef"),
            "Ocp-Apim-Subscription-Key: [redacted]"
        );
        assert_eq!(
            mask("elevenlabs key sk_0123456789abcdef0123456789abcdef0123456789abcdef here"),
            "elevenlabs key [redacted] here"
        );
        assert_eq!(mask("sk_short"), "sk_short", "too short to be a key");
        assert_eq!(
            mask("sk-proj-abcdefghijklmnopqrstuvwx"),
            "[redacted]",
            "OpenAI project keys are covered by sk-"
        );
    }

    #[test]
    fn a_secret_in_escaped_json_is_masked() {
        assert_eq!(
            mask(r#"curl -d "{\"api_key\":\"hunter2abc\"}" x"#),
            r#"curl -d "{\"api_key\":\"[redacted]\"}" x"#
        );
    }

    #[test]
    fn a_quoted_secret_of_several_words_is_masked_up_to_its_closing_quote() {
        for (raw, masked) in [
            (
                r#"login --password "my pass" --verbose"#,
                r#"login --password "[redacted]" --verbose"#,
            ),
            (
                "login --password 'my pass phrase' now",
                "login --password '[redacted]' now",
            ),
            (
                r#"{"password": "two words", "user": "max"}"#,
                r#"{"password": "[redacted]", "user": "max"}"#,
            ),
            // An assignment, and a value that looks like one itself.
            (
                r#"PASSWORD="my pass" run it"#,
                r#"PASSWORD="[redacted]" run it"#,
            ),
            (r#"password: "a=b c" d"#, r#"password: "[redacted]" d"#),
            // Escaped JSON closes at the escaped quote.
            (
                r#"-d "{\"password\": \"two words\", \"a\": 1}""#,
                r#"-d "{\"password\": \"[redacted]\", \"a\": 1}""#,
            ),
            // An escaped quote inside the value does not close it.
            (
                r#"{"password": "one \" two"} x"#,
                r#"{"password": "[redacted]"} x"#,
            ),
            (
                r#"-d "{\"password\": \"one \\\" two\", \"a\": 1}""#,
                r#"-d "{\"password\": \"[redacted]\", \"a\": 1}""#,
            ),
            // The value may start (or be made) of other characters.
            (
                r#"login --password "$ecret pass" x"#,
                r#"login --password "[redacted]" x"#,
            ),
            (
                r#"{"password": "ø! (", "user": "max"}"#,
                r#"{"password": "[redacted]", "user": "max"}"#,
            ),
            (
                r#"{"password": "!?", "user": "max"}"#,
                r#"{"password": "[redacted]", "user": "max"}"#,
            ),
            (r#"PASSWORD=" #1 a" x"#, r#"PASSWORD="[redacted]" x"#),
            (
                r#"-d "{\"password\":\"%a b\"}""#,
                r#"-d "{\"password\":\"[redacted]\"}""#,
            ),
            // Nothing to mask: an empty value, a quote that closes a name.
            (
                r#"{"password": "", "user": "max"}"#,
                r#"{"password": "", "user": "max"}"#,
            ),
            (
                r#"["--password", "user", "max"]"#,
                r#"["--password", "user", "max"]"#,
            ),
            // No closing quote: one word, as without quotes.
            (
                r#"login --password "hunter2 and more"#,
                r#"login --password "[redacted] and more"#,
            ),
        ] {
            assert_eq!(mask(raw), masked);
        }
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for t in [
            "Claude needs your permission",
            "cargo test --workspace",
            "Which color do you want? Red, Blue",
            "the token count is fine",
        ] {
            assert!(matches!(mask(t), Cow::Borrowed(_)), "{t}");
        }
    }
}
