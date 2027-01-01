//! Logins for private registries: which images one is for, and how Docker gets it. Driftwatch, the agent and `docker-jobs` all
//! ask the same `covers`.
//!
//! What Docker does is from the source of 29.10.2. It only compares the login's host with the image's in one of its two image
//! stores (`daemon/containerd/resolver.go`), and never the path.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use driftwatch_proto::{Reason, Secret};
use hyper::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Failure;

/// Docker ignores one that it can't read, and pulls without a login.
pub const HEADER: HeaderName = HeaderName::from_static("x-registry-auth");

const DOCKER_HUB: &str = "docker.io";

/// On its way to the worker, for one pull. Unknown fields are refused, as in `Job`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    /// A registry and a path, such as `ghcr.io/example`.
    pub scope: String,
    pub username: Secret,
    pub password: Secret,
}

impl Login {
    /// It never goes to another registry, whoever asks for that.
    pub fn check(&self, image: &str) -> Result<(), Failure> {
        if covers(&self.scope, image) {
            return Ok(());
        }
        Err(Failure::new(
            Reason::BadRequest,
            "the login isn't for this image",
        ))
    }

    pub fn header(&self, image: &str) -> Result<HeaderValue, Failure> {
        self.check(image)?;
        let (registry, _) = split(image);
        let server = match registry {
            // As `docker login` stores it. Every version of Docker knows this one.
            DOCKER_HUB => "https://index.docker.io/v1/",
            other => other,
        };
        let login =
            json!({"username": self.username, "password": self.password, "serveraddress": server});
        let mut header = HeaderValue::try_from(URL_SAFE.encode(login.to_string()))
            .expect("base64 is a valid header");
        header.set_sensitive(true);
        Ok(header)
    }
}

/// The registry and the path of an image, with its tag or digest still there. As `splitDockerDomain` in
/// `distribution/reference`: what looks like no host is a path on Docker Hub.
fn split(image: &str) -> (&str, &str) {
    match image.split_once('/') {
        Some(("index.docker.io", path)) => (DOCKER_HUB, path),
        Some((host, path)) if is_host(host) || host.bytes().any(|b| b.is_ascii_uppercase()) => {
            (host, path)
        }
        _ => (DOCKER_HUB, image),
    }
}

fn is_host(part: &str) -> bool {
    part == "localhost" || part.contains(['.', ':'])
}

/// Whether an image is at or below a scope. Whole parts of the path count: `ghcr.io/a` isn't for `ghcr.io/ab`.
pub fn covers(scope: &str, image: &str) -> bool {
    let (registry, path) = split(image);
    let path = path.split('@').next().unwrap_or_default();
    // The registry's port is gone already.
    let path = path.split(':').next().unwrap_or_default();
    let path = match path.contains('/') {
        false if registry == DOCKER_HUB => format!("library/{path}"),
        _ => path.to_string(),
    };
    let Some((host, above)) = scope.split_once('/') else {
        return false;
    };
    registry.eq_ignore_ascii_case(host)
        && path
            .strip_prefix(above)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What somebody typed, as it is stored. It needs a path: one for all of Docker Hub would keep every other key from `debian`.
pub fn scope(typed: &str) -> Result<String, String> {
    // No path has capital letters, but names on GitHub do.
    let typed = typed.trim().trim_end_matches('/').to_ascii_lowercase();
    let wrong = || {
        Err(
            "give the registry and a path, such as ghcr.io/example or docker.io/example"
                .to_string(),
        )
    };
    let Some((host, path)) = typed.split_once('/') else {
        return wrong();
    };
    let ends = |p: &str| {
        let ends = [p.bytes().next(), p.bytes().last()];
        ends.iter().flatten().count() == 2 && ends.iter().flatten().all(u8::is_ascii_alphanumeric)
    };
    let word = |p: &str, more: &[u8]| {
        ends(p)
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
    };
    let port = |p: &str| p.parse::<u16>().is_ok_and(|p| p > 0);
    let host_is_good = match host.split_once(':') {
        Some((name, p)) => word(name, b".-") && port(p),
        None => word(host, b".-"),
    };
    if !is_host(host)
        || !host_is_good
        || typed.len() > 255
        || !path.split('/').all(|p| word(p, b"._-"))
    {
        return wrong();
    }
    let host = if host == "index.docker.io" {
        DOCKER_HUB
    } else {
        host
    };
    Ok(format!("{host}/{path}"))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn login(scope: &str) -> Login {
        Login {
            scope: scope.into(),
            username: Secret("made-up-user".into()),
            password: Secret("made-up-password".into()),
        }
    }

    /// What Docker reads from the header.
    pub fn read(header: &str) -> serde_json::Value {
        serde_json::from_slice(&URL_SAFE.decode(header).expect("not base64url")).expect("not JSON")
    }

    #[test]
    fn which_images_a_login_is_for() {
        let digest = format!("sha256:{}", "a".repeat(64));
        for (scope, image, is) in [
            ("ghcr.io/a", "ghcr.io/a/b", true),
            ("ghcr.io/a", "ghcr.io/a/b/c:1", true),
            ("ghcr.io/a", "ghcr.io/a:1", true),
            ("ghcr.io/a", &format!("ghcr.io/a/b@{digest}"), true),
            ("ghcr.io/a", &format!("ghcr.io/a/b:1@{digest}"), true),
            ("ghcr.io/a", "GHCR.io/a/b", true),
            ("ghcr.io/a", "ghcr.io/a2/b", false),
            ("ghcr.io/a", "ghcr.io/a-b/c", false),
            ("ghcr.io/a", "ghcr.io/b/a", false),
            ("ghcr.io/a", "a/b", false),
            ("ghcr.io/a", "ghcr.io.example.com/a/b", false),
            ("ghcr.io/a", "ghcr.io:5000/a/b", false),
            ("ghcr.io/a/b", "ghcr.io/a/b:1", true),
            ("ghcr.io/a/b", "ghcr.io/a/bc:1", false),
            ("ghcr.io/a/b", "ghcr.io/a", false),
            ("localhost:5000/a", "localhost:5000/a/b", true),
            ("localhost:5000/a", "localhost:5001/a/b", false),
            ("localhost:5000/a", "localhost/a/b", false),
            ("localhost/a", "localhost/a/b", true),
            // Docker Hub has short names.
            ("docker.io/a", "a/b", true),
            ("docker.io/a", "a/b:1", true),
            ("docker.io/a", "docker.io/a/b", true),
            ("docker.io/a", "index.docker.io/a/b", true),
            ("docker.io/a", "a2/b", false),
            ("docker.io/a", "a", false),
            ("docker.io/a", "a:1", false),
            ("docker.io/library", "debian", true),
            ("docker.io/library", "debian:13", true),
            ("docker.io/library", "docker.io/debian:13", true),
            ("docker.io/library/debian", "debian:13", true),
            ("docker.io/library", "a/debian", false),
        ] {
            assert_eq!(covers(scope, image), is, "{scope} and {image}");
        }
    }

    #[test]
    fn what_can_be_typed() {
        for (typed, stored) in [
            ("ghcr.io/a", "ghcr.io/a"),
            (" ghcr.io/Some-One/ ", "ghcr.io/some-one"),
            ("index.docker.io/a", "docker.io/a"),
            ("localhost:5000/a/b_c", "localhost:5000/a/b_c"),
            ("localhost/a", "localhost/a"),
        ] {
            assert_eq!(scope(typed).as_deref(), Ok(stored), "{typed}");
        }
        for bad in [
            "",
            "/",
            "a",
            "a/b",
            "ghcr.io",
            "ghcr.io/",
            "https://ghcr.io/a",
            "ghcr.io//a",
            "ghcr.io/a:1",
            "ghcr.io/a@sha256:1",
            "ghcr.io/../a",
            "ghcr.io/a b",
            "ghcr.io/a*",
            "ghcr.io:x/a",
            "ghcr.io:1:2/a",
            ":5000/a",
            "user@ghcr.io/a",
        ] {
            assert!(scope(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_docker_gets() {
        for (scope, image, server) in [
            ("ghcr.io/a", "ghcr.io/a/b:1", "ghcr.io"),
            ("localhost:5000/a", "localhost:5000/a/b", "localhost:5000"),
            ("docker.io/a", "a/b", "https://index.docker.io/v1/"),
        ] {
            let mut login = login(scope);
            // Its base64 has the characters in which the two alphabets differ.
            login.password = Secret("~~~???ÿ>\"\\".into());
            let header = login.header(image).unwrap();
            assert!(header.is_sensitive());
            assert_eq!(
                read(header.to_str().unwrap()),
                json!({"username": "made-up-user", "password": "~~~???ÿ>\"\\", "serveraddress": server})
            );
        }
        assert!(login("ghcr.io/a").header("ghcr.io/ab/c").is_err());
        assert!(login("ghcr.io/a").header("a/b").is_err());
        let shown = format!("{:?}", login("ghcr.io/a"));
        assert!(!shown.contains("made-up"), "{shown}");
    }
}
