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
pub const MAX_EXCLUDES: usize = 20;
/// The longest pattern compiled: the exclusions reach an agent as one regex.
const MAX_COMPILED: usize = 32 * 1024;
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

/// What to look for in a line, as rules store it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "RawFilterSpec")]
pub struct FilterSpec {
    /// Text to find; a regular expression if `regex`. Empty matches every line.
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    /// Lines that also match any of these are skipped.
    pub exclude: Vec<Exclude>,
    pub streams: Streams,
}

/// A line to skip although it matches: one that contains `text` (or, if
/// `regex`, has a match of it anywhere), each with its own switches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Exclude {
    pub text: String,
    pub regex: bool,
    pub case_sensitive: bool,
}

/// [`FilterSpec`] as stored: releases before the list kept one `exclude`
/// string, which shared the pattern's `regex` and `case_sensitive`.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawFilterSpec {
    pattern: String,
    regex: bool,
    case_sensitive: bool,
    exclude: RawExclude,
    streams: Streams,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawExclude {
    One(String),
    List(Vec<Exclude>),
}

impl Default for RawExclude {
    fn default() -> Self {
        RawExclude::List(Vec::new())
    }
}

impl From<RawFilterSpec> for FilterSpec {
    fn from(r: RawFilterSpec) -> Self {
        let exclude = match r.exclude {
            RawExclude::One(text) if text.is_empty() => Vec::new(),
            RawExclude::One(text) => vec![Exclude {
                text,
                regex: r.regex,
                case_sensitive: r.case_sensitive,
            }],
            RawExclude::List(l) => l,
        };
        FilterSpec {
            pattern: r.pattern,
            regex: r.regex,
            case_sensitive: r.case_sensitive,
            exclude,
            streams: r.streams,
        }
    }
}

impl FilterSpec {
    /// The limits for a filter someone wrote (a rule, an MCP call), on top of
    /// what [`LineFilter::new`] checks. Drops empty exclusions.
    pub fn validate(&mut self) -> Result<()> {
        self.exclude.retain(|e| !e.text.is_empty());
        if self.exclude.len() > MAX_EXCLUDES {
            bail!("give at most {MAX_EXCLUDES} exceptions");
        }
        if self.exclude.iter().any(|e| e.text.len() > MAX_PATTERN) {
            bail!("an exception is longer than {MAX_PATTERN} characters");
        }
        LineFilter::new(self)?;
        Ok(())
    }

    /// The pattern as a regular expression, and the exclusions as one, with
    /// their case switches inline, for the agent's `/v1/logs/range`. Agents
    /// from before the list read one `exclude` with the pattern's switches, so
    /// with exclusions everything is sent as a regex. `None`: no exclusions.
    pub fn wire_exclude(&self) -> Option<(String, String)> {
        if self.exclude.iter().all(|e| e.text.is_empty()) {
            return None;
        }
        let as_regex = |text: &str, regex: bool| {
            if regex {
                text.to_string()
            } else {
                regex::escape(text)
            }
        };
        let exclude = self
            .exclude
            .iter()
            .filter(|e| !e.text.is_empty())
            .map(|e| {
                let flags = if e.case_sensitive { "-i" } else { "i" };
                format!("(?{flags}:{})", as_regex(&e.text, e.regex))
            })
            .collect::<Vec<_>>()
            .join("|");
        Some((as_regex(&self.pattern, self.regex), exclude))
    }
}

/// A compiled [`FilterSpec`].
#[derive(Debug, Clone)]
pub struct LineFilter {
    include: Option<Regex>,
    exclude: Vec<Regex>,
    streams: Streams,
}

fn compile(
    pattern: &str,
    regex: bool,
    case_sensitive: bool,
    what: &str,
    max: usize,
) -> Result<Option<Regex>> {
    if pattern.is_empty() {
        return Ok(None);
    }
    if pattern.len() > max {
        bail!("the {what} is longer than {max} characters");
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
        let include = compile(
            &spec.pattern,
            spec.regex,
            spec.case_sensitive,
            "pattern",
            MAX_PATTERN,
        )?;
        let mut exclude = Vec::new();
        for (i, e) in spec.exclude.iter().enumerate() {
            let what = if spec.exclude.len() == 1 {
                "exception".to_string()
            } else {
                format!("exception {}", i + 1)
            };
            exclude.extend(compile(
                &e.text,
                e.regex,
                e.case_sensitive,
                &what,
                MAX_COMPILED,
            )?);
        }
        Ok(LineFilter {
            include,
            exclude,
            streams: spec.streams,
        })
    }

    pub fn matches(&self, stream: StreamKind, line: &str) -> bool {
        self.streams.allows(stream)
            && self.include.as_ref().is_none_or(|r| r.is_match(line))
            && !self.exclude.iter().any(|r| r.is_match(line))
    }

    /// Whether it lets every line through.
    pub fn is_empty(&self) -> bool {
        self.include.is_none() && self.exclude.is_empty() && self.streams == Streams::Any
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
            exclude: vec![Exclude {
                text: "errors=0".into(),
                ..Default::default()
            }],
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

    #[test]
    fn exclusions() {
        let ex = |text: &str, regex: bool, case_sensitive: bool| Exclude {
            text: text.into(),
            regex,
            case_sensitive,
        };
        let spec = FilterSpec {
            pattern: r"\berror\b".into(),
            regex: true,
            exclude: vec![
                ex("PollNetMap: unexpected EOF", false, false),
                ex(r"retry \d+/\d+", true, false),
                ex("Expected", false, true),
                ex("", true, false),
            ],
            ..Default::default()
        };
        let f = LineFilter::new(&spec).unwrap();
        let cases = [
            ("error: pollnetmap: unexpected eof", false),
            ("error (retry 2/5)", false),
            ("Expected error", false),
            ("expected error", true),
            ("error: disk full", true),
            ("error: retry x/5", true),
            ("unexpected EOF", false),
        ];
        for (line, want) in cases {
            assert_eq!(f.matches(StreamKind::Stdout, line), want, "{line}");
        }

        // What an agent gets must filter the same, also an agent from before
        // the list (which read `exclude` with the pattern's switches).
        for spec in [
            spec.clone(),
            FilterSpec {
                pattern: "a.b".into(),
                case_sensitive: true,
                exclude: vec![ex("X.y", false, false)],
                ..Default::default()
            },
        ] {
            let q = crate::model::RangeQuery {
                container: "c".into(),
                limit: 5,
                filter: spec.clone(),
                ..Default::default()
            };
            let uri: axum::http::Uri = format!("/v1/logs/range?{}", q.encode()).parse().unwrap();
            let axum::extract::Query(p) =
                axum::extract::Query::<crate::model::RangeParams>::try_from_uri(&uri).unwrap();
            let sent = crate::model::RangeQuery::from(p).filter;
            assert!(sent.regex && sent.exclude.len() == 1);
            let there = LineFilter::new(&sent).unwrap();
            let here = LineFilter::new(&spec).unwrap();
            for line in cases
                .iter()
                .map(|c| c.0)
                .chain(["a.b", "A.B", "aXb", "a.b X.Y", "a.b x.Y"])
            {
                assert_eq!(
                    there.matches(StreamKind::Stdout, line),
                    here.matches(StreamKind::Stdout, line),
                    "{line}"
                );
            }
        }

        let mut too_many = FilterSpec {
            pattern: "x".into(),
            exclude: vec![ex("y", false, false); MAX_EXCLUDES + 1],
            ..Default::default()
        };
        assert!(too_many.validate().is_err());
        let mut bad = FilterSpec {
            pattern: "x".into(),
            exclude: vec![ex("ok", false, false), ex("(", true, false)],
            ..Default::default()
        };
        let e = bad.validate().unwrap_err().to_string();
        assert!(e.contains("exception 2"), "{e}");
    }

    #[test]
    fn stored_before_the_list() {
        let old: FilterSpec = serde_json::from_str(
            r#"{"pattern":"error","regex":true,"caseSensitive":true,"exclude":"E\\d","streams":"stderr"}"#,
        )
        .unwrap();
        assert_eq!(
            old.exclude,
            vec![Exclude {
                text: r"E\d".into(),
                regex: true,
                case_sensitive: true
            }]
        );
        assert_eq!(old.streams, Streams::Stderr);
        let none: FilterSpec = serde_json::from_str(r#"{"pattern":"x","exclude":""}"#).unwrap();
        assert!(none.exclude.is_empty());
        let back: FilterSpec = serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
        assert_eq!(back, old);
    }
}
