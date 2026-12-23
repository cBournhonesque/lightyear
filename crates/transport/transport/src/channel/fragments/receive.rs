//! Fragment validation, reassembly, and decompression for channel receives.

use alloc::{vec, vec::Vec};
use bevy_platform::collections::HashMap;

use crate::channel::receive::ChannelReceiveError;

type Result<T> = core::result::Result<T, ChannelReceiveError>;
#[cfg(feature = "compression_lz4")]
use crate::packet::compression::CompressionAlgorithm;
use crate::packet::compression::{CompressionConfig, decompress_payload};
use crate::packet::error::PacketError;
use crate::packet::message::{FragmentCompression, FragmentData, MessageId};
use crate::packet::packet::FRAGMENT_SIZE;
use bytes::Bytes;
use core::time::Duration;
use lightyear_core::tick::Tick;
use tracing::trace;

/// Default maximum size, in bytes, of a message reassembled from fragments.
///
/// The fragment count comes from the remote peer and the reassembly buffer is allocated up front,
/// so it has to be bounded before allocating.
pub(crate) const DEFAULT_MAX_FRAGMENTED_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Default maximum number of bytes, per channel, reserved by fragmented messages that are not
/// complete yet.
///
/// Each unfinished message reserves its whole reassembly buffer when its first fragment arrives,
/// and most reliable channels keep an unfinished message until it completes, so the total has to
/// be bounded as well as the size of each message.
pub(crate) const DEFAULT_MAX_UNFINISHED_FRAGMENTED_BYTES: usize = 64 * 1024 * 1024;

/// `FragmentReceiver` is used to reconstruct fragmented messages
#[derive(Debug)]
pub struct FragmentReceiver {
    fragment_messages: HashMap<MessageId, FragmentConstructor>,
    fragment_size: usize,
    max_fragmented_message_size: usize,
    /// Bytes reserved by the reassembly buffers of `fragment_messages`.
    unfinished_bytes: usize,
    max_unfinished_bytes: usize,
}

impl FragmentReceiver {
    pub fn new() -> Self {
        Self {
            fragment_messages: HashMap::default(),
            fragment_size: FRAGMENT_SIZE,
            max_fragmented_message_size: DEFAULT_MAX_FRAGMENTED_MESSAGE_SIZE,
            unfinished_bytes: 0,
            max_unfinished_bytes: DEFAULT_MAX_UNFINISHED_FRAGMENTED_BYTES,
        }
    }

    pub(crate) fn set_max_fragmented_message_size(&mut self, max_size: usize) {
        self.max_fragmented_message_size = max_size;
    }

    pub(crate) fn set_max_unfinished_fragmented_bytes(&mut self, max_bytes: usize) {
        self.max_unfinished_bytes = max_bytes;
    }

    pub(crate) fn set_fragment_size(&mut self, fragment_size: usize) {
        debug_assert!(fragment_size > 0);
        self.fragment_size = fragment_size;
    }

    #[cfg(test)]
    pub(crate) fn unfinished_bytes(&self) -> usize {
        self.unfinished_bytes
    }

    /// Discard all messages for which the latest fragment was received before the cleanup time
    /// (i.e. we probably lost some fragments and we will never complete the message)
    ///
    /// If we don't keep track of the last received time, we will never clean up the messages.
    pub fn cleanup(&mut self, cleanup_time: Duration) {
        let unfinished_bytes = &mut self.unfinished_bytes;
        self.fragment_messages.retain(|_, c| {
            let keep = c
                .last_received
                .map(|t| t > cleanup_time)
                .unwrap_or_else(|| true);
            if !keep {
                *unfinished_bytes -= c.reserved_bytes();
            }
            keep
        })
    }

    /// Discard the unfinished messages older than `newest`.
    ///
    /// Sequenced channels ignore the remaining fragments of those messages, so they can never
    /// complete.
    pub(crate) fn discard_older_than(&mut self, newest: MessageId) {
        let unfinished_bytes = &mut self.unfinished_bytes;
        self.fragment_messages.retain(|message_id, c| {
            let keep = *message_id >= newest;
            if !keep {
                *unfinished_bytes -= c.reserved_bytes();
            }
            keep
        })
    }

    /// Receive a fragment of a FragmentData message.
    ///
    /// When we complete the final message by aggregating all fragments, we will return the
    /// `remote_sent_tick` associated with the first fragment received.
    pub fn receive_fragment(
        &mut self,
        fragment: FragmentData,
        remote_sent_tick: Tick,
        current_time: Option<Duration>,
        compression: CompressionConfig,
    ) -> Result<Option<(Tick, Bytes)>> {
        let num_fragments = fragment.num_fragments.0;
        let fragment_index = fragment.fragment_id.0;
        if num_fragments == 0 {
            return Err(ChannelReceiveError::InvalidFragmentCount { num_fragments });
        }
        if fragment_index >= num_fragments {
            return Err(ChannelReceiveError::InvalidFragmentIndex {
                fragment_index,
                num_fragments,
            });
        }
        let num_fragments = usize::try_from(num_fragments)
            .map_err(|_| ChannelReceiveError::FragmentedMessageSizeOverflow)?;
        let fragment_index = usize::try_from(fragment_index)
            .map_err(|_| ChannelReceiveError::FragmentedMessageSizeOverflow)?;

        let message_id = fragment.message_id;
        let fragment_compression = fragment.compression;
        if !self.fragment_messages.contains_key(&message_id) {
            let size = num_fragments
                .checked_mul(self.fragment_size)
                .ok_or(ChannelReceiveError::FragmentedMessageSizeOverflow)?;
            if size > self.max_fragmented_message_size {
                return Err(ChannelReceiveError::FragmentedMessageTooLarge {
                    size,
                    limit: self.max_fragmented_message_size,
                });
            }
            if self
                .unfinished_bytes
                .checked_add(size)
                .is_none_or(|total| total > self.max_unfinished_bytes)
            {
                return Err(ChannelReceiveError::UnfinishedFragmentedMessagesTooLarge {
                    size,
                    unfinished: self.unfinished_bytes,
                    limit: self.max_unfinished_bytes,
                });
            }
            let constructor =
                FragmentConstructor::new(remote_sent_tick, num_fragments, self.fragment_size)?;
            self.unfinished_bytes += size;
            self.fragment_messages.insert(message_id, constructor);
        }
        let fragment_message = self
            .fragment_messages
            .get_mut(&message_id)
            .expect("fragment constructor was just inserted");
        if fragment_message.num_fragments != num_fragments {
            return Err(ChannelReceiveError::FragmentCountMismatch {
                expected: fragment_message.num_fragments,
                actual: num_fragments,
            });
        }
        if let Some(fragment_compression) = fragment_compression {
            fragment_message.set_compression(fragment_compression)?;
        } else if fragment_index == 0 {
            return Err(ChannelReceiveError::MissingFragmentCompression);
        }

        // completed the fragmented message!
        if let Some(payload) = fragment_message.receive_fragment(
            fragment_index,
            fragment.bytes.as_ref(),
            current_time,
        )? {
            let fragment_compression = fragment_message
                .compression
                .ok_or(ChannelReceiveError::MissingFragmentCompression)?;
            if let Some(finished) = self.fragment_messages.remove(&message_id) {
                self.unfinished_bytes -= finished.reserved_bytes();
            }
            let (tick, payload) = payload;
            return decompress_fragment_payload(fragment_compression, payload, compression)
                .map(|payload| Some((tick, payload)));
        }

        Ok(None)
    }
}

#[derive(Debug, Clone)]
/// Data structure to reconstruct a single fragmented message from individual fragments
pub struct FragmentConstructor {
    num_fragments: usize,
    fragment_size: usize,
    num_received_fragments: usize,
    received: Vec<bool>,
    // bytes: Bytes,
    bytes: Vec<u8>,

    tick: Tick,
    compression: Option<FragmentCompression>,
    last_received: Option<Duration>,
}

impl FragmentConstructor {
    pub fn new(tick: Tick, num_fragments: usize, fragment_size: usize) -> Result<Self> {
        let max_message_size = num_fragments
            .checked_mul(fragment_size)
            .ok_or(ChannelReceiveError::FragmentedMessageSizeOverflow)?;
        Ok(Self {
            num_fragments,
            fragment_size,
            num_received_fragments: 0,
            received: vec![false; num_fragments],
            bytes: vec![0; max_message_size],
            tick,
            compression: None,
            last_received: None,
        })
    }

    /// The bytes this message's reassembly buffer was allocated with.
    fn reserved_bytes(&self) -> usize {
        // Can't overflow: the product was checked when the constructor was created.
        self.num_fragments * self.fragment_size
    }

    pub fn set_compression(&mut self, compression: FragmentCompression) -> Result<()> {
        if let Some(expected) = self.compression {
            if expected != compression {
                return Err(ChannelReceiveError::FragmentCompressionMismatch {
                    expected: expected.as_str(),
                    actual: compression.as_str(),
                });
            }
        } else {
            self.compression = Some(compression);
        }
        Ok(())
    }

    pub fn receive_fragment(
        &mut self,
        fragment_index: usize,
        bytes: &[u8],
        received_time: Option<Duration>,
    ) -> Result<Option<(Tick, Bytes)>> {
        self.last_received = received_time;

        let is_last_fragment = fragment_index == self.num_fragments - 1;

        if !is_last_fragment && bytes.len() != self.fragment_size {
            return Err(ChannelReceiveError::InvalidNonFinalFragmentSize {
                actual: bytes.len(),
                expected: self.fragment_size,
            });
        }
        if is_last_fragment && bytes.len() > self.fragment_size {
            return Err(ChannelReceiveError::InvalidFinalFragmentSize {
                actual: bytes.len(),
                max: self.fragment_size,
            });
        }

        if !self.received[fragment_index] {
            self.received[fragment_index] = true;
            self.num_received_fragments += 1;

            if is_last_fragment {
                let len = (self.num_fragments - 1)
                    .checked_mul(self.fragment_size)
                    .and_then(|len| len.checked_add(bytes.len()))
                    .ok_or(ChannelReceiveError::FragmentedMessageSizeOverflow)?;
                self.bytes.resize(len, 0);
            }

            let start = fragment_index
                .checked_mul(self.fragment_size)
                .ok_or(ChannelReceiveError::FragmentedMessageSizeOverflow)?;
            let end = start
                .checked_add(bytes.len())
                .ok_or(ChannelReceiveError::FragmentedMessageSizeOverflow)?;
            self.bytes[start..end].copy_from_slice(bytes);
        }

        if self.num_received_fragments == self.num_fragments {
            trace!("Received all fragments!");
            let payload = core::mem::take(&mut self.bytes);
            return Ok(Some((self.tick, payload.into())));
        }

        Ok(None)
    }
}

fn decompress_fragment_payload(
    compression: FragmentCompression,
    payload: Bytes,
    config: CompressionConfig,
) -> Result<Bytes> {
    match compression {
        FragmentCompression::None => Ok(payload),
        FragmentCompression::Lz4 => {
            let config = config_for_fragment_compression(compression, config)?;
            decompress_payload(payload.as_ref(), config)
                .map(Bytes::from)
                .map_err(map_fragment_decompression_error)
        }
    }
}

fn config_for_fragment_compression(
    compression: FragmentCompression,
    config: CompressionConfig,
) -> Result<CompressionConfig> {
    match compression {
        FragmentCompression::None => Ok(config),
        FragmentCompression::Lz4 => {
            #[cfg(feature = "compression_lz4")]
            {
                if config.algorithm == Some(CompressionAlgorithm::Lz4) {
                    Ok(config)
                } else {
                    Err(ChannelReceiveError::UnsupportedFragmentCompression {
                        compression: compression.as_str(),
                    })
                }
            }
            #[cfg(not(feature = "compression_lz4"))]
            {
                Err(ChannelReceiveError::UnsupportedFragmentCompression {
                    compression: compression.as_str(),
                })
            }
        }
    }
}

fn map_fragment_decompression_error(error: PacketError) -> ChannelReceiveError {
    match error {
        PacketError::UnsupportedCompression => {
            ChannelReceiveError::UnsupportedFragmentCompression {
                compression: FragmentCompression::Lz4.as_str(),
            }
        }
        PacketError::DecompressionFailed => ChannelReceiveError::FragmentDecompressionFailed,
        PacketError::DecompressedPayloadTooLarge { actual, limit } => {
            ChannelReceiveError::FragmentDecompressedPayloadTooLarge { actual, limit }
        }
        _ => ChannelReceiveError::FragmentDecompressionFailed,
    }
}

#[cfg(test)]
mod tests {
    use crate::channel::fragments::FragmentSender;
    #[cfg(feature = "compression_lz4")]
    use crate::packet::compression::CompressionScratch;

    use super::*;
    use crate::packet::message::FragmentIndex;

    #[test]
    fn test_receiver() -> Result<()> {
        let mut receiver = FragmentReceiver::new();
        let num_bytes = (FRAGMENT_SIZE as f32 * 1.5) as usize;
        let message_bytes = Bytes::from(vec![1u8; num_bytes]);
        let fragments = FragmentSender::new().build_fragments(MessageId(0), message_bytes.clone());

        assert_eq!(
            receiver.receive_fragment(
                fragments[1].clone(),
                Tick(1),
                None,
                CompressionConfig::DISABLED
            )?,
            None
        );
        assert_eq!(
            receiver.receive_fragment(
                fragments[0].clone(),
                Tick(0),
                None,
                CompressionConfig::DISABLED
            )?,
            Some((Tick(1), message_bytes.clone()))
        );
        Ok(())
    }

    #[test]
    fn reassembles_out_of_order_fragments_with_non_default_size() -> Result<()> {
        let mut sender = FragmentSender::new();
        sender.set_fragment_size(37);
        let message_bytes = Bytes::from(vec![3u8; 100]);
        let fragments = sender.build_fragments(MessageId(4), message_bytes.clone());
        let mut receiver = FragmentReceiver::new();
        receiver.set_fragment_size(37);

        assert_eq!(fragments.len(), 3);
        assert_eq!(
            receiver.receive_fragment(
                fragments[2].clone(),
                Tick(2),
                None,
                CompressionConfig::DISABLED,
            )?,
            None
        );
        assert_eq!(
            receiver.receive_fragment(
                fragments[0].clone(),
                Tick(0),
                None,
                CompressionConfig::DISABLED,
            )?,
            None
        );
        assert_eq!(
            receiver.receive_fragment(
                fragments[1].clone(),
                Tick(1),
                None,
                CompressionConfig::DISABLED,
            )?,
            Some((Tick(2), message_bytes))
        );
        Ok(())
    }

    #[test]
    fn huge_declared_fragment_count_is_rejected_before_allocating() {
        let mut receiver = FragmentReceiver::new();
        let fragment = FragmentData {
            message_id: MessageId(0),
            fragment_id: FragmentIndex(0),
            // ~1 TiB of reassembly buffer if trusted
            num_fragments: FragmentIndex(1 << 30),
            compression: Some(FragmentCompression::None),
            bytes: Bytes::from(vec![0u8; FRAGMENT_SIZE]),
        };

        let result =
            receiver.receive_fragment(fragment, Tick(0), None, CompressionConfig::DISABLED);

        assert!(matches!(
            result,
            Err(ChannelReceiveError::FragmentedMessageTooLarge { .. })
        ));
        assert!(receiver.fragment_messages.is_empty());
    }

    #[test]
    fn fragmented_message_limit_is_configurable() {
        let mut receiver = FragmentReceiver::new();
        receiver.set_max_fragmented_message_size(FRAGMENT_SIZE);
        let fragments = FragmentSender::new()
            .build_fragments(MessageId(0), Bytes::from(vec![1u8; FRAGMENT_SIZE + 1]));

        let result = receiver.receive_fragment(
            fragments[0].clone(),
            Tick(0),
            None,
            CompressionConfig::DISABLED,
        );

        assert!(matches!(
            result,
            Err(ChannelReceiveError::FragmentedMessageTooLarge { size, limit })
                if size == 2 * FRAGMENT_SIZE && limit == FRAGMENT_SIZE
        ));
    }

    /// The first fragment of a two-fragment message, which reserves two fragments of room.
    fn first_fragment(message_id: u16) -> FragmentData {
        FragmentSender::new()
            .build_fragments(
                MessageId(message_id),
                Bytes::from(vec![1u8; FRAGMENT_SIZE + 1]),
            )
            .swap_remove(0)
    }

    #[test]
    fn unfinished_fragmented_messages_are_capped_per_receiver() {
        let mut receiver = FragmentReceiver::new();
        // Room for two unfinished two-fragment messages.
        receiver.set_max_unfinished_fragmented_bytes(4 * FRAGMENT_SIZE);
        for message_id in 0..2 {
            let result = receiver.receive_fragment(
                first_fragment(message_id),
                Tick(0),
                None,
                CompressionConfig::DISABLED,
            );
            assert!(matches!(result, Ok(None)));
        }

        let result = receiver.receive_fragment(
            first_fragment(2),
            Tick(0),
            None,
            CompressionConfig::DISABLED,
        );

        assert!(matches!(
            result,
            Err(ChannelReceiveError::UnfinishedFragmentedMessagesTooLarge { size, unfinished, limit })
                if size == 2 * FRAGMENT_SIZE
                    && unfinished == 4 * FRAGMENT_SIZE
                    && limit == 4 * FRAGMENT_SIZE
        ));
        assert_eq!(receiver.fragment_messages.len(), 2);
        assert_eq!(receiver.unfinished_bytes, 4 * FRAGMENT_SIZE);
    }

    #[test]
    fn a_completed_message_releases_its_room() -> Result<()> {
        let mut receiver = FragmentReceiver::new();
        receiver.set_max_unfinished_fragmented_bytes(2 * FRAGMENT_SIZE);
        let fragments = FragmentSender::new()
            .build_fragments(MessageId(0), Bytes::from(vec![1u8; FRAGMENT_SIZE + 1]));
        let mut result = None;
        for fragment in fragments {
            result =
                receiver.receive_fragment(fragment, Tick(0), None, CompressionConfig::DISABLED)?;
        }
        assert!(result.is_some());
        assert_eq!(receiver.unfinished_bytes, 0);

        // The room is free for the next message.
        let next = receiver.receive_fragment(
            first_fragment(1),
            Tick(0),
            None,
            CompressionConfig::DISABLED,
        )?;
        assert!(next.is_none());
        assert_eq!(receiver.unfinished_bytes, 2 * FRAGMENT_SIZE);
        Ok(())
    }

    #[test]
    fn a_discarded_message_releases_its_room() -> Result<()> {
        let mut receiver = FragmentReceiver::new();
        receiver.set_max_unfinished_fragmented_bytes(2 * FRAGMENT_SIZE);
        receiver.receive_fragment(
            first_fragment(0),
            Tick(0),
            Some(Duration::from_secs(1)),
            CompressionConfig::DISABLED,
        )?;
        receiver.cleanup(Duration::from_secs(2));
        assert!(receiver.fragment_messages.is_empty());
        assert_eq!(receiver.unfinished_bytes, 0);

        let next = receiver.receive_fragment(
            first_fragment(1),
            Tick(0),
            Some(Duration::from_secs(3)),
            CompressionConfig::DISABLED,
        )?;
        assert!(next.is_none());
        Ok(())
    }

    #[cfg(feature = "compression_lz4")]
    #[test]
    fn compressed_fragments_are_decompressed_after_reassembly() -> Result<()> {
        let compression = CompressionConfig {
            min_payload_size: 0,
            max_decompressed_payload_size: FRAGMENT_SIZE * 4,
            ..CompressionConfig::LZ4
        };
        let mut receiver = FragmentReceiver::new();
        let message_bytes = Bytes::from(vec![7u8; FRAGMENT_SIZE * 3]);
        let fragments = FragmentSender::new().build_fragments_for_message(
            MessageId(1),
            message_bytes.clone(),
            compression,
            &mut CompressionScratch::default(),
        );

        assert!(fragments.len() < 3);
        assert_eq!(fragments[0].compression, Some(FragmentCompression::Lz4));
        assert!(
            fragments
                .iter()
                .skip(1)
                .all(|fragment| fragment.compression.is_none())
        );

        let mut result = None;
        for (index, fragment) in fragments.into_iter().enumerate() {
            result = receiver.receive_fragment(fragment, Tick(index as u32), None, compression)?;
        }

        assert_eq!(result, Some((Tick(0), message_bytes)));
        Ok(())
    }
}
