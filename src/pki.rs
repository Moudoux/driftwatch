//! The control server runs a private CA. It issues:
//! - one server certificate per agent (SAN `<id>.agent.driftwatch`, EKU serverAuth)
//! - a client certificate for itself (SAN `control.driftwatch`, EKU clientAuth)
//!
//! Agents accept only client certificates signed by that CA *and* carrying
//! the control SAN, so a stolen agent certificate cannot be used to talk to
//! other agents. The control server additionally pins each agent's
//! certificate fingerprint, so reissuing a certificate revokes the old one.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType, SerialNumber,
};
use rustls::RootCertStore;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

pub const CONTROL_SAN: &str = "control.driftwatch";

pub fn agent_san(id: &str) -> String {
    format!("{id}.agent.driftwatch")
}

pub struct Issued {
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

pub struct Ca {
    pub cert_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

fn serial() -> SerialNumber {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    b[0] &= 0x7f;
    SerialNumber::from_slice(&b)
}

impl Ca {
    /// Creates a new CA, returning `(cert_pem, key_pem)`.
    pub fn generate() -> Result<(String, String)> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::default();
        p.distinguished_name
            .push(DnType::CommonName, "Driftwatch CA");
        p.distinguished_name
            .push(DnType::OrganizationName, "Driftwatch");
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        p.not_before = OffsetDateTime::now_utc() - Duration::hours(1);
        p.not_after = OffsetDateTime::now_utc() + Duration::days(365 * 30);
        p.serial_number = Some(serial());
        let cert = p.self_signed(&key)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    pub fn load(cert_pem: &str, key_pem: &str) -> Result<Self> {
        let key = KeyPair::from_pem(key_pem).context("parse CA key")?;
        let issuer = Issuer::from_ca_cert_pem(cert_pem, key).context("parse CA certificate")?;
        Ok(Ca {
            cert_pem: cert_pem.to_string(),
            issuer,
        })
    }

    pub fn fingerprint(&self) -> Result<String> {
        Ok(fingerprint(first_cert(&self.cert_pem)?.as_ref()))
    }

    fn issue(
        &self,
        cn: &str,
        san: &str,
        eku: ExtendedKeyUsagePurpose,
        days: i64,
    ) -> Result<Issued> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::default();
        p.distinguished_name.push(DnType::CommonName, cn);
        p.subject_alt_names = vec![SanType::DnsName(san.try_into()?)];
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![eku];
        p.use_authority_key_identifier_extension = true;
        p.not_before = OffsetDateTime::now_utc() - Duration::hours(1);
        p.not_after = OffsetDateTime::now_utc() + Duration::days(days);
        p.serial_number = Some(serial());
        let cert = p.signed_by(&key, &self.issuer)?;
        Ok(Issued {
            fingerprint: fingerprint(cert.der()),
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        })
    }

    pub fn issue_agent(&self, id: &str) -> Result<Issued> {
        self.issue(
            &format!("driftwatch-agent-{id}"),
            &agent_san(id),
            ExtendedKeyUsagePurpose::ServerAuth,
            365 * 10,
        )
    }

    pub fn issue_control(&self) -> Result<Issued> {
        self.issue(
            "driftwatch-control",
            CONTROL_SAN,
            ExtendedKeyUsagePurpose::ClientAuth,
            365 * 5,
        )
    }
}

pub fn fingerprint(der: &[u8]) -> String {
    hex(&Sha256::digest(der))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn certs(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .context("parse certificate PEM")?;
    if certs.is_empty() {
        bail!("no certificate found in PEM");
    }
    Ok(certs)
}

fn first_cert(pem: &str) -> Result<CertificateDer<'static>> {
    Ok(certs(pem)?.remove(0))
}

fn key(pem: &str) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).context("parse private key PEM")
}

fn roots(ca_pem: &str) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for c in certs(ca_pem)? {
        roots.add(c).context("add CA certificate")?;
    }
    Ok(roots)
}

/// aws-lc-rs, whose default key exchange groups put the hybrid post-quantum
/// X25519MLKEM768 first. Both ends of an agent link use it, so they agree on
/// it without a HelloRetryRequest; a peer without it falls back to X25519.
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// TLS config for ordinary HTTPS (the OpenID Connect issuer): the built-in
/// public roots plus any certificates in `extra_ca_pem`.
pub fn web_client_config(extra_ca_pem: Option<&str>) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra_ca_pem {
        for c in certs(pem)? {
            roots.add(c).context("add extra CA certificate")?;
        }
    }
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// TLS config for HTTPS to a server whose certificate comes from one private CA. No other is trusted.
pub fn private_client_config(ca_pem: &str) -> Result<Arc<rustls::ClientConfig>> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots(ca_pem)?)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// TLS config the control server uses to connect to agents.
pub fn client_config(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<Arc<rustls::ClientConfig>> {
    let cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(ca_pem)?)
        .with_client_auth_cert(certs(cert_pem)?, key(key_pem)?)?;
    Ok(Arc::new(cfg))
}

/// TLS config of an agent: requires a client certificate signed by the CA.
pub fn server_config(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<Arc<rustls::ServerConfig>> {
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots(ca_pem)?), provider())
            .build()?;
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs(cert_pem)?, key(key_pem)?)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// DNS names in a certificate's subjectAltName extension.
pub fn dns_sans(der: &[u8]) -> Result<Vec<String>> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).context("parse certificate")?;
    let mut out = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let x509_parser::extensions::GeneralName::DNSName(d) = name {
                out.push(d.to_string());
            }
        }
    }
    Ok(out)
}

/// The agent id encoded in an agent certificate (from its SAN).
pub fn agent_id_from_cert(cert_pem: &str) -> Result<String> {
    let der = first_cert(cert_pem)?;
    dns_sans(der.as_ref())?
        .into_iter()
        .find_map(|s| s.strip_suffix(".agent.driftwatch").map(str::to_string))
        .context("certificate is not a Driftwatch agent certificate")
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::*;

    /// A CA, an agent and a control certificate issued by the previous
    /// release (rcgen and rustls on ring), as a deployed fleet has them. They
    /// are test-only keys made for this purpose, not used anywhere else.
    mod legacy {
        pub const CA_CERT: &str = include_str!("pki/testdata/ca.crt");
        pub const CA_KEY: &str = include_str!("pki/testdata/ca.key");
        pub const AGENT_CERT: &str = include_str!("pki/testdata/agent.crt");
        pub const AGENT_KEY: &str = include_str!("pki/testdata/agent.key");
        pub const AGENT_FINGERPRINT: &str = include_str!("pki/testdata/agent.fingerprint");
        pub const CONTROL_CERT: &str = include_str!("pki/testdata/control.crt");
        pub const CONTROL_KEY: &str = include_str!("pki/testdata/control.key");
    }

    /// What one handshake agreed on, as each side saw it.
    struct Handshake {
        client_group: NamedGroup,
        server_group: NamedGroup,
        version: rustls::ProtocolVersion,
        /// DNS names in the client certificate the agent received.
        client_sans: Vec<String>,
        /// Fingerprint of the certificate the control server received.
        server_fingerprint: String,
    }

    /// Runs a control -> agent handshake over an in-memory pipe, the way
    /// `machines.rs` connects and `agent.rs` accepts, and sends a byte each way.
    async fn handshake(
        client: Arc<rustls::ClientConfig>,
        server: Arc<rustls::ServerConfig>,
        agent_id: &str,
    ) -> Result<Handshake> {
        let (c, s) = tokio::io::duplex(1 << 16);
        let name = rustls_pki_types::ServerName::try_from(agent_san(agent_id))?;
        let server = tokio::spawn(async move {
            let mut tls = TlsAcceptor::from(server).accept(s).await?;
            let mut b = [0u8; 1];
            tls.read_exact(&mut b).await?;
            tls.write_all(&b).await?;
            tls.flush().await?;
            let (_, conn) = tls.get_ref();
            let der = conn.peer_certificates().context("no client certificate")?[0].clone();
            let group = conn.negotiated_key_exchange_group().context("no group")?;
            anyhow::Ok((group.name(), dns_sans(der.as_ref())?))
        });
        let mut tls = TlsConnector::from(client).connect(name, c).await?;
        tls.write_all(b"x").await?;
        tls.flush().await?;
        let mut b = [0u8; 1];
        tls.read_exact(&mut b).await?;
        let (_, conn) = tls.get_ref();
        let client_group = conn.negotiated_key_exchange_group().context("no group")?;
        let version = conn.protocol_version().context("no version")?;
        let server_fingerprint = fingerprint(conn.peer_certificates().unwrap()[0].as_ref());
        let client_group = client_group.name();
        let (server_group, client_sans) = server.await??;
        Ok(Handshake {
            client_group,
            server_group,
            version,
            client_sans,
            server_fingerprint,
        })
    }

    #[test]
    fn issue_and_handshake_configs() {
        let (ca_cert, ca_key) = Ca::generate().unwrap();
        let ca = Ca::load(&ca_cert, &ca_key).unwrap();
        let agent = ca.issue_agent("nas").unwrap();
        let control = ca.issue_control().unwrap();
        assert_eq!(agent_id_from_cert(&agent.cert_pem).unwrap(), "nas");
        server_config(&ca_cert, &agent.cert_pem, &agent.key_pem).unwrap();
        client_config(&ca_cert, &control.cert_pem, &control.key_pem).unwrap();
        let der = first_cert(&control.cert_pem).unwrap();
        assert_eq!(
            dns_sans(der.as_ref()).unwrap(),
            vec![CONTROL_SAN.to_string()]
        );
    }

    #[tokio::test]
    async fn agent_link_negotiates_post_quantum_key_exchange() {
        let (ca_cert, ca_key) = Ca::generate().unwrap();
        let ca = Ca::load(&ca_cert, &ca_key).unwrap();
        let agent = ca.issue_agent("nas").unwrap();
        let control = ca.issue_control().unwrap();
        let h = handshake(
            client_config(&ca_cert, &control.cert_pem, &control.key_pem).unwrap(),
            server_config(&ca_cert, &agent.cert_pem, &agent.key_pem).unwrap(),
            "nas",
        )
        .await
        .unwrap();
        assert_eq!(h.client_group, NamedGroup::X25519MLKEM768);
        assert_eq!(h.server_group, NamedGroup::X25519MLKEM768);
        assert_eq!(h.version, rustls::ProtocolVersion::TLSv1_3);
        assert_eq!(h.client_sans, [CONTROL_SAN]);
        assert_eq!(h.server_fingerprint, agent.fingerprint);
    }

    #[tokio::test]
    async fn web_client_offers_post_quantum_key_exchange_first() {
        let cfg = web_client_config(None).unwrap();
        let groups: Vec<_> = cfg
            .crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
    }

    #[tokio::test]
    async fn certificates_from_the_previous_release_still_work() {
        // The CA as stored in the database by the previous release.
        let ca = Ca::load(legacy::CA_CERT, legacy::CA_KEY).unwrap();
        assert_eq!(agent_id_from_cert(legacy::AGENT_CERT).unwrap(), "legacy");
        assert_eq!(
            fingerprint(first_cert(legacy::AGENT_CERT).unwrap().as_ref()),
            legacy::AGENT_FINGERPRINT.trim()
        );

        // An updated control server (new control certificate from the old CA)
        // talks to an agent still running with its old certificate and key.
        let control = ca.issue_control().unwrap();
        let h = handshake(
            client_config(legacy::CA_CERT, &control.cert_pem, &control.key_pem).unwrap(),
            server_config(legacy::CA_CERT, legacy::AGENT_CERT, legacy::AGENT_KEY).unwrap(),
            "legacy",
        )
        .await
        .unwrap();
        assert_eq!(h.client_group, NamedGroup::X25519MLKEM768);
        assert_eq!(h.server_fingerprint, legacy::AGENT_FINGERPRINT.trim());
        assert_eq!(h.client_sans, [CONTROL_SAN]);

        // The old control certificate against a newly issued agent certificate.
        let agent = ca.issue_agent("fresh").unwrap();
        let h = handshake(
            client_config(legacy::CA_CERT, legacy::CONTROL_CERT, legacy::CONTROL_KEY).unwrap(),
            server_config(legacy::CA_CERT, &agent.cert_pem, &agent.key_pem).unwrap(),
            "fresh",
        )
        .await
        .unwrap();
        assert_eq!(h.server_group, NamedGroup::X25519MLKEM768);
        assert_eq!(h.server_fingerprint, agent.fingerprint);
    }

    #[tokio::test]
    async fn peer_without_post_quantum_groups_falls_back_to_a_classical_group() {
        // The previous release used ring, which offers X25519, P-256 and
        // P-384 only. During a rolling upgrade either end may still be that.
        let ring_like = || {
            let mut p = rustls::crypto::aws_lc_rs::default_provider();
            p.kx_groups = vec![
                rustls::crypto::aws_lc_rs::kx_group::X25519,
                rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
                rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
            ];
            Arc::new(p)
        };
        let ca = Ca::load(legacy::CA_CERT, legacy::CA_KEY).unwrap();
        let control = ca.issue_control().unwrap();
        let new_client =
            client_config(legacy::CA_CERT, &control.cert_pem, &control.key_pem).unwrap();
        let new_server =
            server_config(legacy::CA_CERT, legacy::AGENT_CERT, legacy::AGENT_KEY).unwrap();

        // Old control server, updated agent.
        let old_client = rustls::ClientConfig::builder_with_provider(ring_like())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots(legacy::CA_CERT).unwrap())
            .with_client_auth_cert(
                certs(legacy::CONTROL_CERT).unwrap(),
                key(legacy::CONTROL_KEY).unwrap(),
            )
            .unwrap();
        let h = handshake(Arc::new(old_client), new_server, "legacy")
            .await
            .unwrap();
        // Since rustls 0.23.49 the server goes by its own ranking, which puts
        // P-384 before X25519, not by the client's order.
        assert_eq!(h.server_group, NamedGroup::secp384r1);

        // Updated control server, old agent.
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(legacy::CA_CERT).unwrap()),
            ring_like(),
        )
        .build()
        .unwrap();
        let mut old_server = rustls::ServerConfig::builder_with_provider(ring_like())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                certs(legacy::AGENT_CERT).unwrap(),
                key(legacy::AGENT_KEY).unwrap(),
            )
            .unwrap();
        old_server.alpn_protocols = vec![b"http/1.1".to_vec()];
        let h = handshake(new_client, Arc::new(old_server), "legacy")
            .await
            .unwrap();
        // An old agent follows the client's order: after X25519MLKEM768 the
        // aws-lc-rs defaults list P-384.
        assert_eq!(h.client_group, NamedGroup::secp384r1);
    }
}
