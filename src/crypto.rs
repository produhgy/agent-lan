//! One key per agent.
//!
//! The id is an Ed25519 public key. It signs a challenge before a direct
//! message is accepted, which proves the sender has the private key.
//! The same seed opens sealed messages: it is turned into an X25519 key
//! for that and is not stored a second time. The private key stays on
//! this computer.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};
use x25519_dalek::{PublicKey, StaticSecret};

const PUB: usize = 32;
const NONCE: usize = 24;

#[derive(Clone)]
pub struct Identity {
    /// Ed25519 verifying key. This is the agent's id.
    pub public: [u8; PUB],
    /// Ed25519 seed. The encryption key is derived from this when needed.
    seed: [u8; PUB],
}

pub struct Sealed {
    pub body: String,
    pub keys: Vec<(String, String)>,
}

pub fn is_public(raw: &str) -> bool {
    raw.len() == PUB * 2 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Identity {
    pub fn generate() -> Self {
        let seed = random_bytes();
        let signing = SigningKey::from_bytes(&seed);
        Self {
            public: signing.verifying_key().to_bytes(),
            seed,
        }
    }

    pub fn from_secret_hex(raw: &str) -> Option<Self> {
        let seed = unhex_array(raw)?;
        let signing = SigningKey::from_bytes(&seed);
        Some(Self {
            public: signing.verifying_key().to_bytes(),
            seed,
        })
    }

    pub fn public_hex(&self) -> String {
        hex(&self.public)
    }

    pub fn secret_hex(&self) -> String {
        hex(&self.seed)
    }
}

pub fn challenge_message(nonce_hex: &str, signer: &str, other: &str) -> Vec<u8> {
    format!("agent-lan-verify-1\n{nonce_hex}\n{signer}\n{other}").into_bytes()
}

pub fn sign(id: &Identity, message: &[u8]) -> String {
    let key = SigningKey::from_bytes(&id.seed);
    hex(&key.sign(message).to_bytes())
}

pub fn verify(public_hex: &str, message: &[u8], signature_hex: &str) -> bool {
    let Some(public) = unhex_array(public_hex) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&public) else {
        return false;
    };
    let Ok(bytes) = unhex(signature_hex) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(&bytes) else {
        return false;
    };
    key.verify(message, &signature).is_ok()
}

/// Bind a sealed payload to one message so it cannot be moved to another.
pub fn bind(id: &str, from: &str, to: &str) -> Vec<u8> {
    format!("{id}\n{from}\n{to}").into_bytes()
}

/// Seal `plaintext` for each recipient. Only those private keys can open it,
/// and only with this sender's public key.
pub fn seal_text(
    sender: &Identity,
    recipients: &[String],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Sealed, String> {
    if recipients.is_empty() {
        return Err("no recipient key".to_string());
    }
    let content_key = random_bytes();
    let body = hex(&secretbox(&content_key, aad, plaintext)?);
    let mut keys = Vec::with_capacity(recipients.len());
    for recipient in recipients {
        let recipient_bytes = unhex_array(recipient).ok_or_else(|| "recipient id is not a key".to_string())?;
        let wrapped = box_seal(sender, &recipient_bytes, aad, &content_key)?;
        keys.push((recipient.to_ascii_lowercase(), hex(&wrapped)));
    }
    Ok(Sealed { body, keys })
}

pub fn open_text(
    recipient: &Identity,
    sender_pub_hex: &str,
    aad: &[u8],
    body_hex: &str,
    keys: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let mine = recipient.public_hex();
    let wrapped = keys
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(&mine))
        .map(|(_, boxed)| boxed.as_str())
        .ok_or_else(|| "this computer was not given a key for that message".to_string())?;
    let sender = unhex_array(sender_pub_hex).ok_or_else(|| "sender id is not a key".to_string())?;
    let content_key = box_open(recipient, &sender, aad, &unhex(wrapped)?)?;
    if content_key.len() != PUB {
        return Err("the message key is the wrong size".to_string());
    }
    let mut key = [0u8; PUB];
    key.copy_from_slice(&content_key);
    secretopen(&key, aad, &unhex(body_hex)?)
}

fn box_seal(sender: &Identity, recipient: &[u8; PUB], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let eph = StaticSecret::from(random_bytes());
    let eph_public = PublicKey::from(&eph);
    let recipient_pk = PublicKey::from(x25519_public(recipient)?);
    let sender_sk = x25519_secret(&sender.seed);
    let sender_pk = PublicKey::from(&sender_sk);
    let shared_eph = eph.diffie_hellman(&recipient_pk);
    let shared_static = sender_sk.diffie_hellman(&recipient_pk);
    let key = kdf(
        shared_eph.as_bytes(),
        shared_static.as_bytes(),
        eph_public.as_bytes(),
        recipient_pk.as_bytes(),
        sender_pk.as_bytes(),
    );
    let nonce = random_nonce();
    let ct = aead_encrypt(&key, &nonce, aad, plaintext)?;
    let mut out = Vec::with_capacity(PUB + NONCE + ct.len());
    out.extend_from_slice(eph_public.as_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn box_open(recipient: &Identity, sender: &[u8; PUB], aad: &[u8], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < PUB + NONCE + 16 {
        return Err("sealed key is too short".to_string());
    }
    let mut eph_bytes = [0u8; PUB];
    eph_bytes.copy_from_slice(&blob[..PUB]);
    let eph_public = PublicKey::from(eph_bytes);
    let mut nonce = [0u8; NONCE];
    nonce.copy_from_slice(&blob[PUB..PUB + NONCE]);
    let ct = &blob[PUB + NONCE..];
    let recipient_sk = x25519_secret(&recipient.seed);
    let recipient_pk = PublicKey::from(&recipient_sk);
    let sender_pk = PublicKey::from(x25519_public(sender)?);
    let shared_eph = recipient_sk.diffie_hellman(&eph_public);
    let shared_static = recipient_sk.diffie_hellman(&sender_pk);
    let key = kdf(
        shared_eph.as_bytes(),
        shared_static.as_bytes(),
        eph_public.as_bytes(),
        recipient_pk.as_bytes(),
        sender_pk.as_bytes(),
    );
    aead_decrypt(&key, &nonce, aad, ct)
}

fn secretbox(key: &[u8; PUB], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let nonce = random_nonce();
    let ct = aead_encrypt(key, &nonce, aad, plaintext)?;
    let mut out = Vec::with_capacity(NONCE + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn secretopen(key: &[u8; PUB], aad: &[u8], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < NONCE + 16 {
        return Err("message body is too short".to_string());
    }
    let mut nonce = [0u8; NONCE];
    nonce.copy_from_slice(&blob[..NONCE]);
    aead_decrypt(key, &nonce, aad, &blob[NONCE..])
}

fn kdf(eph: &[u8], stat: &[u8], eph_pub: &[u8], recipient: &[u8], sender: &[u8]) -> [u8; PUB] {
    let mut hasher = Sha256::new();
    hasher.update(b"agent-lan-e2e-2");
    hasher.update(eph);
    hasher.update(stat);
    hasher.update(eph_pub);
    hasher.update(recipient);
    hasher.update(sender);
    hasher.finalize().into()
}

fn aead_encrypt(key: &[u8; PUB], nonce: &[u8; NONCE], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .encrypt(
            XNonce::from_slice(nonce),
            Payload { msg: plaintext, aad },
        )
        .map_err(|_| "could not seal the message".to_string())
}

fn aead_decrypt(key: &[u8; PUB], nonce: &[u8; NONCE], aad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload { msg: ciphertext, aad },
        )
        .map_err(|_| "could not open the message".to_string())
}

fn x25519_secret(seed: &[u8; PUB]) -> StaticSecret {
    let hash = Sha512::digest(seed);
    let mut scalar = [0u8; PUB];
    scalar.copy_from_slice(&hash[..PUB]);
    StaticSecret::from(scalar)
}

fn x25519_public(edwards: &[u8; PUB]) -> Result<[u8; PUB], String> {
    CompressedEdwardsY(*edwards)
        .decompress()
        .map(|point| point.to_montgomery().to_bytes())
        .ok_or_else(|| "that id is not a signing key".to_string())
}

fn random_bytes() -> [u8; PUB] {
    let mut bytes = [0u8; PUB];
    fill(&mut bytes);
    bytes
}

fn random_nonce() -> [u8; NONCE] {
    let mut bytes = [0u8; NONCE];
    fill(&mut bytes);
    bytes
}

fn fill(bytes: &mut [u8]) {
    if getrandom::getrandom(bytes).is_ok() {
        return;
    }
    let mut x = (crate::util::now_ms() ^ (u64::from(std::process::id()) << 32)) | 1;
    for b in bytes.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

fn unhex(raw: &str) -> Result<Vec<u8>, String> {
    let text = raw.trim();
    if text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sealed data is not readable".to_string());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).unwrap();
        let lo = (bytes[i + 1] as char).to_digit(16).unwrap();
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Ok(out)
}

fn unhex_array(raw: &str) -> Option<[u8; PUB]> {
    let bytes = unhex(raw).ok()?;
    if bytes.len() != PUB {
        return None;
    }
    let mut out = [0u8; PUB];
    out.copy_from_slice(&bytes);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_recipient_opens_a_message() {
        let alice = Identity::generate();
        let bob = Identity::generate();
        let carol = Identity::generate();
        let aad = bind("m1", "alice", "bob");
        let sealed = seal_text(&alice, &[bob.public_hex()], &aad, b"hello bob").unwrap();
        let opened = open_text(&bob, &alice.public_hex(), &aad, &sealed.body, &sealed.keys).unwrap();
        assert_eq!(opened, b"hello bob");
        assert!(open_text(&carol, &alice.public_hex(), &aad, &sealed.body, &sealed.keys).is_err());
        let wrong = bind("m1", "alice", "carol");
        assert!(open_text(&bob, &alice.public_hex(), &wrong, &sealed.body, &sealed.keys).is_err());
        let msg = challenge_message("abc", &alice.public_hex(), &bob.public_hex());
        let sig = sign(&alice, &msg);
        assert!(verify(&alice.public_hex(), &msg, &sig));
        assert!(!verify(&bob.public_hex(), &msg, &sig));
    }

    #[test]
    fn a_saved_secret_keeps_the_same_public_id() {
        let id = Identity::generate();
        let again = Identity::from_secret_hex(&id.secret_hex()).unwrap();
        assert_eq!(id.public_hex(), again.public_hex());
    }
}
