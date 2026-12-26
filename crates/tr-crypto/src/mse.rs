//! Message stream encryption between peers.
//!
//! See <https://wiki.vuze.com/w/Message_Stream_Encryption>. It hides BitTorrent traffic from
//! simple filters. It is not a secure channel.

use crypto_bigint::modular::ConstMontyForm;
use crypto_bigint::{U192, U768, const_monty_params};
use tr_base::types::Sha1Digest;

use crate::hash::sha1;
use crate::random;

/// Bytes of a public key and of the shared secret.
pub const KEY_LEN: usize = 96;
/// The specification recommends 160 bits.
pub const PRIVATE_KEY_LEN: usize = 20;

const_monty_params!(
    Prime,
    U768,
    "ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74\
     020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f1437\
     4fe1356d6d51c245e485b576625e7ec6f44c42e9a63a36210000000000090563"
);

const GENERATOR: U768 = U768::from_u8(2);

fn pow(base: &U768, private_key: &[u8; PRIVATE_KEY_LEN]) -> [u8; KEY_LEN] {
    let mut exponent = [0; 24];
    exponent[24 - PRIVATE_KEY_LEN..].copy_from_slice(private_key);
    let result = ConstMontyForm::<Prime, { U768::LIMBS }>::new(base)
        .pow(&U192::from_be_slice(&exponent))
        .retrieve();
    let mut out = [0; KEY_LEN];
    out.copy_from_slice(result.to_be_bytes().as_ref());
    out
}

/// Our half of a Diffie-Hellman key exchange. Keys are big-endian.
#[derive(Clone)]
pub struct KeyPair {
    private_key: [u8; PRIVATE_KEY_LEN],
    public_key: [u8; KEY_LEN],
}

impl KeyPair {
    #[must_use]
    pub fn random() -> Self {
        Self::from_private_key(random::bytes())
    }

    #[must_use]
    pub fn from_private_key(private_key: [u8; PRIVATE_KEY_LEN]) -> Self {
        Self {
            public_key: pow(&GENERATOR, &private_key),
            private_key,
        }
    }

    #[must_use]
    pub fn public_key(&self) -> &[u8; KEY_LEN] {
        &self.public_key
    }

    /// The secret that both sides can compute.
    #[must_use]
    pub fn shared_secret(&self, peer_public_key: &[u8; KEY_LEN]) -> [u8; KEY_LEN] {
        pow(&U768::from_be_slice(peer_public_key), &self.private_key)
    }
}

/// The RC4 stream cipher.
#[derive(Clone)]
struct Rc4 {
    state: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut state = std::array::from_fn(|i| i as u8);
        let mut j = 0_u8;
        for i in 0..256 {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, usize::from(j));
        }
        Self { state, i: 0, j: 0 }
    }

    fn next(&mut self) -> u8 {
        self.i = self.i.wrapping_add(1);
        self.j = self.j.wrapping_add(self.state[usize::from(self.i)]);
        self.state.swap(usize::from(self.i), usize::from(self.j));
        let sum = self.state[usize::from(self.i)].wrapping_add(self.state[usize::from(self.j)]);
        self.state[usize::from(sum)]
    }
}

/// Which side opened the connection. Each side uses its own key for sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Receiver,
}

/// Encrypts or decrypts one direction of a connection. Does nothing until a key is set.
#[derive(Clone, Default)]
pub struct Cipher(Option<Box<Rc4>>);

impl Cipher {
    /// The cipher for what `sender` sends.
    #[must_use]
    pub fn new(sender: Role, secret: &[u8; KEY_LEN], info_hash: &Sha1Digest) -> Self {
        let label: &[u8] = match sender {
            Role::Initiator => b"keyA",
            Role::Receiver => b"keyB",
        };
        let mut rc4 = Rc4::new(&sha1(&[label, secret, info_hash]));
        // The first bytes of RC4 output reveal information about the key.
        for _ in 0..1024 {
            rc4.next();
        }
        Self(Some(Box::new(rc4)))
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.0.is_some()
    }

    pub fn disable(&mut self) {
        self.0 = None;
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        if let Some(rc4) = &mut self.0 {
            data.iter_mut().for_each(|byte| *byte ^= rc4.next());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Rc4;

    #[test]
    fn rc4_test_vectors() {
        for (key, text, expected) in [
            (
                "Key",
                "Plaintext",
                &[0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3][..],
            ),
            ("Wiki", "pedia", &[0x10, 0x21, 0xBF, 0x04, 0x20]),
        ] {
            let mut rc4 = Rc4::new(key.as_bytes());
            let actual: Vec<u8> = text.bytes().map(|byte| byte ^ rc4.next()).collect();
            assert_eq!(expected, actual);
        }
    }
}
