use crate::protocol::NativeInput as MyInput;
use crate::stepper::*;
use bevy::prelude::*;
use bevy_replicon::shared::server_entity_map::ServerEntityMap;
use lightyear::input::native::prelude::{InputMarker, NativeBuffer};
use lightyear::input::server::InputRebroadcaster;
use lightyear::prelude::input::native::{ActionState, NativeStateSequence};
use lightyear_connection::network_target::NetworkTarget;
use lightyear_core::prelude::{LocalTimeline, Rollback};
use lightyear_inputs::prelude::client::InputSystems as ClientInputSystems;
use lightyear_inputs::prelude::server::{InputValidationAppExt, authorize_controlled_targets};
use lightyear_link::Link;
use lightyear_link::prelude::LinkConditionerConfig;
use lightyear_messages::plugin::MessageSystems;
use lightyear_prediction::prelude::PredictionManager;
use lightyear_replication::prelude::{ControlledBy, PredictionTarget, Replicate};
use lightyear_replication::prelude::{RoomAllocator, Rooms};
use test_log::test;
use tracing::info;

#[test]
fn stopped_session_does_not_capture_inputs_but_catch_up_does() {
    use lightyear_connection::network_topology::{NetworkTopology, NetworkingMetadata};
    use lightyear_connection::p2p::{P2PRoster, P2PSessionPhase};

    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());
    let world = stepper.client_app().world_mut();
    let player = world.spawn(InputMarker::<MyInput>::default()).id();
    for (phase, captures_input) in [
        (P2PSessionPhase::Stopped, false),
        (P2PSessionPhase::Starting, false),
        (P2PSessionPhase::Joining, true),
        (P2PSessionPhase::Active, true),
        (P2PSessionPhase::Stopped, false),
    ] {
        world.resource_mut::<NetworkingMetadata>().mode = NetworkTopology::P2P(P2PRoster {
            phase,
            ..Default::default()
        });
        world.get_mut::<ActionState<MyInput>>(player).unwrap().0 = MyInput(9);
        world.run_schedule(bevy::app::FixedMain);
        let tick = world.resource::<LocalTimeline>().tick()
            + i32::from(
                world
                    .resource::<lightyear_sync::prelude::LocalTimelineSync>()
                    .input_delay(),
            );
        assert_eq!(
            world
                .get::<NativeBuffer<MyInput>>(player)
                .unwrap()
                .get(tick),
            captures_input.then_some(&ActionState(MyInput(9))),
            "{phase:?}"
        );
    }
}

/// Test a remote client's replicated entity sending inputs to the server
#[test]
fn test_remote_client_replicated_input() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());

    assert!(input_timeline_is_synced(stepper.client_app().world()));

    // SETUP
    // entity controlled by the remote client
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn(Replicate::to_clients(NetworkTarget::All))
        .id();

    stepper.frame_step(2);

    let client_entity = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity was not replicated to client");

    // TEST
    stepper
        .client_app()
        .world_mut()
        .entity_mut(client_entity)
        .insert(InputMarker::<MyInput>::default());
    stepper
        .client_app()
        .world_mut()
        .get_mut::<ActionState<MyInput>>(client_entity)
        .unwrap()
        .0 = MyInput(1);

    stepper.frame_step(1);
    let server_tick = stepper.server_tick();
    let client_tick = stepper.client_tick(0);

    // Client send an InputMessage to the server, who then adds an InputBuffer.
    assert_eq!(
        stepper
            .server_app
            .world()
            .get::<NativeBuffer<MyInput>>(server_entity)
            .unwrap()
            .get(client_tick)
            .unwrap(),
        &ActionState(MyInput(1))
    );

    // Advance to client tick to verify server applies the input
    stepper.frame_step((client_tick.0 - server_tick.0) as usize);

    assert_eq!(
        stepper
            .server_app
            .world()
            .get::<ActionState<MyInput>>(server_entity)
            .unwrap(),
        &ActionState(MyInput(1))
    );
}

/// Test a remote client's predicted entity sending inputs to the server
#[test]
fn test_remote_client_predicted_input() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());

    // SETUP
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
        ))
        .id();

    stepper.frame_step(2);

    let client_predicted = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity was not replicated to client");

    info!(?client_predicted, "client entities");

    // TEST
    stepper
        .client_app()
        .world_mut()
        .entity_mut(client_predicted)
        .insert(InputMarker::<MyInput>::default());
    stepper
        .client_app()
        .world_mut()
        .get_mut::<ActionState<MyInput>>(client_predicted)
        .unwrap()
        .0 = MyInput(2);

    stepper.frame_step(1);
    let server_tick = stepper.server_tick();
    let client_tick = stepper.client_tick(0);

    // ASSERT
    assert_eq!(
        stepper
            .server_app
            .world()
            .get::<NativeBuffer<MyInput>>(server_entity)
            .unwrap()
            .get(client_tick)
            .unwrap(),
        &ActionState(MyInput(2))
    );

    // Advance to client tick to verify server applies the input
    stepper.frame_step((client_tick.0 - server_tick.0) as usize);

    assert_eq!(
        stepper
            .server_app
            .world()
            .get::<ActionState<MyInput>>(server_entity)
            .unwrap(),
        &ActionState(MyInput(2))
    );
}

/// Test remote client inputs: we should be using the last known input value of the remote client, for better prediction accuracy!
///
/// Also checks that during rollbacks we fetch the correct input value even for remote inputs.
///
/// For example if we receive inputs from client 1 with 5 tick delay, then when we are tick 35 we receive
/// the input for tick 30. In that case we should either:
/// - launch a rollback check immediately for tick 30
/// - or at least at tick 35 use the newly received input value for prediction!
#[test]
fn test_input_broadcasting_prediction() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::with_netcode_clients(2));
    let server_recv_delay: i16 = 2;

    // client 0 has some latency to send inputs to the server
    stepper
        .client_of_mut(0)
        .get_mut::<Link>()
        .unwrap()
        .recv
        .conditioner = Some(lightyear_link::LinkConditioner::new(
        LinkConditionerConfig {
            incoming_latency: TICK_DURATION * (server_recv_delay as u32),
            ..default()
        },
    ));

    // SETUP - Create an entity controlled by client 0, predicted by all clients
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            ActionState::<MyInput>::default(),
        ))
        .id();
    stepper.frame_step_server_first(1);

    // Get the predicted entities on both clients
    let client0_predicted = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 0");

    let client1_predicted = stepper.client_apps[1]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 1");

    // Add input markers to client 0, and make sure that it's replicated to client 1
    let client0_tick = stepper.client_tick(0);
    let client1_tick = stepper.client_tick(1);
    info!(
        ?client0_tick,
        ?client1_tick,
        ?client0_predicted,
        ?client1_predicted,
        ?server_entity,
        "Add input marker on client 0"
    );
    stepper.client_apps[0]
        .world_mut()
        .entity_mut(client0_predicted)
        .insert(InputMarker::<MyInput>::default());
    stepper.frame_step(5);

    assert!(
        stepper.client_apps[1]
            .world()
            .get::<NativeBuffer<MyInput>>(client1_predicted)
            .is_some()
    );

    // TEST SCENARIO:
    // Client 0 sends value 10
    stepper.client_apps[0]
        .world_mut()
        .get_mut::<ActionState<MyInput>>(client0_predicted)
        .unwrap()
        .0 = MyInput(10);
    stepper.frame_step(1);
    let client1_tick = stepper.client_tick(1);

    // switch to a different input value so distinction is clear
    stepper.client_apps[0]
        .world_mut()
        .get_mut::<ActionState<MyInput>>(client0_predicted)
        .unwrap()
        .0 = MyInput(5);

    // Step 2 more frames because the input is delayed. And because we need client0 -> server -> client1
    // the client 1 should just have received the Input(10)
    stepper.frame_step_server_first(2);

    // make sure that the client 1 receives them
    let buffer = stepper.client_apps[1]
        .world()
        .get::<NativeBuffer<MyInput>>(client1_predicted)
        .expect("input buffer should exist");
    info!(?buffer, "client 1 tick: {:?}", client1_tick);
    assert_eq!(buffer.last_remote_tick.unwrap(), client1_tick);
    // make sure that the ActionState on client 1's predicted entity has been updated
    let action_state = stepper.client_apps[1]
        .world()
        .get::<ActionState<MyInput>>(client1_predicted)
        .expect("action state should exist");
    assert_eq!(action_state.0, MyInput(10));

    stepper.frame_step_server_first(2);
    // check that the next input has been received
    let action_state = stepper.client_apps[1]
        .world()
        .get::<ActionState<MyInput>>(client1_predicted)
        .expect("action state should exist");
    assert_eq!(action_state.0, MyInput(5));

    // check that during rollbacks, we fetch the input value from the input buffer even for remote inputs
    let check_input =
        move |timeline: Res<LocalTimeline>,
              _rollback: Res<Rollback>,
              q: Single<&ActionState<MyInput>, Without<InputMarker<MyInput>>>| {
            let tick = timeline.tick();
            info!(
                "Checking input value {:?} during rollback. Tick: {:?}",
                q.0, tick
            );
            if tick == client1_tick {
                info!("checking that we fetch old value from the buffer");
                assert_eq!(
                    q.0,
                    MyInput(10),
                    "During rollback, we should fetch the ActionState from the buffer",
                );
            }
            if tick == client1_tick + 3 {
                info!(
                    "checking that the action state stays correct for ticks for which we don't have an input in the buffer. (we predict that it stays the same)"
                );
                assert_eq!(
                    q.0,
                    MyInput(5),
                    "During rollback, we should fetch the ActionState from the buffer",
                );
            }
        };

    stepper.client_apps[1].add_systems(FixedUpdate, check_input);

    // trigger rollback for client 1
    let rollback_tick = client1_tick - 1;
    stepper.client_apps[1].insert_resource(Rollback::FromInputs);
    stepper.client_apps[1]
        .world()
        .resource::<PredictionManager>()
        .set_rollback_tick(rollback_tick);
    stepper.client_apps[1].update();
}

/// Test that a client receives rebroadcasted input even when [`authorize_controlled_targets`] is
/// added as an input validator. Input validators should only be run on a server. Otherwise,
/// [`authorize_controlled_targets`] drops all rebroadcasted inputs sent from the server.
#[test]
fn test_client_side_validator_keeps_rebroadcast_inputs() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::with_netcode_clients(2));
    stepper
        .server_app
        .add_input_validator(authorize_controlled_targets::<NativeStateSequence<MyInput>>);
    for app in &mut stepper.client_apps {
        app.add_input_validator(
            authorize_controlled_targets::<NativeStateSequence<MyInput>>
                .after(MessageSystems::Receive)
                .before(ClientInputSystems::ReceiveInputMessages),
        );
    }

    let client_of_0 = stepper.client_of(0).id();
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            ActionState::<MyInput>::default(),
            ControlledBy {
                owner: client_of_0,
                lifetime: Default::default(),
            },
        ))
        .id();
    stepper.frame_step_server_first(1);
    let client0_predicted = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 0");
    let client1_predicted = stepper.client_apps[1]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 1");
    stepper.client_apps[0]
        .world_mut()
        .entity_mut(client0_predicted)
        .insert(InputMarker::<MyInput>::default());
    stepper.frame_step(5);

    // Set Client 0's input.
    stepper.client_apps[0]
        .world_mut()
        .get_mut::<ActionState<MyInput>>(client0_predicted)
        .unwrap()
        .0 = MyInput(10);

    // Make client 0 send the input to the server. The server should then rebroadcast the input to
    // client 1.
    stepper.frame_step_server_first(4);

    // Client 1 should receive the rebroadcasted input.
    let last_remote_tick = stepper.client_apps[1]
        .world()
        .get::<NativeBuffer<MyInput>>(client1_predicted)
        .and_then(|buffer| buffer.last_remote_tick);
    assert!(
        last_remote_tick.is_some(),
        "client 1 received none of client 0's rebroadcast input"
    );
}

/// Test the server can rebroadcast inputs to custom targets
#[test]
fn test_input_custom_rebroadcast() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::with_netcode_clients(3));
    let server_recv_delay: i16 = 2;

    // client 0 has some latency to send inputs to the server
    stepper
        .client_of_mut(0)
        .get_mut::<Link>()
        .unwrap()
        .recv
        .conditioner = Some(lightyear_link::LinkConditioner::new(
        LinkConditionerConfig {
            incoming_latency: TICK_DURATION * (server_recv_delay as u32),
            ..default()
        },
    ));

    // SETUP - Create an entity controlled by client 0, predicted by all clients
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            ActionState::<MyInput>::default(),
        ))
        .id();
    stepper.frame_step_server_first(1);

    // Add rooms only for clients 0 and 1 (but NOT the entity, so it stays visible to all clients)
    let room = stepper
        .server_app
        .world_mut()
        .resource_mut::<RoomAllocator>()
        .allocate();

    let client_of0 = stepper.client_of(0).id();
    let client_of1 = stepper.client_of(1).id();
    stepper
        .server_app
        .world_mut()
        .entity_mut(client_of0)
        .insert(Rooms::single(room));
    stepper
        .server_app
        .world_mut()
        .entity_mut(client_of1)
        .insert(Rooms::single(room));
    stepper.frame_step_server_first(1);

    // make sure that ClientOf 0 only rebroadcasts inputs to the room (so to client 1)
    stepper
        .client_of_mut(0)
        .insert(InputRebroadcaster::<MyInput>::Room(room));

    // Get the predicted entities on both clients
    let client0_predicted = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 0");

    let client1_predicted = stepper.client_apps[1]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 1");

    let client2_predicted = stepper.client_apps[2]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity not replicated to client 2");

    // Add input markers to client 0, and make sure that it's replicated to client 1 but not to client 2
    // because the input message is not broadcasted to client 2
    let client0_tick = stepper.client_tick(0);
    let client1_tick = stepper.client_tick(1);
    info!(?client0_tick, ?client1_tick, "Add input marker on client 0");
    stepper.client_apps[0]
        .world_mut()
        .entity_mut(client0_predicted)
        .insert(InputMarker::<MyInput>::default());
    stepper.frame_step(5);

    assert!(
        stepper.client_apps[1]
            .world()
            .get::<NativeBuffer<MyInput>>(client1_predicted)
            .is_some()
    );
    assert!(
        stepper.client_apps[2]
            .world()
            .get::<NativeBuffer<MyInput>>(client2_predicted)
            .is_none()
    );
}

// /// Test a remote client's pre-predicted entity sending inputs to the server
// #[test]
// fn test_remote_client_prepredicted_entity_input() {
//     let mut stepper = ClientServerStepper::default();
//
//     // SETUP
//     let client_pre_predicted_entity = stepper
//         .client_app
//         .world_mut()
//         .spawn((client::Replicate::default(), PrePredicted::default()))
//         .id();
//
//     for _ in 0..10 {
//         stepper.frame_step();
//     }
//
//     let server_pre_predicted_entity = stepper
//         .server_app
//         .world_mut()
//         .query_filtered::<Entity, With<PrePredicted>>()
//         .single(stepper.server_app.world())
//         .unwrap();
//
//     // Replicate back the pre-predicted entity
//     stepper
//         .server_app
//         .world_mut()
//         .entity_mut(server_pre_predicted_entity)
//         .insert(Replicate::default());
//
//     stepper.frame_step();
//     stepper.frame_step();
//
//     // TEST
//     stepper
//         .client_app
//         .world_mut()
//         .entity_mut(client_pre_predicted_entity)
//         .insert(InputMarker::<MyInput>::default());
//     stepper
//         .client_app
//         .world_mut()
//         .get_mut::<ActionState<MyInput>>(client_pre_predicted_entity)
//         .unwrap()
//         .value = Some(MyInput(4));
//
//     stepper.frame_step();
//     let server_tick = stepper.server_tick();
//     let client_tick = stepper.client_tick();
//
//     // ASSERT
//     assert_eq!(
//         stepper
//             .server_app
//             .world()
//             .get::<NativeBuffer<MyInput>>(server_pre_predicted_entity)
//             .unwrap()
//             .get(client_tick)
//             .unwrap(),
//         &ActionState {
//             value: Some(MyInput(4))
//         }
//     );
//
//     // Advance to client tick to verify server applies the input
//     for tick in (server_tick.0 as usize)..(client_tick.0 as usize) {
//         stepper.frame_step();
//     }
//
//     assert_eq!(
//         stepper
//             .server_app
//             .world()
//             .get::<ActionState<MyInput>>(server_pre_predicted_entity)
//             .unwrap(),
//         &ActionState {
//             value: Some(MyInput(4))
//         }
//     );
// }

// /// Test local client inputs being sent to the server
// #[test]
// fn test_local_client_input_to_server() {
//     // Note: In a host-server mode, local client inputs are automatically
//     // applied to the server as they share the same process
//     let mut stepper = ClientServerStepper::default();
//
//     // SETUP
//     // Entity controlled by the local client
//     let local_entity = stepper
//         .server_app
//         .world_mut()
//         .spawn((
//             Replicate {
//                 sync: SyncTarget {
//                     prediction: NetworkTarget::All,
//                     ..default()
//                 },
//                 ..default()
//             },
//             InputMarker::<MyInput>::default(),
//         ))
//         .id();
//
//     for _ in 0..10 {
//         stepper.frame_step();
//     }
//
//     // TEST
//     // In host-server mode, we can directly set the input on the server entity
//     // and it will be used in the next frame
//     stepper
//         .server_app
//         .world_mut()
//         .get_mut::<ActionState<MyInput>>(local_entity)
//         .unwrap()
//         .value = Some(MyInput(5));
//
//     stepper.frame_step();
//
//     // ASSERT
//     assert_eq!(
//         stepper
//             .server_app
//             .world()
//             .get::<ActionState<MyInput>>(local_entity)
//             .unwrap(),
//         &ActionState {
//             value: Some(MyInput(5))
//         }
//     );
// }
//
// /// Test local host-server client inputs being sent to remote client for prediction
// #[test]
// fn test_local_client_input_for_prediction() {
//     let mut stepper = ClientServerStepper::default();
//
//     // SETUP
//     // Entity controlled by the local client
//     let local_entity = stepper
//         .server_app
//         .world_mut()
//         .spawn((
//             Replicate {
//                 sync: SyncTarget {
//                     prediction: NetworkTarget::All,
//                     ..default()
//                 },
//                 ..default()
//             },
//             InputMarker::<MyInput>::default(),
//         ))
//         .id();
//
//     for _ in 0..10 {
//         stepper.frame_step();
//     }
//
//     let local_confirmed = stepper
//         .client_app
//         .world()
//         .resource::<client::ConnectionManager>()
//         .replication_receiver
//         .remote_entity_map
//         .get_local(local_entity)
//         .expect("entity was not replicated to client");
//
//     let local_predicted = stepper
//         .client_app
//         .world()
//         .get::<Confirmed>(local_confirmed)
//         .unwrap()
//         .predicted
//         .unwrap();
//
//     // TEST
//     // Set input on the server entity which should be broadcasted to clients
//     stepper
//         .server_app
//         .world_mut()
//         .get_mut::<ActionState<MyInput>>(local_entity)
//         .unwrap()
//         .value = Some(MyInput(6));
//
//     // Run server first, then client, so the server's rebroadcasted inputs can be read by the client
//     stepper.advance_time(stepper.frame_duration);
//     stepper.server_app.update();
//     stepper.client_app().update();
//
//     let server_tick = stepper.server_tick();
//
//     // ASSERT
//     // For input broadcasting, we write the remote client inputs to the Predicted entity only
//     assert_eq!(
//         stepper
//             .client_app
//             .world()
//             .get::<NativeBuffer<MyInput>>(local_predicted)
//             .unwrap()
//             .get(server_tick)
//             .unwrap(),
//         &ActionState {
//             value: Some(MyInput(6))
//         }
//     );
// }

/// The first rebroadcast input for a remote entity adds its `InputBuffer` and `ActionState` through
/// `Commands`. If replication despawns that entity in the same `PreUpdate`, before the commands are
/// applied, the client should ignore the input instead of panicking.
#[test]
fn test_first_rebroadcast_input_for_entity_despawned_in_same_frame() {
    let mut stepper = ClientServerStepper::from_config(StepperConfig::with_netcode_clients(2));

    // SETUP - Create an entity controlled by client 0, predicted by all clients
    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn((
            Replicate::to_clients(NetworkTarget::All),
            PredictionTarget::to_clients(NetworkTarget::All),
            ActionState::<MyInput>::default(),
        ))
        .id();
    stepper.frame_step_server_first(1);

    let client_entity = |stepper: &ClientServerStepper, client_id: usize| {
        stepper.client_apps[client_id]
            .world()
            .resource::<ServerEntityMap>()
            .to_client()
            .get(&server_entity)
            .copied()
            .expect("entity was not replicated to client")
    };
    let client0_predicted = client_entity(&stepper, 0);
    let client1_predicted = client_entity(&stepper, 1);

    // TEST
    // Client 0 starts sending inputs, and the server despawns the entity right away, so client 1
    // receives the first rebroadcast input together with the despawn.
    stepper.client_apps[0]
        .world_mut()
        .entity_mut(client0_predicted)
        .insert(InputMarker::<MyInput>::default());
    assert!(
        stepper.client_apps[1]
            .world()
            .get::<NativeBuffer<MyInput>>(client1_predicted)
            .is_none(),
        "client 1 should not have received any input for the entity yet"
    );
    stepper.server_app.world_mut().despawn(server_entity);
    stepper.frame_step(6);

    assert!(
        stepper.client_apps[1]
            .world()
            .get_entity(client1_predicted)
            .is_err()
    );
}

/// Same as [`test_first_rebroadcast_input_for_entity_despawned_in_same_frame`], but on the server:
/// the first input for an entity is received in the same `PreUpdate` as a system despawns it.
#[test]
fn test_first_input_for_entity_despawned_in_same_frame_on_server() {
    #[derive(Resource)]
    struct DespawnTarget(Entity);

    let mut stepper = ClientServerStepper::from_config(StepperConfig::single());
    stepper.server_app.add_systems(
        PreUpdate,
        (|target: Res<DespawnTarget>, mut commands: Commands| {
            commands.entity(target.0).try_despawn();
        })
        .run_if(resource_exists::<DespawnTarget>)
        .after(MessageSystems::Receive)
        // Apply the despawn in the same sync point as the commands of the system that receives the
        // inputs, just before them.
        .before_ignore_deferred(lightyear_inputs::server::InputSystems::ReceiveInputs),
    );

    let server_entity = stepper
        .server_app
        .world_mut()
        .spawn(Replicate::to_clients(NetworkTarget::All))
        .id();
    stepper.frame_step(2);
    let client_entity = stepper.client_apps[0]
        .world()
        .resource::<ServerEntityMap>()
        .to_client()
        .get(&server_entity)
        .copied()
        .expect("entity was not replicated to client");

    // Send the first input, and despawn the entity when the server receives it.
    stepper
        .client_app()
        .world_mut()
        .entity_mut(client_entity)
        .insert(InputMarker::<MyInput>::default());
    stepper.client_app().update();
    assert!(
        stepper
            .server_app
            .world()
            .get::<NativeBuffer<MyInput>>(server_entity)
            .is_none(),
        "the server should not have received any input for the entity yet"
    );
    stepper
        .server_app
        .insert_resource(DespawnTarget(server_entity));
    stepper.frame_step(2);

    assert!(
        stepper
            .server_app
            .world()
            .get_entity(server_entity)
            .is_err()
    );
}
