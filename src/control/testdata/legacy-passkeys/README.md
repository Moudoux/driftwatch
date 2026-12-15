# Passkeys stored before webauthn-rs

Fixtures for `webauthn::tests::legacy_passkeys_sign_in`. They were made by the
hand-written WebAuthn code that Driftwatch used up to commit `eab811c`, so they
hold passkeys exactly as that release stored them.

- `driftwatch.db`: a control database made by that release's `Db::open`, with
  five passkeys registered through its `RelyingParty::verify_registration` and
  `Db::insert_passkey`, some signed in with through `verify_assertion` and
  `Db::passkey_used`. `passkeys.public_key` is the COSE key, `sign_count` the
  last counter, and `meta.user_handle` the 16-byte WebAuthn user handle.
- `keys.json`: the matching **test-only** private keys (PKCS#8, base64url),
  their kind, and the backup flags (BE/BS) their authenticator data carried.

| Passkey | Kind | Flags | Counter | Signs in with webauthn-rs |
| --- | --- | --- | --- | --- |
| Synced ES256 | P-256, like iCloud or Google Password Manager | BE, BS | 0 | yes |
| Hardware ES256 | P-256, like a security key | none | 7 | yes |
| RS256 2048 | RSA 2048, like Windows Hello | none | 3 | yes |
| Ed25519 | EdDSA | none | 2 | no: webauthn-rs 0.6 can't verify Ed25519 |
| RS256 3072 | RSA 3072 | none | 0 | no: webauthn-rs only takes 2048-bit RSA |

To regenerate them (the keys are random, so the files change):

```sh
git worktree add /tmp/dw-old eab811c
cd /tmp/dw-old && git apply <this dir>/generator.patch
cargo test generate_legacy_fixtures -- --ignored
# then copy src/control/testdata/legacy-passkeys/{driftwatch.db,keys.json} back
```
