//! The recovery key: a second way to open the master key when the passphrase
//! is forgotten.
//!
//! The code shown to the user once is a random 256-bit seed. An X25519 and an
//! ML-KEM-768 key pair are derived from it, and only their public halves are
//! stored. The master key is wrapped by a key that needs both shared secrets,
//! so it stays safe while either algorithm holds. Because wrapping only needs
//! the public halves, a new master key (rotation) is wrapped again without the
//! code.

use super::{MasterKey, Result, Wrapped, fail, hex, unhex};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use hkdf::Hkdf;
use ml_kem::{Decapsulate, Encapsulate, EncapsulationKey, KeyExport, MlKem768};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

const SEED_LEN: usize = 32;
const CHECK_LEN: usize = 2;
/// Characters of a code: 34 bytes in base 32.
const CODE_LEN: usize = 55;
/// Crockford's alphabet: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Recovery {
    x25519_public: String,
    mlkem_public: String,
    x25519_ephemeral: String,
    mlkem_ciphertext: String,
    wrapped: Wrapped,
}

type Seed = Zeroizing<[u8; SEED_LEN]>;

struct Keys {
    x25519: StaticSecret,
    mlkem: ml_kem::DecapsulationKey<MlKem768>,
}

fn expand(ikm: &[u8], salt: &[u8], info: &[u8], out: &mut [u8]) {
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, out)
        .expect("a short HKDF output is always valid");
}

fn keys(seed: &Seed) -> Keys {
    let mut x25519 = Zeroizing::new([0u8; 32]);
    expand(
        seed.as_slice(),
        b"rustmail-recovery",
        b"x25519",
        x25519.as_mut_slice(),
    );
    let mut mlkem = ml_kem::Seed::default();
    expand(
        seed.as_slice(),
        b"rustmail-recovery",
        b"ml-kem-768",
        mlkem.as_mut_slice(),
    );
    let keys = Keys {
        x25519: StaticSecret::from(*x25519),
        mlkem: ml_kem::DecapsulationKey::<MlKem768>::from_seed(mlkem),
    };
    zeroize::Zeroize::zeroize(mlkem.as_mut_slice());
    keys
}

/// The key that wraps the master key, bound to everything that was exchanged.
fn combine(mlkem: &[u8], x25519: &[u8; 32], transcript: [&[u8]; 4]) -> Zeroizing<[u8; 32]> {
    let mut secrets = Zeroizing::new(Vec::with_capacity(mlkem.len() + x25519.len()));
    secrets.extend_from_slice(mlkem);
    secrets.extend_from_slice(x25519);
    let mut bound = Sha256::new();
    for part in transcript {
        bound.update((part.len() as u64).to_be_bytes());
        bound.update(part);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    expand(
        &secrets,
        b"rustmail-recovery-wrap",
        &bound.finalize(),
        out.as_mut_slice(),
    );
    out
}

fn damaged() -> crate::error::CoreError {
    fail("the encryption header is damaged")
}

fn bytes32(text: &str) -> Result<[u8; 32]> {
    unhex(text)?.try_into().map_err(|_| damaged())
}

/// Wrap `master` for the holder of the secret halves.
fn wrap_for(x25519_public: [u8; 32], mlkem_public: &[u8], master: &MasterKey) -> Result<Recovery> {
    let key =
        ml_kem::Key::<EncapsulationKey<MlKem768>>::try_from(mlkem_public).map_err(|_| damaged())?;
    let encapsulation = EncapsulationKey::<MlKem768>::new(&key).map_err(|_| damaged())?;
    let (ciphertext, mlkem_shared) = encapsulation.encapsulate();
    let ephemeral = StaticSecret::from(rand::random::<[u8; 32]>());
    let ephemeral_public = PublicKey::from(&ephemeral).to_bytes();
    let shared = ephemeral.diffie_hellman(&PublicKey::from(x25519_public));
    if !shared.was_contributory() {
        return Err(damaged());
    }
    let key = combine(
        mlkem_shared.as_slice(),
        shared.as_bytes(),
        [
            &ephemeral_public,
            &x25519_public,
            ciphertext.as_slice(),
            mlkem_public,
        ],
    );
    let nonce: [u8; 24] = rand::random();
    let sealed = XChaCha20Poly1305::new(key.as_slice().into())
        .encrypt(XNonce::from_slice(&nonce), master.bytes())
        .map_err(|_| fail("could not protect the encryption key"))?;
    Ok(Recovery {
        x25519_public: hex(&x25519_public),
        mlkem_public: hex(mlkem_public),
        x25519_ephemeral: hex(&ephemeral_public),
        mlkem_ciphertext: hex(ciphertext.as_slice()),
        wrapped: Wrapped {
            nonce: hex(&nonce),
            key: hex(&sealed),
        },
    })
}

impl Recovery {
    /// A new recovery block and the code that opens it.
    pub(super) fn create(master: &MasterKey) -> Result<(Self, Zeroizing<String>)> {
        let seed: Seed = Zeroizing::new(rand::random());
        let keys = keys(&seed);
        let recovery = wrap_for(
            PublicKey::from(&keys.x25519).to_bytes(),
            keys.mlkem.encapsulation_key().to_bytes().as_slice(),
            master,
        )?;
        Ok((recovery, encode(&seed)))
    }

    /// The same public keys, wrapping another master key.
    pub(super) fn rewrap(&self, master: &MasterKey) -> Result<Self> {
        wrap_for(
            bytes32(&self.x25519_public)?,
            &unhex(&self.mlkem_public)?,
            master,
        )
    }

    pub(super) fn open(&self, code: &str) -> Result<MasterKey> {
        let seed = decode(code).ok_or_else(|| fail("that is not a recovery key"))?;
        let keys = keys(&seed);
        let ciphertext = unhex(&self.mlkem_ciphertext)?;
        let mlkem_ciphertext = ml_kem::Ciphertext::<MlKem768>::try_from(ciphertext.as_slice())
            .map_err(|_| damaged())?;
        let mlkem_shared = keys.mlkem.decapsulate(&mlkem_ciphertext);
        let ephemeral = bytes32(&self.x25519_ephemeral)?;
        let shared = keys.x25519.diffie_hellman(&PublicKey::from(ephemeral));
        let key = combine(
            mlkem_shared.as_slice(),
            shared.as_bytes(),
            [
                &ephemeral,
                &bytes32(&self.x25519_public)?,
                &ciphertext,
                &unhex(&self.mlkem_public)?,
            ],
        );
        self.wrapped
            .open(&key)
            .ok_or_else(|| fail("wrong recovery key"))
    }
}

fn checksum(seed: &[u8]) -> [u8; CHECK_LEN] {
    let digest = Sha256::digest(seed);
    [digest[0], digest[1]]
}

/// Groups of five characters, easy to copy by hand.
fn encode(seed: &Seed) -> Zeroizing<String> {
    let mut bytes = Zeroizing::new(seed.to_vec());
    bytes.extend_from_slice(&checksum(seed.as_slice()));
    let mut out = Zeroizing::new(String::with_capacity(CODE_LEN + CODE_LEN / 5));
    let (mut value, mut bits, mut written) = (0u32, 0u32, 0usize);
    let mut push = |index: u32| {
        if written > 0 && written.is_multiple_of(5) {
            out.push('-');
        }
        out.push(char::from(ALPHABET[index as usize]));
        written += 1;
    };
    for &byte in bytes.iter() {
        value = (value << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            push((value >> bits) & 31);
        }
        value &= (1 << bits) - 1;
    }
    if bits > 0 {
        push((value << (5 - bits)) & 31);
    }
    out
}

/// Accepts any case, spaces and dashes, and the letters people confuse.
fn decode(code: &str) -> Option<Seed> {
    if code.len() > 4 * CODE_LEN {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(SEED_LEN + CHECK_LEN));
    let (mut value, mut bits, mut read) = (0u32, 0u32, 0usize);
    for character in code.chars() {
        if character.is_whitespace() || character == '-' {
            continue;
        }
        let character = match character.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        let index = ALPHABET.iter().position(|&c| char::from(c) == character)?;
        read += 1;
        value = (value << 5) | index as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((value >> bits) as u8);
        }
        value &= (1 << bits) - 1;
    }
    if read != CODE_LEN || bytes.len() != SEED_LEN + CHECK_LEN {
        return None;
    }
    let mut seed = Zeroizing::new([0u8; SEED_LEN]);
    seed.copy_from_slice(&bytes[..SEED_LEN]);
    (checksum(seed.as_slice()) == bytes[SEED_LEN..]).then_some(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_round_trips_and_typing_slips_are_forgiven_or_noticed() {
        let seed: Seed = Zeroizing::new(rand::random());
        let code = encode(&seed);
        assert_eq!(code.split('-').count(), 11);
        assert_eq!(*decode(&code).unwrap(), *seed);
        let sloppy = code.to_lowercase().replace('-', " ").replace('0', "o");
        assert_eq!(*decode(&sloppy).unwrap(), *seed);
        // One wrong character fails the checksum (or changes nothing at all).
        let mut wrong: Vec<char> = code.chars().collect();
        wrong[0] = if wrong[0] == '2' { '3' } else { '2' };
        assert!(decode(&wrong.iter().collect::<String>()).is_none());
        assert!(decode(&code[..code.len() - 1]).is_none());
        assert!(decode("not a recovery key").is_none());
    }

    #[test]
    fn only_the_code_opens_the_key_and_a_new_key_needs_no_code() {
        let master = MasterKey::new(&[9; 32]);
        let (recovery, code) = Recovery::create(&master).unwrap();
        assert_eq!(recovery.open(&code).unwrap().bytes(), &[9; 32]);
        let (_, other) = Recovery::create(&master).unwrap();
        assert!(recovery.open(&other).is_err());

        let next = recovery.rewrap(&MasterKey::new(&[4; 32])).unwrap();
        assert_eq!(next.open(&code).unwrap().bytes(), &[4; 32]);

        // Either half being changed is noticed.
        for field in 0..2 {
            let mut damaged = recovery.clone();
            let text = match field {
                0 => &mut damaged.mlkem_ciphertext,
                _ => &mut damaged.x25519_ephemeral,
            };
            let flipped = if text.starts_with('0') { "1" } else { "0" };
            text.replace_range(0..1, flipped);
            assert!(damaged.open(&code).is_err());
        }
    }
}
