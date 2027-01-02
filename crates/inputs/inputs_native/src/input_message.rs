use crate::action_state::{ActionState, InputMarker};
use alloc::vec::Vec;
use bevy_ecs::entity::{EntityMapper, MapEntities};
use bevy_reflect::{FromReflect, Reflect, Reflectable};
use core::cmp::max;
use core::fmt::Debug;
use core::time::Duration;
use lightyear_core::prelude::Tick;
use lightyear_inputs::input_buffer::InputBuffer;
use lightyear_inputs::input_message::{
    ActionStateSequence, Compressed, InputSnapshot, message_start_tick,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub type NativeBuffer<A> = InputBuffer<ActionState<A>, A>;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Reflect)]
pub struct NativeStateSequence<A> {
    states: Vec<Compressed<A>>,
}

impl<A: Debug + Default + PartialEq + Clone + Send + Sync + 'static> InputSnapshot
    for ActionState<A>
{
    fn decay_tick(&mut self, tick_duration: Duration) {}
}

impl<
    A: Serialize
        + DeserializeOwned
        + Clone
        + PartialEq
        + Send
        + Sync
        + Debug
        + Default
        + Reflectable
        + FromReflect
        + 'static,
> ActionStateSequence for NativeStateSequence<A>
{
    type Action = A;
    type Snapshot = ActionState<A>;
    type State = ActionState<A>;
    type Marker = InputMarker<A>;

    fn len(&self) -> usize {
        self.states.len()
    }

    fn get_snapshots_from_message(
        self,
        tick_duration: Duration,
    ) -> impl Iterator<Item = Compressed<Self::Snapshot>> {
        self.states.into_iter().map(|input| match input {
            Compressed::Absent => Compressed::Absent,
            Compressed::SameAsPrecedent => Compressed::SameAsPrecedent,
            Compressed::Input(i) => Compressed::Input(ActionState(i)),
        })
    }

    fn build_from_input_buffer(
        input_buffer: &InputBuffer<Self::Snapshot, Self::Action>,
        num_ticks: usize,
        end_tick: Tick,
    ) -> Option<Self> {
        let buffer_start_tick = input_buffer.start_tick?;
        // Clamp the canonical window to the buffered range. (Unlike leafwing/BEI,
        // native tolerates a leading gap: `Absent` is preserved on the wire.)
        let start_tick = max(message_start_tick(end_tick, num_ticks), buffer_start_tick);

        // find the initial state, (which we convert out of SameAsPrecedent)
        let start_state = input_buffer
            .get(start_tick)
            .map_or(Compressed::Absent, |input| input.into());
        // Pre-size for the full window: one state per tick, so this never
        // reallocates.
        let mut states =
            Vec::with_capacity((end_tick - start_tick).saturating_add(1).max(0) as usize);
        states.push(start_state);

        // Append the other states until the end tick, re-deriving wire
        // compression by comparing neighbors (`get` returns `None` past the
        // buffer end, which encodes as `Absent`).
        let mut tick = start_tick + 1;
        while tick <= end_tick {
            let state = match input_buffer.get(tick) {
                None => Compressed::Absent,
                Some(value) => match input_buffer.get(tick - 1u32) {
                    Some(prev) if prev == value => Compressed::SameAsPrecedent,
                    _ => value.into(),
                },
            };
            states.push(state);
            tick = tick + 1;
        }
        Some(Self { states })
    }

    fn to_snapshot(state: &ActionState<A>) -> Self::Snapshot {
        (*state).clone()
    }

    fn from_snapshot(state: &mut ActionState<A>, snapshot: &Self::Snapshot) {
        *state = snapshot.clone();
    }
}

impl<A: MapEntities> MapEntities for NativeStateSequence<A> {
    fn map_entities<E: EntityMapper>(&mut self, entity_mapper: &mut E) {
        self.states.iter_mut().for_each(|state| {
            if let Compressed::Input(action_state) = state {
                action_state.map_entities(entity_mapper);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::time::Duration;
    use test_log::test;

    #[test]
    fn test_build_sequence_from_buffer() {
        let mut input_buffer = InputBuffer::default();
        input_buffer.set_empty(Tick(2));
        input_buffer.set(Tick(3), ActionState(1));
        input_buffer.set(Tick(7), ActionState(2));

        let sequence =
            NativeStateSequence::<usize>::build_from_input_buffer(&input_buffer, 9, Tick(10))
                .unwrap();
        assert_eq!(
            sequence,
            NativeStateSequence::<usize> {
                states: vec![
                    // tick 2
                    Compressed::Absent,
                    // tick 3
                    Compressed::Input(1),
                    Compressed::SameAsPrecedent,
                    Compressed::SameAsPrecedent,
                    Compressed::SameAsPrecedent,
                    Compressed::Input(2),
                    // Past the buffer end the input is genuinely unknown, so
                    // it encodes as Absent — SameAsPrecedent would claim a
                    // repeat we never observed.
                    Compressed::Absent,
                    Compressed::Absent,
                    Compressed::Absent,
                ],
            }
        );
    }

    #[test]
    fn test_update_buffer_from_sequence() {
        let mut input_buffer = InputBuffer::default();
        let sequence = NativeStateSequence::<i32> {
            states: vec![
                // tick 13
                Compressed::Absent,
                // tick 14
                Compressed::Input(0),
                Compressed::SameAsPrecedent,
                // tick 16
                Compressed::Input(1),
                Compressed::SameAsPrecedent,
                // tick 18
                Compressed::Absent,
                Compressed::SameAsPrecedent,
                // Tick 20
                Compressed::SameAsPrecedent,
            ],
        };
        sequence.update_buffer(&mut input_buffer, Tick(20), Duration::default());
        assert_eq!(input_buffer.get(Tick(20)), None,);
        assert_eq!(input_buffer.get(Tick(19)), None,);
        assert_eq!(input_buffer.get(Tick(18)), None,);
        assert_eq!(input_buffer.get(Tick(17)), Some(&ActionState::<i32>(1)));
        assert_eq!(input_buffer.get(Tick(16)), Some(&ActionState::<i32>(1)));
        assert_eq!(input_buffer.get(Tick(15)), Some(&ActionState::<i32>(0)));
        assert_eq!(input_buffer.get(Tick(14)), Some(&ActionState::<i32>(0)));
        assert_eq!(input_buffer.get(Tick(13)), None,);
    }

    /// Test that the sequence updates the buffer correctly when the sequence's start tick is lower than the input
    /// buffer's start tick
    #[test]
    fn test_update_buffer_from_sequence_lower_start_tick() {
        // Logical contents: start 10, [Input(0), SameAsPrecedent, SameAsPrecedent]
        let mut input_buffer = InputBuffer::default();
        input_buffer.set(Tick(10), ActionState(0));
        input_buffer.set(Tick(11), ActionState(0));
        input_buffer.set(Tick(12), ActionState(0));
        input_buffer.last_remote_tick = Some(Tick(12));
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // tick 7
                Compressed::Absent,
                Compressed::SameAsPrecedent,
                // tick 9
                Compressed::Input(0),
                Compressed::SameAsPrecedent,
                Compressed::SameAsPrecedent,
                Compressed::SameAsPrecedent,
                Compressed::SameAsPrecedent,
                Compressed::Input(1),
            ],
        };
        let mismatch = sequence.update_buffer(&mut input_buffer, Tick(14), Duration::default());
        assert_eq!(mismatch, Some(Tick(14)));
        assert_eq!(input_buffer.get(Tick(14)), Some(&ActionState(1)));
        assert_eq!(input_buffer.get(Tick(13)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(12)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(11)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(10)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(9)), None);
        assert_eq!(input_buffer.get(Tick(8)), None);
        assert_eq!(input_buffer.get(Tick(7)), None);
    }

    #[test]
    fn test_update_buffer_stale_message_keeps_frontier() {
        // A reordered (stale) message ending at or before `last_remote_tick`
        // writes nothing and must not move the confirmed frontier backward.
        let mut input_buffer = InputBuffer::default();
        input_buffer.set(Tick(10), ActionState(0));
        input_buffer.set(Tick(11), ActionState(0));
        input_buffer.set(Tick(12), ActionState(0));
        input_buffer.last_remote_tick = Some(Tick(12));
        // ticks 10..=11, agreeing with the buffer
        let stale = NativeStateSequence::<usize> {
            states: vec![Compressed::Input(0), Compressed::SameAsPrecedent],
        };
        let mismatch = stale.update_buffer(&mut input_buffer, Tick(11), Duration::default());
        assert_eq!(mismatch, None);
        assert_eq!(input_buffer.last_remote_tick, Some(Tick(12)));
        assert_eq!(input_buffer.get(Tick(10)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(11)), Some(&ActionState(0)));
        assert_eq!(input_buffer.get(Tick(12)), Some(&ActionState(0)));
        // A newer message carrying a changed value still mismatches (against
        // the decay-anchored prediction) and advances the frontier.
        let fresh = NativeStateSequence::<usize> {
            states: vec![Compressed::Input(1)],
        };
        let mismatch = fresh.update_buffer(&mut input_buffer, Tick(13), Duration::default());
        assert_eq!(mismatch, Some(Tick(13)));
        assert_eq!(input_buffer.last_remote_tick, Some(Tick(13)));
        assert_eq!(input_buffer.get(Tick(13)), Some(&ActionState(1)));
    }

    #[test]
    fn test_update_buffer_late_message_fills_skipped_ticks() {
        let update = |buffer: &mut _, states: &[usize], end_tick| {
            let states = states.iter().copied().map(Compressed::Input).collect();
            NativeStateSequence { states }.update_buffer(
                buffer,
                Tick(end_tick),
                Duration::default(),
            )
        };
        let values = |buffer: &InputBuffer<_, _>| {
            [10u32, 11, 12, 13, 14].map(|tick| {
                let ActionState(value) = buffer.get(Tick(tick)).unwrap();
                *value
            })
        };
        let mut input_buffer = InputBuffer::default();
        update(&mut input_buffer, &[0], 10);
        // the message with ticks 11..=12 is delayed: ticks 11..=13 repeat tick 10
        update(&mut input_buffer, &[3], 14);
        assert_eq!(values(&input_buffer), [0, 0, 0, 0, 3]);

        let mismatch = update(&mut input_buffer, &[0, 1], 12);
        assert_eq!(mismatch, Some(Tick(12)));
        // tick 13 is still missing, and now repeats tick 12
        assert_eq!(values(&input_buffer), [0, 0, 1, 1, 3]);
        assert_eq!(input_buffer.last_remote_tick, Some(Tick(14)));

        // only tick 13 can still change: the other ticks were received
        let mismatch = update(&mut input_buffer, &[9, 9, 2, 9], 14);
        assert_eq!(mismatch, Some(Tick(13)));
        assert_eq!(values(&input_buffer), [0, 0, 1, 2, 3]);
    }

    #[test]
    fn test_update_buffer_from_sequence_absent() {
        // Logical contents: start 10, [Input(0), Absent, Absent] (runs are
        // stored materialized; `SameAsPrecedent` exists only on the wire).
        let mut input_buffer = InputBuffer::default();
        input_buffer.set(Tick(10), ActionState(0));
        input_buffer.set_empty(Tick(11));
        input_buffer.set_empty(Tick(12));
        input_buffer.last_remote_tick = Some(Tick(12));
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // Tick 11
                Compressed::Absent,
                // Tick 12
                Compressed::SameAsPrecedent,
            ],
        };
        sequence.update_buffer(&mut input_buffer, Tick(12), Duration::default());
        assert_eq!(input_buffer.get(Tick(12)), None);
        assert_eq!(input_buffer.get(Tick(11)), None);
        assert_eq!(input_buffer.get(Tick(10)), Some(&ActionState(0)));
    }

    #[test]
    fn test_update_buffer_from_sequence_present() {
        // Logical contents: start 10, [Absent, Absent] (runs are stored
        // materialized; `SameAsPrecedent` exists only on the wire).
        let mut input_buffer = InputBuffer::default();
        input_buffer.set_empty(Tick(10));
        input_buffer.set_empty(Tick(11));
        input_buffer.last_remote_tick = Some(Tick(11));
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // Tick 9
                Compressed::Input(0),
                // Tick 10
                Compressed::Absent,
                // Tick 11
                Compressed::SameAsPrecedent,
            ],
        };
        let mismatch = sequence.update_buffer(&mut input_buffer, Tick(11), Duration::default());
        assert_eq!(mismatch, None);
        assert_eq!(input_buffer.get(Tick(11)), None);
        assert_eq!(input_buffer.get(Tick(10)), None);
        assert_eq!(input_buffer.get(Tick(9)), None);
    }

    #[test]
    fn test_update_buffer_resolves_wire_runs() {
        // Wire runs resolve while applying: the buffer stores materialized
        // values, never `SameAsPrecedent`.
        let mut input_buffer = InputBuffer::default();
        input_buffer.set(Tick(10), ActionState(0));
        input_buffer.last_remote_tick = Some(Tick(10));
        // Tick 11 repeats tick 10 on the wire and agrees with prediction.
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // Tick 10
                Compressed::Input(0),
                // Tick 11
                Compressed::SameAsPrecedent,
            ],
        };
        let mismatch = sequence.update_buffer(&mut input_buffer, Tick(11), Duration::default());
        assert_eq!(mismatch, None);
        assert_eq!(input_buffer.last_remote_tick, Some(Tick(11)));
        // materialized copy, not a stored run marker
        assert_eq!(input_buffer.get(Tick(11)), Some(&ActionState(0)));

        // `SameAsPrecedent` behind `Absent` resolves to neutral.
        let mut input_buffer = InputBuffer::default();
        input_buffer.set(Tick(10), ActionState(0));
        input_buffer.set_empty(Tick(11));
        input_buffer.last_remote_tick = Some(Tick(11));
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // Tick 12
                Compressed::SameAsPrecedent,
            ],
        };
        let mismatch = sequence.update_buffer(&mut input_buffer, Tick(12), Duration::default());
        assert_eq!(mismatch, None);
        assert_eq!(input_buffer.last_remote_tick, Some(Tick(12)));
        assert_eq!(input_buffer.get(Tick(12)), None);
    }

    /// Build → send → update roundtrip preserves every tick.
    #[test]
    fn test_build_update_roundtrip() {
        let mut sender = InputBuffer::default();
        sender.set(Tick(5), ActionState(0));
        sender.set(Tick(6), ActionState(0));
        sender.set(Tick(7), ActionState(1));
        sender.set(Tick(8), ActionState(1));
        let sequence =
            NativeStateSequence::<i32>::build_from_input_buffer(&sender, 4, Tick(8)).unwrap();

        let mut receiver = InputBuffer::default();
        let mismatch = sequence.update_buffer(&mut receiver, Tick(8), Duration::default());
        assert_eq!(mismatch, Some(Tick(5)));
        for (tick, value) in [(5u32, 0), (6, 0), (7, 1), (8, 1)] {
            assert_eq!(receiver.get(Tick(tick)), Some(&ActionState(value)));
        }
    }

    /// Check that everything after the mismatch is cleared
    #[test]
    fn test_update_buffer_from_sequence_clip_after() {
        // Logical contents: start 10, [Absent, Input(3)]
        let mut input_buffer = InputBuffer::default();
        input_buffer.set_empty(Tick(10));
        input_buffer.set(Tick(11), ActionState(3));
        input_buffer.last_remote_tick = Some(Tick(9));
        let sequence = NativeStateSequence::<usize> {
            states: vec![
                // Tick 10
                Compressed::Input(0),
            ],
        };
        let mismatch = sequence.update_buffer(&mut input_buffer, Tick(10), Duration::default());
        assert_eq!(mismatch, Some(Tick(10)));
        // check that everything after tick 10 is empty
        assert_eq!(input_buffer.get(Tick(11)), None);
        assert_eq!(input_buffer.len(), 1);
    }
}
