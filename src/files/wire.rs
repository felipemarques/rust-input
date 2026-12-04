//! Frames of the file channel.
//!
//! Every frame is a type byte, a big endian u32 payload length and the
//! payload. Both sides start with [`MAGIC`], so a peer speaking something else
//! is recognized right away.

use std::io;

use rustinput_ipc::LeftOut;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// sent by both sides before the first frame: "RustInput Files", version 1
pub(crate) const MAGIC: [u8; 4] = *b"RIF1";

/// payload of one data frame
pub(crate) const CHUNK_SIZE: usize = 256 * 1024;

/// largest accepted frame, offers of many files are the largest ones
const MAX_FRAME_SIZE: usize = 64 * 1024 * 1024;
/// The items an offer may hold, and the ones it may say did not come
/// (0.58.0). A frame of 64 MiB fits about 1.8 million small entries, and the
/// receiving side does work for each.
pub(crate) const MAX_ENTRIES: usize = 1_000_000;
pub(crate) const MAX_LEFT_OUT: usize = 10_000;
/// the last modification time an offer may carry: the end of the year 9999
/// (a larger one does not fit a `SystemTime` on every system)
pub(crate) const MAX_MODIFIED: u64 = 253_402_300_799;
/// the characters kept of a text the other side sends (a reason, a why)
const MAX_TEXT: usize = 1000;

/// The total size of `entries`; `None` when it does not fit in 64 bits.
/// Summed without checking, two entries of 2^63 bytes added up to 0 and got
/// past the check of the free space.
pub(crate) fn total(entries: &[Entry]) -> Option<u64> {
    entries
        .iter()
        .try_fold(0u64, |sum, e| sum.checked_add(e.size))
}

/// the entries of an offer that this side takes: not too many, sizes that
/// add up
fn offered(entries: Vec<Entry>) -> io::Result<Vec<Entry>> {
    if entries.len() > MAX_ENTRIES {
        return Err(invalid(format!("an offer of {} items", entries.len())));
    }
    // the sender never offers nothing; an empty one would only leave an
    // empty folder behind
    if entries.is_empty() {
        return Err(invalid("an empty offer"));
    }
    if total(&entries).is_none() {
        return Err(invalid("an offer whose sizes do not add up"));
    }
    if entries
        .iter()
        .any(|e| e.modified.is_some_and(|m| m > MAX_MODIFIED))
    {
        return Err(invalid("an offer with a modification time out of range"));
    }
    Ok(entries)
}

/// what the other side says was left out, capped and as it can be shown
fn clean_left_out(items: Vec<LeftOut>) -> Vec<LeftOut> {
    items
        .into_iter()
        .take(MAX_LEFT_OUT)
        .map(|l| LeftOut {
            path: text(&l.path),
            why: text(&l.why),
            detail: text(&l.detail),
        })
        .collect()
}

/// a text of the other side, as it can be logged and shown
fn text(text: &str) -> String {
    rustinput_ipc::plain_text(text, MAX_TEXT)
}

const OFFER: u8 = 1;
const ACCEPT: u8 = 2;
const DECLINE: u8 = 3;
const DATA: u8 = 4;
const CANCEL: u8 = 5;
const COMPLETE: u8 = 6;
const ABORT: u8 = 7;
// only to peers that announced `CAP_FILE_RESUME`
const OFFER_RESUMABLE: u8 = 8;
const ACCEPT_AT: u8 = 9;
const START: u8 = 10;
const SKIP: u8 = 11;

/// length of [`Position::tail`]: a SHA-256
pub(crate) const TAIL_HASH: usize = 32;

/// a file or folder of a transfer
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// path inside the transfer, components separated by `/`; the first
    /// component is one of the items that were copied
    pub(crate) path: String,
    pub(crate) dir: bool,
    /// size in bytes, 0 for folders
    pub(crate) size: u64,
    /// modification time in seconds since the Unix epoch
    pub(crate) modified: Option<u64>,
}

/// Where a resumable transfer goes on: the receiver has every file before
/// the `file`-th (counting files only, not folders) and the first `offset`
/// bytes of that one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Position {
    pub(crate) file: u32,
    pub(crate) offset: u64,
    /// SHA-256 of the last bytes before `offset` (up to
    /// [`super::store::TAIL`]), for the sender to check that they are still
    /// those of its file; zeros when `offset` is 0
    pub(crate) tail: [u8; TAIL_HASH],
}

/// the payload of [`Frame::OfferResumable`]
#[derive(Serialize, Deserialize)]
struct Resumable {
    key: String,
    entries: Vec<Entry>,
    #[serde(default)]
    continued: bool,
    #[serde(default)]
    automatic: bool,
    #[serde(default)]
    left_out: Vec<LeftOut>,
}

/// the payload of [`Frame::Skip`]
#[derive(Serialize, Deserialize)]
struct Skipped {
    file: u32,
    why: String,
    #[serde(default)]
    detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Frame {
    /// the sender proposes a transfer of `entries`
    Offer { id: u32, entries: Vec<Entry> },
    /// the receiver wants the data
    Accept { id: u32 },
    /// the receiver does not want the transfer
    Decline { id: u32, reason: String },
    /// the next bytes of the transfer: the contents of the files of the offer,
    /// in order, a chunk never spans two files
    Data { id: u32, bytes: Vec<u8> },
    /// the sender abandons the transfer; also its answer to [`Frame::Abort`]
    Cancel { id: u32 },
    /// the receiver has everything
    Complete { id: u32 },
    /// the receiver abandons the transfer, the sender answers with
    /// [`Frame::Cancel`] once it stopped sending
    Abort { id: u32 },
    /// like [`Frame::Offer`], for a transfer that goes on where it stopped
    /// when the connection is lost: `key` is the same every time these
    /// files are offered by this sender, so the receiver finds what it kept
    OfferResumable {
        id: u32,
        key: String,
        entries: Vec<Entry>,
        /// offered again by itself, after its connection was lost (not
        /// sent again by the user)
        continued: bool,
        /// sent by itself, because the files were copied when the pointer
        /// moved to the receiver (0.38.0): large ones ask the user there
        automatic: bool,
        /// what was copied but is not sent, and why (0.39.0)
        left_out: Vec<LeftOut>,
    },
    /// the answer to [`Frame::OfferResumable`]: the receiver wants the data
    /// from `at` on (the start, for a new transfer)
    AcceptAt { id: u32, at: Position },
    /// the sender begins the data at the `file`-th file, `offset` bytes into
    /// it: the position of [`Frame::AcceptAt`], or the start of that file
    /// when what the receiver has of it is not what the sender has
    Start { id: u32, file: u32, offset: u64 },
    /// The `file`-th file is not sent after all (it changed, went away or
    /// can not be read, `why` and `detail` as in [`LeftOut`]): the receiver
    /// removes what it has of it, and the data goes on with the next file
    /// (0.39.0, only in resumable transfers).
    Skip {
        id: u32,
        file: u32,
        why: String,
        detail: String,
    },
}

impl Frame {
    pub(crate) fn id(&self) -> u32 {
        match self {
            Frame::Offer { id, .. }
            | Frame::Accept { id }
            | Frame::Decline { id, .. }
            | Frame::Data { id, .. }
            | Frame::Cancel { id }
            | Frame::Complete { id }
            | Frame::Abort { id }
            | Frame::OfferResumable { id, .. }
            | Frame::AcceptAt { id, .. }
            | Frame::Start { id, .. }
            | Frame::Skip { id, .. } => *id,
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) async fn write_magic<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    writer.write_all(&MAGIC).await?;
    writer.flush().await
}

/// the first four bytes of a connection on the TCP port: [`MAGIC`] for the
/// file channel, [`crate::pairing::MAGIC`] for pairing
pub(crate) async fn read_any_magic<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<[u8; 4]> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic).await?;
    Ok(magic)
}

pub(crate) async fn read_magic<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<()> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic).await?;
    if magic != MAGIC {
        return Err(invalid("not a RustInput file channel"));
    }
    Ok(())
}

pub(crate) async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> io::Result<()> {
    let (kind, rest): (u8, Vec<u8>) = match frame {
        Frame::Offer { entries, .. } => (OFFER, serde_json::to_vec(entries)?),
        Frame::Accept { .. } => (ACCEPT, vec![]),
        Frame::Decline { reason, .. } => (DECLINE, reason.as_bytes().to_vec()),
        Frame::Data { .. } => (DATA, vec![]),
        Frame::Cancel { .. } => (CANCEL, vec![]),
        Frame::Complete { .. } => (COMPLETE, vec![]),
        Frame::Abort { .. } => (ABORT, vec![]),
        Frame::OfferResumable {
            key,
            entries,
            continued,
            automatic,
            left_out,
            ..
        } => (
            OFFER_RESUMABLE,
            serde_json::to_vec(&Resumable {
                key: key.clone(),
                entries: entries.clone(),
                continued: *continued,
                automatic: *automatic,
                left_out: left_out.clone(),
            })?,
        ),
        Frame::Skip {
            file, why, detail, ..
        } => (
            SKIP,
            serde_json::to_vec(&Skipped {
                file: *file,
                why: why.clone(),
                detail: detail.clone(),
            })?,
        ),
        Frame::AcceptAt { at, .. } => {
            let mut payload = Vec::with_capacity(12 + TAIL_HASH);
            payload.extend_from_slice(&at.file.to_be_bytes());
            payload.extend_from_slice(&at.offset.to_be_bytes());
            payload.extend_from_slice(&at.tail);
            (ACCEPT_AT, payload)
        }
        Frame::Start { file, offset, .. } => {
            let mut payload = Vec::with_capacity(12);
            payload.extend_from_slice(&file.to_be_bytes());
            payload.extend_from_slice(&offset.to_be_bytes());
            (START, payload)
        }
    };
    // data frames are written without copying their bytes
    let data: &[u8] = match frame {
        Frame::Data { bytes, .. } => bytes,
        _ => &rest,
    };
    let length = 4 + data.len();
    if length > MAX_FRAME_SIZE {
        return Err(invalid(format!("frame of {length} bytes is too large")));
    }
    let mut header = [0; 9];
    header[0] = kind;
    header[1..5].copy_from_slice(&(length as u32).to_be_bytes());
    header[5..9].copy_from_slice(&frame.id().to_be_bytes());
    writer.write_all(&header).await?;
    writer.write_all(data).await?;
    Ok(())
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Frame> {
    let mut header = [0; 5];
    reader.read_exact(&mut header).await?;
    let kind = header[0];
    let length = u32::from_be_bytes(header[1..5].try_into().expect("4 bytes")) as usize;
    if !(4..=MAX_FRAME_SIZE).contains(&length) {
        return Err(invalid(format!("invalid frame length {length}")));
    }
    // the id first, then the rest straight into its own buffer: no second
    // allocation and copy for the (large) data frames
    let mut id = [0; 4];
    reader.read_exact(&mut id).await?;
    let id = u32::from_be_bytes(id);
    let rest_length = length - 4;
    let mut rest = Vec::with_capacity(rest_length);
    let read = (&mut *reader)
        .take(rest_length as u64)
        .read_to_end(&mut rest)
        .await?;
    if read != rest_length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let frame = match kind {
        OFFER => Frame::Offer {
            id,
            entries: offered(
                serde_json::from_slice(&rest)
                    .map_err(|e| invalid(format!("invalid offer: {e}")))?,
            )?,
        },
        ACCEPT => Frame::Accept { id },
        DECLINE => Frame::Decline {
            id,
            reason: text(&String::from_utf8_lossy(&rest)),
        },
        DATA => Frame::Data { id, bytes: rest },
        CANCEL => Frame::Cancel { id },
        COMPLETE => Frame::Complete { id },
        ABORT => Frame::Abort { id },
        OFFER_RESUMABLE => {
            let Resumable {
                key,
                entries,
                continued,
                automatic,
                left_out,
            } = serde_json::from_slice(&rest)
                .map_err(|e| invalid(format!("invalid offer: {e}")))?;
            if key.is_empty() || key.len() > 128 {
                return Err(invalid("invalid key of a resumable offer"));
            }
            let left_out = clean_left_out(left_out);
            Frame::OfferResumable {
                id,
                key,
                entries: offered(entries)?,
                continued,
                automatic,
                left_out,
            }
        }
        SKIP => {
            let Skipped { file, why, detail } =
                serde_json::from_slice(&rest).map_err(|e| invalid(format!("invalid skip: {e}")))?;
            Frame::Skip {
                id,
                file,
                why: text(&why),
                detail: text(&detail),
            }
        }
        ACCEPT_AT => {
            if rest.len() != 12 + TAIL_HASH {
                return Err(invalid("invalid position"));
            }
            Frame::AcceptAt {
                id,
                at: Position {
                    file: u32::from_be_bytes(rest[..4].try_into().expect("4 bytes")),
                    offset: u64::from_be_bytes(rest[4..12].try_into().expect("8 bytes")),
                    tail: rest[12..].try_into().expect("hash"),
                },
            }
        }
        START => {
            if rest.len() != 12 {
                return Err(invalid("invalid start"));
            }
            Frame::Start {
                id,
                file: u32::from_be_bytes(rest[..4].try_into().expect("4 bytes")),
                offset: u64::from_be_bytes(rest[4..12].try_into().expect("8 bytes")),
            }
        }
        _ => return Err(invalid(format!("unknown frame type {kind}"))),
    };
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn roundtrip(frame: Frame) -> Frame {
        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        write_frame(&mut a, &frame).await.expect("write");
        read_frame(&mut b).await.expect("read")
    }

    #[tokio::test]
    async fn offers_out_of_range_or_empty_are_refused() {
        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        let mut late = file("a", 1);
        late.modified = Some(u64::MAX);
        write_frame(
            &mut a,
            &Frame::Offer {
                id: 1,
                entries: vec![late],
            },
        )
        .await
        .unwrap();
        assert!(read_frame(&mut b).await.is_err());
        write_frame(
            &mut a,
            &Frame::Offer {
                id: 2,
                entries: vec![],
            },
        )
        .await
        .unwrap();
        assert!(read_frame(&mut b).await.is_err());
        let mut ok = file("a", 1);
        ok.modified = Some(MAX_MODIFIED);
        let frame = Frame::Offer {
            id: 3,
            entries: vec![ok],
        };
        assert_eq!(roundtrip(frame.clone()).await, frame);
    }

    #[tokio::test]
    async fn texts_of_left_out_and_skip_are_cleaned() {
        let long = "x\u{202e}y".repeat(5000);
        let frame = Frame::Skip {
            id: 1,
            file: 0,
            why: "gone".into(),
            detail: long.clone(),
        };
        let Frame::Skip { detail, .. } = roundtrip(frame).await else {
            panic!("not a skip");
        };
        assert_eq!(detail.chars().count(), MAX_TEXT);
        assert!(!detail.contains('\u{202e}'));
        let frame = Frame::OfferResumable {
            id: 2,
            key: "k".into(),
            entries: vec![file("a", 1)],
            continued: false,
            automatic: false,
            left_out: vec![LeftOut::new(long.clone(), "link", long)],
        };
        let Frame::OfferResumable { left_out, .. } = roundtrip(frame).await else {
            panic!("not an offer");
        };
        assert_eq!(left_out[0].path.chars().count(), MAX_TEXT);
        assert_eq!(left_out[0].detail.chars().count(), MAX_TEXT);
    }

    fn file(path: &str, size: u64) -> Entry {
        Entry {
            path: path.into(),
            dir: false,
            size,
            modified: None,
        }
    }

    #[tokio::test]
    async fn data_frames_round_trip_and_truncated_ones_fail() {
        for size in [0, 1, 4096, 256 * 1024] {
            let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let frame = Frame::Data {
                id: 0x0102_0304,
                bytes: bytes.clone(),
            };
            assert_eq!(roundtrip(frame.clone()).await, frame);
        }
        // the length says more than arrives
        let (mut a, mut b) = tokio::io::duplex(1024);
        let mut raw = vec![DATA];
        raw.extend_from_slice(&10u32.to_be_bytes());
        raw.extend_from_slice(&7u32.to_be_bytes());
        raw.extend_from_slice(b"ab");
        a.write_all(&raw).await.unwrap();
        drop(a);
        let e = read_frame(&mut b).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn an_offer_whose_sizes_do_not_add_up_is_refused() {
        // two of 2^63 bytes added up to 0 without checking
        let lying = vec![file("a", 1 << 63), file("b", 1 << 63)];
        assert_eq!(total(&lying), None);
        assert_eq!(total(&[file("a", 1), file("b", 2)]), Some(3));
        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        write_frame(
            &mut a,
            &Frame::Offer {
                id: 1,
                entries: lying,
            },
        )
        .await
        .expect("write");
        assert!(read_frame(&mut b).await.is_err());
    }

    #[tokio::test]
    async fn texts_of_the_other_side_are_plain() {
        let decline = Frame::Decline {
            id: 1,
            reason: "no\n[INFO] fake line \u{202e}".into(),
        };
        match roundtrip(decline).await {
            Frame::Decline { reason, .. } => assert_eq!(reason, "no[INFO] fake line"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn frames_roundtrip() {
        let entries = vec![
            Entry {
                path: "Fotos".into(),
                dir: true,
                size: 0,
                modified: Some(1_700_000_000),
            },
            Entry {
                path: "Fotos/praia ç.jpg".into(),
                dir: false,
                size: 123_456,
                modified: None,
            },
        ];
        for frame in [
            Frame::Offer { id: 7, entries },
            Frame::Accept { id: 7 },
            Frame::Decline {
                id: 7,
                reason: "sem espaço".into(),
            },
            Frame::Data {
                id: u32::MAX,
                bytes: vec![0xab; CHUNK_SIZE],
            },
            Frame::Data {
                id: 1,
                bytes: vec![],
            },
            Frame::Cancel { id: 7 },
            Frame::Complete { id: 7 },
            Frame::Abort { id: 7 },
            Frame::OfferResumable {
                id: 8,
                key: "ab".repeat(32),
                entries: vec![Entry {
                    path: "grande.iso".into(),
                    dir: false,
                    size: 5_000_000_000,
                    modified: Some(1_700_000_000),
                }],
                continued: true,
                automatic: true,
                left_out: vec![LeftOut::new("Pasta/link", "link", "")],
            },
            Frame::Skip {
                id: 8,
                file: 2,
                why: "changed".into(),
                detail: String::new(),
            },
            Frame::AcceptAt {
                id: 8,
                at: Position {
                    file: 3,
                    offset: 4_294_967_296 + 17,
                    tail: [0x5a; TAIL_HASH],
                },
            },
            Frame::AcceptAt {
                id: 8,
                at: Position::default(),
            },
            Frame::Start {
                id: 8,
                file: 3,
                offset: 0,
            },
        ] {
            assert_eq!(roundtrip(frame.clone()).await, frame);
        }
    }

    #[tokio::test]
    async fn magic_is_checked() {
        let (mut a, mut b) = tokio::io::duplex(64);
        write_magic(&mut a).await.expect("write");
        read_magic(&mut b).await.expect("read");
        a.write_all(b"HTTP").await.expect("write");
        assert!(read_magic(&mut b).await.is_err());
    }

    #[tokio::test]
    async fn invalid_frames_are_rejected() {
        let (mut a, mut b) = tokio::io::duplex(64);
        // unknown type
        a.write_all(&[99, 0, 0, 0, 4, 0, 0, 0, 1])
            .await
            .expect("write");
        assert!(read_frame(&mut b).await.is_err());
        // shorter than the id
        a.write_all(&[ACCEPT, 0, 0, 0, 2, 0, 0])
            .await
            .expect("write");
        assert!(read_frame(&mut b).await.is_err());
        // larger than allowed
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[DATA, 0xff, 0xff, 0xff, 0xff])
            .await
            .expect("write");
        assert!(read_frame(&mut b).await.is_err());
        // a position that is too short
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[ACCEPT_AT, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 0])
            .await
            .expect("write");
        assert!(read_frame(&mut b).await.is_err());
        // a resumable offer without a key
        let (mut a, mut b) = tokio::io::duplex(64);
        let payload = br#"{"key":"","entries":[]}"#;
        let mut frame = vec![OFFER_RESUMABLE];
        frame.extend_from_slice(&(4 + payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0, 0, 1]);
        frame.extend_from_slice(payload);
        a.write_all(&frame).await.expect("write");
        assert!(read_frame(&mut b).await.is_err());
        // an offer that is not a list of entries
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[OFFER, 0, 0, 0, 6, 0, 0, 0, 1, b'{', b'}'])
            .await
            .expect("write");
        assert!(read_frame(&mut b).await.is_err());
    }
}
