//! Hides secrets in text before it is logged or returned in an error: the password of a
//! `postgres://` URL, `password=` and `password:` settings, and known secret values.

use std::sync::LazyLock;

use regex::Regex;

/// The password of a URL such as `postgres://user:password@host`. Group 1 keeps the scheme, the
/// user name and the colon before the password. The password runs to the last `@` in the run of
/// text without spaces, so a password that holds `@` or `/` is hidden whole. Letters ignore case.
static URL_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.-]*://[^\s:/@]*:)\S*@").expect("the URL pattern is valid")
});

/// A password setting such as `password=secret`, `"password": "secret"` or `PGPASSWORD: 'secret'`.
/// Group 1 keeps the name and the separator, and the value after it is hidden. A quoted value runs
/// to its closing quote. A quote without a closing quote hides the rest of its line. An unquoted
/// value ends at a space, a quote, a comma or a closing brace. Letters ignore case.
static PASSWORD_SETTING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(password["']?\s*[:=]\s*)(?:'[^']*'|"[^"]*"|'[^'\r\n]*|"[^"\r\n]*|[^\s'",}]+)"#,
    )
    .expect("the password setting pattern is valid")
});

/// Hides secrets in log text: the password in a `postgres://` URL, a password
/// setting, and any known secret value. A safety net for log lines, not a parser.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let without_url_passwords = URL_PASSWORD.replace_all(text, "${1}***@");
    let mut redacted = PASSWORD_SETTING
        .replace_all(&without_url_passwords, "${1}***")
        .into_owned();
    for secret in secrets {
        if !secret.is_empty() {
            redacted = redacted.replace(secret, "***");
        }
    }
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_hides_passwords_in_urls() {
        assert_eq!(
            redact_secrets("connect postgres://app:s3cret/pw@db:5432/shop failed", &[]),
            "connect postgres://app:***@db:5432/shop failed"
        );
        assert_eq!(
            redact_secrets("url postgresql://u:p@ss@h/d", &[]),
            "url postgresql://u:***@h/d"
        );
        assert_eq!(
            redact_secrets("password=hunter2 and PGPASSWORD=x", &[]),
            "password=*** and PGPASSWORD=***"
        );
        assert_eq!(
            redact_secrets("{\"password\": \"two words\"}", &[]),
            "{\"password\": ***}"
        );
        assert_eq!(
            redact_secrets("password: 'quoted secret' rest", &[]),
            "password: *** rest"
        );
        assert_eq!(redact_secrets("no secret here", &[]), "no secret here");
        assert_eq!(
            redact_secrets("value s3cret stays nowhere", &["s3cret"]),
            "value *** stays nowhere"
        );
    }

    #[test]
    fn redaction_hides_passwords() {
        assert_eq!(
            redact_secrets(
                "connect postgres://app:s3cret@db.internal:5432/app failed",
                &[]
            ),
            "connect postgres://app:***@db.internal:5432/app failed"
        );
        assert_eq!(
            redact_secrets("postgresql://u:p/w@x@h/db", &[]),
            "postgresql://u:***@h/db"
        );
        assert_eq!(
            redact_secrets("postgres://app@db/app", &[]),
            "postgres://app@db/app"
        );
        assert_eq!(
            redact_secrets("host=db password='a b' user=x", &[]),
            "host=db password=*** user=x"
        );
        assert_eq!(
            redact_secrets("PGPASSWORD=hunter2 ok", &[]),
            "PGPASSWORD=*** ok"
        );
        assert_eq!(
            redact_secrets("{\"password\": \"hunter2\", \"user\": \"x\"}", &[]),
            "{\"password\": ***, \"user\": \"x\"}"
        );
        assert_eq!(
            redact_secrets("  password: hunter2", &[]),
            "  password: ***"
        );
        assert_eq!(
            redact_secrets("password_env: POWVIEW_PROD_PW", &[]),
            "password_env: POWVIEW_PROD_PW"
        );
        assert_eq!(
            redact_secrets("value abc123 leaked twice abc123", &["abc123"]),
            "value *** leaked twice ***"
        );
        assert_eq!(redact_secrets("hello", &["", ""]), "hello");
    }

    #[test]
    fn a_quote_without_a_closing_quote_hides_the_rest_of_its_line() {
        assert_eq!(
            redact_secrets("password='abc def\nnext line", &[]),
            "password=***\nnext line"
        );
        assert_eq!(
            redact_secrets("\"password\": \"abc", &[]),
            "\"password\": ***"
        );
    }
}
