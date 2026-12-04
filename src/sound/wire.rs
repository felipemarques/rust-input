//! The datagrams of the shared sound (0.52.0): 5 ms of 48 kHz stereo 16-bit
//! sound each, sealed with ChaCha20-Poly1305 under the key of its stream,
//! which the listening computer handed to the sending one over the
//! authenticated channel of the arrangement.
//!
//! `RIS1` | stream (8 bytes) | number (4 bytes, big endian) | sealed sound
//! and its tag. The head is authenticated too, and the nonce is the stream
//! and the number: a key belongs to one stream, whose numbers only grow.
//! Since 0.56.0 the listening computer hands out a new stream at every offer,
//! so a sending computer that starts again never counts from 0 under a key
//! it used, and a number of a stream is taken once ([`Replay`]).

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};

pub(crate) const RATE: u32 = 48_000;
pub(crate) const CHANNELS: usize = 2;
/// 5 ms
pub(crate) const FRAMES: usize = 240;
/// the samples of a datagram, both channels
pub(crate) const SAMPLES: usize = FRAMES * CHANNELS;
pub(crate) const PCM_BYTES: usize = SAMPLES * 2;
const MAGIC: &[u8; 4] = b"RIS1";
const HEAD: usize = 16;
const TAG: usize = 16;
/// the size of a datagram
pub(crate) const DATAGRAM: usize = HEAD + PCM_BYTES + TAG;

/// the id of a stream, which the listening computer picks
pub(crate) type StreamId = [u8; 8];

/// what seals and opens the datagrams of one stream
pub(crate) struct Seal {
    stream: StreamId,
    key: LessSafeKey,
}

impl Seal {
    pub(crate) fn new(stream: StreamId, key: &[u8; 32]) -> Self {
        let key = UnboundKey::new(&CHACHA20_POLY1305, key).expect("a key of 32 bytes");
        Self {
            stream,
            key: LessSafeKey::new(key),
        }
    }

    fn nonce(&self, number: u32) -> Nonce {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&self.stream);
        nonce[8..].copy_from_slice(&number.to_be_bytes());
        Nonce::assume_unique_for_key(nonce)
    }

    /// the datagram `number` with `pcm` (little-endian samples)
    pub(crate) fn seal(&self, number: u32, pcm: &[u8; PCM_BYTES]) -> Vec<u8> {
        // one buffer, sealed in place: the head, the sound, then the tag
        let mut out = Vec::with_capacity(DATAGRAM);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.stream);
        out.extend_from_slice(&number.to_be_bytes());
        out.extend_from_slice(pcm);
        let (head, body) = out.split_at_mut(HEAD);
        let tag = self
            .key
            .seal_in_place_separate_tag(self.nonce(number), Aad::from(&*head), body)
            .expect("sealing a datagram");
        out.extend_from_slice(tag.as_ref());
        out
    }

    /// the number and the sound of a datagram of this stream, `None` when
    /// it is not one or was not sealed with this key
    pub(crate) fn open(&self, datagram: &[u8]) -> Option<(u32, [u8; PCM_BYTES])> {
        let (head, body) = (datagram.get(..HEAD)?, datagram.get(HEAD..)?);
        if datagram.len() != DATAGRAM || &head[..4] != MAGIC || head[4..12] != self.stream {
            return None;
        }
        let number = u32::from_be_bytes(head[12..16].try_into().ok()?);
        // opened in a buffer on the stack
        let mut sealed = [0u8; PCM_BYTES + TAG];
        sealed.copy_from_slice(body);
        let pcm = self
            .key
            .open_in_place(self.nonce(number), Aad::from(head), &mut sealed)
            .ok()?;
        Some((number, pcm.try_into().ok()?))
    }
}

/// The numbers of one stream already taken (0.56.0): the highest, and which
/// of the 64 before it. A datagram recorded on the way and sent again is
/// refused, one that only came late still plays (the window of RFC 4303).
/// Only for datagrams that opened: a forged one must not move it.
#[derive(Debug, Default)]
pub(crate) struct Replay {
    highest: Option<u32>,
    /// bit `n`: number `highest - n` was taken
    seen: u64,
}

impl Replay {
    /// whether `number` is new; it is taken
    pub(crate) fn take(&mut self, number: u32) -> bool {
        let Some(highest) = self.highest else {
            self.highest = Some(number);
            self.seen = 1;
            return true;
        };
        let ahead = number.wrapping_sub(highest);
        if ahead != 0 && ahead < u32::MAX / 2 {
            self.seen = if ahead >= 64 {
                1
            } else {
                (self.seen << ahead) | 1
            };
            self.highest = Some(number);
            return true;
        }
        let behind = highest.wrapping_sub(number);
        if behind >= 64 || self.seen & (1 << behind) != 0 {
            return false;
        }
        self.seen |= 1 << behind;
        true
    }
}

/// the stream a datagram says it belongs to
pub(crate) fn stream_of(datagram: &[u8]) -> Option<StreamId> {
    (datagram.len() == DATAGRAM && &datagram[..4] == MAGIC)
        .then(|| datagram[4..12].try_into().ok())
        .flatten()
}

/// the samples of a datagram
pub(crate) fn samples(pcm: &[u8; PCM_BYTES]) -> [i16; SAMPLES] {
    let mut out = [0i16; SAMPLES];
    for (i, pair) in pcm.as_chunks::<2>().0.iter().enumerate() {
        out[i] = i16::from_le_bytes(*pair);
    }
    out
}

/// samples as the bytes of a datagram
pub(crate) fn bytes(samples: &[i16; SAMPLES]) -> [u8; PCM_BYTES] {
    let mut out = [0u8; PCM_BYTES];
    for (i, s) in samples.iter().enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_taken_once() {
        let mut replay = Replay::default();
        assert!(replay.take(10));
        assert!(!replay.take(10), "the same again");
        assert!(replay.take(12));
        assert!(replay.take(11), "late, not yet taken");
        assert!(!replay.take(11));
        assert!(replay.take(200));
        assert!(!replay.take(12), "too far behind");
        assert!(replay.take(150), "within the window, not taken");
        // the numbers wrap
        let mut replay = Replay::default();
        assert!(replay.take(u32::MAX));
        assert!(replay.take(0));
        assert!(!replay.take(u32::MAX));
    }

    #[test]
    fn sealed_and_opened() {
        let seal = Seal::new(*b"stream01", &[7; 32]);
        let mut pcm = [0u8; PCM_BYTES];
        pcm[..4].copy_from_slice(&[1, 2, 3, 4]);
        let datagram = seal.seal(42, &pcm);
        assert_eq!(datagram.len(), DATAGRAM);
        assert_eq!(stream_of(&datagram), Some(*b"stream01"));
        assert_eq!(seal.open(&datagram), Some((42, pcm)));
        // another key, another stream, a changed byte, a changed number
        assert_eq!(Seal::new(*b"stream01", &[8; 32]).open(&datagram), None);
        assert_eq!(Seal::new(*b"stream02", &[7; 32]).open(&datagram), None);
        let mut bad = datagram.clone();
        bad[HEAD + 10] ^= 1;
        assert_eq!(seal.open(&bad), None);
        let mut renumbered = datagram;
        renumbered[15] ^= 1;
        assert_eq!(seal.open(&renumbered), None);
    }

    #[test]
    fn the_bytes_on_the_wire_stay_the_same() {
        // the same as sealing by hand, with a copy of the sound
        let seal = Seal::new(*b"stream01", &[7; 32]);
        let pcm = [3u8; PCM_BYTES];
        let datagram = seal.seal(5, &pcm);
        let mut expected = Vec::from(&datagram[..HEAD]);
        assert_eq!(&expected[..4], MAGIC);
        let mut body = pcm.to_vec();
        seal.key
            .seal_in_place_append_tag(seal.nonce(5), Aad::from(&expected[..HEAD]), &mut body)
            .unwrap();
        expected.extend_from_slice(&body);
        assert_eq!(datagram, expected);
    }

    #[test]
    fn samples_and_bytes() {
        let mut s = [0i16; SAMPLES];
        s[0] = -2;
        s[SAMPLES - 1] = 300;
        assert_eq!(samples(&bytes(&s)), s);
    }
}
