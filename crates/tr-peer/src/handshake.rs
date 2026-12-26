//! The start of a connection: both sides say which torrent they want, and may agree on encryption.
//!
//! See [BEP 3](https://www.bittorrent.org/beps/bep_0003.html) for the plain handshake, and
//! [Message Stream Encryption](https://wiki.vuze.com/w/Message_Stream_Encryption) for the other
//! one. The names of its parts are used here: `A` is the side that connects and `B` the other.

use std::time::Duration;

use tr_base::types::{EncryptionMode, PeerId, Sha1Digest};
use tr_crypto::hash::sha1;
use tr_crypto::mse::{Cipher, KEY_LEN, KeyPair, Role};
use tr_crypto::random;

/// A handshake that takes longer has failed.
pub const TIMEOUT: Duration = Duration::from_secs(30);

const PROTOCOL_NAME: &[u8; 20] = b"\x13BitTorrent protocol";
const FLAGS_LEN: usize = 8;
const HASH_LEN: usize = 20;
const PEER_ID_LEN: usize = 20;
const HANDSHAKE_LEN: usize = PROTOCOL_NAME.len() + FLAGS_LEN + HASH_LEN + PEER_ID_LEN;
/// The other side may wait for our answer after this much, before it sends its peer ID.
const BEFORE_PEER_ID_LEN: usize = HANDSHAKE_LEN - PEER_ID_LEN;

/// Positions of the flags, as byte and mask.
const FLAG_EXTENSIONS: (usize, u8) = (5, 0x10);
const FLAG_FAST: (usize, u8) = (7, 0x04);
const FLAG_DHT: (usize, u8) = (7, 0x01);

const CRYPTO_PLAIN: u32 = 1;
const CRYPTO_RC4: u32 = 2;

const MAX_PADDING: usize = 512;
/// Both sides use this known text to find out whether decryption works.
const VERIFICATION: [u8; 8] = [0; 8];

/// What the handshake needs to know about a torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Torrent {
    pub info_hash: Sha1Digest,
    /// Our own ID for this torrent.
    pub peer_id: PeerId,
}

/// Finds the torrents that are running.
pub trait Torrents {
    fn find(&self, info_hash: &Sha1Digest) -> Option<Torrent>;
    /// Finds a torrent by [`obfuscate`] of its hash.
    fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<Torrent>;
    fn is_dht_enabled(&self) -> bool;
}

/// Encrypted handshakes identify a torrent in this way, so that observers do not learn which.
#[must_use]
pub fn obfuscate(info_hash: &Sha1Digest) -> Sha1Digest {
    sha1(&[b"req2", info_hash])
}

/// Decrypts what a peer sends.
#[derive(Clone, Default)]
pub struct Decryptor {
    cipher: Cipher,
    /// After this many bytes, the rest is plain.
    encrypted_len: Option<usize>,
}

impl Decryptor {
    fn new(cipher: Cipher) -> Self {
        Self { cipher, encrypted_len: None }
    }

    fn disable_after(&mut self, len: usize) {
        self.encrypted_len = Some(len);
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.cipher.is_active()
    }

    /// Decrypts data in place. All data of the stream must pass through here in order.
    pub fn apply(&mut self, data: &mut [u8]) {
        match &mut self.encrypted_len {
            None => self.cipher.apply(data),
            Some(left) => {
                let len = data.len().min(*left);
                self.cipher.apply(&mut data[..len]);
                *left -= len;
                if *left == 0 {
                    self.cipher.disable();
                }
            }
        }
    }
}

/// The result of a successful handshake.
pub struct Connected {
    pub info_hash: Sha1Digest,
    pub peer_id: PeerId,
    pub supports_dht: bool,
    /// Extension protocol (BEP 10).
    pub supports_extensions: bool,
    /// Fast extension (BEP 6).
    pub supports_fast: bool,
    pub is_encrypted: bool,
    /// For everything we send from now on.
    pub encryptor: Cipher,
    /// For everything we receive from now on, including what is left of the input.
    pub decryptor: Decryptor,
}

pub enum Progress {
    /// More input is needed.
    Pending,
    Connected(Box<Connected>),
    Failed(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    // Both sides.
    Handshake,
    PeerId,

    // The peer has connected to us.
    PublicKeyA,
    PaddingA,
    CryptoProvide,
    PaddingC,
    InitialPayload,

    // We have connected to the peer.
    PublicKeyB,
    Verification,
    CryptoSelect,
    PaddingD,
}

/// Where a step leads to.
enum Step {
    Next(State),
    NeedMore,
    Done(Box<Connected>),
    Fail(&'static str),
}

pub struct Handshake {
    mode: EncryptionMode,
    state: State,
    /// Known from the start if we connect. Otherwise the peer tells us.
    info_hash: Option<Sha1Digest>,
    keys: Option<KeyPair>,
    secret: [u8; KEY_LEN],
    encryptor: Cipher,
    decryptor: Decryptor,

    crypto_provide: u32,
    crypto_select: u32,
    /// Bytes that were skipped while looking for the end of the padding.
    skipped: usize,
    padding_len: usize,
    initial_payload_len: usize,

    has_sent_handshake: bool,
    /// The peer has answered with something meaningful.
    has_received: bool,
    flags: [u8; FLAGS_LEN],
}

fn has_flag(flags: &[u8; FLAGS_LEN], (byte, mask): (usize, u8)) -> bool {
    flags[byte] & mask != 0
}

fn xor(a: &Sha1Digest, b: &Sha1Digest) -> Sha1Digest {
    std::array::from_fn(|index| a[index] ^ b[index])
}

impl Handshake {
    /// Waits for the peer to begin.
    #[must_use]
    pub fn incoming(mode: EncryptionMode) -> Self {
        Self::new(mode, None, State::PublicKeyA)
    }

    /// Begins a handshake. Returns `None` if the torrent is not running.
    ///
    /// `output` gets what has to be sent.
    pub fn outgoing(
        mode: EncryptionMode,
        info_hash: Sha1Digest,
        torrents: &impl Torrents,
        output: &mut Vec<u8>,
    ) -> Option<Self> {
        Self::outgoing_with_keys(mode, info_hash, None, torrents, output)
    }

    fn outgoing_with_keys(
        mode: EncryptionMode,
        info_hash: Sha1Digest,
        keys: Option<KeyPair>,
        torrents: &impl Torrents,
        output: &mut Vec<u8>,
    ) -> Option<Self> {
        let mut handshake = Self::new(mode, Some(info_hash), State::Handshake);
        handshake.keys = keys;
        if mode == EncryptionMode::ClearPreferred {
            handshake.send_handshake(torrents, output).then_some(handshake)
        } else {
            handshake.send_public_key(output);
            handshake.state = State::PublicKeyB;
            Some(handshake)
        }
    }

    fn new(mode: EncryptionMode, info_hash: Option<Sha1Digest>, state: State) -> Self {
        Self {
            mode,
            state,
            info_hash,
            keys: None,
            secret: [0; KEY_LEN],
            encryptor: Cipher::default(),
            decryptor: Decryptor::default(),
            crypto_provide: 0,
            crypto_select: 0,
            skipped: 0,
            padding_len: 0,
            initial_payload_len: 0,
            has_sent_handshake: false,
            has_received: false,
            flags: [0; FLAGS_LEN],
        }
    }

    /// The torrent, as far as it is known.
    #[must_use]
    pub fn info_hash(&self) -> Option<Sha1Digest> {
        self.info_hash
    }

    /// Whether there was an answer that a peer would give.
    #[must_use]
    pub fn has_received(&self) -> bool {
        self.has_received
    }

    /// Whether the connection may have failed because the peer does not know encryption or uTP.
    #[must_use]
    pub fn is_unanswered(&self) -> bool {
        // Plain handshakes begin with another state.
        let is_plain = self.mode == EncryptionMode::ClearPreferred;
        self.state == State::PublicKeyB
            || (is_plain && self.state == State::Handshake && !self.has_received)
    }

    /// The mode for another attempt over TCP after the connection broke. `None` if there is no
    /// point in trying again.
    #[must_use]
    pub fn mode_for_retry(&self, was_utp: bool) -> Option<EncryptionMode> {
        if !self.is_unanswered() {
            None
        } else if was_utp {
            // The peer may only lack uTP.
            Some(self.mode)
        } else {
            // The peer may not know encryption.
            (self.mode == EncryptionMode::EncryptionPreferred)
                .then_some(EncryptionMode::ClearPreferred)
        }
    }

    /// Handles received data. What was used is removed from `input`.
    pub fn receive(
        &mut self,
        input: &mut Vec<u8>,
        torrents: &impl Torrents,
        output: &mut Vec<u8>,
    ) -> Progress {
        loop {
            let step = match self.state {
                State::Handshake => self.read_handshake(input, torrents, output),
                State::PeerId => self.read_peer_id(input, torrents),
                State::PublicKeyA => self.read_public_key_a(input, output),
                State::PaddingA => self.read_padding_a(input),
                State::CryptoProvide => self.read_crypto_provide(input, torrents),
                State::PaddingC => self.read_padding_c(input),
                State::InitialPayload => self.read_initial_payload(input, output),
                State::PublicKeyB => self.read_public_key_b(input, torrents, output),
                State::Verification => self.read_verification(input),
                State::CryptoSelect => self.read_crypto_select(input),
                State::PaddingD => self.read_padding_d(input),
            };
            match step {
                Step::Next(state) => self.state = state,
                Step::NeedMore => return Progress::Pending,
                Step::Done(connected) => return Progress::Connected(connected),
                Step::Fail(reason) => return Progress::Failed(reason),
            }
        }
    }

    // --- Helpers

    /// Takes and decrypts bytes. The caller has checked that there are enough.
    fn take<const N: usize>(&mut self, input: &mut Vec<u8>) -> [u8; N] {
        let mut out = [0; N];
        let len = N.min(input.len());
        out[..len].copy_from_slice(&input[..len]);
        input.drain(..len);
        self.decryptor.apply(&mut out[..len]);
        out
    }

    fn skip(&mut self, input: &mut Vec<u8>, len: usize) {
        let len = len.min(input.len());
        self.decryptor.apply(&mut input[..len]);
        input.drain(..len);
    }

    fn send(&mut self, data: &[u8], output: &mut Vec<u8>) {
        let start = output.len();
        output.extend_from_slice(data);
        self.encryptor.apply(&mut output[start..]);
    }

    fn keys(&mut self) -> &KeyPair {
        self.keys.get_or_insert_with(KeyPair::random)
    }

    /// Sends our key, and padding that hides where it ends.
    fn send_public_key(&mut self, output: &mut Vec<u8>) {
        output.extend_from_slice(self.keys().public_key());
        let start = output.len();
        output.resize(start + random::below(MAX_PADDING + 1), 0);
        random::fill(&mut output[start..]);
    }

    fn cipher(&self, sender: Role) -> Cipher {
        Cipher::new(sender, &self.secret, &self.info_hash.unwrap_or_default())
    }

    fn handshake_message(&self, torrents: &impl Torrents) -> Option<[u8; HANDSHAKE_LEN]> {
        let torrent = torrents.find(&self.info_hash?)?;
        let mut flags = [0; FLAGS_LEN];
        let dht = torrents.is_dht_enabled().then_some(FLAG_DHT);
        for (byte, mask) in [Some(FLAG_EXTENSIONS), Some(FLAG_FAST), dht].into_iter().flatten() {
            flags[byte] |= mask;
        }
        let parts: [&[u8]; 4] = [PROTOCOL_NAME, &flags, &torrent.info_hash, &torrent.peer_id];
        parts.concat().try_into().ok()
    }

    fn send_handshake(&mut self, torrents: &impl Torrents, output: &mut Vec<u8>) -> bool {
        let Some(message) = self.handshake_message(torrents) else {
            return false;
        };
        self.send(&message, output);
        self.has_sent_handshake = true;
        true
    }

    /// Reads the peer's key. Returns the next step if there is none yet.
    fn read_public_key(&mut self, input: &mut Vec<u8>) -> Option<Step> {
        if input.len() < PROTOCOL_NAME.len() {
            return Some(Step::NeedMore);
        }
        if input.starts_with(PROTOCOL_NAME) {
            return Some(Step::Next(State::Handshake));
        }
        if input.len() < KEY_LEN {
            return Some(Step::NeedMore);
        }
        self.has_received = true;
        let key = self.take(input);
        self.secret = self.keys().shared_secret(&key);
        // The peer waits for our answer now, so the rest can only be padding.
        self.skipped = input.len();
        if self.skipped > MAX_PADDING {
            return Some(Step::Fail("the padding is too long"));
        }
        input.clear();
        None
    }

    /// Skips padding until `needle` shows up, and removes it.
    fn find_end_of_padding(&mut self, input: &mut Vec<u8>, needle: &[u8]) -> Result<(), Step> {
        let found = input.windows(needle.len()).position(|window| window == needle);
        let skip = found.unwrap_or_else(|| (input.len() + 1).saturating_sub(needle.len()));
        self.skipped += skip;
        if self.skipped > MAX_PADDING {
            return Err(Step::Fail("the padding does not end"));
        }
        input.drain(..skip);
        if found.is_none() {
            return Err(Step::NeedMore);
        }
        input.drain(..needle.len());
        Ok(())
    }

    // --- The peer has connected to us

    fn read_public_key_a(&mut self, input: &mut Vec<u8>, output: &mut Vec<u8>) -> Step {
        if let Some(step) = self.read_public_key(input) {
            return step;
        }
        self.send_public_key(output);
        Step::Next(State::PaddingA)
    }

    fn read_padding_a(&mut self, input: &mut Vec<u8>) -> Step {
        let needle = sha1(&[b"req1", &self.secret]);
        match self.find_end_of_padding(input, &needle) {
            Ok(()) => Step::Next(State::CryptoProvide),
            Err(step) => step,
        }
    }

    fn read_crypto_provide(&mut self, input: &mut Vec<u8>, torrents: &impl Torrents) -> Step {
        if input.len() < HASH_LEN + VERIFICATION.len() + 4 + 2 {
            return Step::NeedMore;
        }
        let hidden = self.take(input);
        let obfuscated = xor(&hidden, &sha1(&[b"req3", &self.secret]));
        let Some(torrent) = torrents.find_obfuscated(&obfuscated) else {
            return Step::Fail("we do not have this torrent");
        };
        self.info_hash = Some(torrent.info_hash);
        self.decryptor = Decryptor::new(self.cipher(Role::Initiator));
        if self.take(input) != VERIFICATION {
            return Step::Fail("decryption does not work");
        }
        self.crypto_provide = u32::from_be_bytes(self.take(input));
        self.padding_len = usize::from(u16::from_be_bytes(self.take(input)));
        if self.padding_len > MAX_PADDING {
            return Step::Fail("the padding is too long");
        }
        Step::Next(State::PaddingC)
    }

    fn read_padding_c(&mut self, input: &mut Vec<u8>) -> Step {
        if input.len() < self.padding_len + 2 {
            return Step::NeedMore;
        }
        self.skip(input, self.padding_len);
        self.initial_payload_len = usize::from(u16::from_be_bytes(self.take(input)));
        Step::Next(State::InitialPayload)
    }

    fn read_initial_payload(&mut self, input: &[u8], output: &mut Vec<u8>) -> Step {
        if input.len() < self.initial_payload_len {
            return Step::NeedMore;
        }
        let choices: &[u32] = match self.mode {
            EncryptionMode::EncryptionRequired => &[CRYPTO_RC4],
            EncryptionMode::EncryptionPreferred => &[CRYPTO_RC4, CRYPTO_PLAIN],
            EncryptionMode::ClearPreferred => &[CRYPTO_PLAIN, CRYPTO_RC4],
        };
        let choice = choices.iter().find(|&&choice| self.crypto_provide & choice != 0);
        let Some(&choice) = choice else {
            return Step::Fail("the peer does not offer encryption that we like");
        };
        self.crypto_select = choice;
        self.encryptor = self.cipher(Role::Receiver);
        // No padding follows.
        let answer = [&VERIFICATION[..], &choice.to_be_bytes(), &[0, 0]].concat();
        self.send(&answer, output);
        if choice == CRYPTO_PLAIN {
            self.encryptor.disable();
            self.decryptor.disable_after(self.initial_payload_len);
        }
        Step::Next(State::Handshake)
    }

    // --- We have connected to the peer

    fn read_public_key_b(
        &mut self,
        input: &mut Vec<u8>,
        torrents: &impl Torrents,
        output: &mut Vec<u8>,
    ) -> Step {
        if let Some(step) = self.read_public_key(input) {
            return step;
        }
        let info_hash = self.info_hash.unwrap_or_default();
        output.extend(sha1(&[b"req1", &self.secret]));
        output.extend(xor(&obfuscate(&info_hash), &sha1(&[b"req3", &self.secret])));
        self.encryptor = self.cipher(Role::Initiator);
        self.crypto_provide = match self.mode {
            EncryptionMode::ClearPreferred => CRYPTO_RC4 | CRYPTO_PLAIN,
            _ => CRYPTO_RC4,
        };
        let Some(handshake) = self.handshake_message(torrents) else {
            return Step::Fail("the torrent has stopped");
        };
        let payload_len = u16::try_from(HANDSHAKE_LEN).unwrap_or(0);
        let message = [
            &VERIFICATION[..],
            &self.crypto_provide.to_be_bytes(),
            // No padding follows.
            &[0, 0],
            &payload_len.to_be_bytes(),
            &handshake,
        ];
        self.send(&message.concat(), output);
        self.has_sent_handshake = true;
        Step::Next(State::Verification)
    }

    fn read_verification(&mut self, input: &mut Vec<u8>) -> Step {
        let mut needle = VERIFICATION;
        let mut cipher = self.cipher(Role::Receiver);
        cipher.apply(&mut needle);
        if let Err(step) = self.find_end_of_padding(input, &needle) {
            return step;
        }
        // It has already decrypted the text that was found.
        self.decryptor = Decryptor::new(cipher);
        Step::Next(State::CryptoSelect)
    }

    fn read_crypto_select(&mut self, input: &mut Vec<u8>) -> Step {
        if input.len() < 4 + 2 {
            return Step::NeedMore;
        }
        self.crypto_select = u32::from_be_bytes(self.take(input));
        if self.crypto_select & self.crypto_provide == 0 {
            return Step::Fail("the peer chose encryption that we did not offer");
        }
        self.padding_len = usize::from(u16::from_be_bytes(self.take(input)));
        if self.padding_len > MAX_PADDING {
            return Step::Fail("the padding is too long");
        }
        Step::Next(State::PaddingD)
    }

    fn read_padding_d(&mut self, input: &mut Vec<u8>) -> Step {
        if input.len() < self.padding_len {
            return Step::NeedMore;
        }
        self.skip(input, self.padding_len);
        if self.crypto_select == CRYPTO_PLAIN {
            self.encryptor.disable();
            self.decryptor = Decryptor::default();
        }
        Step::Next(State::Handshake)
    }

    // --- Both sides

    fn read_handshake(
        &mut self,
        input: &mut Vec<u8>,
        torrents: &impl Torrents,
        output: &mut Vec<u8>,
    ) -> Step {
        if input.len() < BEFORE_PEER_ID_LEN {
            return Step::NeedMore;
        }
        // The initial payload is encrypted in any case.
        if self.initial_payload_len == 0 {
            if input.starts_with(PROTOCOL_NAME) {
                if self.mode == EncryptionMode::EncryptionRequired {
                    return Step::Fail("the peer does not encrypt");
                }
                if self.crypto_select == CRYPTO_RC4 {
                    return Step::Fail("the peer does not encrypt, although we agreed on it");
                }
            } else if self.crypto_select == CRYPTO_PLAIN {
                return Step::Fail("the peer encrypts, although we agreed not to");
            }
        }
        self.has_received = true;
        if self.take(input) != *PROTOCOL_NAME {
            return Step::Fail("the peer uses another protocol");
        }
        self.flags = self.take(input);
        let info_hash: Sha1Digest = self.take(input);
        if torrents.find(&info_hash).is_none() {
            return Step::Fail("we do not have this torrent");
        }
        if *self.info_hash.get_or_insert(info_hash) != info_hash {
            return Step::Fail("the peer names another torrent");
        }
        if !self.has_sent_handshake && !self.send_handshake(torrents, output) {
            return Step::Fail("the torrent has stopped");
        }
        Step::Next(State::PeerId)
    }

    fn read_peer_id(&mut self, input: &mut Vec<u8>, torrents: &impl Torrents) -> Step {
        if input.len() < PEER_ID_LEN {
            return Step::NeedMore;
        }
        let peer_id: PeerId = self.take(input);
        let info_hash = self.info_hash.unwrap_or_default();
        if torrents.find(&info_hash).is_some_and(|torrent| torrent.peer_id == peer_id) {
            return Step::Fail("we have connected to ourselves");
        }
        Step::Done(Box::new(Connected {
            info_hash,
            peer_id,
            supports_dht: has_flag(&self.flags, FLAG_DHT),
            supports_extensions: has_flag(&self.flags, FLAG_EXTENSIONS),
            supports_fast: has_flag(&self.flags, FLAG_FAST),
            is_encrypted: self.encryptor.is_active(),
            encryptor: std::mem::take(&mut self.encryptor),
            decryptor: std::mem::take(&mut self.decryptor),
        }))
    }
}

#[cfg(test)]
mod tests {
    use tr_crypto::encoding::{from_base64, from_hex};

    use super::EncryptionMode::{ClearPreferred, EncryptionPreferred, EncryptionRequired};
    use super::*;

    const OUR_ID: PeerId = *b"-TR420Z-aaaaaaaaaaaa";
    const PEER_ID: PeerId = *b"-UW110Q-bbbbbbbbbbbb";
    const HASH: Sha1Digest = [0x5a; 20];

    struct Fake {
        peer_id: PeerId,
        info_hash: Option<Sha1Digest>,
    }

    impl Torrents for Fake {
        fn find(&self, info_hash: &Sha1Digest) -> Option<Torrent> {
            let info_hash = self.info_hash.filter(|own| own == info_hash)?;
            Some(Torrent { info_hash, peer_id: self.peer_id })
        }

        fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<Torrent> {
            self.info_hash.filter(|own| obfuscate(own) == *hash).and_then(|own| self.find(&own))
        }

        fn is_dht_enabled(&self) -> bool {
            true
        }
    }

    fn ours(info_hash: Sha1Digest) -> Fake {
        Fake { peer_id: OUR_ID, info_hash: Some(info_hash) }
    }

    fn plain_handshake(info_hash: &Sha1Digest) -> Vec<u8> {
        [&PROTOCOL_NAME[..], &[0; 8], info_hash, &PEER_ID].concat()
    }

    fn connected(progress: Progress) -> Connected {
        match progress {
            Progress::Connected(connected) => *connected,
            Progress::Pending => unreachable!("still pending"),
            Progress::Failed(reason) => unreachable!("failed: {reason}"),
        }
    }

    fn failure(progress: Progress) -> &'static str {
        match progress {
            Progress::Failed(reason) => reason,
            _ => unreachable!("not failed"),
        }
    }

    /// Lets both sides talk until they are done. Data arrives in pieces of `chunk` bytes.
    fn converse(
        a_mode: EncryptionMode,
        b_mode: EncryptionMode,
        chunk: usize,
    ) -> Result<(Connected, Connected), &'static str> {
        let a_torrents = ours(HASH);
        let b_torrents = Fake { peer_id: PEER_ID, info_hash: Some(HASH) };
        let (mut to_a, mut to_b) = (Vec::new(), Vec::new());
        let mut a =
            Handshake::outgoing(a_mode, HASH, &a_torrents, &mut to_b).expect("a running torrent");
        let mut b = Handshake::incoming(b_mode);
        let (mut a_input, mut b_input) = (Vec::new(), Vec::new());
        let (mut a_done, mut b_done) = (None, None);
        while a_done.is_none() || b_done.is_none() {
            assert!(!to_a.is_empty() || !to_b.is_empty(), "both sides wait");
            b_input.extend(to_b.drain(..chunk.min(to_b.len())));
            if b_done.is_none() {
                match b.receive(&mut b_input, &b_torrents, &mut to_a) {
                    Progress::Connected(connected) => b_done = Some(*connected),
                    Progress::Failed(reason) => return Err(reason),
                    Progress::Pending => {}
                }
            }
            a_input.extend(to_a.drain(..chunk.min(to_a.len())));
            if a_done.is_none() {
                match a.receive(&mut a_input, &a_torrents, &mut to_b) {
                    Progress::Connected(connected) => a_done = Some(*connected),
                    Progress::Failed(reason) => return Err(reason),
                    Progress::Pending => {}
                }
            }
        }
        assert!(a_input.is_empty() && b_input.is_empty());
        Ok((a_done.expect("connected"), b_done.expect("connected")))
    }

    #[test]
    fn all_modes_work_together() {
        for (a_mode, b_mode, is_encrypted) in [
            (ClearPreferred, ClearPreferred, false),
            (ClearPreferred, EncryptionPreferred, false),
            (EncryptionPreferred, ClearPreferred, true),
            (EncryptionPreferred, EncryptionPreferred, true),
            (EncryptionRequired, ClearPreferred, true),
            (EncryptionRequired, EncryptionRequired, true),
        ] {
            for chunk in [1, 7, 10_000] {
                let (mut a, mut b) = converse(a_mode, b_mode, chunk).expect("connected");
                assert_eq!((a.is_encrypted, b.is_encrypted), (is_encrypted, is_encrypted));
                assert_eq!((a.peer_id, b.peer_id), (PEER_ID, OUR_ID));
                assert_eq!((a.info_hash, b.info_hash), (HASH, HASH));
                for side in [&a, &b] {
                    assert!(side.supports_dht && side.supports_extensions && side.supports_fast);
                }
                for (from, to) in
                    [(&mut a.encryptor, &mut b.decryptor), (&mut b.encryptor, &mut a.decryptor)]
                {
                    let mut data = *b"some data";
                    from.apply(&mut data);
                    assert_eq!(data != *b"some data", is_encrypted);
                    to.apply(&mut data);
                    assert_eq!(data, *b"some data");
                }
            }
        }
    }

    #[test]
    fn plain_peers_are_refused_if_encryption_is_required() {
        let result = converse(ClearPreferred, EncryptionRequired, 10_000);
        assert_eq!(result.err(), Some("the peer does not encrypt"));
    }

    #[test]
    fn plain_handshakes() {
        let mut output = Vec::new();
        let mut incoming = Handshake::incoming(ClearPreferred);
        let mut input = plain_handshake(&HASH);
        input.extend(b"rest");
        let result = connected(incoming.receive(&mut input, &ours(HASH), &mut output));
        assert_eq!((result.info_hash, result.peer_id), (HASH, PEER_ID));
        assert!(!result.supports_dht && !result.supports_extensions && !result.supports_fast);
        assert_eq!(input, b"rest");
        let flags = [0, 0, 0, 0, 0, 0x10, 0, 0x05];
        assert_eq!(output, [&PROTOCOL_NAME[..], &flags, &HASH, &OUR_ID].concat());

        let mut incoming = Handshake::incoming(ClearPreferred);
        let mut input = plain_handshake(&[1; 20]);
        let reason = failure(incoming.receive(&mut input, &ours(HASH), &mut Vec::new()));
        assert_eq!(reason, "we do not have this torrent");
        assert!(incoming.has_received());
    }

    #[test]
    fn we_answer_before_the_peer_id_arrives() {
        let mut output = Vec::new();
        let mut incoming = Handshake::incoming(ClearPreferred);
        let mut input = plain_handshake(&HASH);
        input.truncate(BEFORE_PEER_ID_LEN);
        let progress = incoming.receive(&mut input, &ours(HASH), &mut output);
        assert!(matches!(progress, Progress::Pending));
        assert_eq!(output.len(), HANDSHAKE_LEN);
    }

    #[test]
    fn connections_to_ourselves_are_closed() {
        let mut incoming = Handshake::incoming(ClearPreferred);
        let torrents = Fake { peer_id: PEER_ID, info_hash: Some(HASH) };
        let progress = incoming.receive(&mut plain_handshake(&HASH), &torrents, &mut Vec::new());
        assert_eq!(failure(progress), "we have connected to ourselves");
    }

    // The next two replay connections with real peers.

    const UBUNTU: &str = "2c6b6858d61da9543d4231a71db4b1c9264b0685";
    const OUR_KEY: &[u8] = b"0EYKCwBWQ4Dg9kX3c5xxjVtBDKw=";

    fn our_keys() -> KeyPair {
        KeyPair::from_private_key(from_base64(OUR_KEY).try_into().expect("20 bytes"))
    }

    #[test]
    fn a_recorded_incoming_connection() {
        let info_hash = from_hex(UBUNTU).expect("valid");
        for (torrents, is_known) in
            [(ours(info_hash), true), (Fake { peer_id: OUR_ID, info_hash: None }, false)]
        {
            let mut handshake = Handshake::incoming(ClearPreferred);
            handshake.keys = Some(our_keys());
            let mut output = Vec::new();
            let mut input = from_base64(
                b"svkySIFcCsrDTeHjPt516UFbsoR+5vfbe5/m6stE7u5JLZ10kJ19NmP64E10qInn78sCrJgjw1yEHH\
                  wrzOcKiRlYvcMotzJMe+SjrFUnaw3KBfn2bcKBhxb/sfM9J7nJ",
            );
            let progress = handshake.receive(&mut input, &torrents, &mut output);
            assert!(matches!(progress, Progress::Pending));
            assert!(output.len() >= KEY_LEN);

            let mut input = from_base64(
                b"ICAgICAgICAgIKdr4jIBZ4xFfO4xNiRV7Gl2azTSuTFuu06NU1WyRPif018JYeVGwrTPstEPu3V5lm\
                  zjtMGVLaL5EErlpJ93Xrz+ea6EIQEUZA+D4jKaV/to9NVi04/1W1A2PHgg+I9puac/i9BsFPcjdQeo\
                  VtU73lNCbTDQgTieyjDWmwo=",
            );
            let progress = handshake.receive(&mut input, &torrents, &mut output);
            if is_known {
                let result = connected(progress);
                assert_eq!(result.peer_id, *b"-TR300Z-w4bd4mkebkbi");
                assert_eq!(result.info_hash, info_hash);
            } else {
                assert_eq!(failure(progress), "we do not have this torrent");
                assert!(handshake.has_received());
            }
        }
    }

    #[test]
    fn a_recorded_outgoing_connection() {
        let info_hash = from_hex(UBUNTU).expect("valid");
        let torrents = ours(info_hash);
        let mut output = Vec::new();
        let keys = Some(our_keys());
        let mut handshake = Handshake::outgoing_with_keys(
            EncryptionPreferred,
            info_hash,
            keys,
            &torrents,
            &mut output,
        )
        .expect("a running torrent");
        assert!(output.len() >= KEY_LEN);
        output.clear();

        let mut input = from_base64(
            b"Sfgoq/nrQfD4Iwirfk+uhOmQMOC/QwK/vYiOact1NF9TpWXms3cvlKEKxs0VUmnmytRh9bh4Lcs1bswlC6R\
              05XrJGzLhZqAqcLUUAR1VTLA5oKSjR1038zFbhnc71jql",
        );
        assert!(matches!(handshake.receive(&mut input, &torrents, &mut output), Progress::Pending));
        assert_eq!(output[..20], from_base64(b"mbpZFBwdi4U1snVvboN3sMEpNmU="));

        let mut input = from_base64(
            b"paZ3steQoTE58dNkLfvPJdGfTli1FCa1FcvjqCGkzEigwxVTo7o9MviInBNGZzetXtP0f4PgD0SubXoMNEi\
              2dza/PsuA5e+7GcnNeNT0fcbw49HWtXgL3wb18sg3puL1I6oi1DQhFfCg1xDDwj2AEKA2cy7zMjhLSTP4n9\
              KNFDfPElrbdZI0Q/FDb1JVyHzNGLJyYSgOnye/+IHiu/lqNmonH2ixTshuSBCW04PTkGGwxxWqFcw9MWNA8\
              fidJaKjPgs6z4/FKXlyHGw+6Sa091zxAmxUNdnAmOS1uUcplSMfEz9Goxok8aLtS+w2xg+eEmIFf+KhW2n0\
              bFqfQDvmAyXKLhXf44lTfq95aMb309APR/Q0QDEdK2SqUKV2dWQIQLgDlxhxSL7cPMHenT8m3rufi6Edkvd\
              PyKcB1iI2zW8qUGbgPYZ+CXxTFjz/UxvxNdZaAePjJKz9tlO9ns4y+YqXe+ABBD9P7vMBo9bdpF4TQ/TjX2\
              rAPqWNucvBjNODNAe/tMSprBz+7Z7cECwBmQEx/N6zsWkjt/qP0XYikCQLBsTCFNPLHAXOVTpqwJo3mKyza\
              RZ6V1bmrx+Yn++PdMzArtwxJxvYaW2G4l/eU/hFHEWzOqUgr6908KtU",
        );
        let result = connected(handshake.receive(&mut input, &torrents, &mut output));
        assert_eq!(result.peer_id, *b"-qB4250-scysDI_JuVN3");
        assert!(result.is_encrypted);
    }

    #[test]
    fn unanswered_handshakes_are_tried_differently() {
        let start =
            |mode| Handshake::outgoing(mode, HASH, &ours(HASH), &mut Vec::new()).expect("running");
        assert_eq!(start(EncryptionRequired).mode_for_retry(true), Some(EncryptionRequired));
        assert_eq!(start(EncryptionRequired).mode_for_retry(false), None);
        assert_eq!(start(EncryptionPreferred).mode_for_retry(false), Some(ClearPreferred));
        assert_eq!(start(ClearPreferred).mode_for_retry(false), None);
    }

    #[test]
    fn garbage_fails_instead_of_filling_the_memory() {
        let mut handshake = Handshake::incoming(EncryptionPreferred);
        let mut input = vec![7; KEY_LEN];
        let torrents = ours(HASH);
        assert!(matches!(
            handshake.receive(&mut input, &torrents, &mut Vec::new()),
            Progress::Pending
        ));
        let mut input = vec![7; 2000];
        let reason = failure(handshake.receive(&mut input, &torrents, &mut Vec::new()));
        assert_eq!(reason, "the padding does not end");
    }
}
