//! This module contains the [`Channel`] trait
use crate::channel::fragments::{
    DEFAULT_MAX_FRAGMENTED_MESSAGE_SIZE, DEFAULT_MAX_UNFINISHED_FRAGMENTED_BYTES,
};
use crate::channel::receive::ChannelReceive;
use crate::channel::receive::DEFAULT_MAX_HELD_ORDERED_BYTES;
use crate::channel::registry::{ChannelId, ChannelKind};
use crate::channel::send::ChannelSend;
use crate::packet::compression::{CompressionConfig, CompressionScratch};
use crate::packet::error::PacketError;
use crate::packet::message::{MessageAck, MessageId};
use crate::packet::nack::PacketNackSettings;
use crate::packet::packet::{
    FRAGMENT_SIZE, MIN_FRAGMENT_PACKET_SIZE, PacketId, fragment_size_for_min_mtu,
};
use crate::packet::packet_builder::{PacketBuilder, RecvPayload};
use crate::packet::priority_manager::{BandwidthLimiter, PriorityManager};
use bevy_ecs::component::Component;
use bevy_ecs::lifecycle::HookContext;
use bevy_ecs::world::DeferredWorld;
use bevy_platform::collections::HashMap;
use bytes::Bytes;
use core::marker::PhantomData;
use core::time::Duration;
use lightyear_core::prelude::{IntoMessageTimeline, TimelineKind};
#[cfg(all(test, feature = "compression_lz4"))]
use lightyear_link::DEFAULT_MTU;
use lightyear_link::Link;
#[allow(unused_imports)]
use tracing::trace;

use crate::channel::Channel;
use crate::error::TransportError;
use crate::prelude::{ChannelRegistry, PriorityConfig};
use crossbeam_channel::{Receiver, Sender};
use lightyear_link::SendPayload;
// TODO: hook when you insert ChannelSettings, it creates a ChannelSender and ChannelReceiver component

use alloc::{vec, vec::Vec};
use bevy_utils::prelude::DebugName;

pub const DEFAULT_MESSAGE_PRIORITY: f32 = 1.0;

/// Bounds reusable per-packet ACK lists retained by one transport.
const MAX_RETAINED_PACKET_MESSAGE_ACK_LISTS: usize = 64;
/// Avoid retaining an unusually large ACK list after a pathological packet.
const MAX_RETAINED_PACKET_MESSAGE_ACK_CAPACITY: usize = 256;

type PacketMessageAcks = Vec<(ChannelKind, MessageAck)>;

/// Tracks message ACKs by packet while recycling removed value allocations.
///
/// The map itself retains its buckets after removal, but removing a `Vec` value would otherwise
/// free that value's allocation and force a later tracked packet to allocate it again.
#[derive(Debug, Default)]
pub(crate) struct PacketMessageAckTracker {
    tracked: HashMap<PacketId, PacketMessageAcks>,
    ready: Vec<PacketMessageAcks>,
}

impl PacketMessageAckTracker {
    pub(crate) fn track(
        &mut self,
        packet_id: PacketId,
        channel_kind: ChannelKind,
        message_ack: MessageAck,
    ) {
        if let Some(message_acks) = self.tracked.get_mut(&packet_id) {
            message_acks.push((channel_kind, message_ack));
            return;
        }
        let mut message_acks = self.ready.pop().unwrap_or_default();
        message_acks.push((channel_kind, message_ack));
        self.tracked.insert(packet_id, message_acks);
    }

    pub(crate) fn take(&mut self, packet_id: &PacketId) -> Option<PacketMessageAcks> {
        self.tracked.remove(packet_id)
    }

    pub(crate) fn recycle(&mut self, mut message_acks: PacketMessageAcks) {
        if self.ready.len() >= MAX_RETAINED_PACKET_MESSAGE_ACK_LISTS
            || message_acks.capacity() > MAX_RETAINED_PACKET_MESSAGE_ACK_CAPACITY
        {
            return;
        }
        message_acks.clear();
        self.ready.push(message_acks);
    }
}

/// [`ChannelSettings`] are used to specify how the [`Channel`] behaves (reliability, ordering, direction)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelSettings {
    /// The ordering and reliability guarantees of the channel.
    pub mode: ChannelMode,
    /// How often should we try to send messages on this channel.
    /// Set to `Duration::default()` to send messages every frame if possible.
    pub send_frequency: Duration,
    /// Sets the priority of the channel. The priority is used to choose which bytes to send when we don't have enough
    /// bandwidth to send all bytes. The bytes will be sent in order of highest priority to lowest priority.
    /// The final priority of a message will be `MessagePriority * ChannelPriority`
    ///
    /// See [`PriorityManager`] for more information.
    pub priority: f32,
    /// Whether unreliable messages that could not be admitted by the bandwidth limiter should
    /// remain queued for a later send flush.
    ///
    /// This only controls local bandwidth admission. Once a message enters `Link.send`, network
    /// retransmission behavior is determined by [`ChannelMode`]. Reliable channels always retain
    /// locally unsent messages regardless of this setting. If any fragment of an unreliable
    /// message has already been admitted, its remaining fragments are also retained to avoid
    /// guaranteeing an incomplete local send.
    pub retry_unsent_messages: bool,
    /// Timeline that controls when received messages and events become visible.
    ///
    /// `None` delivers immediately on the local timeline. Prefer configuring
    /// this through [`on_timeline`](Self::on_timeline), which also registers
    /// and hashes the timeline type when the channel is added.
    pub timeline: Option<TimelineKind>,
}

impl Default for ChannelSettings {
    fn default() -> Self {
        Self {
            mode: ChannelMode::UnorderedUnreliable,
            send_frequency: Duration::default(),
            priority: 1.0,
            retry_unsent_messages: true,
            timeline: None,
        }
    }
}

impl ChannelSettings {
    /// Delays messages and events on this channel until timeline `T` reaches
    /// the sender tick carried by transport.
    ///
    /// Adding the channel registers `T` automatically and includes it in the
    /// protocol hash. The receiving connection entity must contain `T` for
    /// payloads on this channel to be accepted.
    pub fn on_timeline<T: IntoMessageTimeline>(self) -> TimelineChannelSettings<T> {
        TimelineChannelSettings {
            settings: self,
            marker: PhantomData,
        }
    }
}

/// Typed channel-registration input for delayed delivery on timeline `T`.
///
/// The marker is erased after `T` is registered and hashed; only its
/// [`TimelineKind`] is retained in the non-generic [`ChannelSettings`].
#[doc(hidden)]
pub struct TimelineChannelSettings<T> {
    pub(crate) settings: ChannelSettings,
    /// Retains `T` in this zero-sized registration input without implying that
    /// it owns a `T`. Using `T` as a function return makes the marker covariant
    /// over `T`; the type is only needed for inference and registration.
    marker: PhantomData<fn() -> T>,
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use crate::channel::registry::ChannelRegistry;
    use lightyear_core::prelude::IntoMessageTimeline;
    use lightyear_core::timeline::TimelineRegistry;

    struct TestChannel;
    struct TestTimeline;

    impl IntoMessageTimeline for TestTimeline {
        fn timeline_kind() -> Option<lightyear_core::timeline::TimelineKind> {
            Some(lightyear_core::timeline::TimelineKind::from(
                core::any::TypeId::of::<Self>(),
            ))
        }

        fn register(app: &mut bevy_app::App) {
            app.init_resource::<TimelineRegistry>();
        }
    }

    #[test]
    fn delivery_timeline_changes_channel_protocol_hash() {
        let mut immediate = ChannelRegistry::default();
        immediate.add_channel::<TestChannel>(ChannelSettings::default());

        let mut delayed = ChannelRegistry::default();
        delayed.add_channel_with_timeline::<TestChannel, TestTimeline>(ChannelSettings::default());

        assert_eq!(
            delayed
                .settings(ChannelKind::of::<TestChannel>())
                .unwrap()
                .timeline,
            TestTimeline::timeline_kind()
        );
        assert_ne!(immediate.finish(), delayed.finish());
    }
}

/// Holds information about all the channels present on the entity.
#[derive(Component)]
#[component(on_add = Transport::on_add)]
#[require(Link)]
pub struct Transport {
    pub(crate) receivers: HashMap<ChannelId, ChannelReceive>,
    pub(crate) senders: HashMap<ChannelKind, ChannelSend>,
    /// PriorityManager shared between all channels of this transport
    pub priority_manager: PriorityManager,
    /// Bandwidth admission is separate from priority ordering and uses final packet bytes.
    pub(crate) bandwidth_limiter: BandwidthLimiter,
    /// PacketBuilder shared between all channels of this transport
    pub(crate) packet_manager: PacketBuilder,
    /// Compression workspace shared by all channel senders and the packet builder.
    pub(crate) compression_scratch: CompressionScratch,
    /// Stable fragment payload size derived from the link's minimum MTU.
    fragment_size: usize,
    /// Maximum size of a message reassembled from received fragments.
    max_fragmented_message_size: usize,
    /// Maximum bytes reserved by unfinished fragmented messages, per receiving channel.
    max_unfinished_fragmented_bytes: usize,
    /// Maximum bytes of messages held ahead of a missing one, per ordered reliable channel.
    max_held_ordered_bytes: usize,
    pub compression: CompressionConfig,

    // TODO: do a HashMap<MessageId, PacketId> instead?
    // - when we receive a packet, go through all messages and check which ones match the packet? there shouldn't be too many
    //   since packets are quickly acked/nacked. We could also have a map from packet_id to message_ids.
    // - if the message is fragmented, we need to ack num_fragment packets to actually receive the ack. Any nack results in a nack
    /// Map to keep track of which messages have been sent in which packets, so that
    /// reliable senders can stop trying to send a message that has already been received
    ///
    /// Every packet is either acked or nacked, so this shouldn't grow indefinitely
    pub(crate) packet_message_acks: PacketMessageAckTracker,
    /// mpsc channel sender/receiver to allow users to write bytes to the same channel in parallel
    pub send_channel: Sender<(ChannelKind, Bytes, f32)>,
    pub recv_channel: Receiver<(ChannelKind, Bytes, f32)>,
    /// Buffer to store payloads that have been processed by the transport, and will be processed
    /// by the Link or the Connection
    pub send: Vec<SendPayload>,
    /// Buffer to store payloads that will be processed by the transport and stored in receive channels.
    pub recv: Vec<RecvPayload>,
}

impl Transport {
    pub fn new(priority_config: PriorityConfig) -> Self {
        let (send_channel, recv_channel) = crossbeam_channel::unbounded();
        let bandwidth_limiter = BandwidthLimiter::new(priority_config.clone());
        Self {
            receivers: Default::default(),
            senders: Default::default(),
            priority_manager: PriorityManager::new(priority_config),
            bandwidth_limiter,
            packet_manager: PacketBuilder::default(),
            compression_scratch: CompressionScratch::default(),
            fragment_size: FRAGMENT_SIZE,
            max_fragmented_message_size: DEFAULT_MAX_FRAGMENTED_MESSAGE_SIZE,
            max_unfinished_fragmented_bytes: DEFAULT_MAX_UNFINISHED_FRAGMENTED_BYTES,
            max_held_ordered_bytes: DEFAULT_MAX_HELD_ORDERED_BYTES,
            compression: CompressionConfig::default(),
            packet_message_acks: Default::default(),
            send_channel,
            recv_channel,
            send: vec![],
            recv: vec![],
        }
    }

    pub fn with_compression(mut self, compression: CompressionConfig) -> Self {
        self.compression = compression;
        self
    }

    pub fn set_compression(&mut self, compression: CompressionConfig) {
        self.compression = compression;
    }

    /// Sets the maximum size, in bytes, of a message reassembled from received fragments.
    ///
    /// The size is checked against the fragment count declared by the remote peer (rounded up to
    /// whole fragments) before the reassembly buffer is allocated. Larger messages are rejected.
    /// Defaults to 16 MiB.
    ///
    /// # Errors
    ///
    /// Returns [`MessageLimitsConflict`] if `max_size` is larger than the limit set with
    /// [`Self::with_max_unfinished_fragmented_bytes`] or [`Self::with_max_held_ordered_bytes`],
    /// since a message of that size could be rejected on its own. Raise those limits first.
    pub fn with_max_fragmented_message_size(
        mut self,
        max_size: usize,
    ) -> Result<Self, MessageLimitsConflict> {
        self.set_max_fragmented_message_size(max_size)?;
        Ok(self)
    }

    /// Sets the maximum size, in bytes, of a message reassembled from received fragments.
    ///
    /// See [`Self::with_max_fragmented_message_size`].
    pub fn set_max_fragmented_message_size(
        &mut self,
        max_size: usize,
    ) -> Result<(), MessageLimitsConflict> {
        check_unfinished_fragmented_bytes(max_size, self.max_unfinished_fragmented_bytes)?;
        check_held_ordered_bytes(max_size, self.max_held_ordered_bytes)?;
        self.max_fragmented_message_size = max_size;
        self.receivers
            .values_mut()
            .for_each(|channel| channel.set_max_fragmented_message_size(max_size));
        Ok(())
    }

    /// Sets the maximum number of bytes, per receiving channel, that fragmented messages which
    /// are not complete yet may reserve.
    ///
    /// The first fragment of a message reserves its whole reassembly buffer (its declared size,
    /// rounded up to whole fragments), which is released when the message completes or is
    /// discarded (on unreliable channels once it stops receiving fragments, on sequenced channels
    /// once a newer message arrives). A first fragment that would take the total over this
    /// limit is rejected. Since the rejected fragment's packet is still acknowledged, a reliable
    /// channel never receives that message, so treat the error as fatal for the link. Defaults
    /// to 64 MiB.
    ///
    /// # Errors
    ///
    /// Returns [`MessageLimitsConflict`] if `max_bytes` is smaller than the limit set with
    /// [`Self::with_max_fragmented_message_size`], since a message of that size could never be
    /// received. Lower that limit first.
    pub fn with_max_unfinished_fragmented_bytes(
        mut self,
        max_bytes: usize,
    ) -> Result<Self, MessageLimitsConflict> {
        self.set_max_unfinished_fragmented_bytes(max_bytes)?;
        Ok(self)
    }

    /// Sets the maximum number of bytes, per receiving channel, that fragmented messages which
    /// are not complete yet may reserve.
    ///
    /// See [`Self::with_max_unfinished_fragmented_bytes`].
    pub fn set_max_unfinished_fragmented_bytes(
        &mut self,
        max_bytes: usize,
    ) -> Result<(), MessageLimitsConflict> {
        check_unfinished_fragmented_bytes(self.max_fragmented_message_size, max_bytes)?;
        self.max_unfinished_fragmented_bytes = max_bytes;
        self.receivers
            .values_mut()
            .for_each(|channel| channel.set_max_unfinished_fragmented_bytes(max_bytes));
        Ok(())
    }

    /// Sets the maximum number of bytes an ordered reliable channel holds in received messages
    /// it can't deliver yet, because an earlier message is still missing.
    ///
    /// A completed message that would take the total over this limit is rejected, unless it is
    /// the next message to deliver. A peer only gets there by sending far ahead of what it lets
    /// arrive: since the rejected message's packet is still acknowledged, the channel can't
    /// deliver past it, so treat the error as fatal for the link. Defaults to 64 MiB.
    ///
    /// Messages count with their decompressed size, so with compression, keep this limit at
    /// least as large as [`CompressionConfig::max_decompressed_payload_size`] too.
    ///
    /// # Errors
    ///
    /// Returns [`MessageLimitsConflict`] if `max_bytes` is smaller than the limit set with
    /// [`Self::with_max_fragmented_message_size`], since a message of that size would be rejected
    /// whenever it completes before an earlier one. Lower that limit first.
    pub fn with_max_held_ordered_bytes(
        mut self,
        max_bytes: usize,
    ) -> Result<Self, MessageLimitsConflict> {
        self.set_max_held_ordered_bytes(max_bytes)?;
        Ok(self)
    }

    /// Sets the maximum number of bytes an ordered reliable channel holds in received messages
    /// it can't deliver yet.
    ///
    /// See [`Self::with_max_held_ordered_bytes`].
    pub fn set_max_held_ordered_bytes(
        &mut self,
        max_bytes: usize,
    ) -> Result<(), MessageLimitsConflict> {
        check_held_ordered_bytes(self.max_fragmented_message_size, max_bytes)?;
        self.max_held_ordered_bytes = max_bytes;
        self.receivers
            .values_mut()
            .for_each(|channel| channel.set_max_held_ordered_bytes(max_bytes));
        Ok(())
    }

    /// Sets the policy used to classify unacknowledged packets as lost.
    pub fn with_packet_nack_settings(mut self, settings: PacketNackSettings) -> Self {
        self.set_packet_nack_settings(settings);
        self
    }

    /// Sets the policy used to classify unacknowledged packets as lost.
    pub fn set_packet_nack_settings(&mut self, settings: PacketNackSettings) {
        self.packet_manager.set_nack_settings(settings);
    }

    /// Returns the policy used to classify unacknowledged packets as lost.
    pub fn packet_nack_settings(&self) -> PacketNackSettings {
        self.packet_manager.nack_settings()
    }

    /// Number of packet payload buffers allocated because none was ready in the local pool.
    ///
    /// This is test-only instrumentation for exercising the real Transport -> Link -> IO path.
    #[cfg(feature = "test_utils")]
    pub fn packet_payload_pool_misses(&self) -> usize {
        self.packet_manager.payload_pool_misses()
    }
}

/// Error returned when a per-channel byte limit is smaller than the maximum size of a fragmented
/// message, so that a message of an allowed size could be rejected on its own.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLimitsConflict {
    /// The limit on unfinished fragmented messages is too small.
    #[error(
        "max fragmented message size {max_fragmented_message_size} is larger than the bytes unfinished fragmented messages may reserve ({max_unfinished_fragmented_bytes})"
    )]
    UnfinishedFragmentedBytes {
        max_fragmented_message_size: usize,
        max_unfinished_fragmented_bytes: usize,
    },
    /// The limit on messages held by an ordered channel is too small.
    #[error(
        "max fragmented message size {max_fragmented_message_size} is larger than the bytes an ordered channel may hold ({max_held_ordered_bytes})"
    )]
    HeldOrderedBytes {
        max_fragmented_message_size: usize,
        max_held_ordered_bytes: usize,
    },
}

fn check_unfinished_fragmented_bytes(
    max_fragmented_message_size: usize,
    max_unfinished_fragmented_bytes: usize,
) -> Result<(), MessageLimitsConflict> {
    if max_fragmented_message_size > max_unfinished_fragmented_bytes {
        return Err(MessageLimitsConflict::UnfinishedFragmentedBytes {
            max_fragmented_message_size,
            max_unfinished_fragmented_bytes,
        });
    }
    Ok(())
}

fn check_held_ordered_bytes(
    max_fragmented_message_size: usize,
    max_held_ordered_bytes: usize,
) -> Result<(), MessageLimitsConflict> {
    if max_fragmented_message_size > max_held_ordered_bytes {
        return Err(MessageLimitsConflict::HeldOrderedBytes {
            max_fragmented_message_size,
            max_held_ordered_bytes,
        });
    }
    Ok(())
}

impl Default for Transport {
    fn default() -> Self {
        Self::new(PriorityConfig::default())
    }
}

impl Transport {
    fn on_add(mut world: DeferredWorld, context: HookContext) {
        let Some(min_mtu) = world.get::<Link>(context.entity).map(|link| link.min_mtu()) else {
            return;
        };
        let Some(mut transport) = world.get_mut::<Transport>(context.entity) else {
            return;
        };
        if let Err(error) = transport.initialize_fragment_size(min_mtu) {
            tracing::error!(?error, "invalid link MTU for transport");
        }
    }

    /// Derives the stable fragment size when this transport is attached to its link.
    fn initialize_fragment_size(&mut self, min_mtu: usize) -> Result<(), PacketError> {
        let fragment_size = fragment_size_for_min_mtu(min_mtu).ok_or(PacketError::MtuTooSmall {
            actual: min_mtu,
            min: MIN_FRAGMENT_PACKET_SIZE,
        })?;
        if self.fragment_size != fragment_size {
            self.fragment_size = fragment_size;
            self.senders
                .values_mut()
                .for_each(|channel| channel.set_fragment_size(fragment_size));
            self.receivers
                .values_mut()
                .for_each(|channel| channel.set_fragment_size(fragment_size));
        }
        Ok(())
    }

    /// Returns whether this transport has a sending side for channel `C`.
    pub fn has_channel_send<C: Channel>(&self) -> bool {
        self.senders.contains_key(&ChannelKind::of::<C>())
    }

    /// Returns whether this transport has a receiving side for channel `C`.
    pub fn has_channel_receive<C: Channel>(&self) -> bool {
        self.receivers
            .values()
            .any(|channel| channel.channel_kind() == ChannelKind::of::<C>())
    }

    /// Returns the sending channel registered for `channel_kind`.
    pub fn channel_send(&self, channel_kind: ChannelKind) -> Option<&ChannelSend> {
        self.senders.get(&channel_kind)
    }

    /// Returns the sending channel registered for `channel_kind`.
    pub fn channel_send_mut(&mut self, channel_kind: ChannelKind) -> Option<&mut ChannelSend> {
        self.senders.get_mut(&channel_kind)
    }

    /// Iterates over the registered sending channels and their channel kinds.
    pub fn channel_sends(&self) -> impl Iterator<Item = (ChannelKind, &ChannelSend)> {
        self.senders
            .iter()
            .map(|(channel_kind, channel)| (*channel_kind, channel))
    }

    /// Mutably iterates over the registered sending channels and their channel kinds.
    pub fn channel_sends_mut(&mut self) -> impl Iterator<Item = (ChannelKind, &mut ChannelSend)> {
        self.senders
            .iter_mut()
            .map(|(channel_kind, channel)| (*channel_kind, channel))
    }

    /// Returns the receiving channel registered for `channel_id`.
    pub fn channel_receive(&self, channel_id: ChannelId) -> Option<&ChannelReceive> {
        self.receivers.get(&channel_id)
    }

    /// Returns the receiving channel registered for `channel_id`.
    pub fn channel_receive_mut(&mut self, channel_id: ChannelId) -> Option<&mut ChannelReceive> {
        self.receivers.get_mut(&channel_id)
    }

    /// Iterates over the registered receiving channels.
    pub fn channel_receives(&self) -> impl Iterator<Item = &ChannelReceive> {
        self.receivers.values()
    }

    /// Mutably iterates over the registered receiving channels.
    pub fn channel_receives_mut(&mut self) -> impl Iterator<Item = &mut ChannelReceive> {
        self.receivers.values_mut()
    }

    /// Adds a manually configured sending channel.
    ///
    /// Normal application setup should use [`Self::add_channel_send_from_registry`].
    pub fn add_channel_send<C: Channel>(
        &mut self,
        settings: ChannelSettings,
        channel_id: ChannelId,
    ) {
        self.senders.insert(
            ChannelKind::of::<C>(),
            ChannelSend::new(
                ChannelKind::of::<C>(),
                channel_id,
                DebugName::type_name::<C>(),
                &settings,
                self.fragment_size,
            ),
        );
    }

    /// Adds a sending channel using the channel's registered settings and wire ID.
    // TODO: make this available via an observer on the Transport entity.
    pub fn add_channel_send_from_registry<C: Channel>(&mut self, registry: &ChannelRegistry) {
        trace!(
            "Adding sender from registry for channel {}. Kind: {:?}",
            DebugName::type_name::<C>(),
            ChannelKind::of::<C>()
        );
        let Some(settings) = registry.settings(ChannelKind::of::<C>()) else {
            panic!(
                "ChannelSettings not found for channel {}",
                DebugName::type_name::<C>()
            );
        };
        let channel_id = *registry.get_net_from_kind(&ChannelKind::of::<C>()).unwrap();
        self.add_channel_send::<C>(*settings, channel_id);
    }

    #[deprecated(note = "Use add_channel_send_from_registry instead")]
    pub fn add_sender_from_registry<C: Channel>(&mut self, registry: &ChannelRegistry) {
        self.add_channel_send_from_registry::<C>(registry);
    }

    /// Adds a manually configured receiving channel.
    ///
    /// Normal application setup should use [`Self::add_channel_receive_from_registry`].
    pub fn add_channel_receive<C: Channel>(
        &mut self,
        settings: ChannelSettings,
        channel_id: ChannelId,
    ) {
        let mut channel = ChannelReceive::new(ChannelKind::of::<C>(), &settings);
        channel.set_fragment_size(self.fragment_size);
        channel.set_max_fragmented_message_size(self.max_fragmented_message_size);
        channel.set_max_unfinished_fragmented_bytes(self.max_unfinished_fragmented_bytes);
        channel.set_max_held_ordered_bytes(self.max_held_ordered_bytes);
        self.receivers.insert(channel_id, channel);
    }

    /// Adds a receiving channel using the channel's registered settings and wire ID.
    pub fn add_channel_receive_from_registry<C: Channel>(&mut self, registry: &ChannelRegistry) {
        let Some(settings) = registry.settings(ChannelKind::of::<C>()) else {
            panic!(
                "ChannelSettings not found for channel {}",
                DebugName::type_name::<C>()
            );
        };
        let channel_id = *registry.get_net_from_kind(&ChannelKind::of::<C>()).unwrap();
        self.add_channel_receive::<C>(*settings, channel_id);
    }

    #[deprecated(note = "Use add_channel_receive_from_registry instead")]
    pub fn add_receiver_from_registry<C: Channel>(&mut self, registry: &ChannelRegistry) {
        self.add_channel_receive_from_registry::<C>(registry);
    }

    pub fn send_with_priority<C: Channel>(
        &self,
        bytes: SendPayload,
        priority: f32,
    ) -> Result<(), TransportError> {
        self.send_erased(ChannelKind::of::<C>(), bytes, priority)
    }

    pub fn send<C: Channel>(&self, bytes: SendPayload) -> Result<(), TransportError> {
        self.send_with_priority::<C>(bytes, 1.0)
    }

    pub fn send_erased(
        &self,
        kind: ChannelKind,
        bytes: SendPayload,
        priority: f32,
    ) -> Result<(), TransportError> {
        self.send_channel.try_send((kind, bytes, priority))?;
        Ok(())
    }

    pub fn send_mut<C: Channel>(
        &mut self,
        bytes: SendPayload,
    ) -> Result<Option<MessageId>, TransportError> {
        self.send_mut_with_priority::<C>(bytes, 1.0)
    }

    pub fn send_mut_with_priority<C: Channel>(
        &mut self,
        bytes: SendPayload,
        priority: f32,
    ) -> Result<Option<MessageId>, TransportError> {
        self.send_mut_erased(ChannelKind::of::<C>(), bytes, priority)
    }

    /// Buffers bytes directly in the channel sender.
    ///
    /// Requires exclusive access; producers should prefer the shared-access
    /// `send_*` staging queue instead.
    pub fn send_mut_erased(
        &mut self,
        kind: ChannelKind,
        bytes: SendPayload,
        priority: f32,
    ) -> Result<Option<MessageId>, TransportError> {
        let compression = self.compression;
        let Self {
            senders,
            compression_scratch,
            ..
        } = self;
        let channel_send = senders
            .get_mut(&kind)
            .ok_or(TransportError::ChannelNotFound(kind))?;
        let message_id = channel_send.buffer_send_with_scratch(
            bytes,
            priority,
            compression,
            compression_scratch,
        );
        Ok(message_id)
    }

    /// Reset the Transport to a default state upon disconnection
    pub(crate) fn reset(&mut self, registry: &ChannelRegistry) {
        self.receivers.iter_mut().for_each(|(channel_id, r)| {
            let settings = registry.settings_from_net_id(*channel_id).unwrap();
            let mut channel = ChannelReceive::new(r.channel_kind(), settings);
            channel.set_fragment_size(self.fragment_size);
            channel.set_max_fragmented_message_size(self.max_fragmented_message_size);
            channel.set_max_unfinished_fragmented_bytes(self.max_unfinished_fragmented_bytes);
            channel.set_max_held_ordered_bytes(self.max_held_ordered_bytes);
            *r = channel;
        });
        self.senders.iter_mut().for_each(|(channel_kind, s)| {
            let settings = registry.settings(*channel_kind).unwrap();
            *s = ChannelSend::new(
                *channel_kind,
                s.channel_id(),
                s.name().clone(),
                settings,
                self.fragment_size,
            );
        });
        let priority_config = self.priority_manager.config.clone();
        self.priority_manager = PriorityManager::new(priority_config.clone());
        self.bandwidth_limiter = BandwidthLimiter::new(priority_config);
        let packet_nack_settings = self.packet_manager.nack_settings();
        self.packet_manager = PacketBuilder::with_nack_settings(packet_nack_settings);
        self.compression_scratch = Default::default();
        self.packet_message_acks = Default::default();
        let (send_channel, recv_channel) = crossbeam_channel::unbounded();
        self.send_channel = send_channel;
        self.recv_channel = recv_channel;
        self.recv.clear();
        self.send.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
/// ChannelMode specifies how messages are sent and received
/// See more information [here](https://web.archive.org/web/20250113064633/http://www.jenkinssoftware.com/raknet/manual/reliabilitytypes.html)
pub enum ChannelMode {
    /// Messages may arrive out-of-order, or not at all.
    /// Still keep track of which messages got received.
    UnorderedUnreliableWithAcks,
    /// Messages may arrive out-of-order, or not at all
    UnorderedUnreliable,
    /// Same as unordered unreliable, but only the newest message is ever accepted, older messages
    /// are ignored
    SequencedUnreliable,
    /// Messages may arrive out-of-order, but we make sure (with retries, acks) that the message
    /// will arrive
    UnorderedReliable(ReliableSettings),
    /// Same as unordered reliable, but the messages are sequenced (only the newest message is accepted)
    SequencedReliable(ReliableSettings),
    /// Messages will arrive in the correct order at the destination
    OrderedReliable(ReliableSettings),
}

impl ChannelMode {
    pub fn is_reliable(&self) -> bool {
        match self {
            ChannelMode::UnorderedUnreliableWithAcks => false,
            ChannelMode::UnorderedUnreliable => false,
            ChannelMode::SequencedUnreliable => false,
            ChannelMode::UnorderedReliable(_) => true,
            ChannelMode::SequencedReliable(_) => true,
            ChannelMode::OrderedReliable(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReliableSettings {
    /// Multiplier of the current RTT estimate, used for delay to wait before resending a packet if it has not been acked.
    pub rtt_resend_factor: f32,
    /// Minimum duration to wait before resending a packet if it has not been acked
    pub rtt_resend_min_delay: Duration,
}

impl Default for ReliableSettings {
    fn default() -> Self {
        Self {
            rtt_resend_factor: 1.5,
            rtt_resend_min_delay: Duration::default(),
        }
    }
}

impl ReliableSettings {
    pub(crate) fn resend_delay(&self, rtt: Duration) -> Duration {
        let delay = rtt.mul_f32(self.rtt_resend_factor);
        core::cmp::max(delay, self.rtt_resend_min_delay)
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::channel::fragments::FragmentSender;
    use crate::channel::receive::ChannelReceiveError;
    use crate::packet::message::{MessageData, ReceiveMessage, SingleData};
    use bevy_ecs::world::World;
    use lightyear_core::tick::Tick;
    use lightyear_link::LinkMtu;

    #[test]
    fn fragment_size_is_initialized_once_from_link_minimum_mtu() {
        let mut world = World::new();
        let entity = world
            .spawn((
                Link::default().with_mtu(LinkMtu::new(256)),
                Transport::default(),
            ))
            .id();
        let expected_fragment_size = fragment_size_for_min_mtu(256).unwrap();

        assert_eq!(
            world.get::<Transport>(entity).unwrap().fragment_size,
            expected_fragment_size
        );

        world.get_mut::<Link>(entity).unwrap().set_mtu(512).unwrap();

        assert_eq!(world.get::<Link>(entity).unwrap().min_mtu(), 256);
        assert_eq!(world.get::<Link>(entity).unwrap().mtu(), 512);
        assert_eq!(
            world.get::<Transport>(entity).unwrap().fragment_size,
            expected_fragment_size
        );
    }

    #[test]
    fn message_limits_that_conflict_are_refused() {
        const MIB: usize = 1024 * 1024;
        let mut transport = Transport::default();

        // The defaults are 16 MiB for one message and 64 MiB for each of the two totals.
        assert_eq!(
            transport.set_max_unfinished_fragmented_bytes(16 * MIB - 1),
            Err(MessageLimitsConflict::UnfinishedFragmentedBytes {
                max_fragmented_message_size: 16 * MIB,
                max_unfinished_fragmented_bytes: 16 * MIB - 1,
            })
        );
        assert_eq!(
            transport.set_max_held_ordered_bytes(16 * MIB - 1),
            Err(MessageLimitsConflict::HeldOrderedBytes {
                max_fragmented_message_size: 16 * MIB,
                max_held_ordered_bytes: 16 * MIB - 1,
            })
        );
        assert_eq!(
            transport.set_max_fragmented_message_size(64 * MIB + 1),
            Err(MessageLimitsConflict::UnfinishedFragmentedBytes {
                max_fragmented_message_size: 64 * MIB + 1,
                max_unfinished_fragmented_bytes: 64 * MIB,
            })
        );
        // Raising one total isn't enough: the message has to fit in both.
        assert_eq!(
            transport.set_max_unfinished_fragmented_bytes(128 * MIB),
            Ok(())
        );
        assert_eq!(
            transport.set_max_fragmented_message_size(64 * MIB + 1),
            Err(MessageLimitsConflict::HeldOrderedBytes {
                max_fragmented_message_size: 64 * MIB + 1,
                max_held_ordered_bytes: 64 * MIB,
            })
        );
        // A refused value changes nothing.
        assert_eq!(transport.max_fragmented_message_size, 16 * MIB);
        assert_eq!(transport.max_unfinished_fragmented_bytes, 128 * MIB);
        assert_eq!(transport.max_held_ordered_bytes, 64 * MIB);

        // Totals with room for exactly one message of the maximum size are accepted.
        assert_eq!(transport.set_max_held_ordered_bytes(128 * MIB), Ok(()));
        assert_eq!(transport.set_max_fragmented_message_size(128 * MIB), Ok(()));
        assert_eq!(transport.max_fragmented_message_size, 128 * MIB);
        assert_eq!(transport.max_held_ordered_bytes, 128 * MIB);
    }

    #[test]
    fn message_limits_reach_the_receiving_channels() {
        struct LimitsChannel;

        /// Checks the limits set below on a channel that hasn't received anything yet.
        fn assert_limits(channel: &mut ChannelReceive) {
            let mut receive = |data: MessageData| {
                channel.buffer_recv(ReceiveMessage {
                    data,
                    remote_sent_tick: Tick(0),
                    compression: CompressionConfig::DISABLED,
                })
            };
            let first_fragment = |id, size| {
                FragmentSender::new()
                    .build_fragments(MessageId(id), Bytes::from(vec![1; size]))
                    .swap_remove(0)
                    .into()
            };
            let single =
                |id, size| SingleData::new(Some(MessageId(id)), Bytes::from(vec![1; size])).into();

            assert!(matches!(
                receive(first_fragment(1, 3 * FRAGMENT_SIZE)),
                Err(ChannelReceiveError::FragmentedMessageTooLarge { limit, .. })
                    if limit == 2 * FRAGMENT_SIZE
            ));
            receive(first_fragment(1, 2 * FRAGMENT_SIZE)).unwrap();
            assert!(matches!(
                receive(first_fragment(2, 2 * FRAGMENT_SIZE)),
                Err(ChannelReceiveError::UnfinishedFragmentedMessagesTooLarge { limit, .. })
                    if limit == 3 * FRAGMENT_SIZE
            ));
            receive(single(3, 4 * FRAGMENT_SIZE)).unwrap();
            assert!(matches!(
                receive(single(4, 1)),
                Err(ChannelReceiveError::OrderedMessagesTooLarge { limit, .. })
                    if limit == 4 * FRAGMENT_SIZE
            ));
        }

        let settings = ChannelSettings {
            mode: ChannelMode::OrderedReliable(ReliableSettings::default()),
            ..ChannelSettings::default()
        };
        let mut registry = ChannelRegistry::default();
        let (_, channel_id) = registry.add_channel::<LimitsChannel>(settings);
        let mut transport = Transport::default();
        transport.add_channel_receive::<LimitsChannel>(settings, channel_id);
        transport
            .set_max_fragmented_message_size(2 * FRAGMENT_SIZE)
            .unwrap();
        transport
            .set_max_unfinished_fragmented_bytes(3 * FRAGMENT_SIZE)
            .unwrap();
        transport
            .set_max_held_ordered_bytes(4 * FRAGMENT_SIZE)
            .unwrap();

        // A channel that existed before the limits were set.
        assert_limits(transport.receivers.get_mut(&channel_id).unwrap());
        transport.reset(&registry);
        assert_limits(transport.receivers.get_mut(&channel_id).unwrap());
        // A channel added after the limits were set.
        transport.add_channel_receive::<LimitsChannel>(settings, channel_id);
        assert_limits(transport.receivers.get_mut(&channel_id).unwrap());
    }

    #[test]
    fn packet_nack_settings_are_configurable_and_survive_reset() {
        let settings = PacketNackSettings {
            rtt_multiplier: 2.0,
            jitter_multiplier: 1.5,
            minimum_timeout: Duration::from_millis(34),
            maximum_timeout: Duration::from_secs(2),
        };
        let mut transport = Transport::default().with_packet_nack_settings(settings);

        assert_eq!(transport.packet_nack_settings(), settings);
        transport.reset(&ChannelRegistry::default());
        assert_eq!(transport.packet_nack_settings(), settings);
    }
}

#[cfg(all(test, feature = "compression_lz4"))]
mod tests {
    use super::*;
    use crate::packet::compression::decompress_payload;
    use crate::packet::error::PacketError;
    use crate::packet::header::PacketHeader;
    use crate::packet::message::{
        FragmentCompression, FragmentData, MessageData, ReceiveMessage, SingleData,
    };
    use crate::packet::packet::{FRAGMENT_SIZE, Packet};
    use crate::packet::packet_type::PacketType;
    use bytes::Bytes;
    use lightyear_core::tick::Tick;
    use lightyear_serde::reader::{ReadInteger, Reader};
    use lightyear_serde::{SerializationError, ToBytes};

    struct CompressionChannel;

    #[test]
    fn compressed_fragmented_message_round_trips_through_sender_packet_builder_and_receiver()
    -> Result<(), PacketError> {
        let compression = CompressionConfig {
            min_payload_size: 0,
            max_decompressed_payload_size: FRAGMENT_SIZE * 4,
            ..CompressionConfig::LZ4
        };
        let settings = ChannelSettings {
            mode: ChannelMode::SequencedUnreliable,
            ..ChannelSettings::default()
        };
        let mut registry = ChannelRegistry::default();
        let (channel_kind, channel_id) = registry.add_channel::<CompressionChannel>(settings);

        let mut sender_transport =
            Transport::new(PriorityConfig::default()).with_compression(compression);
        sender_transport.add_channel_send::<CompressionChannel>(settings, channel_id);

        let mut receiver_transport =
            Transport::new(PriorityConfig::default()).with_compression(compression);
        receiver_transport.add_channel_receive::<CompressionChannel>(settings, channel_id);

        let message = Bytes::from(vec![7u8; FRAGMENT_SIZE * 3]);
        let message_id = sender_transport
            .send_mut_erased(channel_kind, message.clone(), 1.0)
            .unwrap()
            .unwrap();

        let mut candidates = vec![];
        sender_transport
            .senders
            .get_mut(&channel_kind)
            .unwrap()
            .collect_send_candidates(&mut candidates);
        assert!(!candidates.is_empty());

        let fragments = candidates
            .iter()
            .map(|candidate| match &candidate.message.data {
                MessageData::Fragment(fragment) => fragment,
                MessageData::Single(_) => panic!("oversized message should be fragmented"),
            })
            .collect::<Vec<_>>();
        assert!(fragments.len() < 3);
        assert_eq!(fragments[0].compression, Some(FragmentCompression::Lz4));
        assert!(
            fragments
                .iter()
                .skip(1)
                .all(|fragment| fragment.compression.is_none())
        );

        let mut cursor = crate::packet::packet_builder::CandidateCursor::default();
        let mut packets = vec![];
        while let Some(packet) = sender_transport.packet_manager.build_next_packet(
            Tick(0),
            &candidates,
            &mut cursor,
            compression,
            DEFAULT_MTU,
            &mut sender_transport.compression_scratch,
        )? {
            sender_transport
                .packet_manager
                .header_manager
                .commit_send_packet(packet.packet_id, Duration::default());
            packets.push(packet);
        }
        assert!(!packets.is_empty());

        for packet in packets {
            buffer_packet_into_receivers(&mut receiver_transport, packet, compression)?;
        }

        let receiver = receiver_transport.receivers.get_mut(&channel_id).unwrap();
        assert_eq!(
            receiver.read_message(),
            Some((Tick(0), message, Some(message_id)))
        );
        Ok(())
    }

    #[test]
    fn bandwidth_limiter_uses_compressed_packet_size_after_packing() -> Result<(), PacketError> {
        let compression = CompressionConfig {
            min_payload_size: 0,
            ..CompressionConfig::LZ4
        };
        let settings = ChannelSettings {
            mode: ChannelMode::UnorderedUnreliableWithAcks,
            ..ChannelSettings::default()
        };
        let mut registry = ChannelRegistry::default();
        let (channel_kind, channel_id) = registry.add_channel::<CompressionChannel>(settings);
        let mut transport = Transport::new(PriorityConfig::new(600)).with_compression(compression);
        transport.add_channel_send::<CompressionChannel>(settings, channel_id);

        for _ in 0..8 {
            transport
                .send_mut_erased(channel_kind, Bytes::from(vec![5u8; 200]), 1.0)
                .unwrap();
        }

        let candidates = transport.priority_manager.candidates_mut();
        transport
            .senders
            .get_mut(&channel_kind)
            .unwrap()
            .collect_send_candidates(candidates);
        assert_eq!(transport.priority_manager.candidates().len(), 8);
        transport.priority_manager.prioritize(&registry);
        let mut cursor = crate::packet::packet_builder::CandidateCursor::default();
        let packet = transport
            .packet_manager
            .build_next_packet(
                Tick(0),
                transport.priority_manager.candidates(),
                &mut cursor,
                compression,
                DEFAULT_MTU,
                &mut transport.compression_scratch,
            )?
            .unwrap();

        assert_eq!(packet.num_messages(), 8);
        assert!(packet.compression.is_some());
        assert!(packet.payload.len() <= 600);
        assert!(
            transport
                .bandwidth_limiter
                .consume_packet_quota(packet.payload.len())
        );
        Ok(())
    }

    fn buffer_packet_into_receivers(
        transport: &mut Transport,
        packet: Packet,
        compression: CompressionConfig,
    ) -> Result<(), PacketError> {
        let mut cursor = Reader::from(packet.payload.freeze());
        let header = PacketHeader::from_bytes(&mut cursor)?;
        let tick = header.tick;
        let mut packet_type = header.get_packet_type();
        if packet_type.is_compressed() {
            let compressed_payload = cursor.take_remaining();
            let decompressed_payload =
                decompress_payload(compressed_payload.as_ref(), compression)?;
            cursor = Reader::from(decompressed_payload);
            packet_type = packet_type.uncompressed_variant();
        }

        if packet_type == PacketType::DataFragment {
            let channel_id = ChannelId::from_bytes(&mut cursor)?;
            let fragment_data = FragmentData::from_bytes(&mut cursor)?;
            transport
                .receivers
                .get_mut(&channel_id)
                .ok_or(PacketError::ChannelNotFound)?
                .buffer_recv(ReceiveMessage {
                    data: fragment_data.into(),
                    remote_sent_tick: tick,
                    compression,
                })?;
        }

        while cursor.has_remaining() {
            let channel_id = ChannelId::from_bytes(&mut cursor)?;
            let num_messages = cursor.read_u8().map_err(SerializationError::from)?;
            for _ in 0..num_messages {
                let single_data = SingleData::from_bytes(&mut cursor)?;
                transport
                    .receivers
                    .get_mut(&channel_id)
                    .ok_or(PacketError::ChannelNotFound)?
                    .buffer_recv(ReceiveMessage {
                        data: single_data.into(),
                        remote_sent_tick: tick,
                        compression,
                    })?;
            }
        }
        Ok(())
    }
}
