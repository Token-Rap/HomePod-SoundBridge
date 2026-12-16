// AirPlay HAP messages follow pyatv (MIT, Pierre Ståhl). See THIRD-PARTY-NOTICES.md.
use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, ensure};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use srp::{client::SrpClient, groups::G_3072, utils::compute_k};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::channel::{Channel, derive, nonce, random, success};

const ID: u8 = 1;
const SALT: u8 = 2;
const PUBLIC: u8 = 3;
const PROOF: u8 = 4;
const ENCRYPTED: u8 = 5;
const STATE: u8 = 6;
const SIGNATURE: u8 = 10;
const SETUP: &str = "/pair-setup";
const VERIFY: &str = "/pair-verify";

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Credentials {
    controller: String,
    secret: [u8; 32],
    accessory: Vec<u8>,
    accessory_key: [u8; 32],
}

struct Tlv(BTreeMap<u8, Vec<u8>>);

impl Tlv {
    fn encode(fields: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (tag, value) in fields {
            for chunk in value.chunks(255) {
                bytes.extend([*tag, chunk.len() as u8]);
                bytes.extend(chunk);
            }
        }
        bytes
    }

    fn decode(mut bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= 4096, "AirPlay pairing message exceeds limit");
        let mut fields = BTreeMap::<u8, Vec<u8>>::new();
        let mut previous = None;
        while !bytes.is_empty() {
            ensure!(bytes.len() >= 2, "truncated AirPlay pairing header");
            let (tag, size) = (bytes[0], bytes[1] as usize);
            ensure!(bytes.len() >= size + 2, "truncated AirPlay pairing field");
            if fields.contains_key(&tag) {
                ensure!(
                    previous == Some((tag, 255)),
                    "duplicate AirPlay pairing field"
                );
            }
            fields.entry(tag).or_default().extend(&bytes[2..2 + size]);
            previous = Some((tag, size));
            bytes = &bytes[2 + size..];
        }
        if let Some(error) = fields.get(&7) {
            return Err(anyhow!(
                "receiver rejected AirPlay pairing (HAP error {})",
                error.first().copied().unwrap_or(0)
            ));
        }
        Ok(Self(fields))
    }

    fn get(&self, tag: u8) -> Result<&[u8]> {
        self.0
            .get(&tag)
            .filter(|value| !value.is_empty())
            .map(Vec::as_slice)
            .with_context(|| format!("missing AirPlay pairing field {tag}"))
    }
}

fn exchange(
    channel: &mut Channel,
    path: &str,
    hkp: &str,
    fields: &[(u8, &[u8])],
    expected: u8,
) -> Result<Tlv> {
    let response = success(channel.pair(path, hkp, &Tlv::encode(fields))?, path)?;
    let reply = Tlv::decode(&response.body)?;
    ensure!(
        reply.get(STATE)? == [expected],
        "unexpected AirPlay pairing state"
    );
    Ok(reply)
}

fn hash(parts: &[&[u8]]) -> [u8; 64] {
    let mut digest = Sha512::new();
    for part in parts {
        digest.update(part);
    }
    digest.finalize().into()
}

fn pad_3072(value: &[u8]) -> [u8; 384] {
    let mut bytes = [0; 384];
    bytes[384 - value.len()..].copy_from_slice(value);
    bytes
}

struct SrpProof {
    public: Vec<u8>,
    proof: [u8; 64],
    server_proof: Zeroizing<[u8; 64]>,
    secret: Zeroizing<[u8; 64]>,
}

fn srp_proof(
    pin: &[u8],
    salt: &[u8],
    server_public: &[u8],
    private: &[u8; 32],
) -> Result<SrpProof> {
    ensure!(
        salt.len() == 16 && server_public.len() <= 384,
        "invalid HAP SRP parameters"
    );
    let group = &*G_3072;
    let client = SrpClient::<Sha512>::new(group);
    let server = BigUint::from_bytes_be(server_public);
    ensure!(
        server > BigUint::ZERO && server < group.n,
        "invalid HAP server public key"
    );
    let server_public = server.to_bytes_be();
    let private = BigUint::from_bytes_be(private);
    let public = client.compute_a_pub(&private).to_bytes_be();
    let u = BigUint::from_bytes_be(&hash(&[&pad_3072(&public), &pad_3072(&server_public)]));
    ensure!(u != BigUint::ZERO, "invalid HAP SRP scrambling parameter");
    let username = b"Pair-Setup";
    let x = SrpClient::<Sha512>::compute_x(&hash(&[username, b":", pin]), salt);
    let k = compute_k::<Sha512>(group);
    let premaster = client.compute_premaster_secret(&server, &k, &x, &private, &u);
    let secret = Zeroizing::new(hash(&[&Zeroizing::new(premaster.to_bytes_be())]));
    let mut group_hash = hash(&[&group.n.to_bytes_be()]);
    for (byte, other) in group_hash.iter_mut().zip(hash(&[&group.g.to_bytes_be()])) {
        *byte ^= other;
    }
    let proof = hash(&[
        &group_hash,
        &hash(&[username]),
        salt,
        &public,
        &server_public,
        secret.as_ref(),
    ]);
    let server_proof = Zeroizing::new(hash(&[&public, &proof, secret.as_ref()]));
    Ok(SrpProof {
        public,
        proof,
        server_proof,
        secret,
    })
}

fn setup_start(channel: &mut Channel, transient: bool) -> Result<Tlv> {
    let hkp = if transient { "4" } else { "3" };
    success(
        channel.pair("/pair-pin-start", hkp, &[])?,
        "/pair-pin-start",
    )?;
    if transient {
        exchange(
            channel,
            SETUP,
            hkp,
            &[(0, &[0]), (STATE, &[1]), (19, &[0x10])],
            2,
        )
    } else {
        exchange(channel, SETUP, hkp, &[(0, &[0]), (STATE, &[1])], 2)
    }
}

fn setup_prove(
    channel: &mut Channel,
    hkp: &str,
    challenge: &Tlv,
    pin: &[u8],
) -> Result<Zeroizing<[u8; 64]>> {
    let private = Zeroizing::new(random()?);
    let srp = srp_proof(pin, challenge.get(SALT)?, challenge.get(PUBLIC)?, &private)?;
    let message = exchange(
        channel,
        SETUP,
        hkp,
        &[(STATE, &[3]), (PUBLIC, &srp.public), (PROOF, &srp.proof)],
        4,
    )?;
    ensure!(
        bool::from(srp.server_proof.as_ref().ct_eq(message.get(PROOF)?)),
        "AirPlay SRP server proof mismatch"
    );
    Ok(srp.secret)
}

pub fn transient(channel: &mut Channel) -> Result<Zeroizing<Vec<u8>>> {
    let challenge = setup_start(channel, true)?;
    // This is the protocol constant for receiver-authorized transient HAP, distinct from a user PIN.
    let secret = setup_prove(channel, "4", &challenge, b"3939")?;
    Ok(Zeroizing::new(secret.to_vec()))
}

fn encrypt(key: &[u8; 32], label: [u8; 8], message: &[u8]) -> Result<Vec<u8>> {
    ChaCha20Poly1305::new(key.into())
        .encrypt((&nonce(label)).into(), message)
        .map_err(|_| anyhow!("could not encrypt AirPlay pairing message"))
}

fn decrypt(key: &[u8; 32], label: [u8; 8], message: &[u8]) -> Result<Tlv> {
    let bytes = ChaCha20Poly1305::new(key.into())
        .decrypt((&nonce(label)).into(), message)
        .map_err(|_| anyhow!("could not authenticate AirPlay pairing message"))?;
    Tlv::decode(&bytes)
}

pub fn pair_pin(
    channel: &mut Channel,
    pin: impl FnOnce() -> Result<Zeroizing<String>>,
) -> Result<Credentials> {
    let challenge = setup_start(channel, false)?;
    let pin = pin()?;
    ensure!(
        pin.len() == 4 && pin.bytes().all(|byte| byte.is_ascii_digit()),
        "enter the four digits shown by the receiver"
    );
    let shared = setup_prove(channel, "3", &challenge, pin.as_bytes())?;
    let controller = Uuid::new_v4().to_string();
    let secret = Zeroizing::new(random()?);
    let signer = SigningKey::from_bytes(&secret);
    let public = signer.verifying_key().to_bytes();
    let sign_key = derive(
        shared.as_ref(),
        "Pair-Setup-Controller-Sign-Salt",
        "Pair-Setup-Controller-Sign-Info",
    );
    let signature = signer
        .sign(&[sign_key.as_ref(), controller.as_bytes(), &public].concat())
        .to_bytes();
    let payload = Tlv::encode(&[
        (ID, controller.as_bytes()),
        (PUBLIC, &public),
        (SIGNATURE, &signature),
    ]);
    let encryption_key = derive(
        shared.as_ref(),
        "Pair-Setup-Encrypt-Salt",
        "Pair-Setup-Encrypt-Info",
    );
    let payload = encrypt(&encryption_key, *b"PS-Msg05", &payload)?;
    let reply = exchange(
        channel,
        SETUP,
        "3",
        &[(STATE, &[5]), (ENCRYPTED, &payload)],
        6,
    )?;
    let reply = decrypt(&encryption_key, *b"PS-Msg06", reply.get(ENCRYPTED)?)?;
    let accessory = reply.get(ID)?.to_vec();
    let accessory_key = reply
        .get(PUBLIC)?
        .try_into()
        .context("invalid AirPlay accessory key")?;
    let signature = Signature::from_slice(reply.get(SIGNATURE)?)?;
    let verify_key = derive(
        shared.as_ref(),
        "Pair-Setup-Accessory-Sign-Salt",
        "Pair-Setup-Accessory-Sign-Info",
    );
    VerifyingKey::from_bytes(&accessory_key)?
        .verify_strict(
            &[verify_key.as_ref(), &accessory, &accessory_key].concat(),
            &signature,
        )
        .context("AirPlay accessory signature did not verify")?;
    Ok(Credentials {
        controller,
        secret: *secret,
        accessory,
        accessory_key,
    })
}

pub fn verify(channel: &mut Channel, credentials: &Credentials) -> Result<Zeroizing<Vec<u8>>> {
    let secret = StaticSecret::from(random::<32>()?);
    let public = PublicKey::from(&secret).to_bytes();
    let response = exchange(channel, VERIFY, "3", &[(STATE, &[1]), (PUBLIC, &public)], 2)?;
    let peer: [u8; 32] = response
        .get(PUBLIC)?
        .try_into()
        .context("invalid AirPlay ephemeral key")?;
    let shared = secret.diffie_hellman(&PublicKey::from(peer));
    ensure!(shared.was_contributory(), "invalid AirPlay shared secret");
    let session_key = derive(
        shared.as_bytes(),
        "Pair-Verify-Encrypt-Salt",
        "Pair-Verify-Encrypt-Info",
    );
    let reply = decrypt(&session_key, *b"PV-Msg02", response.get(ENCRYPTED)?)?;
    ensure!(
        reply.get(ID)? == credentials.accessory,
        "unexpected AirPlay accessory identity"
    );
    let signature = Signature::from_slice(reply.get(SIGNATURE)?)?;
    VerifyingKey::from_bytes(&credentials.accessory_key)?
        .verify_strict(
            &[&peer[..], &credentials.accessory, &public].concat(),
            &signature,
        )
        .context("AirPlay pair-verify signature did not verify")?;
    let signature = SigningKey::from_bytes(&credentials.secret)
        .sign(&[&public[..], credentials.controller.as_bytes(), &peer].concat())
        .to_bytes();
    let payload = Tlv::encode(&[
        (ID, credentials.controller.as_bytes()),
        (SIGNATURE, &signature),
    ]);
    let encrypted = encrypt(&session_key, *b"PV-Msg03", &payload)?;
    exchange(
        channel,
        VERIFY,
        "3",
        &[(STATE, &[3]), (ENCRYPTED, &encrypted)],
        4,
    )?;
    Ok(Zeroizing::new(shared.as_bytes().to_vec()))
}

#[cfg(test)]
pub fn mock_transient(channel: &mut Channel) -> Result<[u8; 64]> {
    let start = channel.mock_request("POST", Some("/pair-pin-start"))?;
    channel.mock_reply(&start, &[])?;
    let setup = channel.mock_request("POST", Some(SETUP))?;
    let request = Tlv::decode(&setup.body)?;
    ensure!(
        request.get(STATE)? == [1] && request.get(19)? == [0x10],
        "incorrect transient request"
    );
    let salt = [9_u8; 16];
    let group = &*G_3072;
    let k = compute_k::<Sha512>(group);
    let x = BigUint::from_bytes_be(&hash(&[&salt, &hash(&[b"Pair-Setup:3939"])]));
    let verifier = group.g.modpow(&x, &group.n);
    let private = BigUint::from_bytes_be(&[0xd3; 32]);
    let public = ((group.g.modpow(&private, &group.n) + k * &verifier) % &group.n).to_bytes_be();
    channel.mock_reply(
        &setup,
        &Tlv::encode(&[(STATE, &[2]), (SALT, &salt), (PUBLIC, &public)]),
    )?;
    let proof = channel.mock_request("POST", Some(SETUP))?;
    let request = Tlv::decode(&proof.body)?;
    ensure!(request.get(STATE)? == [3], "incorrect client state");
    let client = request.get(PUBLIC)?;
    ensure!(client.len() <= 384, "oversized mock SRP public key");
    let u = BigUint::from_bytes_be(&hash(&[&pad_3072(client), &pad_3072(&public)]));
    let premaster =
        (BigUint::from_bytes_be(client) * verifier.modpow(&u, &group.n)).modpow(&private, &group.n);
    let key = hash(&[&premaster.to_bytes_be()]);
    let client_proof = request.get(PROOF)?;
    let mut group_hash = hash(&[&group.n.to_bytes_be()]);
    for (byte, other) in group_hash.iter_mut().zip(hash(&[&group.g.to_bytes_be()])) {
        *byte ^= other;
    }
    ensure!(
        client_proof
            == hash(&[
                &group_hash,
                &hash(&[b"Pair-Setup"]),
                &salt,
                client,
                &public,
                &key
            ]),
        "mock client proof mismatch"
    );
    let server_proof = hash(&[client, client_proof, &key]);
    channel.mock_reply(
        &proof,
        &Tlv::encode(&[(STATE, &[4]), (PROOF, &server_proof)]),
    )?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlv_accepts_contiguous_chunks_and_rejects_truncation_and_errors() -> Result<()> {
        let value = vec![11; 384];
        let encoded = Tlv::encode(&[(PUBLIC, &value), (STATE, &[2])]);
        assert_eq!(Tlv::decode(&encoded)?.get(PUBLIC)?, value);
        assert!(Tlv::decode(&encoded[..encoded.len() - 1]).is_err());
        assert!(Tlv::decode(&[7, 1, 2]).is_err());
        assert!(Tlv::decode(&[PUBLIC, 1, 1, PUBLIC, 1, 2]).is_err());
        Ok(())
    }

    #[test]
    fn hap_srp_matches_independent_reference() -> Result<()> {
        // Synthetic inputs cross-checked using @sonn-audio/node-airplay at a37bd8e.
        let salt = hex::decode("0102030405060708090a0b0c0d0e0f10")?;
        let actual = srp_proof(b"3939", &salt, &[0x42; 384], &[0x11; 32])?;
        assert_eq!(
            hex::encode(actual.proof),
            "a1a296180bbe3964ae887edaeea72907800518ca577ccf9da6a891e4360d4589da859936162b73a6a38df25c175a63505c89e27ad67abffaef550eb24d0fcf2d"
        );
        assert_eq!(
            hex::encode(actual.server_proof.as_ref()),
            "10920d972ea9687864586dc1a8e778f92739a88a67ee2b6492734a50f66b23515a944f001196e95fcb8d6b8a79db6574b2b658d1efc8eac2a697a206d6a0f093"
        );
        assert_eq!(
            hex::encode(actual.secret.as_ref()),
            "5fbae91f92a4fc36668e8b657279592bfa1c4b40552b0c03d907f326cc8a72a70b1ca46dc3472932dc4ef97542c83132d0ecafdb7401609cd942a8ee997ae3ec"
        );
        assert!(srp_proof(b"3939", &salt, &[0; 384], &[0x11; 32]).is_err());
        Ok(())
    }
}
