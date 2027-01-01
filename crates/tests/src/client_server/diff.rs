use crate::protocol::{CompFull, CompRepliconDiff};
use crate::stepper::*;
use bevy::prelude::*;
use bevy_replicon::bytes::Bytes;
use bevy_replicon::postcard_utils;
use bevy_replicon::prelude::{EntityDiffExt, RepliconPlugins, RepliconTick, RuleFns};
use bevy_replicon::shared::replication::diff::diff_index::DiffIndex;
use bevy_replicon::shared::replication::registry::ReplicationRegistry;
use bevy_replicon::shared::replication::registry::test_fns::TestFnsEntityExt;
use bevy_replicon::shared::replication::storage::ReplicationStorage;
use bevy_replicon::shared::server_entity_map::ServerEntityMap;
use lightyear::prelude::{
    InterpolationMarkerPlugin, InterpolationPlugin, InterpolationRegistrationExt,
    PredictionBuilderExt,
};
use lightyear_connection::network_target::NetworkTarget;
use lightyear_core::prelude::{ConfirmedHistory, HistoryState, Interpolated};
use lightyear_prediction::Predicted;
use lightyear_prediction::manager::{PredictionManager, StateRollbackMetadata};
use lightyear_prediction::plugin::{PredictionMarkerPlugin, PredictionPlugin};
use lightyear_replication::checkpoint::ReplicationCheckpointMap;
use lightyear_replication::diff_history::HistoryDiffReceiver;
use lightyear_replication::prelude::{
    AppComponentExt, InterpolationTarget, PredictionTarget, Replicate,
};
use serde::Serialize;

fn client_entity(stepper: &ClientServerStepper, server_entity: Entity) -> Entity {
    stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .unwrap()
}

fn newest_confirmed_value(app: &App, entity: Entity) -> Option<u32> {
    app.world()
        .entity(entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .and_then(ConfirmedHistory::newest_present)
        .map(|(_, value)| value.0)
}

/// Verifies the end-to-end prediction path for Replicon diff components:
/// server-side `apply_diff` produces diff replication, and the client stores
/// the materialized value in `ConfirmedHistory`.
#[test]
fn diff_prediction_records_confirmed_history_from_replicon_diffs() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());

    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            CompRepliconDiff(0),
        ))
        .id();
    stepper
        .server_app
        .world_mut()
        .entity_mut(server_entity)
        .apply_diff::<CompRepliconDiff>(0)
        .unwrap();

    stepper.frame_step_server_first(1);
    let client_entity = client_entity(&stepper, server_entity);
    assert!(
        stepper
            .client_app()
            .world()
            .entity(client_entity)
            .contains::<Predicted>()
    );
    assert_eq!(
        newest_confirmed_value(stepper.client_app(), client_entity),
        Some(0)
    );

    stepper
        .server_app
        .world_mut()
        .entity_mut(server_entity)
        .apply_diff::<CompRepliconDiff>(1)
        .unwrap();
    stepper.frame_step_server_first(1);

    assert_eq!(
        newest_confirmed_value(stepper.client_app(), client_entity),
        Some(1)
    );
}

/// Verifies the end-to-end interpolation path for Replicon diff components:
/// server-side `apply_diff` produces diff replication, and the client stores
/// the materialized value in `ConfirmedHistory`.
#[test]
fn diff_interpolation_records_confirmed_history_from_replicon_diffs() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());

    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            InterpolationTarget::to_clients(NetworkTarget::All),
            CompRepliconDiff(0),
        ))
        .id();
    stepper
        .server_app
        .world_mut()
        .entity_mut(server_entity)
        .apply_diff::<CompRepliconDiff>(0)
        .unwrap();

    stepper.frame_step_server_first(1);
    let client_entity = client_entity(&stepper, server_entity);
    assert!(
        stepper
            .client_app()
            .world()
            .entity(client_entity)
            .contains::<Interpolated>()
    );
    assert_eq!(
        newest_confirmed_value(stepper.client_app(), client_entity),
        Some(0)
    );

    stepper
        .server_app
        .world_mut()
        .entity_mut(server_entity)
        .apply_diff::<CompRepliconDiff>(1)
        .unwrap();
    stepper.frame_step_server_first(1);

    assert_eq!(
        newest_confirmed_value(stepper.client_app(), client_entity),
        Some(1)
    );
}

#[derive(Serialize)]
enum TestComponentDelta<'a> {
    Snapshot {
        index: DiffIndex,
        component: &'a CompRepliconDiff,
    },
    Diffs {
        index: DiffIndex,
        diffs: &'a [u32],
    },
}

fn diff_snapshot(index: u16, component: CompRepliconDiff) -> Bytes {
    let mut message = Vec::new();
    let wire = TestComponentDelta::Snapshot {
        index: DiffIndex::new(index),
        component: &component,
    };
    postcard_utils::to_extend_mut(&wire, &mut message).unwrap();
    message.into()
}

fn diff_message(index: u16, diffs: &[u32]) -> Bytes {
    let mut message = Vec::new();
    let wire = TestComponentDelta::Diffs {
        index: DiffIndex::new(index),
        diffs,
    };
    postcard_utils::to_extend_mut(&wire, &mut message).unwrap();
    message.into()
}

fn setup_prediction_receive_app() -> (App, bevy_replicon::shared::replication::registry::FnsId) {
    let mut app = App::new();
    app.add_plugins((
        bevy::state::app::StatesPlugin,
        RepliconPlugins,
        PredictionMarkerPlugin,
        PredictionPlugin,
    ));
    app.insert_resource(lightyear_core::prelude::LocalTimeline::default());
    app.insert_resource(ReplicationCheckpointMap::default());
    app.insert_resource(PredictionManager::default());
    app.world_mut().flush();
    app.component::<CompRepliconDiff>()
        .replicate_diff()
        .predict_diff();

    let fns_id = app
        .world_mut()
        .resource_scope(|world, mut registry: Mut<ReplicationRegistry>| {
            let (_, fns_id) =
                registry.register_rule_fns(world, RuleFns::<CompRepliconDiff>::new_diff());
            fns_id
        });
    (app, fns_id)
}

fn setup_interpolation_receive_app() -> (App, bevy_replicon::shared::replication::registry::FnsId) {
    let mut app = App::new();
    app.add_plugins((
        bevy::state::app::StatesPlugin,
        RepliconPlugins,
        InterpolationMarkerPlugin,
        InterpolationPlugin,
    ));
    app.insert_resource(ReplicationCheckpointMap::default());
    app.component::<CompRepliconDiff>()
        .replicate_diff()
        .add_custom_interpolation_diff();

    let fns_id = app
        .world_mut()
        .resource_scope(|world, mut registry: Mut<ReplicationRegistry>| {
            let (_, fns_id) =
                registry.register_rule_fns(world, RuleFns::<CompRepliconDiff>::new_diff());
            fns_id
        });
    (app, fns_id)
}

fn record_checkpoint(app: &mut App, tick: u32) -> RepliconTick {
    let replicon_tick = RepliconTick::new(tick);
    app.world_mut()
        .resource_mut::<ReplicationCheckpointMap>()
        .record(replicon_tick, lightyear_core::prelude::Tick(tick));
    replicon_tick
}

/// Verifies that prediction buffers a newer diff range when its historical
/// base is missing, then materializes both the older and newer states once the
/// older base diff range arrives.
#[test]
fn diff_prediction_materializes_older_diff_after_newer_diff_arrives_first() {
    let (mut app, fns_id) = setup_prediction_receive_app();
    let tick0 = record_checkpoint(&mut app, 0);
    let tick3 = record_checkpoint(&mut app, 3);
    let tick5 = record_checkpoint(&mut app, 5);
    let entity = app.world_mut().spawn(Predicted).id();

    app.world_mut().entity_mut(entity).apply_write(
        diff_snapshot(0, CompRepliconDiff(0)),
        fns_id,
        tick0,
    );
    app.world_mut()
        .entity_mut(entity)
        .apply_write(diff_message(5, &[4, 5]), fns_id, tick5);
    assert_eq!(
        app.world()
            .entity(entity)
            .get::<ConfirmedHistory<CompRepliconDiff>>()
            .unwrap()
            .get_state_at(lightyear_core::prelude::Tick(5)),
        None
    );

    app.world_mut()
        .entity_mut(entity)
        .apply_write(diff_message(3, &[1, 2, 3]), fns_id, tick3);

    let history = app
        .world()
        .entity(entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .unwrap();
    assert_eq!(
        history
            .get_state_at(lightyear_core::prelude::Tick(3))
            .and_then(HistoryState::value),
        Some(&CompRepliconDiff(3))
    );
    assert_eq!(
        history
            .get_state_at(lightyear_core::prelude::Tick(5))
            .and_then(HistoryState::value),
        Some(&CompRepliconDiff(5))
    );
}

/// Verifies that interpolation buffers a newer diff range when its historical
/// base is missing, then materializes both the older and newer states once the
/// older base diff range arrives.
#[test]
fn diff_interpolation_materializes_older_diff_after_newer_diff_arrives_first() {
    let (mut app, fns_id) = setup_interpolation_receive_app();
    let tick0 = record_checkpoint(&mut app, 0);
    let tick3 = record_checkpoint(&mut app, 3);
    let tick5 = record_checkpoint(&mut app, 5);
    let entity = app.world_mut().spawn(Interpolated).id();

    app.world_mut().entity_mut(entity).apply_write(
        diff_snapshot(0, CompRepliconDiff(0)),
        fns_id,
        tick0,
    );
    app.world_mut()
        .entity_mut(entity)
        .apply_write(diff_message(5, &[4, 5]), fns_id, tick5);
    assert_eq!(
        app.world()
            .entity(entity)
            .get::<ConfirmedHistory<CompRepliconDiff>>()
            .unwrap()
            .get_state_at(lightyear_core::prelude::Tick(5)),
        None
    );

    app.world_mut()
        .entity_mut(entity)
        .apply_write(diff_message(3, &[1, 2, 3]), fns_id, tick3);

    let history = app
        .world()
        .entity(entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .unwrap();
    assert_eq!(
        history
            .get_state_at(lightyear_core::prelude::Tick(3))
            .and_then(HistoryState::value),
        Some(&CompRepliconDiff(3))
    );
    assert_eq!(
        history
            .get_state_at(lightyear_core::prelude::Tick(5))
            .and_then(HistoryState::value),
        Some(&CompRepliconDiff(5))
    );
}

/// Verifies that `prune_confirmed_history::<C>` is explicitly ordered before
/// `prune_history_diff_receiver::<C>` within `PostUpdate` (with no schedule
/// ambiguity between them), so the receiver's retained base tick tracks the
/// post-prune floor of `ConfirmedHistory`.
#[test]
fn diff_prediction_prunes_confirmed_history_before_diff_receiver_in_post_update() {
    let (mut app, _) = setup_prediction_receive_app();

    let (confirmed_key, confirmed_pos, diff_key, diff_pos, conflicts) = app
        .world_mut()
        .schedule_scope(PostUpdate, |world, schedule| {
            schedule.initialize(world).unwrap();

            let mut confirmed = None;
            let mut diff = None;
            for (pos, (key, system)) in schedule.systems().unwrap().enumerate() {
                let name = system.name();
                if name.contains("prune_confirmed_history") && name.contains("CompRepliconDiff") {
                    confirmed = Some((key, pos));
                } else if name.contains("prune_history_diff_receiver")
                    && name.contains("CompRepliconDiff")
                {
                    diff = Some((key, pos));
                }
            }
            let (confirmed_key, confirmed_pos) = confirmed
                .expect("prune_confirmed_history::<CompRepliconDiff> must be in PostUpdate");
            let (diff_key, diff_pos) = diff
                .expect("prune_history_diff_receiver::<CompRepliconDiff> must be in PostUpdate");

            let conflicts: Vec<_> = schedule
                .graph()
                .conflicting_systems()
                .iter()
                .filter(|(a, b, _)| {
                    (*a == confirmed_key && *b == diff_key)
                        || (*a == diff_key && *b == confirmed_key)
                })
                .map(|(a, b, _)| (*a, *b))
                .collect();

            (confirmed_key, confirmed_pos, diff_key, diff_pos, conflicts)
        });

    assert!(
        conflicts.is_empty(),
        "prune_confirmed_history ({confirmed_key:?}) and prune_history_diff_receiver ({diff_key:?}) must be explicitly ordered in PostUpdate"
    );
    assert!(
        confirmed_pos < diff_pos,
        "prune_confirmed_history (pos {confirmed_pos}) must run before prune_history_diff_receiver (pos {diff_pos}) in PostUpdate"
    );
}

/// Regression test for #1862: a predicted diff component that stays unchanged
/// past the rollback horizon must still materialize its first subsequent diff
/// without leaving pending diffs that stall state rollback checks.
#[test]
fn diff_prediction_applies_diff_and_rolls_back_after_idle_history_pruning() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());
    stepper
        .client_app()
        .world_mut()
        .resource_mut::<PredictionManager>()
        .rollback_policy
        .max_rollback_ticks = 4;

    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            CompRepliconDiff(0),
            CompFull(0.0),
        ))
        .id();
    stepper
        .server_app
        .world_mut()
        .entity_mut(server_entity)
        .apply_diff::<CompRepliconDiff>(0)
        .unwrap();

    stepper.frame_step_server_first(1);
    let client_entity = client_entity(&stepper, server_entity);
    let initial_floor = stepper
        .client_app()
        .world()
        .entity(client_entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .and_then(|history| history.get_nth_tick(0))
        .expect("initial snapshot should be recorded in ConfirmedHistory");

    // Keep CompRepliconDiff unchanged longer than max_rollback_ticks while
    // another predicted component keeps updating every frame, advancing the
    // ConfirmedHistory floor on each PostUpdate.
    for step in 1..=12 {
        stepper
            .server_app
            .world_mut()
            .entity_mut(server_entity)
            .get_mut::<CompFull>()
            .unwrap()
            .0 = step as f32;
        stepper.frame_step_server_first(1);
    }

    let pruned_floor = stepper
        .client_app()
        .world()
        .entity(client_entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .and_then(|history| history.get_nth_tick(0))
        .expect("ConfirmedHistory should retain the pruned floor value");
    assert!(
        pruned_floor > initial_floor,
        "expected ConfirmedHistory floor ({pruned_floor:?}) to advance past initial tick ({initial_floor:?})"
    );

    // Send the first diff after the idle window alongside a conflicting
    // CompFull update that should trigger a state rollback.
    {
        let mut entity = stepper.server_app.world_mut().entity_mut(server_entity);
        entity.apply_diff::<CompRepliconDiff>(1).unwrap();
        entity.get_mut::<CompFull>().unwrap().0 = 999.0;
    }
    stepper.frame_step_server_first(2);

    let world = stepper.client_app().world();
    let receiver = world
        .resource::<ReplicationStorage>()
        .get::<HistoryDiffReceiver<CompRepliconDiff>>(client_entity)
        .expect("predicted diff entity should have a HistoryDiffReceiver");
    assert!(
        !receiver.has_pending_diffs(),
        "diff after idle history pruning must not stay pending"
    );

    let history = world
        .entity(client_entity)
        .get::<ConfirmedHistory<CompRepliconDiff>>()
        .unwrap();
    let (diff_tick, diff_value) = history
        .newest_present()
        .expect("materialized diff should be present in ConfirmedHistory");
    assert_eq!(diff_value.0, 1);

    assert_eq!(
        world.entity(client_entity).get::<CompFull>(),
        Some(&CompFull(999.0)),
        "state rollback should correct CompFull instead of stalling on a pending diff"
    );
    let last_processed = world
        .resource::<StateRollbackMetadata>()
        .last_processed_confirmed_tick()
        .expect("rollback checks should have processed checkpoints");
    assert!(
        last_processed >= diff_tick,
        "rollback watermark ({last_processed:?}) should advance to at least diff tick ({diff_tick:?})"
    );
}
