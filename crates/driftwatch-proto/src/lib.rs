//! The messages on a job's control stream, between the submitter (the client library) and Driftwatch: one JSON object per
//! line with a `type`. See "Messages and defaults" in docs/JOBS.md.
//!
//! Apps, control server and agents are upgraded separately. So unknown fields and message types are ignored, and so are
//! states and reasons that a submitter doesn't know. A value in a job that Driftwatch doesn't know is an error, since the
//! job would otherwise run differently from what was asked for.

pub mod key;
pub mod log;

use std::collections::BTreeMap;
use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The version of these messages, in `submit` and `resume`.
pub const VERSION: u32 = 1;

/// What a connection becomes after the `101`, in the `Upgrade` header.
pub const PROTOCOL: &str = "driftwatch-job/1";

/// The header with a job's own token, next to the key in `Authorization`: for `resume` and for data streams.
pub const TOKEN_HEADER: &str = "driftwatch-job-token";

/// Both sides of a control stream send a `ping` this often, in seconds.
pub const PING_EVERY: u64 = 15;

/// After this long without a line, in seconds, the other side is gone.
pub const PING_LIMIT: u64 = 45;

/// How long a job may run if it doesn't say, in seconds.
pub const DEFAULT_TIMEOUT: u64 = 24 * 60 * 60;

/// How long a job waits for its start if it doesn't say, in seconds.
pub const DEFAULT_START_WITHIN: u64 = 60 * 60;

/// From the submitter to Driftwatch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FromSubmitter {
    Submit(Box<Submit>),
    /// Go on with a job after the control stream broke. Its token is in the request.
    Resume {
        version: u32,
        job: String,
        /// Only log lines with a later time are sent then, otherwise all. See [`log::Seen`] for which time that has to be.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logs_after: Option<String>,
    },
    /// The answer to `sendEnv`. Driftwatch never stores the values.
    Env {
        variables: BTreeMap<String, Secret>,
    },
    /// The answer to `sync`: everything the job wrote is on the submitter's disk, or why it isn't.
    Synced {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Cancel,
    Ping,
    /// A type this version doesn't know. [`parse`] leaves it out.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// From Driftwatch to the submitter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToSubmitter {
    /// The job exists. The token is for `resume` and the data streams.
    Accepted {
        job: String,
        token: Secret,
    },
    State {
        state: State,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Please open the data stream `conn`.
    Open {
        conn: String,
        /// What the worker's Docker adds to the ids in containers.
        id_shift: u32,
        /// Mount `n` of the job, counted from 0, is at `<export_path>/<n>`. Only the library sees which path the worker
        /// asks for, so it has to check it. The same for all streams of a job.
        export_path: Secret,
    },
    Log {
        stream: LogStream,
        /// RFC 3339.
        at: String,
        text: String,
    },
    /// The job is about to start: please send `env`.
    SendEnv,
    /// The job has ended and its writes have arrived: please sync them, then send `synced`.
    Sync,
    Exit {
        state: State,
        /// The container's exit code, if it ended by itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Reason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Driftwatch can't say that the submitter got the log up to its end.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        log_incomplete: bool,
    },
    Ping,
    /// A type this version doesn't know. [`parse`] leaves it out.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// A job. What is left out gets its default from Driftwatch or the machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Submit {
    pub version: u32,
    pub machine: String,
    pub image: String,
    /// The image's own command if empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The values follow in `env`, when the job starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub user: User,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    /// Folders on the worker's own disk, deleted with the job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<String>,
    #[serde(default)]
    pub network: Network,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Seconds, [`DEFAULT_START_WITHIN`] if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_within: Option<u64>,
    /// Seconds, [`DEFAULT_TIMEOUT`] if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

/// One of the submitter's folders. Where it is on the submitter's side stays there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mount {
    /// The path in the container.
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

/// Who the job runs as, inside its container.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum User {
    /// Normally the submitter's own.
    Ids { uid: u32, gid: u32 },
    /// The one that the image says.
    Image,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Network {
    /// The internet, but no private addresses.
    #[default]
    Internet,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Queued,
    StartingMachine,
    Preparing,
    Running,
    /// The container has ended, and its last writes are on their way.
    Finishing,
    Done,
    Failed,
    Cancelled,
    /// The submitter was away too long.
    Lost,
    #[serde(other)]
    Unknown,
}

impl State {
    /// Whether the job is over.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Cancelled | Self::Lost
        )
    }
}

/// Why a job didn't end as `done`, for programs. `message` says it for people.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    BadRequest,
    NotAllowed,
    MachineNotAccepting,
    MachineDidNotStart,
    StartTimeout,
    ImageNotFound,
    ImageArchitecture,
    LanUnreachable,
    MountFailed,
    ContainerFailed,
    Timeout,
    WritesUnconfirmed,
    SubmitterAway,
    MachineLost,
    KeyRevoked,
    Internal,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogStream {
    Stdout,
    Stderr,
    #[serde(other)]
    Unknown,
}

/// A value that `Debug` doesn't show.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(secret)")
    }
}

/// A line that isn't a message. It says where, not what is there: that could be a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    column: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a valid message (at byte {})", self.column)
    }
}

impl std::error::Error for ParseError {}

/// A message for one direction of the control stream.
pub trait Message: Serialize + DeserializeOwned {
    fn is_unknown(&self) -> bool;
}

impl Message for FromSubmitter {
    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

impl Message for ToSubmitter {
    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// The message as a line, with its line break.
pub fn to_line(message: &impl Message) -> String {
    let mut line = serde_json::to_string(message).expect("messages have string keys only");
    line.push('\n');
    line
}

/// Reads one line. `None` is a message of a type that this version doesn't know.
pub fn parse<M: Message>(line: &[u8]) -> Result<Option<M>, ParseError> {
    match serde_json::from_slice::<M>(line) {
        Ok(message) => Ok((!message.is_unknown()).then_some(message)),
        Err(err) => Err(ParseError {
            column: err.column(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit() -> Submit {
        Submit {
            version: VERSION,
            machine: "desktop".into(),
            image: "ghcr.io/example/worker".into(),
            args: vec!["process".into(), "/in".into()],
            env_names: vec!["QUALITY".into()],
            workdir: Some("/in".into()),
            user: User::Ids {
                uid: 1000,
                gid: 1000,
            },
            mounts: vec![Mount {
                target: "/in".into(),
                read_only: true,
            }],
            scratch: vec!["/tmp".into()],
            network: Network::None,
            cpus: Some(1.5),
            memory_mb: Some(512),
            start_within: Some(60),
            timeout: Some(3600),
        }
    }

    fn same<M: Message + PartialEq + fmt::Debug>(message: M, json: &str) {
        let line = to_line(&message);
        assert_eq!(line, format!("{json}\n"));
        assert_eq!(parse::<M>(line.as_bytes()), Ok(Some(message)));
    }

    #[test]
    fn messages_from_the_submitter() {
        same(
            FromSubmitter::Submit(Box::new(submit())),
            r#"{"type":"submit","version":1,"machine":"desktop","image":"ghcr.io/example/worker","args":["process","/in"],"envNames":["QUALITY"],"workdir":"/in","user":{"ids":{"uid":1000,"gid":1000}},"mounts":[{"target":"/in","readOnly":true}],"scratch":["/tmp"],"network":"none","cpus":1.5,"memoryMb":512,"startWithin":60,"timeout":3600}"#,
        );
        same(
            FromSubmitter::Resume {
                version: VERSION,
                job: "j1".into(),
                logs_after: None,
            },
            r#"{"type":"resume","version":1,"job":"j1"}"#,
        );
        same(
            FromSubmitter::Resume {
                version: VERSION,
                job: "j1".into(),
                logs_after: Some("2027-01-01T00:00:00Z".into()),
            },
            r#"{"type":"resume","version":1,"job":"j1","logsAfter":"2027-01-01T00:00:00Z"}"#,
        );
        let variables = [("QUALITY".into(), Secret("high".into()))].into();
        same(
            FromSubmitter::Env { variables },
            r#"{"type":"env","variables":{"QUALITY":"high"}}"#,
        );
        same(
            FromSubmitter::Synced { error: None },
            r#"{"type":"synced"}"#,
        );
        same(FromSubmitter::Cancel, r#"{"type":"cancel"}"#);
        same(FromSubmitter::Ping, r#"{"type":"ping"}"#);
    }

    #[test]
    fn messages_to_the_submitter() {
        same(
            ToSubmitter::Accepted {
                job: "j1".into(),
                token: Secret("t".into()),
            },
            r#"{"type":"accepted","job":"j1","token":"t"}"#,
        );
        same(
            ToSubmitter::State {
                state: State::StartingMachine,
                detail: None,
            },
            r#"{"type":"state","state":"startingMachine"}"#,
        );
        same(
            ToSubmitter::Open {
                conn: "c1".into(),
                id_shift: 200_000,
                export_path: Secret("/x".into()),
            },
            r#"{"type":"open","conn":"c1","idShift":200000,"exportPath":"/x"}"#,
        );
        same(
            ToSubmitter::Log {
                stream: LogStream::Stderr,
                at: "2027-01-01T00:00:00Z".into(),
                text: "a\nb".into(),
            },
            r#"{"type":"log","stream":"stderr","at":"2027-01-01T00:00:00Z","text":"a\nb"}"#,
        );
        same(ToSubmitter::SendEnv, r#"{"type":"sendEnv"}"#);
        same(ToSubmitter::Sync, r#"{"type":"sync"}"#);
        same(
            ToSubmitter::Exit {
                state: State::Failed,
                code: Some(1),
                reason: Some(Reason::WritesUnconfirmed),
                message: Some("no".into()),
                log_incomplete: false,
            },
            r#"{"type":"exit","state":"failed","code":1,"reason":"writesUnconfirmed","message":"no"}"#,
        );
        same(
            ToSubmitter::Exit {
                state: State::Done,
                code: Some(0),
                reason: None,
                message: None,
                log_incomplete: true,
            },
            r#"{"type":"exit","state":"done","code":0,"logIncomplete":true}"#,
        );
        same(ToSubmitter::Ping, r#"{"type":"ping"}"#);
    }

    #[test]
    fn a_small_job_gets_the_defaults() {
        let line = br#"{"type":"submit","version":1,"machine":"m","image":"i","user":"image"}"#;
        let Ok(Some(FromSubmitter::Submit(job))) = parse(line) else {
            panic!("not read");
        };
        assert_eq!(job.user, User::Image);
        assert_eq!(job.network, Network::Internet);
        assert_eq!((job.timeout, job.cpus), (None, None));
    }

    #[test]
    fn unknown_fields_and_types_are_ignored() {
        let more = br#"{"type":"resume","version":2,"job":"j1","new":{"a":[1]}}"#;
        assert_eq!(
            parse(more),
            Ok(Some(FromSubmitter::Resume {
                version: 2,
                job: "j1".into(),
                logs_after: None,
            }))
        );
        assert_eq!(
            parse::<FromSubmitter>(br#"{"type":"cancel","why":"late"}"#),
            Ok(Some(FromSubmitter::Cancel))
        );
        for line in [&br#"{"type":"new"}"#[..], br#"{"type":"new","a":{"b":1}}"#] {
            assert_eq!(parse::<FromSubmitter>(line), Ok(None));
            assert_eq!(parse::<ToSubmitter>(line), Ok(None));
        }
        let exit = br#"{"type":"exit","state":"melted","reason":"tooHot"}"#;
        assert_eq!(
            parse(exit),
            Ok(Some(ToSubmitter::Exit {
                state: State::Unknown,
                code: None,
                reason: Some(Reason::Unknown),
                message: None,
                log_incomplete: false,
            }))
        );
    }

    #[test]
    fn unknown_values_in_a_job_are_refused() {
        let job = |more: &str| {
            format!(r#"{{"type":"submit","version":1,"machine":"m","image":"i",{more}}}"#)
        };
        for more in [
            r#""user":"image","network":"lan""#,
            r#""user":"somebody""#,
            r#""network":"none""#,
        ] {
            assert!(parse::<FromSubmitter>(job(more).as_bytes()).is_err());
        }
    }

    #[test]
    fn secrets_stay_out_of_debug_and_errors() {
        let messages = [
            format!(
                "{:?}",
                FromSubmitter::Env {
                    variables: [("KEY".into(), Secret("hunter2".into()))].into()
                }
            ),
            format!(
                "{:?}",
                ToSubmitter::Accepted {
                    job: "j".into(),
                    token: Secret("hunter2".into())
                }
            ),
            format!(
                "{:?}",
                ToSubmitter::Open {
                    conn: "c".into(),
                    id_shift: 0,
                    export_path: Secret("hunter2".into())
                }
            ),
            parse::<FromSubmitter>(br#"{"type":"env","variables":"hunter2"}"#)
                .unwrap_err()
                .to_string(),
            parse::<FromSubmitter>(br#"{"type":"env","variables":{"KEY":"hunter2"}"#)
                .unwrap_err()
                .to_string(),
        ];
        for message in messages {
            assert!(!message.contains("hunter2"), "{message}");
        }
    }
}
