use crate::ping::plugin::{PingSystems, ServerRate};
use crate::plugin::TimelineSyncPlugin;
use bevy_app::{App, Plugin, PostUpdate};
use bevy_ecs::prelude::*;
use bevy_time::{Fixed, Time};
use core::time::Duration;
use lightyear_core::tick::TickDuration;
use lightyear_core::time::{Instant, TickInstant};
use lightyear_core::timeline::LocalTimeline;

pub struct ServerPlugin;

impl Plugin for ServerPlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<TimelineSyncPlugin>() {
            app.add_plugins(TimelineSyncPlugin);
        }
        app.init_resource::<ServerRate>();
        app.add_systems(PostUpdate, measure_rate.before(PingSystems::Send));
    }
}

// A fixed-step runner may advance even Time<Real> by exactly one tick per update.
// Sample wall time once per server frame, independently of connection count.
fn measure_rate(
    timeline: Res<LocalTimeline>,
    fixed: Res<Time<Fixed>>,
    tick_duration: Res<TickDuration>,
    mut sample: Local<Option<(Instant, TickInstant)>>,
    mut rate: ResMut<ServerRate>,
) {
    let now = Instant::now();
    let tick = timeline.instant(&fixed);
    let (start, first) = *sample.get_or_insert((now, tick));
    let elapsed = now.saturating_duration_since(start);
    if elapsed >= Duration::from_millis(100) {
        rate.0 = simulation_rate(first, tick, tick_duration.0, elapsed);
        *sample = Some((now, tick));
    }
}

fn simulation_rate(
    first: TickInstant,
    last: TickInstant,
    tick_duration: Duration,
    elapsed: Duration,
) -> f32 {
    let rate = (last - first).to_f32() * tick_duration.as_secs_f32() / elapsed.as_secs_f32();
    // Ignore ordinary frame pacing noise and catch-up bursts.
    if rate >= 0.9 || rate <= 0.0 {
        1.0
    } else {
        rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightyear_core::tick::Tick;

    #[test]
    fn measure_simulation_progress_across_tick_wrap_and_recovery() {
        let start = TickInstant::from(Tick(u32::MAX - 1));
        let end = TickInstant::from(Tick(1));
        let dt = Duration::from_nanos(33_333_333);
        assert!((simulation_rate(start, end, dt, Duration::from_millis(400)) - 0.25).abs() < 0.001);
        for ms in [50, 100, 105] {
            assert_eq!(
                simulation_rate(start, end, dt, Duration::from_millis(ms)),
                1.0
            );
        }
    }
}
