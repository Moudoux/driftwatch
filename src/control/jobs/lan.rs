//! Where Driftwatch is on the LAN. Agents connect there for a job's files, and it is part of each key.
//!
//! It is the published port of the container that serves the public URL, from the local Docker's list, or set by hand.
//! Before it is used, Driftwatch connects there, checks the certificate, and asks for a path that only this process knows.
//! So another server with the same certificate isn't taken for this one.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::control::App;
use crate::control::auth::random_token;
use crate::{http, pki};

const LIMIT: Duration = Duration::from_secs(5);

/// The address that was set by hand.
const SET: &str = "jobs_lan_address";

/// An address that was just checked.
#[derive(Clone, Debug)]
pub struct Way {
    pub address: SocketAddr,
    /// The name in the certificate.
    pub server_name: String,
    /// The CA that signed it, as PEM, if it isn't a public one.
    pub ca: Option<String>,
}

/// What goes into a key.
pub struct ForKey {
    pub lan: Option<SocketAddr>,
    /// Why there is no LAN address.
    pub problem: Option<String>,
    pub ca: Option<String>,
}

pub fn ca_hash(pem: &str) -> Result<[u8; 32]> {
    let der = CertificateDer::from_pem_slice(pem.as_bytes()).context("read the CA certificate")?;
    Ok(Sha256::digest(&der).into())
}

/// Every certificate in a file, as PEM of its own.
fn each_ca(file: &str) -> Vec<String> {
    const END: &str = "-----END CERTIFICATE-----";
    file.split_inclusive(END)
        .filter_map(|part| {
            part.find("-----BEGIN CERTIFICATE-----")
                .map(|at| &part[at..])
        })
        .map(|pem| format!("{pem}\n"))
        .collect()
}

pub fn set_by_hand(app: &App) -> Result<Option<SocketAddr>> {
    Ok(app.db.meta_get(SET)?.and_then(|a| a.parse().ok()))
}

pub fn set(app: &App, address: Option<SocketAddr>) -> Result<()> {
    let address = address.map(|a| a.to_string()).unwrap_or_default();
    app.db.meta_set(SET, &address)
}

/// Looks again each time: the address may change, and a wrong one would leave a job hanging.
pub async fn find(app: &App) -> Result<Way, String> {
    if let Some(address) = set_by_hand(app).map_err(|e| format!("{e:#}"))? {
        return check(app, address).await;
    }
    let (_, port) = public(app).map_err(|e| format!("{e:#}"))?;
    let none = |why: &str| {
        format!("Driftwatch's address on the LAN couldn't be found ({why}); set it in the settings")
    };
    let Some(docker) = &app.local else {
        return Err(none("there is no local Docker to ask"));
    };
    let published = docker
        .published(port)
        .await
        .map_err(|e| none(&format!("{e:#}")))?;
    let mut why = format!("no container publishes port {port} on one address");
    for address in published {
        match check(app, address).await {
            Ok(way) => return Ok(way),
            Err(e) => why = e,
        }
    }
    Err(none(&why))
}

/// For a key: also without a LAN address, if the public URL works.
pub async fn for_key(app: &App) -> Result<ForKey, String> {
    let problem = match find(app).await {
        Ok(way) => {
            return Ok(ForKey {
                lan: Some(way.address),
                problem: None,
                ca: way.ca,
            });
        }
        Err(e) => e,
    };
    let by_name = async {
        let (host, port) = public(app)?;
        let address = crate::dns::resolve(&host, port, None).await?;
        reach(app, address).await
    };
    match by_name.await {
        Ok(way) => Ok(ForKey {
            lan: None,
            problem: Some(problem),
            ca: way.ca,
        }),
        Err(e) => Err(format!(
            "{problem}. It can't reach itself at its public URL either, so the key couldn't work: {e:#}"
        )),
    }
}

fn public(app: &App) -> Result<(String, u16)> {
    let url = Url::parse(&app.rp.origin)?;
    ensure!(
        url.scheme() == "https",
        "jobs need an https address in DRIFTWATCH_PUBLIC_URL"
    );
    let host = url.host_str().context("the public URL has no host")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Ok((host.into(), url.port_or_known_default().unwrap_or(443)))
}

pub async fn check(app: &App, address: SocketAddr) -> Result<Way, String> {
    reach(app, address)
        .await
        .map_err(|e| format!("{address} isn't this Driftwatch: {e:#}"))
}

async fn reach(app: &App, address: SocketAddr) -> Result<Way> {
    let (host, _) = public(app)?;
    let mut cas = vec![None];
    cas.extend(app.jobs.web_ca.iter().flat_map(|f| each_ca(f)).map(Some));
    let mut last = anyhow!("no CA to try");
    for ca in cas {
        let tls = match &ca {
            None => pki::web_client_config(None),
            Some(ca) => pki::private_client_config(ca),
        };
        let tls = match tls {
            Ok(tls) => tls,
            // One that can't be used doesn't spoil the others.
            Err(e) => {
                last = e;
                continue;
            }
        };
        let tried = tokio::time::timeout(LIMIT, ask_self(app, address, &host, tls)).await;
        match tried.unwrap_or_else(|_| Err(anyhow!("it doesn't answer"))) {
            Ok(()) => {
                return Ok(Way {
                    address,
                    server_name: host,
                    ca,
                });
            }
            Err(e) => {
                // Only for another CA is it worth another try.
                let unknown = e.chain().any(|c| {
                    let io = c.downcast_ref::<std::io::Error>().and_then(|e| e.get_ref());
                    let tls = io.and_then(|e| e.downcast_ref::<rustls::Error>());
                    matches!(tls, Some(rustls::Error::InvalidCertificate(_)))
                });
                last = e;
                if !unknown {
                    break;
                }
            }
        }
    }
    Err(last)
}

async fn ask_self(
    app: &App,
    address: SocketAddr,
    host: &str,
    tls: Arc<rustls::ClientConfig>,
) -> Result<()> {
    let tcp = TcpStream::connect(address).await.context("connect")?;
    let name = ServerName::try_from(host.to_string())?;
    let tls = TlsConnector::from(tls)
        .connect(name, tcp)
        .await
        .context("TLS")?;
    let nonce = random_token();
    app.jobs.expected.lock().unwrap().insert(nonce.clone());
    let answer = async {
        let request = http::get(&format!("/api/v1/self/{nonce}"), host)?;
        http::send(tls, request).await
    }
    .await;
    // Whatever was answered: did the request arrive here?
    let arrived = !app.jobs.expected.lock().unwrap().remove(&nonce);
    answer?;
    if !arrived {
        bail!("another server answered");
    }
    Ok(())
}

/// `GET /api/v1/self/{nonce}`: says nothing to anybody, but this process notices its own request.
pub async fn arrived(State(app): State<App>, Path(nonce): Path<String>) -> StatusCode {
    app.jobs.expected.lock().unwrap().remove(&nonce);
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_with_several_cas() {
        let (a, _) = pki::Ca::generate().unwrap();
        let (b, _) = pki::Ca::generate().unwrap();
        let all = each_ca(&format!("# ours\n{a}\n# theirs\n{b}\n# end\n"));
        assert_eq!(all.len(), 2);
        assert_eq!(ca_hash(&all[0]).unwrap(), ca_hash(&a).unwrap());
        assert_eq!(ca_hash(&all[1]).unwrap(), ca_hash(&b).unwrap());
        assert!(each_ca("nothing").is_empty());
    }
}
