//! Which image each container was last seen with, to tell when a new one was
//! deployed: the container was replaced by one of the same name (another id)
//! whose image differs. Restarts, and recreating it from the same image,
//! don't count.
//!
//! Stored in `container_images`, so that an update made while the control
//! server was down is noticed too. Its own is always one of those.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::shorten;
use crate::control::db::Db;
use crate::model::ContainerInfo;

/// How long the image of a container that is gone is remembered, for one
/// that is removed first and created again later.
const REMEMBER_SECS: i64 = 7 * 86_400;
const MAX_VALUE: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seen {
    container: String,
    /// The reference the container was created from. Docker lists a bare id
    /// instead once the tag has moved on, so the first one seen is kept.
    image: String,
    #[serde(default)]
    image_id: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    revision: Option<String>,
}

impl Seen {
    fn of(c: &ContainerInfo) -> Seen {
        Seen {
            container: c.id.clone(),
            image: c.image.clone(),
            image_id: c.image_id.clone(),
            version: c.version.clone(),
            revision: c.revision.clone(),
        }
    }

    /// The same container, with what an older agent didn't say yet.
    fn completed(&self, now: Seen) -> Seen {
        Seen {
            container: now.container,
            image: self.image.clone(),
            image_id: self.image_id.clone().or(now.image_id),
            version: self.version.clone().or(now.version),
            revision: self.revision.clone().or(now.revision),
        }
    }

    /// The reference without its digest, and the digest it is pinned to.
    fn reference(&self) -> (&str, Option<&str>) {
        match self.image.split_once('@') {
            Some((name, digest)) => (name, Some(digest)),
            None => (&self.image, None),
        }
    }

    /// The digests to compare: what both are pinned to, or else the ids of
    /// their images, which agents from before this don't send.
    fn digests<'a>(&'a self, new: &'a Seen) -> Option<(&'a str, &'a str)> {
        self.reference()
            .1
            .zip(new.reference().1)
            .or_else(|| self.image_id.as_deref().zip(new.image_id.as_deref()))
    }

    fn same_image(&self, new: &Seen) -> bool {
        match self.digests(new) {
            Some((a, b)) => a == b,
            None => self.image == new.image,
        }
    }
}

/// A container that runs another image than before.
#[derive(Debug, PartialEq)]
pub struct Update {
    pub container: String,
    /// What changed, in words.
    pub body: String,
}

pub struct Images {
    /// By machine and container name, with when it was last listed.
    seen: HashMap<String, HashMap<String, (Seen, i64)>>,
}

/// What a poll changed, to be stored once its news are queued.
#[derive(Default)]
pub struct Changes {
    set: Vec<(String, String)>,
    gone: Vec<String>,
}

impl Images {
    pub fn load(db: &Db, now: i64) -> Images {
        let mut seen: HashMap<String, HashMap<String, (Seen, i64)>> = HashMap::new();
        match db.container_images() {
            Ok(rows) => {
                for (machine, name, json) in rows {
                    if let Ok(s) = serde_json::from_str(&json) {
                        seen.entry(machine).or_default().insert(name, (s, now));
                    }
                }
            }
            Err(e) => tracing::warn!("couldn't read the containers' images: {e:#}"),
        }
        Images { seen }
    }

    /// Takes in what a poll listed. A container seen for the first time is
    /// not an update.
    pub fn observe(
        &mut self,
        machine: &str,
        containers: &[ContainerInfo],
        now: i64,
    ) -> (Vec<Update>, Changes) {
        let known = self.seen.entry(machine.to_string()).or_default();
        let mut updates = Vec::new();
        let mut changes = Changes::default();
        for c in containers {
            let mut new = Seen::of(c);
            let old = known.get(&c.name).map(|(s, _)| s);
            if let Some(old) = old {
                if old.container == new.container {
                    new = old.completed(new);
                } else if !old.same_image(&new) {
                    updates.push(Update {
                        container: c.name.clone(),
                        body: describe(old, &new),
                    });
                }
            }
            if old != Some(&new)
                && let Ok(json) = serde_json::to_string(&new)
            {
                changes.set.push((c.name.clone(), json));
            }
            known.insert(c.name.clone(), (new, now));
        }
        known.retain(|name, (_, at)| {
            let keep = now - *at < REMEMBER_SECS;
            if !keep {
                changes.gone.push(name.clone());
            }
            keep
        });
        (updates, changes)
    }

    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.seen.retain(|id, _| keep(id));
    }
}

impl Changes {
    pub fn store(&self, db: &Db, machine: &str) {
        if self.set.is_empty() && self.gone.is_empty() {
            return;
        }
        if let Err(e) = db.save_container_images(machine, &self.set, &self.gone) {
            tracing::warn!("couldn't store the images of {machine}'s containers: {e:#}");
        }
    }
}

/// "a → b", only "b" if the old one isn't known, nothing if it is the same.
fn change(old: Option<&str>, new: Option<&str>, short: fn(&str) -> String) -> Option<String> {
    let new = new?;
    match old {
        Some(old) if old == new => None,
        Some(old) => Some(format!("{} → {}", short(old), short(new))),
        None => Some(short(new)),
    }
}

/// Labels are the image's own text.
fn text(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    shorten(s.trim(), MAX_VALUE)
}

fn commit(s: &str) -> String {
    if s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        s[..7].to_string()
    } else {
        text(s)
    }
}

fn digest(s: &str) -> String {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    hex.chars().take(12).collect()
}

fn describe(old: &Seen, new: &Seen) -> String {
    let mut lines = Vec::new();
    let (was, is) = (old.reference().0, new.reference().0);
    lines.push(if was == is || was.starts_with("sha256:") {
        format!("Image: {}", text(is))
    } else {
        format!("Image: {} → {}", text(was), text(is))
    });
    let version = change(old.version.as_deref(), new.version.as_deref(), text);
    lines.extend(version.map(|v| format!("Version: {v}")));
    let revision = change(old.revision.as_deref(), new.revision.as_deref(), commit);
    lines.extend(revision.map(|r| format!("Commit: {r}")));
    if let Some((a, b)) = old.digests(new) {
        lines.push(format!("Digest: {} → {}", digest(a), digest(b)));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(container: &str, image: &str, image_id: Option<&str>) -> Seen {
        Seen {
            container: container.into(),
            image: image.into(),
            image_id: image_id.map(Into::into),
            version: None,
            revision: None,
        }
    }

    #[test]
    fn same_images() {
        let same = |a: (&str, Option<&str>), b: (&str, Option<&str>)| {
            seen("a", a.0, a.1).same_image(&seen("b", b.0, b.1))
        };
        // Pinned: the digest decides, also from an agent that sends no ids.
        assert!(!same(
            ("app:latest@sha256:1", None),
            ("app:latest@sha256:2", None)
        ));
        assert!(same(
            ("app:1@sha256:1", Some("x")),
            ("app:latest@sha256:1", Some("x"))
        ));
        // A tag that moved.
        assert!(!same(
            ("app:latest", Some("sha256:1")),
            ("app:latest", Some("sha256:2"))
        ));
        assert!(same(
            ("app:1", Some("sha256:1")),
            ("app:latest", Some("sha256:1"))
        ));
        // Only the reference is known.
        assert!(same(("app:1", None), ("app:1", Some("sha256:1"))));
        assert!(!same(("app:1", None), ("app:2", Some("sha256:1"))));
    }

    #[test]
    fn descriptions() {
        let mut a = seen("a", "app:latest@sha256:0123456789abcdef", None);
        let mut b = seen("b", "app:latest@sha256:fedcba9876543210", None);
        assert_eq!(
            describe(&a, &b),
            "Image: app:latest\nDigest: 0123456789ab → fedcba987654"
        );
        a.version = Some("latest".into());
        b.version = Some("latest".into());
        a.revision = Some("a".repeat(40));
        b.revision = Some("b".repeat(40));
        assert_eq!(
            describe(&a, &b),
            "Image: app:latest\nCommit: aaaaaaa → bbbbbbb\nDigest: 0123456789ab → fedcba987654"
        );
        let mut c = seen("c", "app:2", None);
        c.version = Some("2.0\n".into());
        assert_eq!(
            describe(&seen("a", "app:1", None), &c),
            "Image: app:1 → app:2\nVersion: 2.0"
        );
    }
}
