//! Passkey (WebAuthn) ceremonies on top of webauthn-rs.
//!
//! Sign-in uses discoverable credentials: the browser is sent an empty
//! `allowCredentials` and the passkey is looked up by the id it returns, so
//! registration asks for a resident key. Registration requests
//! `attestation: "none"` and user verification; webauthn-rs checks the
//! challenge, origin, RP id hash, flags, signature and counter.
//!
//! Releases before webauthn-rs stored only a passkey's COSE public key and
//! counter (`passkeys.public_key`, `passkeys.sign_count`). webauthn-rs also
//! keeps the credential's backup eligibility and refuses sign-ins where it
//! changes, and that flag was never stored. So such a passkey is converted on
//! its first sign-in: its key goes through webauthn-rs's own COSE parser, the
//! flags come from that assertion's authenticator data (which the signature
//! covers), and the converted passkey is saved for later sign-ins.

use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value as Json, json};
use webauthn_rs::prelude::*;

pub use webauthn_rs::prelude::{
    DiscoverableAuthentication, Passkey, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential,
};

/// Authenticator data flags (WebAuthn §6.1).
const FLAG_BE: u8 = 0x08;
const FLAG_BS: u8 = 0x10;

pub struct RelyingParty {
    pub id: String,
    pub origin: String,
    webauthn: Webauthn,
}

pub fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

pub fn unb64(s: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('=').as_bytes())
        .context("invalid base64url")
}

impl RelyingParty {
    /// `id` is the RP id (the public URL's host), `origin` the exact origin
    /// browsers must report.
    pub fn new(id: &str, origin: &str) -> Result<Self> {
        let url = Url::parse(origin).with_context(|| format!("bad origin {origin}"))?;
        let webauthn = WebauthnBuilder::new(id, &url)
            .and_then(|b| b.rp_name("Driftwatch").build())
            .map_err(|e| anyhow!("WebAuthn relying party for {origin}: {e}"))?;
        Ok(RelyingParty {
            id: id.to_string(),
            origin: origin.to_string(),
            webauthn,
        })
    }

    /// Options for `navigator.credentials.create`. All passkeys belong to one
    /// user, `user_handle` (16 bytes, the `user_handle` meta value).
    pub fn start_registration(
        &self,
        user_handle: &[u8],
        exclude: Vec<Vec<u8>>,
    ) -> Result<(Json, PasskeyRegistration)> {
        let user = Uuid::from_slice(user_handle).context("stored user handle is not 16 bytes")?;
        let (ccr, state) = self
            .webauthn
            .start_passkey_registration(user, "driftwatch", "Driftwatch admin", Some(exclude))
            .map_err(|e| anyhow!("{e}"))?;
        let mut options = serde_json::to_value(&ccr.public_key)?;
        // Sign-in sends an empty allowCredentials, so the passkey must be
        // discoverable. webauthn-rs only sends this as a hint either way.
        let sel = options
            .get_mut("authenticatorSelection")
            .and_then(Json::as_object_mut)
            .context("no authenticatorSelection in creation options")?;
        sel.insert("residentKey".into(), json!("required"));
        sel.insert("requireResidentKey".into(), json!(true));
        Ok((options, state))
    }

    pub fn finish_registration(
        &self,
        cred: &RegisterPublicKeyCredential,
        state: &PasskeyRegistration,
    ) -> Result<Passkey> {
        self.webauthn
            .finish_passkey_registration(cred, state)
            .map_err(|e| anyhow!("{e}"))
    }

    /// Options for `navigator.credentials.get`, with an empty
    /// `allowCredentials`.
    pub fn start_login(&self) -> Result<(Json, DiscoverableAuthentication)> {
        let (rcr, state) = self
            .webauthn
            .start_discoverable_authentication()
            .map_err(|e| anyhow!("{e}"))?;
        // Only the publicKey options: the UI makes a modal request, so
        // webauthn-rs's `mediation: conditional` is left out.
        Ok((serde_json::to_value(&rcr.public_key)?, state))
    }

    /// Checks an assertion against the stored passkey and returns it with its
    /// counter and backup flags updated, to be saved, and the new counter.
    pub fn finish_login(
        &self,
        cred: &PublicKeyCredential,
        state: DiscoverableAuthentication,
        stored: Stored<'_>,
    ) -> Result<(Passkey, u32)> {
        let mut passkey = match stored {
            Stored::Passkey(json) => serde_json::from_str(json).context("stored passkey")?,
            Stored::Legacy { cose, sign_count } => {
                let flags = *cred
                    .response
                    .authenticator_data
                    .get(32)
                    .context("authenticator data too short")?;
                legacy_passkey(
                    cred.get_credential_id(),
                    cose,
                    sign_count,
                    flags & FLAG_BE != 0,
                    flags & FLAG_BS != 0,
                )?
            }
        };
        ensure!(
            passkey.cred_id().as_slice() == cred.get_credential_id(),
            "credential id mismatch"
        );
        let result = self
            .webauthn
            .finish_discoverable_authentication_v2(cred, state, &passkey)
            .map_err(|e| anyhow!("{e}"))?;
        passkey.update_credential(&result);
        Ok((passkey, result.counter()))
    }
}

/// A passkey as the database holds it.
pub enum Stored<'a> {
    /// webauthn-rs's `Passkey` as JSON.
    Passkey(&'a str),
    /// A passkey registered before webauthn-rs: COSE public key and counter.
    Legacy { cose: &'a [u8], sign_count: u32 },
}

/// Parses a COSE public key stored by an earlier release with webauthn-rs's
/// own parser, which also rejects keys it cannot verify (Ed25519, RSA other
/// than 2048-bit).
pub fn legacy_key(cose: &[u8]) -> Result<COSEKey> {
    let value: serde_cbor_2::Value =
        serde_cbor_2::from_slice(cose).context("stored key is not CBOR")?;
    COSEKey::try_from(&value).map_err(|e| {
        anyhow!(
            "this passkey's key type is not supported any more ({e}); sign in another way, add a new passkey and delete this one"
        )
    })
}

/// Builds webauthn-rs's `Passkey` for a passkey registered before
/// webauthn-rs, through its stored (serde) form. Earlier releases required
/// user verification at registration, like webauthn-rs's passkeys.
pub fn legacy_passkey(
    id: &[u8],
    cose: &[u8],
    sign_count: u32,
    backup_eligible: bool,
    backup_state: bool,
) -> Result<Passkey> {
    let key = legacy_key(cose)?;
    let none = ParsedAttestation {
        data: ParsedAttestationData::None,
        metadata: AttestationMetadata::None,
    };
    let stored = json!({
        "cred": {
            "cred_id": b64(id),
            "cred": key,
            "counter": sign_count,
            "transports": null,
            "user_verified": true,
            "backup_eligible": backup_eligible,
            "backup_state": backup_state,
            "registration_policy": "required",
            "extensions": {},
            "attestation": none,
            "attestation_format": AttestationFormat::None,
        }
    });
    serde_json::from_value(stored).context("convert stored passkey")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair, RSA_PKCS1_SHA256,
        RsaKeyPair,
    };
    use serde_cbor_2::Value as Cbor;
    use sha2::{Digest, Sha256};

    use super::super::db::Db;

    const FLAG_UP: u8 = 0x01;
    const FLAG_UV: u8 = 0x04;
    const FLAG_AT: u8 = 0x40;
    const ORIGIN: &str = "http://localhost:8080";

    fn rp() -> RelyingParty {
        RelyingParty::new("localhost", ORIGIN).unwrap()
    }

    /// A software authenticator key.
    pub enum TestKey {
        Ec(EcdsaKeyPair),
        Rsa(RsaKeyPair),
        Ed(Ed25519KeyPair),
    }

    impl TestKey {
        pub fn es256() -> Self {
            TestKey::Ec(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap())
        }

        fn from_pkcs8(kind: &str, der: &[u8]) -> Self {
            match kind {
                "es256" => TestKey::Ec(
                    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, der).unwrap(),
                ),
                "ed25519" => TestKey::Ed(Ed25519KeyPair::from_pkcs8(der).unwrap()),
                _ => TestKey::Rsa(RsaKeyPair::from_pkcs8(der).unwrap()),
            }
        }

        /// COSE public key (ES256 only; enough for new registrations).
        pub fn cose(&self) -> Vec<u8> {
            let TestKey::Ec(k) = self else {
                unimplemented!()
            };
            let p = k.public_key().as_ref();
            let map = [
                (1, Cbor::Integer(2)),
                (3, Cbor::Integer(-7)),
                (-1, Cbor::Integer(1)),
                (-2, Cbor::Bytes(p[1..33].to_vec())),
                (-3, Cbor::Bytes(p[33..65].to_vec())),
            ]
            .into_iter()
            .map(|(k, v)| (Cbor::Integer(k), v))
            .collect();
            serde_cbor_2::to_vec(&Cbor::Map(map)).unwrap()
        }

        pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
            let rng = SystemRandom::new();
            match self {
                TestKey::Ec(k) => k.sign(&rng, msg).unwrap().as_ref().to_vec(),
                TestKey::Ed(k) => k.sign(msg).as_ref().to_vec(),
                TestKey::Rsa(k) => {
                    let mut s = vec![0; k.public_modulus_len()];
                    k.sign(&RSA_PKCS1_SHA256, &rng, msg, &mut s).unwrap();
                    s
                }
            }
        }
    }

    fn auth_data(flags: u8, count: u32, attested: Option<(&[u8], &[u8])>) -> Vec<u8> {
        let mut a = Sha256::digest(b"localhost").to_vec();
        a.push(flags);
        a.extend_from_slice(&count.to_be_bytes());
        if let Some((id, key)) = attested {
            a.extend_from_slice(&[0u8; 16]);
            a.extend_from_slice(&(id.len() as u16).to_be_bytes());
            a.extend_from_slice(id);
            a.extend_from_slice(key);
        }
        a
    }

    fn client_data(kind: &str, options: &Json) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "type": kind,
            "challenge": options["challenge"],
            "origin": ORIGIN,
        }))
        .unwrap()
    }

    /// What the UI posts to /api/auth/register/finish.
    pub fn registration(options: &Json, key: &TestKey, id: &[u8], extra_flags: u8) -> Json {
        let ad = auth_data(
            FLAG_UP | FLAG_UV | FLAG_AT | extra_flags,
            0,
            Some((id, &key.cose())),
        );
        let att = Cbor::Map(
            [
                ("fmt", Cbor::Text("none".into())),
                ("attStmt", Cbor::Map(Default::default())),
                ("authData", Cbor::Bytes(ad)),
            ]
            .into_iter()
            .map(|(k, v)| (Cbor::Text(k.into()), v))
            .collect(),
        );
        json!({
            "id": b64(id),
            "rawId": b64(id),
            "type": "public-key",
            "response": {
                "clientDataJSON": b64(&client_data("webauthn.create", options)),
                "attestationObject": b64(&serde_cbor_2::to_vec(&att).unwrap()),
            },
        })
    }

    /// What the UI posts to /api/auth/login/finish.
    pub fn assertion(options: &Json, key: &TestKey, id: &[u8], flags: u8, count: u32) -> Json {
        let ad = auth_data(FLAG_UP | FLAG_UV | flags, count, None);
        let cd = client_data("webauthn.get", options);
        let mut msg = ad.clone();
        msg.extend_from_slice(&Sha256::digest(&cd));
        json!({
            "id": b64(id),
            "rawId": b64(id),
            "type": "public-key",
            "response": {
                "clientDataJSON": b64(&cd),
                "authenticatorData": b64(&ad),
                "signature": b64(&key.sign(&msg)),
                "userHandle": null,
            },
        })
    }

    fn parse<T: serde::de::DeserializeOwned>(v: &Json) -> T {
        serde_json::from_value(v.clone()).unwrap()
    }

    /// Full software round trip: register an ES256 key, then sign in with it.
    #[test]
    fn register_and_sign_in() {
        let rp = rp();
        let key = TestKey::es256();
        let id = b"credential-1";
        let handle = [7u8; 16];

        let (options, state) = rp
            .start_registration(&handle, vec![b"other".to_vec()])
            .unwrap();
        // The fields the UI reads (web/src/lib/webauthn.ts).
        assert_eq!(options["rp"]["id"], "localhost");
        assert_eq!(options["user"]["id"], b64(&handle));
        assert_eq!(options["user"]["name"], "driftwatch");
        assert_eq!(options["authenticatorSelection"]["residentKey"], "required");
        assert_eq!(
            options["authenticatorSelection"]["requireResidentKey"],
            true
        );
        assert_eq!(
            options["authenticatorSelection"]["userVerification"],
            "required"
        );
        assert_eq!(options["attestation"], "none");
        assert_eq!(options["excludeCredentials"][0]["id"], b64(b"other"));
        assert!(
            options["pubKeyCredParams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["alg"] == -7)
        );
        assert!(options["challenge"].is_string() && options["timeout"].is_number());

        // Wrong challenge, then the real one.
        let (other, _) = rp.start_registration(&handle, vec![]).unwrap();
        assert!(
            rp.finish_registration(&parse(&registration(&other, &key, id, 0)), &state)
                .is_err()
        );
        let passkey = rp
            .finish_registration(&parse(&registration(&options, &key, id, 0)), &state)
            .unwrap();
        assert_eq!(passkey.cred_id().as_slice(), id);
        let json = serde_json::to_string(&passkey).unwrap();

        let (options, state) = rp.start_login().unwrap();
        assert_eq!(options["rpId"], "localhost");
        assert_eq!(options["userVerification"], "required");
        assert_eq!(options["allowCredentials"], json!([]));
        let a: PublicKeyCredential = parse(&assertion(&options, &key, id, 0, 5));
        let (passkey, count) = rp.finish_login(&a, state, Stored::Passkey(&json)).unwrap();
        assert_eq!(count, 5);
        let json = serde_json::to_string(&passkey).unwrap();

        // Replayed counter, wrong challenge and tampered data are rejected.
        let (options, state) = rp.start_login().unwrap();
        let a: PublicKeyCredential = parse(&assertion(&options, &key, id, 0, 5));
        assert!(rp.finish_login(&a, state, Stored::Passkey(&json)).is_err());
        let (options, _) = rp.start_login().unwrap();
        let (_, state) = rp.start_login().unwrap();
        let a: PublicKeyCredential = parse(&assertion(&options, &key, id, 0, 6));
        assert!(rp.finish_login(&a, state, Stored::Passkey(&json)).is_err());
        let (options, state) = rp.start_login().unwrap();
        let mut a = assertion(&options, &key, id, 0, 6);
        a["response"]["authenticatorData"] = json!(b64(&auth_data(FLAG_UP | FLAG_UV, 7, None)));
        assert!(
            rp.finish_login(&parse(&a), state, Stored::Passkey(&json))
                .is_err()
        );
        // Without user verification.
        let (options, state) = rp.start_login().unwrap();
        let mut a = assertion(&options, &key, id, 0, 6);
        let ad = auth_data(FLAG_UP, 6, None);
        let mut msg = ad.clone();
        msg.extend_from_slice(&Sha256::digest(client_data("webauthn.get", &options)));
        a["response"]["authenticatorData"] = json!(b64(&ad));
        a["response"]["signature"] = json!(b64(&key.sign(&msg)));
        assert!(
            rp.finish_login(&parse(&a), state, Stored::Passkey(&json))
                .is_err()
        );
        // The right one still works.
        let (options, state) = rp.start_login().unwrap();
        let a: PublicKeyCredential = parse(&assertion(&options, &key, id, 0, 6));
        rp.finish_login(&a, state, Stored::Passkey(&json)).unwrap();
    }

    /// Passkeys stored by the release before webauthn-rs (fixtures made with
    /// that code, see testdata/legacy-passkeys/README.md) still sign in, and
    /// are converted on the way; the key types webauthn-rs cannot verify fail
    /// with a message that says what to do.
    #[test]
    fn legacy_passkeys_sign_in() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/control/testdata/legacy-passkeys");
        let tmp = std::env::temp_dir().join(format!(
            "driftwatch-legacy-{}-{}",
            std::process::id(),
            super::super::db::now()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::copy(dir.join("driftwatch.db"), tmp.join("driftwatch.db")).unwrap();
        let db = Db::open(&tmp.join("driftwatch.db")).unwrap();
        let fixtures: Json =
            serde_json::from_slice(&std::fs::read(dir.join("keys.json")).unwrap()).unwrap();
        let rp = rp();

        // The old user handle is usable as webauthn-rs's user id.
        let handle = unb64(&db.meta_get("user_handle").unwrap().unwrap()).unwrap();
        rp.start_registration(&handle, vec![]).unwrap();

        let mut supported = 0;
        for f in fixtures["passkeys"].as_array().unwrap() {
            let name = f["name"].as_str().unwrap();
            let kind = f["kind"].as_str().unwrap();
            let id = unb64(f["credentialId"].as_str().unwrap()).unwrap();
            let key = TestKey::from_pkcs8(kind, &unb64(f["pkcs8"].as_str().unwrap()).unwrap());
            let flags = if f["backupEligible"] == true {
                FLAG_BE
            } else {
                0
            } | if f["backupState"] == true { FLAG_BS } else { 0 };
            let row = db.passkey(&id).unwrap().unwrap();
            assert_eq!(row.name, name);
            assert_eq!(row.sign_count as u64, f["signCount"].as_u64().unwrap());
            assert!(row.credential.is_none(), "{name} is stored the old way");
            let stored = Stored::Legacy {
                cose: &row.public_key,
                sign_count: row.sign_count,
            };

            let (options, state) = rp.start_login().unwrap();
            let count = if row.sign_count == 0 {
                0
            } else {
                row.sign_count + 1
            };
            let a: PublicKeyCredential = parse(&assertion(&options, &key, &id, flags, count));
            let res = rp.finish_login(&a, state, stored);
            if kind == "ed25519" || kind == "rs256-3072" {
                let e = res.unwrap_err().to_string();
                assert!(e.contains("not supported any more"), "{name}: {e}");
                assert!(legacy_key(&row.public_key).is_err());
                continue;
            }
            let (passkey, new_count) = res.unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(new_count, count);
            supported += 1;
            db.passkey_used(&id, count, &serde_json::to_string(&passkey).unwrap())
                .unwrap();

            // Later sign-ins use the converted passkey.
            let row = db.passkey(&id).unwrap().unwrap();
            let json = row.credential.as_deref().unwrap();
            let (options, state) = rp.start_login().unwrap();
            let next = if count == 0 { 0 } else { count + 1 };
            let a: PublicKeyCredential = parse(&assertion(&options, &key, &id, flags, next));
            rp.finish_login(&a, state, Stored::Passkey(json))
                .unwrap_or_else(|e| panic!("{name} after conversion: {e:#}"));

            if count > 0 {
                // A counter at or below the stored one is still rejected.
                let (options, state) = rp.start_login().unwrap();
                let a: PublicKeyCredential = parse(&assertion(&options, &key, &id, flags, count));
                assert!(
                    rp.finish_login(&a, state, Stored::Passkey(json)).is_err(),
                    "{name}"
                );
            }
            // A changed backup eligibility is rejected after conversion.
            let (options, state) = rp.start_login().unwrap();
            let a: PublicKeyCredential = parse(&assertion(
                &options,
                &key,
                &id,
                flags ^ (FLAG_BE | FLAG_BS),
                next + 1,
            ));
            assert!(
                rp.finish_login(&a, state, Stored::Passkey(json)).is_err(),
                "{name}"
            );
        }
        assert_eq!(supported, 3);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A legacy passkey signed with someone else's key is rejected, also on
    /// the conversion path.
    #[test]
    fn legacy_conversion_checks_the_signature() {
        let rp = rp();
        let key = TestKey::es256();
        let other = TestKey::es256();
        let id = b"legacy";
        let cose = key.cose();
        let (options, state) = rp.start_login().unwrap();
        let a: PublicKeyCredential = parse(&assertion(&options, &other, id, 0, 0));
        assert!(
            rp.finish_login(
                &a,
                state,
                Stored::Legacy {
                    cose: &cose,
                    sign_count: 0
                }
            )
            .is_err()
        );
        // A credential id that isn't the one looked up.
        let (options, state) = rp.start_login().unwrap();
        let a: PublicKeyCredential = parse(&assertion(&options, &key, id, 0, 0));
        let stored =
            serde_json::to_string(&legacy_passkey(b"else", &cose, 0, false, false).unwrap())
                .unwrap();
        assert!(
            rp.finish_login(&a, state, Stored::Passkey(&stored))
                .is_err()
        );
    }
}
