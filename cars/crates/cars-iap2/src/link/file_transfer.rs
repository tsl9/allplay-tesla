// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2FileTransferReceiver.kt).

use std::sync::Arc;

use parking_lot::Mutex;

use crate::Iap2Error;

const HEADER_BYTES: usize = 2;
const SIZE_OFFSET: usize = 2;
const FILE_TYPE_OFFSET: usize = 10;
const VERSION_2_SETUP_BYTES: usize = 12;
const OPCODE_MASK: u8 = 0x0f;
const FLAG_LAST: u8 = 0x40;
const OPCODE_DATA: u8 = 0;
const OPCODE_START: u8 = 1;
const OPCODE_CANCEL: u8 = 2;
const OPCODE_SETUP: u8 = 4;
const OPCODE_SUCCESS: u8 = 5;
const NOW_PLAYING_ARTWORK_TYPE: u16 = 2;
const MAXIMUM_PENDING_TRANSFERS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2ArtworkTransfer {
    pub id: u8,
    pub bytes: Vec<u8>,
}

pub type ArtworkSink = Arc<dyn Fn(Iap2ArtworkTransfer) + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub replies: Vec<Vec<u8>>,
    pub completed: Option<Iap2ArtworkTransfer>,
}

struct Pending {
    expected_bytes: usize,
    output: Vec<u8>,
}

/// Bounded receiver for iAP2 file-transfer session datagrams.
///
/// Datagram byte 0 is the transfer id. Byte 1 holds First/Last flags and a low-nibble opcode:
/// Data(0), Start(1), Cancel(2), Setup(4) or Success(5). Version-2 Setup carries an eight-byte
/// big-endian size followed by a two-byte file type. Only NowPlayingArtworkData is accepted.
pub struct Iap2FileTransferReceiver {
    maximum_artwork_bytes: usize,
    pending: Mutex<Vec<(u8, Pending)>>,
}

impl Default for Iap2FileTransferReceiver {
    fn default() -> Self {
        Self {
            maximum_artwork_bytes: Self::DEFAULT_MAXIMUM_ARTWORK_BYTES,
            pending: Mutex::new(Vec::new()),
        }
    }
}

impl Iap2FileTransferReceiver {
    pub const DEFAULT_MAXIMUM_ARTWORK_BYTES: usize = 2 * 1024 * 1024;

    pub fn new(maximum_artwork_bytes: usize) -> Result<Self, Iap2Error> {
        if maximum_artwork_bytes == 0 {
            return Err(Iap2Error::InvalidArgument(
                "maximumArtworkBytes must be positive".into(),
            ));
        }
        Ok(Self {
            maximum_artwork_bytes,
            pending: Mutex::new(Vec::new()),
        })
    }

    pub fn accept(&self, datagram: &[u8]) -> Outcome {
        let &[id, flags, ..] = datagram else {
            return Outcome::default();
        };
        let mut pending = self.pending.lock();
        match flags & OPCODE_MASK {
            OPCODE_SETUP => self.setup(&mut pending, id, datagram),
            OPCODE_DATA => data(&mut pending, id, flags, datagram),
            OPCODE_CANCEL => {
                if remove(&mut pending, id).is_none() {
                    return Outcome::default();
                }
                Outcome {
                    replies: Vec::new(),
                    completed: Some(empty_transfer(id)),
                }
            }
            _ => Outcome::default(),
        }
    }

    pub fn clear(&self) {
        self.pending.lock().clear();
    }

    fn setup(&self, pending: &mut Vec<(u8, Pending)>, id: u8, datagram: &[u8]) -> Outcome {
        remove(pending, id);
        let (Some(size), Some(file_type)) = (
            datagram.get(SIZE_OFFSET..FILE_TYPE_OFFSET),
            datagram.get(FILE_TYPE_OFFSET..VERSION_2_SETUP_BYTES),
        ) else {
            return replies(vec![cancel(id)]);
        };
        let size = size.iter().fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
        let file_type = u16::from_be_bytes([file_type[0], file_type[1]]);
        if file_type != NOW_PLAYING_ARTWORK_TYPE {
            return replies(vec![cancel(id)]);
        }
        if size > self.maximum_artwork_bytes as u64 {
            return rejected(id);
        }
        if size == 0 {
            return Outcome {
                replies: vec![start(id), success(id)],
                completed: Some(empty_transfer(id)),
            };
        }
        let expected_bytes = size as usize;
        pending.push((
            id,
            Pending {
                expected_bytes,
                output: Vec::with_capacity(expected_bytes),
            },
        ));
        while pending.len() > MAXIMUM_PENDING_TRANSFERS {
            pending.remove(0);
        }
        replies(vec![start(id)])
    }
}

fn data(pending: &mut Vec<(u8, Pending)>, id: u8, flags: u8, datagram: &[u8]) -> Outcome {
    let Some(index) = pending.iter().position(|(key, _)| *key == id) else {
        return Outcome::default();
    };
    let chunk = datagram.get(HEADER_BYTES..).unwrap_or_default();
    let transfer = &mut pending[index].1;
    if chunk.len() > transfer.expected_bytes - transfer.output.len() {
        pending.remove(index);
        return rejected(id);
    }
    transfer.output.extend_from_slice(chunk);
    let last = flags & FLAG_LAST != 0;
    if !last && transfer.output.len() < transfer.expected_bytes {
        return Outcome::default();
    }
    let (_, transfer) = pending.remove(index);
    if transfer.output.len() != transfer.expected_bytes {
        return rejected(id);
    }
    Outcome {
        replies: vec![success(id)],
        completed: Some(Iap2ArtworkTransfer {
            id,
            bytes: transfer.output,
        }),
    }
}

fn remove(pending: &mut Vec<(u8, Pending)>, id: u8) -> Option<Pending> {
    let index = pending.iter().position(|(key, _)| *key == id)?;
    Some(pending.remove(index).1)
}

fn replies(replies: Vec<Vec<u8>>) -> Outcome {
    Outcome {
        replies,
        completed: None,
    }
}

// An empty completion clears the art, so a refused cover does not leave the previous song's.
fn rejected(id: u8) -> Outcome {
    Outcome {
        replies: vec![cancel(id)],
        completed: Some(empty_transfer(id)),
    }
}

fn empty_transfer(id: u8) -> Iap2ArtworkTransfer {
    Iap2ArtworkTransfer { id, bytes: Vec::new() }
}

fn start(id: u8) -> Vec<u8> {
    vec![id, OPCODE_START]
}

fn cancel(id: u8) -> Vec<u8> {
    vec![id, OPCODE_CANCEL]
}

fn success(id: u8) -> Vec<u8> {
    vec![id, OPCODE_SUCCESS]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(id: u8, size: u64, file_type: u16) -> Vec<u8> {
        let mut datagram = vec![id, 4];
        datagram.extend_from_slice(&size.to_be_bytes());
        datagram.extend_from_slice(&file_type.to_be_bytes());
        datagram
    }

    fn data(id: u8, flags: u8, bytes: &[u8]) -> Vec<u8> {
        let mut datagram = vec![id, flags];
        datagram.extend_from_slice(bytes);
        datagram
    }

    #[test]
    fn accepts_and_reassembles_now_playing_artwork() {
        let receiver = Iap2FileTransferReceiver::default();

        assert_eq!(receiver.accept(&setup(0x81, 5, 2)).replies, vec![vec![0x81, 0x01]]);
        assert_eq!(receiver.accept(&data(0x81, 0x80, &[1, 2, 3])).completed, None);
        let completed = receiver.accept(&data(0x81, 0x40, &[4, 5]));

        assert_eq!(completed.replies, vec![vec![0x81, 0x05]]);
        let transfer = completed.completed.unwrap();
        assert_eq!(transfer.id, 0x81);
        assert_eq!(transfer.bytes, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn rejects_oversized_unsupported_and_truncated_transfers() {
        let receiver = Iap2FileTransferReceiver::new(4).unwrap();

        let oversized = receiver.accept(&setup(1, 5, 2));
        assert_eq!(oversized.replies, vec![vec![1, 2]]);
        assert_eq!(oversized.completed.unwrap().bytes.len(), 0);
        let unsupported = receiver.accept(&setup(2, 3, 7));
        assert_eq!(unsupported.replies, vec![vec![2, 2]]);
        assert_eq!(unsupported.completed, None);
        assert_eq!(receiver.accept(&[4, 4]).completed, None);
        receiver.accept(&setup(3, 4, 2));
        let truncated = receiver.accept(&data(3, 0x40, &[1, 2]));
        assert_eq!(truncated.replies, vec![vec![3, 2]]);
        let completed = truncated.completed.unwrap();
        assert_eq!(completed.id, 3);
        assert_eq!(completed.bytes.len(), 0);
    }

    #[test]
    fn a_sender_cancel_clears_only_a_pending_artwork_transfer() {
        let receiver = Iap2FileTransferReceiver::default();
        receiver.accept(&setup(5, 4, 2));

        let cancelled = receiver.accept(&data(5, 0x02, &[]));
        assert!(cancelled.replies.is_empty());
        let completed = cancelled.completed.unwrap();
        assert_eq!(completed.id, 5);
        assert_eq!(completed.bytes.len(), 0);
        assert_eq!(receiver.accept(&data(5, 0x02, &[])).completed, None);
    }

    #[test]
    fn zero_sized_artwork_clears_the_current_image() {
        let outcome = Iap2FileTransferReceiver::default().accept(&setup(0x80, 0, 2));

        assert_eq!(outcome.replies.len(), 2);
        assert_eq!(outcome.replies[0], vec![0x80, 1]);
        assert_eq!(outcome.replies[1], vec![0x80, 5]);
        assert_eq!(outcome.completed.unwrap().bytes.len(), 0);
    }

    #[test]
    fn rejects_a_zero_maximum_and_sizes_with_the_top_bit_set() {
        assert!(Iap2FileTransferReceiver::new(0).is_err());
        let outcome = Iap2FileTransferReceiver::default().accept(&setup(9, u64::MAX, 2));
        assert_eq!(outcome.replies, vec![vec![9, 2]]);
        assert_eq!(outcome.completed.unwrap().bytes.len(), 0);
    }

    #[test]
    fn keeps_at_most_four_pending_transfers_and_drops_the_oldest() {
        let receiver = Iap2FileTransferReceiver::default();
        for id in 1..=5 {
            receiver.accept(&setup(id, 1, 2));
        }
        assert_eq!(receiver.accept(&data(1, 0x40, &[7])), Outcome::default());
        let completed = receiver.accept(&data(5, 0x40, &[7])).completed.unwrap();
        assert_eq!(completed.bytes, vec![7]);
    }

    #[test]
    fn a_new_setup_restarts_a_transfer_with_the_same_id() {
        let receiver = Iap2FileTransferReceiver::default();
        receiver.accept(&setup(1, 3, 2));
        receiver.accept(&data(1, 0x80, &[1, 2]));
        receiver.accept(&setup(1, 2, 2));
        let completed = receiver.accept(&data(1, 0x40, &[8, 9])).completed.unwrap();
        assert_eq!(completed.bytes, vec![8, 9]);
    }

    #[test]
    fn short_setups_are_cancelled_and_clear_drops_pending_transfers() {
        let receiver = Iap2FileTransferReceiver::default();
        assert_eq!(receiver.accept(&[1, 4, 0, 0]).replies, vec![vec![1, 2]]);
        receiver.accept(&setup(2, 2, 2));
        receiver.clear();
        assert_eq!(receiver.accept(&data(2, 0x40, &[1, 2])), Outcome::default());
    }
}
