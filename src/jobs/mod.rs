//! Running jobs on this machine: the agent's side (`agent.rs`, `ports.rs`, `dial.rs`), the process with Docker's socket
//! (`docker_jobs.rs`), logins for private images (`registry.rs`), the small container next to each job (`keeper.rs`), and what a test of the machine runs instead of a job
//! (`tester.rs`). See docs/JOBS.md.

pub mod agent;
pub mod dial;
pub mod docker_jobs;
#[cfg(test)]
pub mod fake_docker;
pub mod keeper;
pub mod ports;
pub mod registry;
pub mod tester;
pub mod unix;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use driftwatch_proto::{Network, Reason, Secret, User};
use serde::{Deserialize, Serialize};

/// The most mounts, and the most scratch folders, of one job.
const MAX_FOLDERS: usize = 32;

/// A job's id. Letters and digits only, since it is part of the names of containers and volumes, where `-` separates.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JobId(String);

impl TryFrom<String> for JobId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let good = (16..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        good.then_some(Self(id)).ok_or("not a job's id")
    }
}

impl From<JobId> for String {
    fn from(id: JobId) -> Self {
        id.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The agent's NFS ports, written as `20490-20505`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRange {
    pub first: u16,
    pub count: u16,
}

impl PortRange {
    pub fn contains(self, port: u16) -> bool {
        port.checked_sub(self.first).is_some_and(|n| n < self.count)
    }

    pub fn iter(self) -> impl Iterator<Item = u16> {
        (0..self.count).map(move |n| self.first + n)
    }
}

impl FromStr for PortRange {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const WRONG: &str = "expected a range of ports, such as 20490-20505";
        let (first, last) = s.split_once('-').ok_or(WRONG)?;
        let first: u16 = first.trim().parse().map_err(|_| WRONG)?;
        let last: u16 = last.trim().parse().map_err(|_| WRONG)?;
        if first == 0 || last < first || last - first >= 256 {
            return Err("expected 1 to 256 ports, such as 20490-20505");
        }
        Ok(Self {
            first,
            count: last - first + 1,
        })
    }
}

/// Why something about a job failed: for programs, and for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub reason: Reason,
    pub message: String,
}

impl Failure {
    pub fn new(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(Reason::BadRequest, message)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// One of the submitter's folders. Like the one in `driftwatch-proto`, but a field that this version doesn't know is an
/// error: the job would otherwise run differently from what was asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Mount {
    pub target: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// What `docker-jobs` needs to know to make a job's volumes and containers. Unknown fields are refused. So a new field
/// has to be left out of the JSON while it has its default, or an older `docker-jobs` refuses every job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Job {
    /// What the submitter asked for, as a label. The container is made from `image_id`.
    pub image: String,
    pub image_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub user: User,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<String>,
    #[serde(default)]
    pub network: Network,
    /// All cores if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    /// 80% of the machine's if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    pub port: u16,
    /// Mount `n` is at `<export_path>/<n>`.
    pub export_path: Secret,
    /// The container is Driftwatch's own (`tester.rs`), from the image that is here already. It has one folder and nothing else
    /// that a job can have, and `image` is only a name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

impl Job {
    /// Whether it can run at all. Both the agent and `docker-jobs` ask: the first to answer at once, the second because it
    /// doesn't trust the first.
    pub fn check(&self, ports: PortRange) -> Result<(), Failure> {
        full_reference(&self.image)?;
        if !ports.contains(self.port) {
            return Err(Failure::bad(format!(
                "port {} isn't one of the agent's",
                self.port
            )));
        }
        let export = self.export_path.0.strip_prefix('/').unwrap_or_default();
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if !(22..=64).contains(&export.len()) || !export.bytes().all(word) {
            return Err(Failure::bad(
                "the export path has to be / and 22 to 64 letters or digits",
            ));
        }
        if self.mounts.len() > MAX_FOLDERS || self.scratch.len() > MAX_FOLDERS {
            return Err(Failure::bad(format!(
                "at most {MAX_FOLDERS} mounts and {MAX_FOLDERS} scratch folders"
            )));
        }
        if let Some(dir) = &self.workdir
            && (!dir.starts_with('/') || dir.contains('\0'))
        {
            return Err(Failure::bad(
                "the working directory has to be an absolute path",
            ));
        }
        if self.args.iter().any(|a| a.contains('\0')) {
            return Err(Failure::bad("an argument contains a zero byte"));
        }
        // Without the name: a mistake may have put the value there.
        let named = |(k, v): (&String, &Secret)| {
            !k.is_empty() && !k.contains(['=', '\0']) && !v.0.contains('\0')
        };
        if !self.env.iter().all(named) {
            return Err(Failure::bad("an environment variable isn't valid"));
        }
        if self.cpus.is_some_and(|c| !c.is_finite() || c < 0.01) {
            return Err(Failure::bad("cpus has to be at least 0.01"));
        }
        // Docker's own minimum is 6 MB.
        if self.memory_mb.is_some_and(|m| !(6..=1 << 30).contains(&m)) {
            return Err(Failure::bad("memoryMb has to be at least 6"));
        }
        let only_a_folder = self.args.is_empty()
            && self.env.is_empty()
            && self.workdir.is_none()
            && self.scratch.is_empty()
            && matches!(&self.mounts[..], [m] if m.target == tester::FILES && !m.read_only);
        if self.test && !only_a_folder {
            return Err(Failure::bad("a test has one folder and nothing else"));
        }
        self.check_targets()
    }

    /// Every folder has a place of its own, and none is inside another: Docker would make the inner one's mount point in
    /// the outer one, so in the submitter's files.
    fn check_targets(&self) -> Result<(), Failure> {
        let targets: Vec<&str> = self
            .mounts
            .iter()
            .map(|m| m.target.as_str())
            .chain(self.scratch.iter().map(String::as_str))
            .collect();
        for target in &targets {
            let good = target.strip_prefix('/').is_some_and(|rest| {
                rest.split('/')
                    .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
            });
            if !good || target.len() > 4096 {
                return Err(Failure::bad(format!(
                    "{target:?} can't be a mount: it has to be an absolute path below /, without . or .. or a / at the end"
                )));
            }
        }
        let all: HashSet<&str> = targets.iter().copied().collect();
        if all.len() != targets.len() {
            return Err(Failure::bad("two mounts have the same path"));
        }
        for target in &targets {
            let outer = target
                .match_indices('/')
                .skip(1)
                .map(|(at, _)| &target[..at])
                .find(|parent| all.contains(parent));
            if let Some(outer) = outer {
                return Err(Failure::bad(format!(
                    "{target} is inside {outer}: a mount inside another one isn't possible"
                )));
            }
        }
        Ok(())
    }
}

/// The image with its tag or digest. Docker pulls every tag of an image that has neither, and takes 64 hex digits for an
/// id.
pub fn full_reference(image: &str) -> Result<String, Failure> {
    let wrong = || Failure::bad(format!("{image:?} isn't the name of an image"));
    let word = |s: &str, more: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || more.as_bytes().contains(&b))
    };
    if image.len() > 512 {
        return Err(Failure::bad("the name of the image is too long"));
    }
    let (named, digest) = match image.split_once('@') {
        Some((named, digest)) => (named, Some(digest)),
        None => (image, None),
    };
    // A colon before the last slash belongs to the registry's port.
    let (name, tag) = match named.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => (name, Some(tag)),
        _ => (named, None),
    };
    // What Docker takes for an image's id, with and without `sha256:`.
    let id = name == "sha256" || name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
    // The name becomes part of a path in Docker's API.
    let part = |p: &str| {
        let ends = [p.bytes().next(), p.bytes().last()];
        word(p, "._-:") && !p.contains("..") && ends.iter().flatten().all(u8::is_ascii_alphanumeric)
    };
    if id || !name.split('/').all(part) {
        return Err(wrong());
    }
    if tag.is_some_and(|t| t.len() > 128 || !word(t, "._-")) {
        return Err(wrong());
    }
    match digest {
        Some(digest) => {
            let hex = digest.strip_prefix("sha256:").unwrap_or_default();
            let good =
                hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            good.then(|| image.to_string()).ok_or_else(wrong)
        }
        None if tag.is_some() => Ok(image.to_string()),
        None => Ok(format!("{image}:latest")),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const PORTS: PortRange = PortRange {
        first: 20490,
        count: 16,
    };

    pub fn job() -> Job {
        Job {
            image: "ghcr.io/example/worker:1".into(),
            image_id: format!("sha256:{}", "a".repeat(64)),
            args: vec!["process".into(), "/in".into()],
            env: [("QUALITY".into(), Secret("high".into()))].into(),
            workdir: None,
            user: User::Ids {
                uid: 1000,
                gid: 1000,
            },
            mounts: vec![
                Mount {
                    target: "/in".into(),
                    read_only: true,
                },
                Mount {
                    target: "/out".into(),
                    read_only: false,
                },
            ],
            scratch: vec!["/tmp".into()],
            network: Network::Internet,
            cpus: None,
            memory_mb: None,
            port: 20490,
            export_path: Secret(format!("/{}", "x".repeat(32))),
            test: false,
        }
    }

    /// What the agent makes of a test.
    pub fn test_job() -> Job {
        Job {
            image: "driftwatch".into(),
            image_id: String::new(),
            args: vec![],
            env: BTreeMap::new(),
            user: User::Ids { uid: 0, gid: 0 },
            mounts: vec![Mount {
                target: tester::FILES.into(),
                read_only: false,
            }],
            scratch: vec![],
            network: Network::None,
            test: true,
            ..job()
        }
    }

    #[test]
    fn ids_and_ports() {
        let id = |s: &str| JobId::try_from(s.to_string());
        assert!(id("4f0123456789abcdef").is_ok());
        for bad in [
            "",
            "short",
            "4F0123456789ABCDEF",
            "4f0123456789-keeper",
            "../../../../etc/x",
        ] {
            assert!(id(bad).is_err(), "{bad}");
        }
        assert_eq!("20490-20505".parse(), Ok(PORTS));
        assert!(PORTS.contains(20490) && PORTS.contains(20505));
        assert!(!PORTS.contains(20489) && !PORTS.contains(20506));
        for bad in ["", "20490", "0-5", "5-4", "1-60000", "a-b"] {
            assert!(bad.parse::<PortRange>().is_err(), "{bad}");
        }
    }

    #[test]
    fn jobs_that_cannot_run_are_refused() {
        assert_eq!(job().check(PORTS), Ok(()));
        let refused = |change: fn(&mut Job)| {
            let mut job = job();
            change(&mut job);
            let failure = job.check(PORTS).expect_err("accepted");
            assert_eq!(failure.reason, Reason::BadRequest);
        };
        refused(|j| j.port = 22);
        refused(|j| j.export_path = Secret("/short".into()));
        refused(|j| j.export_path = Secret(format!("/{}/..", "x".repeat(32))));
        refused(|j| j.export_path = Secret("x".repeat(32)));
        for target in [
            "",
            "/",
            "in",
            "/in/",
            "/in/../etc",
            "/./in",
            "//in",
            "/a\0b",
        ] {
            let mut job = job();
            job.mounts[0].target = target.into();
            assert!(job.check(PORTS).is_err(), "{target:?}");
        }
        refused(|j| j.scratch = vec!["/in".into()]);
        refused(|j| j.scratch = vec!["/out/build".into()]);
        refused(|j| j.mounts[1].target = "/tmp/a/b".into());
        refused(|j| j.workdir = Some("in".into()));
        refused(|j| j.env = [("A=B".into(), Secret("c".into()))].into());
        refused(|j| j.cpus = Some(f64::NAN));
        refused(|j| j.memory_mb = Some(0));
        // Only the same start of a name isn't inside.
        let mut job = job();
        job.scratch = vec!["/input".into()];
        assert_eq!(job.check(PORTS), Ok(()));
        // A test is never more than a test.
        assert_eq!(test_job().check(PORTS), Ok(()));
        for change in [
            (|j| j.args = vec!["sh".into()]) as fn(&mut Job),
            |j| j.env = [("A".into(), Secret("b".into()))].into(),
            |j| j.scratch = vec!["/tmp".into()],
            |j| j.workdir = Some("/".into()),
            |j| j.mounts.clear(),
            |j| j.mounts[0].target = "/usr".into(),
            |j| j.mounts[0].read_only = true,
        ] {
            let mut job = test_job();
            change(&mut job);
            assert!(job.check(PORTS).is_err());
        }
    }

    #[test]
    fn references_always_name_one_image() {
        let digest = format!("sha256:{}", "0a".repeat(32));
        for (image, full) in [
            ("debian", "debian:latest".to_string()),
            ("debian:13", "debian:13".into()),
            ("localhost:5000/a/b", "localhost:5000/a/b:latest".into()),
            ("localhost:5000/a/b:c", "localhost:5000/a/b:c".into()),
        ] {
            assert_eq!(full_reference(image).as_ref(), Ok(&full));
        }
        let pinned = format!("ghcr.io/a/b@{digest}");
        assert_eq!(full_reference(&pinned), Ok(pinned.clone()));
        for bad in [
            "",
            ":13",
            "a//b",
            "a b",
            "a&tag=b",
            "../../info",
            "a/../b",
            "a/.b",
            "a..b",
            "a:b?c",
            "a@sha256:12",
            "a@md5:12",
            &digest,
            &"0a".repeat(32),
        ] {
            assert!(full_reference(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_fields_are_refused_and_defaults_left_out() {
        let mut plain = job();
        (plain.args, plain.mounts, plain.scratch) = (vec![], vec![], vec![]);
        plain.env.clear();
        let json = serde_json::to_value(&plain).unwrap();
        for left_out in [
            "args", "env", "workdir", "mounts", "scratch", "cpus", "memoryMb", "test",
        ] {
            assert!(json.get(left_out).is_none(), "{left_out}");
        }
        assert_eq!(serde_json::from_value::<Job>(json.clone()).unwrap(), plain);
        let mut more = json;
        more["privileged"] = true.into();
        assert!(serde_json::from_value::<Job>(more).is_err());
        let mount = r#"{"target":"/in","propagation":"shared"}"#;
        assert!(serde_json::from_str::<Mount>(mount).is_err());
    }
}
