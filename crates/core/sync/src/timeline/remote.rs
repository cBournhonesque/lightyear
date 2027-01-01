use crate::ping::manager::PingManager;
use crate::timeline::sync::SyncTargetTimeline;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::prelude::*;
use bevy_reflect::Reflect;
use bevy_time::{Real, Time, Virtual};
use core::time::Duration;
use lightyear_connection::client::Connected;
use lightyear_core::prelude::Rollback;
use lightyear_core::tick::{Tick, TickDuration};
use lightyear_core::time::{TickDelta, TickInstant};
use lightyear_core::timeline::{NetworkTimeline, Timeline, TimelineConfig};
use lightyear_link::Linked;
use lightyear_transport::plugin::PacketReceived;
use tracing::trace;

#[derive(Component, Default, Debug, Reflect)]
#[require(RemoteTimeline)]
pub struct RemoteTimelineConfig;

/// The local peer's estimate of the remote peer's timeline
///
/// This component maintains the local estimate of what time it is on a remote peer
/// based on received network packets and measured latency. It's primarily used to
/// synchronize game state between peers in a networked environment.
#[derive(Debug, Reflect)]
pub struct RemoteEstimate {
    /// Offset before this frame. None until the first sample after a connection or stall.
    frame_start_offset: Option<TickDelta>,
    /// Total EMA weight of the packets accepted this frame.
    frame_weight: f32,
    /// Most recent tick received from the Server
    last_received_tick: Option<Tick>,
    /// Our estimate of the offset of the remote timeline compared with our estimate
    /// if we just updated the timeline without any adjustments
    ///
    /// We don't touch the remote estimate directly but only modify the offset.
    offset: TickDelta,
    /// Exponential smoothing factor for our estimate of the remote time
    /// Smaller values mean more smoothing but less responsiveness (works well in high-jitter situations)
    /// Bigger values means less smoothing and more responsiveness (works well in low-jitter situations)
    ///
    /// We will choose the actual smoothing factor based on the current jitter
    ///
    min_ema_alpha: f32,
    max_ema_alpha: f32,
    /// Number of handshake pings to be received before we start computing the offset
    handshake_pings: u32,
}

impl Default for RemoteEstimate {
    fn default() -> Self {
        Self {
            frame_start_offset: None,
            frame_weight: 0.0,
            last_received_tick: None,
            offset: TickDelta::from(0),
            min_ema_alpha: 0.02,
            max_ema_alpha: 0.10,
            handshake_pings: 3,
        }
    }
}

// We need to wrap the inner Timeline to avoid the orphan rule
#[derive(Component, Default, Debug, Deref, DerefMut, Reflect)]
pub struct RemoteTimeline(Timeline<RemoteTimelineConfig>);

impl TimelineConfig for RemoteTimelineConfig {
    type Context = RemoteEstimate;
    type Timeline = RemoteTimeline;
}

impl RemoteTimeline {
    /// Returns the most recent tick received from the remote peer.
    ///
    /// # Returns
    ///
    /// An Option containing the most recent Tick if available, or None if no ticks have been received.
    ///
    /// # Examples
    ///
    /// ```
    /// # use lightyear_sync::timeline::remote::RemoteTimeline;
    /// # use std::time::Duration;
    /// #
    /// let remote_estimate = RemoteTimeline::default();
    /// assert_eq!(remote_estimate.last_received_tick(), None);
    /// ```
    pub fn last_received_tick(&self) -> Option<Tick> {
        self.context.last_received_tick
    }

    fn advance(&mut self, delta: Duration, tick_duration: Duration, max_delta: Duration) {
        self.apply_duration(delta, tick_duration);
        // The render timestamp can catch up after we already drained the backlog.
        // Don't extrapolate a pre-stall offset through that jump and count it twice.
        // Keep the tick watermark so late packets still cannot rewind the clock.
        if delta > max_delta {
            self.frame_start_offset = None;
        }
    }

    fn finish_frame(&mut self) {
        if self.received_packet() {
            self.frame_start_offset = Some(self.offset);
            self.frame_weight = 0.0;
        }
    }

    /// Updates the local estimate after receiving a packet from the remote peer.
    ///
    /// This method uses the received tick and network latency information to
    /// update the estimate of the current time on the remote peer.
    ///
    /// # Arguments
    ///
    /// * `remote_tick` - The tick from the remote peer's timeline included in the received packet
    /// * `ping_manager` - Reference to the PingManager that tracks network latency measurements
    ///
    /// # Note
    ///
    /// Ignore packets older than the latest accepted tick.
    pub(crate) fn update(
        &mut self,
        remote_tick: Tick,
        ping_manager: &PingManager,
        tick_duration: Duration,
    ) {
        if ping_manager.latency_samples_recv() < self.handshake_pings {
            trace!(
                target: "lightyear_debug::sync",
                kind = "remote_estimate_waiting_for_latency_samples",
                schedule = "PreUpdate",
                sample_point = "PreUpdate",
                remote_tick = remote_tick.0,
                latency_samples_recv = ping_manager.latency_samples_recv(),
                required_latency_samples = self.handshake_pings,
                "remote timeline estimate skipped until latency samples are available"
            );
            return;
        }
        if self
            .context
            .last_received_tick
            .is_none_or(|previous_tick| remote_tick >= previous_tick)
        {
            self.context.last_received_tick = Some(remote_tick);

            // we have received the packet now, so the remote must already be at RTT/2 ahead
            let network_delay = TickDelta::from_duration(ping_manager.rtt() / 2, tick_duration);
            let packet_time = TickInstant::from(remote_tick);
            let new_estimate = packet_time + network_delay;
            let ideal_estimate = self.now();

            let raw_offset = new_estimate - ideal_estimate;
            let old_offset = self.offset;

            // A clamped frame may only see stale packets, with the backlog
            // arriving in later frames. The server has already reached the
            // packet tick. Allow one tick of sampling jitter, then catch up
            // without letting an inflated RTT alone trigger a jump.
            if let Some(start) = self.frame_start_offset
                && (packet_time - (ideal_estimate + start)).to_f32() <= 1.0
            {
                // Packets drained together share a timestamp. Apply their
                // combined EMA weight to the newest sample only.
                let alpha = self.ema_alpha(ping_manager.jitter().as_millis() as f32);
                self.frame_weight += (1.0 - self.frame_weight) * alpha;
                self.offset = start + (raw_offset - start) * self.frame_weight;
            } else {
                self.frame_weight = 1.0;
                self.offset = raw_offset;
            }
            trace!(
                target: "lightyear_debug::sync",
                kind = "remote_estimate_update",
                schedule = "PreUpdate",
                sample_point = "PreUpdate",
                remote_tick = remote_tick.0,
                estimated_tick = self.current_estimate().tick().0,
                timeline_tick = self.tick().0,
                rtt_ms = ping_manager.rtt().as_secs_f64() * 1000.0,
                jitter_ms = ping_manager.jitter().as_secs_f64() * 1000.0,
                network_delay = ?network_delay,
                new_estimate = ?new_estimate,
                ideal_estimate = ?ideal_estimate,
                raw_offset = ?raw_offset,
                frame_weight = self.frame_weight,
                old_offset = ?old_offset,
                new_offset = ?self.offset,
                "remote timeline estimate updated"
            );
        }
    }

    /// On connection, reset the Remote timeline.
    pub(crate) fn handle_connect(
        trigger: On<Add<Connected>>,
        mut query: Query<&mut RemoteTimeline>,
    ) {
        if let Ok(mut timeline) = query.get_mut(trigger.entity) {
            timeline.frame_start_offset = None;
            timeline.frame_weight = 0.0;
            timeline.offset = TickDelta::from(0);
            timeline.last_received_tick = None;
        }
    }

    /// Calculates a dynamic EMA smoothing factor (alpha) based on network jitter.
    ///
    /// The alpha value is determined as follows:
    /// - If jitter is 1ms or lower, alpha is 0.1.
    /// - If jitter is 10ms or higher, alpha is 0.02.
    /// - Between 1ms and 10ms jitter, alpha decreases linearly from 0.1 to 0.02.
    ///
    /// # Arguments
    ///
    /// * `current_jitter_ms`: The current measured jitter (standard deviation of RTT estimate)
    ///   in milliseconds.
    ///
    /// # Returns
    ///
    /// The calculated dynamic alpha value (f32).
    fn ema_alpha(&self, current_jitter_ms: f32) -> f32 {
        const JITTER_THRESHOLD_LOW_MS: f32 = 1.0;
        const JITTER_THRESHOLD_HIGH_MS: f32 = 10.0;

        let jitter_range = JITTER_THRESHOLD_HIGH_MS - JITTER_THRESHOLD_LOW_MS;
        let alpha_range = self.max_ema_alpha - self.min_ema_alpha;

        // 1. Calculate the normalized position of the jitter within the defined range.
        let normalized_jitter = (current_jitter_ms - JITTER_THRESHOLD_LOW_MS) / jitter_range;

        // 2. Clamp this factor to the range [0.0, 1.0].
        let clamped_normalized_jitter = normalized_jitter.clamp(0.0, 1.0);

        // 3. Linearly interpolate alpha based on clamped_normalized_jitter.

        self.max_ema_alpha - clamped_normalized_jitter * alpha_range
    }
}

// TODO: instead of a trigger, should this be after MessageReceivedSet?
/// Update the timeline in FixedUpdate based on the Pings received
/// Should we use this only in FixedUpdate::First? because we need the tick in FixedUpdate to be correct for the timeline
pub(crate) fn update_remote_timeline(
    trigger: On<PacketReceived>,
    tick_duration: Res<TickDuration>,
    mut query: Query<(&mut RemoteTimeline, &PingManager)>,
) {
    if let Ok((mut t, ping_manager)) = query.get_mut(trigger.entity) {
        trace!(
            "Received packet received with remote tick {:?}",
            trigger.remote_tick
        );
        trace!(
            target: "lightyear_debug::timeline",
            kind = "packet_remote_tick",
            schedule = "PreUpdate",
            sample_point = "PreUpdate",
            entity = ?trigger.entity,
            remote_tick = trigger.remote_tick.0,
            "packet carried remote timeline tick"
        );
        t.update(trigger.remote_tick, ping_manager, tick_duration.0);
    }
}

/// Advance our estimate of the remote timeline based on the real time
pub(crate) fn advance_remote_timeline(
    real_time: Res<Time<Real>>,
    virtual_time: Res<Time<Virtual>>,
    tick_duration: Res<TickDuration>,
    rollback: Option<Res<Rollback>>,
    mut query: Query<&mut RemoteTimeline, With<Linked>>,
) {
    if rollback.is_some() {
        return;
    }
    for mut timeline in &mut query {
        timeline.advance(real_time.delta(), tick_duration.0, virtual_time.max_delta());
    }
}

pub(crate) fn finish_remote_timeline_frame(mut query: Query<&mut RemoteTimeline, With<Linked>>) {
    for mut timeline in &mut query {
        timeline.finish_frame();
    }
}

impl SyncTargetTimeline for RemoteTimeline {
    fn current_estimate(&self) -> TickInstant {
        self.now + self.offset
    }

    fn is_initialized(&self) -> bool {
        self.last_received_tick.is_some()
    }

    fn received_packet(&self) -> bool {
        self.frame_weight > 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK_DURATION: Duration = Duration::from_nanos(33_333_333);

    fn remote_after_handshake() -> RemoteTimeline {
        RemoteTimeline(Timeline {
            context: RemoteEstimate {
                handshake_pings: 0,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn high_jitter_ping() -> PingManager {
        let mut ping = PingManager::default();
        ping.rtt_estimator_ewma.final_stats.rtt = Duration::from_millis(80);
        ping.rtt_estimator_ewma.final_stats.jitter = Duration::from_millis(20);
        ping
    }

    #[test]
    fn remote_estimate_after_a_frame_stall() {
        let mut remote = remote_after_handshake();
        let ping = high_jitter_ping();
        remote.update(Tick(100), &ping, TICK_DURATION);
        remote.finish_frame();

        // Drain 5.5 seconds of queued packets at one timestamp, even when
        // the application allows the full delta without clamping.
        remote.advance(Duration::from_millis(5500), TICK_DURATION, Duration::MAX);
        for tick in 101..=265 {
            remote.update(Tick(tick), &ping, TICK_DURATION);
        }
        remote.update(Tick(264), &ping, TICK_DURATION); // reordered
        // Tick 265 plus half the RTT (1.2 ticks).
        let error = (TickInstant::lit("266.2") - remote.current_estimate()).to_f32();
        assert!(error.abs() < 0.001, "remote clock off by {error} ticks");

        // A normal frame still smooths a one-tick correction at 2%.
        remote.finish_frame();
        remote.update(Tick(266), &ping, TICK_DURATION);
        let error = (TickInstant::lit("266.22") - remote.current_estimate()).to_f32();
        assert!(error.abs() < 0.001, "remote clock off by {error} ticks");

        // With two samples, apply 1 - 0.98² to the newest two-tick correction.
        remote.update(Tick(267), &ping, TICK_DURATION);
        let error = (TickInstant::lit("266.2792") - remote.current_estimate()).to_f32();
        assert!(error.abs() < 0.001, "remote clock off by {error} ticks");
    }

    #[test]
    fn backlog_arrives_after_the_clamped_frame() {
        let ping = high_jitter_ping();
        // Both sparse delivery and a packet for every queued tick.
        for stride in [16, 1] {
            let mut remote = remote_after_handshake();
            remote.update(Tick(152), &ping, TICK_DURATION);
            remote.finish_frame();

            // Only pre-stall packets are ready when the render clock catches up.
            let max_delta = Duration::from_millis(250);
            remote.advance(Duration::from_millis(5500), TICK_DURATION, max_delta);
            remote.update(Tick(154), &ping, TICK_DURATION);
            remote.finish_frame();

            // The receive queue releases the backlog across two ordinary frames.
            for (first, last) in [(155, 284), (285, 320)] {
                remote.advance(TICK_DURATION, TICK_DURATION, max_delta);
                for tick in (first..last).step_by(stride).chain([last]) {
                    remote.update(Tick(tick), &ping, TICK_DURATION);
                }
                remote.finish_frame();
            }
            let error = (TickInstant::lit("321.2") - remote.current_estimate()).to_f32();
            assert!(error.abs() < 0.001, "remote clock off by {error} ticks");

            // Resume smoothing small corrections immediately.
            remote.update(Tick(321), &ping, TICK_DURATION);
            let error = (TickInstant::lit("321.22") - remote.current_estimate()).to_f32();
            assert!(error.abs() < 0.001, "remote clock off by {error} ticks");
        }
    }

    #[test]
    fn delayed_render_time_does_not_advance_the_estimate_twice() {
        let mut remote = remote_after_handshake();
        let ping = PingManager::default();
        remote.update(Tick(500), &ping, TICK_DURATION);
        remote.finish_frame();

        // The clock catches up after the packets. No new sample arrives until the next frame.
        remote.advance(
            Duration::from_secs(5),
            TICK_DURATION,
            Duration::from_millis(250),
        );
        remote.finish_frame();
        remote.update(Tick(501), &ping, TICK_DURATION);
        assert_eq!(remote.current_estimate(), TickInstant::from(Tick(501)));
    }
}
