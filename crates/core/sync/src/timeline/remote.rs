use crate::ping::manager::PingManager;
use crate::timeline::sync::SyncTargetTimeline;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::prelude::*;
use bevy_reflect::Reflect;
use bevy_time::{Real, Time, Virtual};
use core::time::Duration;
use lightyear_connection::client::Connected;
use lightyear_connection::network_topology::{NetworkTopology, NetworkingMetadata};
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
    /// Returns true if we have received a packet from the remote peer this frame
    received_packet: bool,
    /// Most recent tick received from the Server
    last_received_tick: Option<Tick>,
    /// Our estimate of the offset of the remote timeline compared with our estimate
    /// if we just updated the timeline without any adjustments
    ///
    /// We don't touch the remote estimate directly but only modify the offset.
    offset: TickDelta,
    /// Tick progression relative to wall time on a conventional server link.
    simulation_rate: f32,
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
    /// Indicator for whether this is the first estimate or not
    first_estimate: bool,
}

impl Default for RemoteEstimate {
    fn default() -> Self {
        Self {
            received_packet: false,
            last_received_tick: None,
            offset: TickDelta::from(0),
            simulation_rate: 1.0,
            min_ema_alpha: 0.02,
            max_ema_alpha: 0.10,
            handshake_pings: 3,
            first_estimate: true,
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
    /// Current server simulation seconds per wall second.
    pub fn simulation_rate(&self) -> f32 {
        self.simulation_rate
    }

    fn advance_estimate(&mut self, delta: Duration, tick_duration: Duration) {
        self.apply_duration(delta.mul_f32(self.simulation_rate), tick_duration);
    }

    fn apply_server_rate(
        &mut self,
        rate: f32,
        rtt: Duration,
        tick_duration: Duration,
        clamped: bool,
    ) {
        let previous = self.simulation_rate;
        self.simulation_rate = rate;
        // A blocked client stops sending pings. The latest rate can predate a
        // server slowdown, so anchor to the newest tick on the clamped frame.
        if !clamped && previous == 1.0 && rate == 1.0 {
            return;
        }
        // Entering or leaving a slowdown invalidates the old phase estimate.
        // During a slowdown keep filtering small errors, but don't spend seconds
        // correcting a backlog or a missed rate change at the reduced packet rate.
        if let Some(tick) = self.last_received_tick {
            let transit = TickDelta::from_duration(rtt / 2, tick_duration) * rate;
            let sample = TickInstant::from(tick) + transit;
            if clamped
                || previous == 1.0
                || rate == 1.0
                || (sample - self.current_estimate()).to_f32().abs() > 1.0
            {
                self.offset = sample - self.now();
            }
        }
    }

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

    // TODO: maybe include remote overstep?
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
    /// This method will only update the estimate if the received tick is newer than
    /// the previously received tick.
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
            // only update if the remote tick is newer than the last received tick
            self.context.received_packet = true;
            self.context.last_received_tick = Some(remote_tick);

            // we have received the packet now, so the remote must already be at RTT/2 ahead
            let network_delay = TickDelta::from_duration(ping_manager.rtt() / 2, tick_duration)
                * self.simulation_rate;
            let new_estimate = TickInstant::from(remote_tick) + network_delay;
            let ideal_estimate = self.now();

            let raw_offset = new_estimate - ideal_estimate;
            let old_offset = self.offset;

            // for the first time, don't apply smoothing
            if self.context.first_estimate {
                self.offset = raw_offset;
                self.context.first_estimate = false;
            } else {
                // the smoothing depends on the amount of jitter
                let jitter_ms = ping_manager.jitter().as_millis() as f32;
                let alpha = self.ema_alpha(jitter_ms);
                let smoothed_offset = self.offset * (1.0 - alpha) + raw_offset * alpha;
                trace!(?new_estimate, ?ideal_estimate, old_offset = ?self.offset, new_offset = ?smoothed_offset, ?jitter_ms, ?alpha, "Update RemoteTimeline offset");
                self.offset = smoothed_offset;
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
            timeline.simulation_rate = 1.0;
            timeline.received_packet = false;
            timeline.offset = TickDelta::from(0);
            timeline.first_estimate = true;
            timeline.last_received_tick = None;
        }
    }

    /// Calculates a dynamic EMA smoothing factor (alpha) based on network jitter.
    ///
    /// The alpha value is determined as follows:
    /// - If jitter is 1ms or lower, alpha is 0.1.
    /// - If jitter is 5ms or higher, alpha is 0.03.
    /// - Between 1ms and 5ms jitter, alpha decreases linearly from 0.1 to 0.03.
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

/// Process the newest accepted pong after transport has drained the frame.
pub(crate) fn apply_server_rate(
    metadata: Res<NetworkingMetadata>,
    real: Res<Time<Real>>,
    virtual_time: Res<Time<Virtual>>,
    tick_duration: Res<TickDuration>,
    mut links: Query<(&mut RemoteTimeline, &PingManager)>,
) {
    if let NetworkTopology::Client(entity) = metadata.mode
        && let Ok((mut timeline, ping)) = links.get_mut(entity)
        && timeline.received_packet()
    {
        timeline.apply_server_rate(
            ping.simulation_rate,
            ping.rtt(),
            tick_duration.0,
            real.delta() > virtual_time.max_delta(),
        );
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
    fixed_time: Res<Time<Real>>,
    tick_duration: Res<TickDuration>,
    rollback: Option<Res<Rollback>>,
    mut query: Query<&mut RemoteTimeline, With<Linked>>,
) {
    if rollback.is_some() {
        return;
    }
    let delta = fixed_time.delta();
    query.iter_mut().for_each(|mut t| {
        t.advance_estimate(delta, tick_duration.0);
    })
}

/// Reset the bool that tracks if we received a packet this frame
pub(crate) fn reset_received_packet_remote_timeline(
    mut query: Query<&mut RemoteTimeline, With<Linked>>,
) {
    query.iter_mut().for_each(|mut t| {
        t.context.received_packet = false;
    });
}

impl SyncTargetTimeline for RemoteTimeline {
    fn current_estimate(&self) -> TickInstant {
        self.now + self.offset
    }

    fn is_initialized(&self) -> bool {
        self.last_received_tick.is_some()
    }

    fn received_packet(&self) -> bool {
        self.received_packet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_clock_tracks_sustained_slowdown_and_recovery() {
        let dt = Duration::from_nanos(33_333_333);
        let mut remote = RemoteTimeline(Timeline {
            context: RemoteEstimate {
                handshake_pings: 0,
                ..Default::default()
            },
            ..Default::default()
        });
        let mut ping = PingManager::default();
        ping.rtt_estimator_ewma.final_stats.rtt = Duration::from_millis(80);
        ping.rtt_estimator_ewma.final_stats.jitter = Duration::from_millis(20);
        remote.update(Tick(100), &ping, dt);
        // A 30 Hz server completes only one tick per four nominal intervals.
        // The first packet arrives before the next pong reports the new rate.
        remote.advance_estimate(dt * 4, dt);
        remote.update(Tick(101), &ping, dt);
        for tick in 102..=153 {
            remote.advance_estimate(dt * 4, dt);
            remote.update(Tick(tick), &ping, dt);
            remote.apply_server_rate(0.25, ping.rtt(), dt, false);
            let lead = (remote.current_estimate() - TickInstant::from(Tick(tick))).to_f32();
            assert!((lead - 0.3).abs() < 0.001, "lead at {tick} was {lead}");
        }
        remote.advance_estimate(dt, dt);
        remote.update(Tick(154), &ping, dt);
        remote.apply_server_rate(1.0, ping.rtt(), dt, false);
        remote.advance_estimate(dt, dt);
        assert!(
            (remote.current_estimate() - TickInstant::lit("156.2"))
                .to_f32()
                .abs()
                < 0.001
        );

        // A client stall can span a second slowdown with no new ping exchange.
        remote.advance_estimate(dt * 69, dt);
        remote.update(Tick(170), &ping, dt);
        remote.apply_server_rate(1.0, ping.rtt(), dt, true);
        assert!(
            (remote.current_estimate() - TickInstant::lit("171.2"))
                .to_f32()
                .abs()
                < 0.001
        );
    }
}
