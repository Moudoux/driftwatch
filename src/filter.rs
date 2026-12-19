//! Matching log lines and container names, shared by the agent (searching a
//! range of logs for the MCP tools) and the control server (notification
//! rules).
//!
//! Patterns are compiled with the `regex` crate, which runs in linear time,
//! with a size limit, so a pattern from a rule or an agent can't stall a
//! machine.

use anyhow::{Result, bail};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::model::StreamKind;

pub const MAX_PATTERN: usize = 500;
const REGEX_SIZE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Streams {
    #[default]
    Any,
    Stdout,
    Stderr,
}

impl Streams {
    pub fn allows(self, s: StreamKind) -> bool {
        match self {
            Streams::Any => true,
            Streams::Stdout => s == StreamKind::Stdout,
            Streams::Stderr => s == StreamKind::Stderr,
        }
    }
}

/// What to look for in a line, as rules store it and agents receive it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FilterSpec {
    /// Text to find; a regular expression if `regex`. Empty matches every line.
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    /// Lines that also match this are skipped. Empty: none are.
    pub exclude: String,
    pub streams: Streams,
}

/// A compiled [`FilterSpec`].
#[derive(Debug, Clone)]
pub struct LineFilter {
    include: Option<Regex>,
    exclude: Option<Regex>,
    streams: Streams,
}

fn compile(pattern: &str, regex: bool, case_sensitive: bool, what: &str) -> Result<Option<Regex>> {
    if pattern.is_empty() {
        return Ok(None);
    }
    if pattern.len() > MAX_PATTERN {
        bail!("the {what} is longer than {MAX_PATTERN} characters");
    }
    let source = if regex {
        pattern.to_string()
    } else {
        regex::escape(pattern)
    };
    match RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
    {
        Ok(r) => Ok(Some(r)),
        // The error spans several lines with a caret under the problem.
        Err(regex::Error::CompiledTooBig(_)) => bail!("the {what} is too complex"),
        Err(e) => {
            let msg = e.to_string();
            let last = msg.lines().last().unwrap_or("invalid").trim();
            bail!("the {what} is not a valid regular expression: {last}")
        }
    }
}

impl LineFilter {
    pub fn new(spec: &FilterSpec) -> Result<Self> {
        Ok(LineFilter {
            include: compile(&spec.pattern, spec.regex, spec.case_sensitive, "pattern")?,
            exclude: compile(
                &spec.exclude,
                spec.regex,
                spec.case_sensitive,
                "exclude pattern",
            )?,
            streams: spec.streams,
        })
    }

    pub fn matches(&self, stream: StreamKind, line: &str) -> bool {
        self.streams.allows(stream)
            && self.include.as_ref().is_none_or(|r| r.is_match(line))
            && !self.exclude.as_ref().is_some_and(|r| r.is_match(line))
    }

    /// Whether it lets every line through.
    pub fn is_empty(&self) -> bool {
        self.include.is_none() && self.exclude.is_none() && self.streams == Streams::Any
    }
}

/// A container name pattern: letters, digits, `_`, `.`, `-`, and the
/// wildcards `*` (any run) and `?` (one character).
pub fn valid_glob(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 128
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'*' | b'?'))
}

/// Whether `name` matches the pattern, case-sensitively, as a whole.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let (mut pi, mut ni) = (0, 0);
    // Where the last `*` was, and the name position it currently covers to.
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|b| *b == b'*')
}

/// Whether a container is in a scope: `None` is every container.
pub fn in_scope(scope: Option<&[String]>, name: &str) -> bool {
    scope.is_none_or(|globs| globs.iter().any(|g| glob_match(g, name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        for (p, n, want) in [
            ("cashpulse", "cashpulse", true),
            ("cashpulse", "cashpulse-db", false),
            ("cashpulse*", "cashpulse-db", true),
            ("cashpulse*", "cashpulse", true),
            ("*-db", "cashpulse-db", true),
            ("*-db", "cashpulse-dbx", false),
            ("a*b*c", "aXXbYYc", true),
            ("a*b*c", "aXXbYY", false),
            ("?ginx", "nginx", true),
            ("*", "", true),
            ("", "x", false),
            ("Nginx", "nginx", false),
        ] {
            assert_eq!(glob_match(p, n), want, "{p} ~ {n}");
        }
        assert!(valid_glob("driftwatch-*"));
        assert!(!valid_glob("a b") && !valid_glob("") && !valid_glob("x/y"));
        assert!(in_scope(None, "x"));
        assert!(in_scope(Some(&["a*".into(), "b".into()]), "b"));
        assert!(!in_scope(Some(&[]), "b"));
    }

    #[test]
    fn filters() {
        let f = |spec: FilterSpec| LineFilter::new(&spec).unwrap();
        let words = f(FilterSpec {
            pattern: "Error".into(),
            ..Default::default()
        });
        assert!(words.matches(StreamKind::Stdout, "an ERROR happened"));
        assert!(!words.matches(StreamKind::Stdout, "all fine"));

        let exact = f(FilterSpec {
            pattern: "a.b".into(),
            case_sensitive: true,
            ..Default::default()
        });
        assert!(exact.matches(StreamKind::Stdout, "xa.by"));
        assert!(
            !exact.matches(StreamKind::Stdout, "xaZby"),
            "literal, not a regex"
        );
        assert!(!exact.matches(StreamKind::Stdout, "A.B"));

        let re = f(FilterSpec {
            pattern: r"\b(error|panic)\b".into(),
            regex: true,
            exclude: "errors=0".into(),
            streams: Streams::Stderr,
            ..Default::default()
        });
        assert!(re.matches(StreamKind::Stderr, "thread panic at x"));
        assert!(
            !re.matches(StreamKind::Stdout, "thread panic at x"),
            "stderr only"
        );
        assert!(
            !re.matches(StreamKind::Stderr, "error: errors=0"),
            "excluded"
        );
        assert!(!re.matches(StreamKind::Stderr, "panicked"), "word boundary");

        assert!(f(FilterSpec::default()).is_empty());
        assert!(
            LineFilter::new(&FilterSpec {
                pattern: "(".into(),
                regex: true,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            LineFilter::new(&FilterSpec {
                pattern: "x".repeat(MAX_PATTERN + 1),
                ..Default::default()
            })
            .is_err()
        );
    }
}
