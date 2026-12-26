//! Buffers and encryption for the data that is exchanged with a peer.

use std::collections::VecDeque;

use tr_crypto::mse::Cipher;

use crate::handshake::Decryptor;

/// Bytes that are added at the end and removed from the start.
#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    /// Everything before this was removed already.
    start: usize,
}

impl Buffer {
    fn data(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    fn len(&self) -> usize {
        self.bytes.len() - self.start
    }

    fn remove(&mut self, len: usize) {
        self.start = self.bytes.len().min(self.start + len);
        if self.start == self.bytes.len() {
            self.bytes.clear();
            self.start = 0;
        }
    }

    /// Adds data, and returns it for changes in place.
    fn add(&mut self, data: &[u8]) -> &mut [u8] {
        // Moving the rest only when it is the smaller part keeps the cost in proportion.
        if self.start > self.len() {
            self.bytes.drain(..self.start);
            self.start = 0;
        }
        let end = self.bytes.len();
        self.bytes.extend_from_slice(data);
        &mut self.bytes[end..]
    }
}

struct Segment {
    len: usize,
    is_piece_data: bool,
}

/// How much of the sent data was of which kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    pub messages: usize,
    pub piece_data: usize,
}

/// Both directions of a connection, after the handshake.
#[derive(Default)]
pub struct Stream {
    input: Buffer,
    decryptor: Decryptor,
    output: Buffer,
    /// The parts of the output, in order.
    segments: VecDeque<Segment>,
    encryptor: Cipher,
}

impl Stream {
    /// Continues after a handshake. `input` is what it left, and `output` what is not sent yet.
    #[must_use]
    pub fn new(encryptor: Cipher, decryptor: Decryptor, input: &[u8], output: &[u8]) -> Self {
        let mut stream = Self { encryptor, decryptor, ..Self::default() };
        stream.receive(input);
        if !output.is_empty() {
            // The handshake has encrypted its own messages.
            stream.output.add(output);
            stream.segments.push_back(Segment { len: output.len(), is_piece_data: false });
        }
        stream
    }

    /// Takes data from the network.
    pub fn receive(&mut self, data: &[u8]) {
        self.decryptor.apply(self.input.add(data));
    }

    /// What was received and not removed yet.
    #[must_use]
    pub fn input(&self) -> &[u8] {
        self.input.data()
    }

    pub fn remove_input(&mut self, len: usize) {
        self.input.remove(len);
    }

    pub fn send(&mut self, message: &[u8], is_piece_data: bool) {
        self.encryptor.apply(self.output.add(message));
        match self.segments.back_mut() {
            Some(last) if last.is_piece_data == is_piece_data => last.len += message.len(),
            _ => self.segments.push_back(Segment { len: message.len(), is_piece_data }),
        }
    }

    /// What has to be sent.
    #[must_use]
    pub fn output(&self) -> &[u8] {
        self.output.data()
    }

    /// The length of the messages in front of the first piece data.
    #[must_use]
    pub fn leading_messages_len(&self) -> usize {
        self.segments.front().filter(|first| !first.is_piece_data).map_or(0, |first| first.len)
    }

    /// Removes data that was sent.
    pub fn remove_output(&mut self, len: usize) -> Sent {
        self.output.remove(len);
        let mut sent = Sent::default();
        let mut left = len;
        while let Some(first) = self.segments.front_mut().filter(|_| left > 0) {
            let part = first.len.min(left);
            let total = if first.is_piece_data { &mut sent.piece_data } else { &mut sent.messages };
            *total += part;
            left -= part;
            first.len -= part;
            if first.len == 0 {
                self.segments.pop_front();
            }
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use tr_crypto::mse::{KEY_LEN, Role};

    use super::*;

    #[test]
    fn buffers_keep_the_order() {
        let mut buffer = Buffer::default();
        let mut expected = VecDeque::new();
        for round in 0..200_usize {
            let data: Vec<u8> = (0..round % 37).map(|i| u8::try_from(i).expect("small")).collect();
            buffer.add(&data);
            expected.extend(data);
            let len = (round % 23).min(expected.len());
            buffer.remove(len);
            expected.drain(..len);
            assert_eq!(buffer.data(), expected.make_contiguous());
        }
        assert!(buffer.bytes.len() < 4 * buffer.len() + 100);
    }

    #[test]
    fn kinds_of_sent_data_are_told_apart() {
        let mut stream = Stream::new(Cipher::default(), Decryptor::default(), b"", b"hello");
        stream.send(b"abc", false);
        stream.send(b"0123456789", true);
        stream.send(b"def", false);
        assert_eq!(stream.leading_messages_len(), 8);
        assert_eq!(stream.output(), b"helloabc0123456789def");
        assert_eq!(stream.remove_output(10), Sent { messages: 8, piece_data: 2 });
        assert_eq!(stream.leading_messages_len(), 0);
        assert_eq!(stream.remove_output(11), Sent { messages: 3, piece_data: 8 });
        assert_eq!(stream.output(), b"");
    }

    #[test]
    fn both_directions_are_encrypted() {
        let cipher = || Cipher::new(Role::Initiator, &[7; KEY_LEN], &[1; 20]);
        let mut sender = Stream::new(cipher(), Decryptor::default(), b"", b"");
        sender.send(b"some", false);
        sender.send(b"thing", true);
        assert_ne!(sender.output(), b"something");

        let mut plain = sender.output().to_vec();
        cipher().apply(&mut plain);
        assert_eq!(plain, b"something");
    }
}
