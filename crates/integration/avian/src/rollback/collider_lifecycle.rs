//! Rollback can restore collider data after Avian's removal observers have already run, so we need
//! to manage collider lifecycles ourselves.

use super::*;
use alloc::collections::BTreeSet;
use bevy_ecs::entity_disabling::Disabled;

// PredictionDisable, DisabledDuringRollback and custom filters only hide colliders from queries.
fn is_physical_collider(world: &World, collider: Entity) -> bool {
    world.get_entity(collider).is_ok_and(|entity| {
        entity.contains::<ColliderMarker>()
            && !entity.contains::<ColliderDisabled>()
            && !entity.contains::<Disabled>()
    })
}

#[derive(Default)]
pub(super) struct ColliderLifecycleBuffers {
    invalid_proxies: Vec<ColliderTreeProxyKey>,
    removed_colliders: Vec<Entity>,
    cleanup_changes: ContactStatusChangeQueue,
}

/// Avian can't split an island if its body query can't see every member (see: lightyear#1827).
fn skip_incomplete_islands(
    world: &World,
    colliders: &mut Vec<Entity>,
    body_nodes: Query<&BodyIslandNode, Allow<Disabled>>,
) {
    let Some(islands) = world.get_resource::<PhysicsIslands>() else {
        return;
    };
    let contacts = world.resource::<ContactGraph>();
    let island_of = |id| islands.contact_node(id).map(|node| node.island_id());
    let mut incomplete = BTreeSet::new();

    for pair in colliders
        .iter()
        .flat_map(|&collider| contacts.contact_pairs_with(collider))
    {
        let Some(id) = island_of(pair.contact_id) else {
            continue;
        };
        // Static bodies never have an island node. Use the saved flags because the body itself may
        // no longer exist. Also, check the body rather than the collider.
        let missing = |body: Option<Entity>, static_flag| {
            !pair.flags.contains(static_flag)
                && body.is_some_and(|body| {
                    body_nodes
                        .get(body)
                        .ok()
                        .is_none_or(|node| node.island_id() != id)
                })
        };
        if missing(pair.body1, ContactPairFlags::STATIC1)
            || missing(pair.body2, ContactPairFlags::STATIC2)
        {
            incomplete.insert(id);
        }
    }

    if !incomplete.is_empty() {
        colliders.retain(|&collider| {
            !contacts
                .contact_edges_with(collider)
                .any(|edge| island_of(edge.id).is_some_and(|id| incomplete.contains(&id)))
        });
    }
}

/// Remove stale colliders before replay without emitting events.
pub(super) fn reconcile_collider_lifecycle(
    world: &mut World,
    body_nodes: &mut QueryState<&BodyIslandNode, Allow<Disabled>>,
    mut buffers: Local<ColliderLifecycleBuffers>,
) {
    let ColliderLifecycleBuffers {
        invalid_proxies,
        removed_colliders,
        cleanup_changes,
    } = &mut *buffers;
    invalid_proxies.clear();
    removed_colliders.clear();

    for tree_type in [
        ColliderTreeType::Dynamic,
        ColliderTreeType::Kinematic,
        ColliderTreeType::Static,
        ColliderTreeType::Standalone,
    ] {
        let tree = world.resource::<ColliderTrees>().tree_for_type(tree_type);
        for (index, proxy) in tree.proxies.iter() {
            if !is_physical_collider(world, proxy.collider) {
                invalid_proxies.push(ColliderTreeProxyKey::new(
                    ProxyId::new(index as u32),
                    tree_type,
                ));
                removed_colliders.push(proxy.collider);
            }
        }
    }

    // Contacts can outlive tree entries. Full entity IDs distinguish reused indices.
    let contacts = world.resource::<ContactGraph>();
    for pair in contacts.iter_active().chain(contacts.iter_sleeping()) {
        for collider in [pair.collider1, pair.collider2] {
            if !is_physical_collider(world, collider) {
                removed_colliders.push(collider);
            }
        }
    }

    if removed_colliders.is_empty() {
        return;
    }

    // Remove each collider's graph node and contacts only once.
    removed_colliders.sort_unstable();
    removed_colliders.dedup();

    for &collider in removed_colliders.iter() {
        // A hidden collider's key may not have rolled back. Re-enabling it with that key could
        // overwrite another collider's slot.
        if let Some(mut current_key) = world.get_mut::<ColliderTreeProxyKey>(collider) {
            current_key.set_if_neq(ColliderTreeProxyKey::PLACEHOLDER);
        }
    }

    let mut trees = world.resource_mut::<ColliderTrees>();
    for &key in invalid_proxies.iter() {
        trees
            .tree_for_type_mut(key.tree_type())
            .remove_proxy(key.id());
    }
    let mut moved_proxies = world.resource_mut::<MovedProxies>();
    for key in invalid_proxies.iter() {
        moved_proxies.remove(key);
    }

    skip_incomplete_islands(world, removed_colliders, body_nodes.query(world));
    let mut contacts = world.resource_mut::<ContactGraph>();
    cleanup_changes.clear();
    for &collider in removed_colliders.iter() {
        contacts.remove_collider_with(collider, |graph, contact_id| {
            let edge = graph.edge_weight(contact_id.into()).unwrap();
            if edge.is_touching()
                && let (Some(body1), Some(body2)) = (edge.body1, edge.body2)
            {
                cleanup_changes.push(ContactStatusChange::StoppedGeneratingConstraints {
                    contact_id,
                    body1,
                    body2,
                });
            }
        });
    }

    if !cleanup_changes.is_empty() {
        // Let Avian unlink constraints and wake sleeping islands before the first replayed tick.
        // Flush only our removals; leave the snapshot's pending changes to be replayed.
        let mut swap_queue = |world: &mut World| {
            core::mem::swap(
                &mut *world.resource_mut::<ContactStatusChangeQueue>(),
                cleanup_changes,
            );
        };
        swap_queue(world);
        FlushContactStatusChangeQueue.apply(world);
        swap_queue(world);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::LightyearAvianPlugin;

    #[cfg(feature = "2d")]
    use bevy_math::Vec2 as Vector;
    #[cfg(feature = "3d")]
    use bevy_math::Vec3 as Vector;

    use bevy_app::PluginGroup;
    use bevy_ecs::system::RunSystemOnce;
    use bevy_time::TimeUpdateStrategy::FixedTimesteps;
    use bevy_transform::components::Transform;
    use lightyear_connection::network_topology::{NetworkTopology, NetworkingMetadata};
    use lightyear_core::{plugin::CorePlugins, prelude::*};
    use lightyear_prediction::{
        manager::StateRollbackMetadata, plugin::PredictionPlugin, prelude::*,
    };
    use lightyear_sync::prelude::{InputTimelineConfig, LocalTimelineSync};

    const TICK_DURATION: core::time::Duration = core::time::Duration::from_micros(15_625);

    fn test_app(islands_enabled: bool) -> App {
        let mut physics = PhysicsPlugins::default().with_length_unit(64.0).build();

        if !islands_enabled {
            physics = physics
                .disable::<IslandPlugin>()
                .disable::<IslandSleepingPlugin>();
        }

        let mut app = App::new();

        // Register before plugins initialize their observer queries.
        app.world_mut()
            .register_disabling_component::<TemporarilyHidden>();

        app.add_plugins((
            bevy_app::TaskPoolPlugin::default(),
            bevy_time::TimePlugin,
            bevy_transform::TransformPlugin,
            CorePlugins {
                tick_duration: TICK_DURATION,
            },
            PredictionPlugin,
            physics,
            LightyearAvianPlugin {
                register_physics_components: false,
                update_syncs_manually: true,
                rollback_resources: true,
                ..Default::default()
            },
        ));

        app.init_resource::<bevy_replicon::shared::replication::storage::ReplicationStorage>();
        app.insert_resource(PredictionManager::default());
        app.init_resource::<InputTimelineConfig>();
        app.init_resource::<LocalTimelineSync>();
        app.world_mut()
            .resource_mut::<LocalTimelineSync>()
            .set_synced(true);

        let client = app.world_mut().spawn_empty().id();

        app.world_mut().resource_mut::<NetworkingMetadata>().mode = NetworkTopology::Client(client);
        app.local_rollback::<Position>();
        app.local_rollback::<LinearVelocity>();
        app.insert_resource(Gravity(-Vector::Y * 3_500.0));
        app.insert_resource(SubstepCount(6));
        app.insert_resource(FixedTimesteps(1));
        app.finish();
        app.cleanup();
        app
    }

    fn wall_components(position: Vector) -> impl Bundle {
        #[cfg(feature = "2d")]
        let collider = Collider::rectangle(128.0, 32.0);
        #[cfg(feature = "3d")]
        let collider = Collider::cuboid(128.0, 32.0, 128.0);

        (
            RigidBody::Static,
            collider,
            Position(position),
            Rotation::default(),
            transform_at(position),
        )
    }

    fn spawn_body(app: &mut App, position: Vector) -> Entity {
        #[cfg(feature = "2d")]
        let collider = Collider::circle(32.0);
        #[cfg(feature = "3d")]
        let collider = Collider::sphere(32.0);

        app.world_mut()
            .spawn((
                Predicted,
                RigidBody::Dynamic,
                collider,
                Position(position),
                Rotation::default(),
                transform_at(position),
                CollidingEntities::default(),
            ))
            .id()
    }

    fn transform_at(position: Vector) -> Transform {
        #[cfg(feature = "2d")]
        let translation = position.extend(0.0);
        #[cfg(feature = "3d")]
        let translation = position;

        Transform::from_translation(translation)
    }

    fn step(app: &mut App, ticks: usize) {
        for _ in 0..ticks {
            app.update();
        }
    }

    fn rollback_to(app: &mut App, tick: Tick) {
        app.world_mut()
            .resource_mut::<StateRollbackMetadata>()
            .request_forced_rollback(tick);
        app.update();
    }

    fn proxy_count(app: &App, collider: Entity) -> usize {
        app.world()
            .resource::<ColliderTrees>()
            .iter_trees()
            .map(|tree| {
                tree.proxies
                    .iter()
                    .filter(|(_, proxy)| proxy.collider == collider)
                    .count()
            })
            .sum()
    }

    #[derive(Clone, Copy, Debug)]
    enum Removal {
        Despawn,
        Component,
        ColliderDisabled,
        EntityDisabled,
    }

    impl Removal {
        const ALL: [Self; 4] = [
            Self::Despawn,
            Self::Component,
            Self::ColliderDisabled,
            Self::EntityDisabled,
        ];

        fn apply(self, world: &mut World, collider: Entity) {
            let mut entity = world.entity_mut(collider);
            match self {
                Self::Despawn => entity.despawn(),
                Self::Component => {
                    entity.remove::<Collider>();
                }
                Self::ColliderDisabled => {
                    entity.insert(ColliderDisabled);
                }
                Self::EntityDisabled => {
                    entity.insert(Disabled);
                }
            }
        }
    }

    #[derive(Component)]
    struct TemporarilyHidden;

    #[test]
    fn physically_disabled_hidden_colliders_reset_their_proxy_keys() {
        let mut app = test_app(true);
        let wall = app.world_mut().spawn(wall_components(Vector::ZERO)).id();
        let other = app
            .world_mut()
            .spawn(wall_components(Vector::X * 256.0))
            .id();

        step(&mut app, 2);

        let tick = app.world().resource::<LocalTimeline>().tick();
        let other_key = *app.world().get::<ColliderTreeProxyKey>(other).unwrap();

        // Swap slots. The hidden wall will keep a key that belongs to the other wall at `tick`.
        app.world_mut().entity_mut(wall).insert(ColliderDisabled);
        app.world_mut().entity_mut(other).insert(ColliderDisabled);
        app.world_mut()
            .entity_mut(other)
            .remove::<ColliderDisabled>();
        app.world_mut()
            .entity_mut(wall)
            .remove::<ColliderDisabled>();
        app.update();

        // Hide the wall so Avian's disable handler cannot reset its key.
        app.world_mut().entity_mut(wall).insert(TemporarilyHidden);
        app.update();
        app.world_mut().entity_mut(wall).insert(ColliderDisabled);
        app.update();

        assert_eq!(
            *app.world().get::<ColliderTreeProxyKey>(wall).unwrap(),
            other_key
        );

        rollback_to(&mut app, tick);

        assert_eq!(
            *app.world().get::<ColliderTreeProxyKey>(other).unwrap(),
            other_key
        );

        app.world_mut()
            .entity_mut(wall)
            .remove::<TemporarilyHidden>();
        check_reenable(&mut app, wall, other);
    }

    fn assert_contact_removed(world: &World, body: Entity, other: Entity) {
        assert!(world.resource::<ContactGraph>().get(body, other).is_none());
        assert!(
            !world
                .get::<CollidingEntities>(body)
                .unwrap()
                .contains(&other)
        );
    }

    #[test]
    fn losing_support_wakes_the_body_without_emitting_another_collision_end() {
        for removal in Removal::ALL {
            let mut app = test_app(true);
            let wall = app
                .world_mut()
                .spawn((wall_components(Vector::ZERO), CollisionEventsEnabled))
                .id();
            let body = spawn_body(&mut app, Vector::Y * 48.0);
            step(&mut app, 8);
            app.world_mut().entity_mut(body).insert(Sleeping);
            app.update();

            let world = app.world();
            let tick = world.resource::<LocalTimeline>().tick();
            let resting_y = world.get::<Position>(body).unwrap().y;
            let (edge, pair) = world.resource::<ContactGraph>().get(body, wall).unwrap();
            assert!(pair.is_touching() && edge.is_sleeping());
            let contact = edge.id;

            removal.apply(app.world_mut(), wall);
            app.update();
            let mut ended = app.world_mut().resource_mut::<Messages<CollisionEnd>>();
            assert!(
                !ended.is_empty(),
                "ordinary {removal:?} must emit CollisionEnd"
            );
            ended.clear();

            // A later fixed step could hide a one-tick delay in waking the body.
            app.insert_resource(FixedTimesteps(0));
            rollback_to(&mut app, tick);

            let world = app.world();
            assert_eq!(world.resource::<PredictionMetrics>().rollback_ticks, 1);
            assert!(world.resource::<Messages<CollisionEnd>>().is_empty());
            assert!(
                world.get::<Position>(body).unwrap().y < resting_y,
                "{removal:?}"
            );
            assert!(
                world
                    .resource::<PhysicsIslands>()
                    .contact_node(contact)
                    .is_none()
            );
            assert_eq!(proxy_count(&app, wall), 0);
            assert_contact_removed(world, body, wall);
        }
    }

    #[test]
    fn removing_a_stacked_body_does_not_split_an_incomplete_island() {
        for islands_enabled in [false, true] {
            for removal in Removal::ALL {
                let mut app = test_app(islands_enabled);
                let floor = app.world_mut().spawn(wall_components(Vector::ZERO)).id();
                let bottom = spawn_body(&mut app, Vector::Y * 48.0);
                let top = spawn_body(&mut app, Vector::Y * 112.0);
                step(&mut app, 8);

                let tick = app.world().resource::<LocalTimeline>().tick();
                let contacts = app.world().resource::<ContactGraph>();
                let (edge, pair) = contacts.get(bottom, top).unwrap();
                assert!(pair.is_touching());
                let contact = edge.id;

                removal.apply(app.world_mut(), top);
                app.update();
                rollback_to(&mut app, tick);
                assert_eq!(proxy_count(&app, top), 0);

                if islands_enabled && matches!(removal, Removal::Despawn | Removal::EntityDisabled)
                {
                    // Avian defers island splitting until the surviving body wants to sleep.
                    step(&mut app, 100);
                    let contacts = app.world().resource::<ContactGraph>();
                    assert!(contacts.get(bottom, floor).unwrap().1.is_touching());
                } else {
                    assert_contact_removed(app.world(), bottom, top);
                    let constraints = app.world().resource::<ConstraintGraph>();
                    assert_eq!(constraints.manifold_count(contact), 0);
                    app.world_mut().despawn(bottom);
                }
            }
        }
    }

    #[test]
    fn restored_geometry_cannot_block_support_from_a_new_entity_generation() {
        check_replacement_wall(test_app(false));
        check_replacement_wall(test_app(true));
    }

    fn check_replacement_wall(mut app: App) {
        let old_wall = app.world_mut().spawn(wall_components(Vector::ZERO)).id();

        step(&mut app, 2);

        let tick = app.world().resource::<LocalTimeline>().tick();

        // Reserve the same entity index with a new generation so reuse is guaranteed.
        let replacement = app.world_mut().despawn_no_free(old_wall).unwrap();

        app.update();

        rollback_to(&mut app, tick);

        // Falling through stale geometry would leave a contact that blocks the replacement (Avian
        // matches collider pairs by entity index).
        let body = spawn_body(&mut app, Vector::Y * 64.0);

        step(&mut app, 32);
        app.world_mut()
            .spawn_at(replacement, wall_components(Vector::X * 256.0))
            .unwrap();

        assert_eq!(old_wall.index(), replacement.index());
        assert_ne!(old_wall, replacement);

        let position = Vector::X * 256.0 + Vector::Y * 64.0;

        app.world_mut().get_mut::<Position>(body).unwrap().0 = position;
        *app.world_mut().get_mut::<Transform>(body).unwrap() = transform_at(position);
        *app.world_mut().get_mut::<LinearVelocity>(body).unwrap() = LinearVelocity::ZERO;

        step(&mut app, 32);

        let position = app.world().get::<Position>(body).unwrap().0;

        assert!(
            (position.y - 48.0).abs() < 1.0,
            "replacement did not support the body: {position:?}"
        );

        let contacts = app.world().resource::<ContactGraph>();
        assert!(
            contacts
                .get(body, replacement)
                .is_some_and(|(_, pair)| pair.is_touching())
        );
        assert!(contacts.get(body, old_wall).is_none());
    }

    #[test]
    fn enabling_a_collider_after_rollback_does_not_remove_a_reused_proxy_slot() {
        let mut app = test_app(true);
        let disabled = app
            .world_mut()
            .spawn((Predicted, wall_components(Vector::ZERO)))
            .id();

        step(&mut app, 2);

        let tick = app.world().resource::<LocalTimeline>().tick();
        let old_key = *app.world().get::<ColliderTreeProxyKey>(disabled).unwrap();

        app.world_mut()
            .entity_mut(disabled)
            .insert(ColliderDisabled);
        app.update();

        let other = app
            .world_mut()
            .spawn(wall_components(Vector::X * 256.0))
            .id();

        app.update();
        assert_eq!(
            *app.world().get::<ColliderTreeProxyKey>(other).unwrap(),
            old_key
        );

        rollback_to(&mut app, tick);
        check_reenable(&mut app, disabled, other);
    }

    fn check_reenable(app: &mut App, disabled: Entity, other: Entity) {
        assert_eq!(proxy_count(app, disabled), 0);
        assert_eq!(proxy_count(app, other), 1);
        assert_eq!(
            *app.world().get::<ColliderTreeProxyKey>(disabled).unwrap(),
            ColliderTreeProxyKey::PLACEHOLDER
        );

        app.world_mut()
            .entity_mut(disabled)
            .remove::<ColliderDisabled>();
        app.update();

        let trees = app.world().resource::<ColliderTrees>();

        for entity in [disabled, other] {
            assert_eq!(proxy_count(app, entity), 1);
            let key = *app.world().get::<ColliderTreeProxyKey>(entity).unwrap();
            assert_eq!(trees.get_proxy(key).unwrap().collider, entity);
        }
    }

    #[test]
    fn removing_stale_contacts_preserves_hidden_colliders_and_cached_impulses() {
        let mut app = test_app(true);
        let wall1 = app.world_mut().spawn(wall_components(Vector::ZERO)).id();
        let body1 = spawn_body(&mut app, Vector::Y * 48.0);
        let wall2 = app
            .world_mut()
            .spawn(wall_components(Vector::X * 256.0))
            .id();
        let body2 = spawn_body(&mut app, Vector::X * 256.0 + Vector::Y * 48.0);

        step(&mut app, 8);

        let contacts = app.world().resource::<ContactGraph>().clone();
        let constraints = app.world().resource::<ConstraintGraph>().clone();
        let islands = app.world().resource::<PhysicsIslands>().clone();
        let handle1 = constraints.contact_handles(contacts.get(body1, wall1).unwrap().0.id)[0];
        let handle2 = constraints.contact_handles(contacts.get(body2, wall2).unwrap().0.id)[0];

        assert_eq!(handle1.color_index, handle2.color_index);

        // Remove the first constraint so Avian must move the surviving handle.
        let (removed_wall, body, wall) = if handle1.local_index < handle2.local_index {
            (wall1, body2, wall2)
        } else {
            (wall2, body1, wall1)
        };
        let (edge, pair) = contacts.get(body, wall).unwrap();
        let contact_id = edge.id;
        let manifolds = pair.manifolds.clone();

        assert!(pair.total_normal_impulse_magnitude() > 0.0);

        app.world_mut().despawn(removed_wall);
        let pending = app.world().resource::<ContactStatusChangeQueue>().0.clone();
        assert!(!pending.is_empty());

        // Restore the stale contact without a corresponding tree entry.
        app.insert_resource(contacts);
        app.insert_resource(constraints);
        app.insert_resource(islands);
        assert_eq!(proxy_count(&app, removed_wall), 0);

        // Prediction markers and custom filters hide the surviving pair from queries, not Avian.
        let tick = app.world().resource::<LocalTimeline>().tick();
        app.world_mut()
            .entity_mut(wall)
            .insert((PredictionDisable { tick }, DisabledDuringRollback));
        app.world_mut().entity_mut(body).insert(TemporarilyHidden);
        app.world_mut()
            .run_system_once(reconcile_collider_lifecycle)
            .unwrap();

        let world = app.world();
        let contacts = world.resource::<ContactGraph>();
        let (edge, pair) = contacts.get(body, wall).unwrap();

        assert_eq!(world.resource::<ContactStatusChangeQueue>().0, pending);
        assert!(contacts.entity_to_node(removed_wall).is_none());
        assert_eq!(proxy_count(&app, wall), 1);
        assert_eq!(proxy_count(&app, body), 1);
        assert_eq!(edge.id, contact_id);
        assert_eq!(pair.manifolds, manifolds);

        app.world_mut()
            .entity_mut(wall)
            .remove::<(PredictionDisable, DisabledDuringRollback)>();
        app.world_mut()
            .entity_mut(body)
            .remove::<TemporarilyHidden>();
        app.update();

        assert!(
            app.world()
                .resource::<ContactGraph>()
                .get(body, wall)
                .is_some_and(|(_, pair)| pair.is_touching())
        );
    }
}
