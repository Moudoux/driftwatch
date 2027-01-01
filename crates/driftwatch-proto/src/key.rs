//! A job key: all that a submitter needs to reach Driftwatch. `dwjob_` and then base64url of
//!
//! | Bytes | |
//! |---|---|
//! | 1 | The version, 1 |
//! | 32 | Random |
//! | 1, and 32 if it is 1 | The SHA-256 of the CA certificate (DER), if it isn't a public one |
//! | 1, and as many as it says, and 2 | 0, 4 or 16: the LAN address, and its port |
//! | The rest | The public URL: scheme, host and port |

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

/// Every key starts with this, so it is easy to spot (and to scan for).
pub const PREFIX: &str = "dwjob_";

/// No key is longer: a host name has at most 253 characters.
pub const MAX_LEN: usize = 512;

const VERSION: u8 = 1;

/// What a key is good for: the answer to `GET /api/v1/jobs/key`, for whoever has the key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInfo {
    /// The name it got in the web UI.
    pub name: String,
    /// The ids of the machines it is for; `None` for all.
    pub machines: Option<Vec<String>>,
    /// Unix seconds.
    pub expires_at: i64,
    /// It can't submit anything new.
    pub expired: bool,
}

impl KeyInfo {
    /// `None` if it isn't one.
    pub fn parse(json: &[u8]) -> Option<Self> {
        serde_json::from_slice(json).ok()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct JobKey {
    pub secret: [u8; 32],
    /// The SHA-256 of the only CA to trust. Without it, the public ones.
    pub ca: Option<[u8; 32]>,
    /// Tried first: containers often can't look up a LAN name.
    pub lan: Option<SocketAddr>,
    /// Such as `https://logs.example.lan`, without a path.
    pub url: String,
}

/// Without the secret, and without where it leads.
impl fmt::Debug for JobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JobKey")
    }
}

/// It doesn't say what is wrong: that could quote the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadKey;

impl fmt::Display for BadKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a job key of this version: it has to start with dwjob_ and be complete")
    }
}

impl std::error::Error for BadKey {}

impl JobKey {
    pub fn encode(&self) -> String {
        let mut b = vec![VERSION];
        b.extend(self.secret);
        match self.ca {
            None => b.push(0),
            Some(hash) => {
                b.push(1);
                b.extend(hash);
            }
        }
        match self.lan {
            None => b.push(0),
            Some(at) => {
                match at.ip() {
                    IpAddr::V4(ip) => {
                        b.push(4);
                        b.extend(ip.octets());
                    }
                    IpAddr::V6(ip) => {
                        b.push(16);
                        b.extend(ip.octets());
                    }
                }
                b.extend(at.port().to_be_bytes());
            }
        }
        b.extend(self.url.as_bytes());
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(b))
    }

    pub fn parse(key: &str) -> Result<Self, BadKey> {
        if key.len() > MAX_LEN {
            return Err(BadKey);
        }
        let text = key.trim().strip_prefix(PREFIX).ok_or(BadKey)?;
        let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| BadKey)?;
        Self::read(&bytes).ok_or(BadKey)
    }

    fn read(bytes: &[u8]) -> Option<Self> {
        let (&version, rest) = bytes.split_first()?;
        if version != VERSION {
            return None;
        }
        let (&secret, rest) = rest.split_first_chunk::<32>()?;
        let (&has_ca, mut rest) = rest.split_first()?;
        let ca = match has_ca {
            0 => None,
            1 => {
                let (&hash, more) = rest.split_first_chunk::<32>()?;
                rest = more;
                Some(hash)
            }
            _ => return None,
        };
        let (&kind, mut rest) = rest.split_first()?;
        let ip: Option<IpAddr> = match kind {
            0 => None,
            4 => {
                let (&ip, more) = rest.split_first_chunk::<4>()?;
                rest = more;
                Some(ip.into())
            }
            16 => {
                let (&ip, more) = rest.split_first_chunk::<16>()?;
                rest = more;
                Some(ip.into())
            }
            _ => return None,
        };
        let lan = match ip {
            None => None,
            Some(ip) => {
                let (&port, more) = rest.split_first_chunk::<2>()?;
                rest = more;
                Some(SocketAddr::new(ip, u16::from_be_bytes(port)))
            }
        };
        let url = std::str::from_utf8(rest).ok()?;
        let host = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._:[]".contains(&b);
        (!host.is_empty() && host.bytes().all(plain)).then(|| Self {
            secret,
            ca,
            lan,
            url: url.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> JobKey {
        JobKey {
            secret: [7; 32],
            ca: Some([9; 32]),
            lan: Some("192.0.2.1:443".parse().unwrap()),
            url: "https://logs.example.lan".into(),
        }
    }

    #[test]
    fn keys_come_back_as_they_were() {
        let small = JobKey {
            ca: None,
            lan: None,
            ..key()
        };
        let v6 = JobKey {
            lan: Some("[2001:db8::1]:8443".parse().unwrap()),
            url: "https://logs.example.lan:8443".into(),
            ..key()
        };
        for key in [key(), small, v6] {
            let text = key.encode();
            assert!(text.starts_with(PREFIX) && text.len() <= MAX_LEN);
            assert_eq!(JobKey::parse(&text), Ok(key.clone()));
            assert_eq!(JobKey::parse(&format!(" {text}\n")), Ok(key));
        }
    }

    #[test]
    fn anything_else_is_refused_without_quoting_it() {
        let good = key().encode();
        let encoded = |b: &[u8]| format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(b));
        let mut bytes = URL_SAFE_NO_PAD.decode(&good[PREFIX.len()..]).unwrap();
        let whole = bytes.clone();
        bytes[0] = 2;
        for bad in [
            String::new(),
            PREFIX.into(),
            "dwmcp_abc".into(),
            good.replace("dwjob_", ""),
            format!("{good}!"),
            "x".repeat(MAX_LEN + 1),
            encoded(&bytes),
            // Every length up to the start of the URL.
            encoded(&whole[..40]),
            encoded(&whole[..70]),
        ] {
            assert_eq!(JobKey::parse(&bad), Err(BadKey), "{bad}");
        }
        for url in ["ftp://a", "https://", "https://a/b", "https://a b"] {
            let bad = JobKey {
                url: url.into(),
                ..key()
            };
            assert_eq!(JobKey::parse(&bad.encode()), Err(BadKey), "{url}");
        }
        assert_eq!(format!("{:?}", key()), "JobKey");
    }
}
