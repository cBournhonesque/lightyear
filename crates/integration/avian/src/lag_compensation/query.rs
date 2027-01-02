//! Provides a system parameter for performing spatial queries while doing lag compensation.
use core::cell::RefCell;

use super::history::{AabbEnvelopeHolder, LagCompensationHistory};
use bevy_ecs::prelude::*;
use bevy_ecs::system::SystemParam;
use lightyear_core::prelude::{LocalTimeline, Tick};
use lightyear_interpolation::plugin::InterpolationDelay;
use lightyear_link::prelude::Server;
#[allow(unused_imports)]
use tracing::{debug, error, info};
#[cfg(all(feature = "2d", not(feature = "3d")))]
use {
    avian2d::{math::*, prelude::*},
    bevy_math::Dir2 as Dir,
};
#[cfg(all(feature = "3d", not(feature = "2d")))]
use {
    avian3d::{math::*, prelude::*},
    bevy_math::Dir3 as Dir,
};

/// Historical collider pose sampled for one lag-compensated query time.
///
/// This is useful for diagnostics even when a spatial query misses: a server
/// can draw the exact collider pose that its narrow phase would have tested.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LagCompensationSample {
    /// The first history tick used to interpolate the collider pose.
    pub interpolation_tick: Tick,
    /// The interpolation fraction between `interpolation_tick` and the next
    /// history tick.
    pub interpolation_overstep: f32,
    /// The collider position used by the narrow-phase query.
    pub position: Position,
    /// The collider rotation used by the narrow-phase query.
    pub rotation: Rotation,
}

/// A lag-compensated ray hit together with the historical pose used for the
/// narrow-phase collision test.
///
/// The regular [`RayHitData`] identifies what was hit and where along the ray
/// it was hit. The additional fields make the rewind observable: debug tools
/// can draw the collider at the exact interpolated pose that produced the hit
/// instead of guessing from the current server transform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LagCompensationRayHit {
    /// The result of testing the ray against the historical collider.
    pub hit: RayHitData,
    /// The first history tick used to interpolate the collider pose.
    pub interpolation_tick: Tick,
    /// The interpolation fraction between `interpolation_tick` and the next
    /// history tick.
    pub interpolation_overstep: f32,
    /// The collider position used by the narrow-phase query.
    pub position: Position,
    /// The collider rotation used by the narrow-phase query.
    pub rotation: Rotation,
}

/// A system parameter for performing [spatial queries](spatial_query) while doing
/// lag compensation.
///
/// Systems using this parameter should run after the [`LagCompensationSet::UpdateHistory`](super::history::LagCompensationSystems) set.
#[derive(SystemParam)]
pub struct LagCompensationSpatialQuery<'w, 's> {
    pub timeline: Res<'w, LocalTimeline>,
    server: Single<'w, 's, (), With<Server>>,
    spatial_query: SpatialQuery<'w, 's>,
    parent_query: Query<
        'w,
        's,
        (
            &'static Collider,
            &'static CollisionLayers,
            &'static LagCompensationHistory,
        ),
    >,
    child_query: Query<'w, 's, &'static ChildOf, With<AabbEnvelopeHolder>>,
}

impl LagCompensationSpatialQuery<'_, '_> {
    /// Sample one collider at the same historical time used by lag-compensated
    /// spatial queries.
    ///
    /// Unlike the `*_with_sample` query methods, this also returns a pose when
    /// no ray or shape intersects the collider. It is primarily useful for
    /// diagnostics that need to explain a miss.
    pub fn sample_collider(
        &self,
        interpolation_delay: InterpolationDelay,
        entity: Entity,
    ) -> Option<LagCompensationSample> {
        let (_, _, history) = self.parent_query.get(entity).ok()?;
        sample_history(history, interpolation_delay, self.timeline.tick(), false)
    }

    /// Similar to [`SpatialQuery::cast_ray`], but does lag compensation by
    /// using the history buffer of the entity.
    pub fn cast_ray(
        &self,
        interpolation_delay: InterpolationDelay,
        origin: RVector,
        direction: Dir,
        max_distance: f32,
        solid: bool,
        filter: &mut SpatialQueryFilter,
    ) -> Option<RayHitData> {
        self.cast_ray_with_sample(
            interpolation_delay,
            origin,
            direction,
            max_distance,
            solid,
            filter,
        )
        .map(|result| result.hit)
    }

    /// Like [`Self::cast_ray`], but also returns the exact historical collider
    /// pose used for the successful narrow-phase test.
    pub fn cast_ray_with_sample(
        &self,
        interpolation_delay: InterpolationDelay,
        origin: RVector,
        direction: Dir,
        max_distance: f32,
        solid: bool,
        filter: &mut SpatialQueryFilter,
    ) -> Option<LagCompensationRayHit> {
        self.cast_ray_predicate_with_sample(
            interpolation_delay,
            origin,
            direction,
            max_distance,
            solid,
            &|_| true,
            filter,
        )
    }

    /// Similar to [`SpatialQuery::cast_ray_predicate`], but does lag compensation by
    /// using the history buffer of the entity.
    #[allow(clippy::too_many_arguments)]
    pub fn cast_ray_predicate(
        &self,
        interpolation_delay: InterpolationDelay,
        origin: RVector,
        direction: Dir,
        max_distance: f32,
        solid: bool,
        predicate: &dyn Fn(Entity) -> bool,
        filter: &mut SpatialQueryFilter,
    ) -> Option<RayHitData> {
        self.cast_ray_predicate_with_sample(
            interpolation_delay,
            origin,
            direction,
            max_distance,
            solid,
            predicate,
            filter,
        )
        .map(|result| result.hit)
    }

    /// Like [`Self::cast_ray_predicate`], but also returns the exact historical
    /// collider pose used for the successful narrow-phase test.
    #[allow(clippy::too_many_arguments)]
    pub fn cast_ray_predicate_with_sample(
        &self,
        interpolation_delay: InterpolationDelay,
        origin: RVector,
        direction: Dir,
        max_distance: f32,
        solid: bool,
        predicate: &dyn Fn(Entity) -> bool,
        filter: &mut SpatialQueryFilter,
    ) -> Option<LagCompensationRayHit> {
        // 1): check if the ray hits the aabb envelope
        let tick = self.timeline.tick();
        // nearest hit with a collider from the history
        // we use interior mutability because the predicate must be a `dyn Fn`
        let nearest_hit: RefCell<Option<LagCompensationRayHit>> = RefCell::new(None);
        self.spatial_query.cast_ray_predicate(
            origin,
            direction,
            max_distance,
            solid,
            // TODO: the user could have excluded the Parent entity from the filter, which would do nothing
            //  since we are checking collisions with the child!
            filter,
            &|child| {
                // 2) there is a hit! Check if we hit the collider from the history
                //
                // Always return false: otherwise avian shortens the ray to the distance of the aabb
                // envelope, which can be nearer than the collider from the history. That would hide
                // the targets in between.

                // we cannot rely directly on the CollisionLayers to filter contacts with aabb envelopes
                // because CollisionLayers only encodes OR conditions, not AND
                let Ok(parent_component) = self.child_query.get(child) else {
                    return false;
                };
                let parent = parent_component.parent();
                debug!(?parent, ?filter, "Broadphase hit with {child:?}");
                let (collider, collision_layers, history) = self
                    .parent_query
                    .get(parent)
                    .expect("the parent must have a history");
                // the collisions are done with the lag compensation collider; make sure that the parent is not excluded
                if !filter.test(parent, *collision_layers) {
                    debug!("Collider entity {parent:?} with layers {collision_layers:?} excluded because of filter");
                    return false;
                }
                let Some(sample) = sample_history(history, interpolation_delay, tick, true) else {
                    return false;
                };

                #[cfg(all(feature = "2d", not(feature = "3d")))]
                let dir = direction.as_vec2();
                #[cfg(all(feature = "3d", not(feature = "2d")))]
                let dir = direction.as_vec3();

                if let Some((distance, normal)) = collider.cast_ray(
                    sample.position.0,
                    sample.rotation,
                    origin,
                    dir,
                    max_distance,
                    solid,
                ) {
                    // the envelopes are not visited in the order of the exact hits
                    if nearest_hit
                        .borrow()
                        .is_some_and(|nearest| nearest.hit.distance <= distance)
                    {
                        return false;
                    }
                    if !predicate(parent) {
                        return false;
                    }
                    debug!(
                        ?tick,
                        interpolation_tick = ?sample.interpolation_tick,
                        interpolation_overstep = ?sample.interpolation_overstep,
                        interpolated_position = ?sample.position,
                        ?parent,
                        "LagCompensation RayHit!"
                    );
                    *nearest_hit.borrow_mut() = Some(LagCompensationRayHit {
                        hit: RayHitData {
                            entity: parent,
                            distance,
                            normal,
                        },
                        interpolation_tick: sample.interpolation_tick,
                        interpolation_overstep: sample.interpolation_overstep,
                        position: sample.position,
                        rotation: sample.rotation,
                    });
                }
                false
            },
        );
        nearest_hit.into_inner()
    }
}

fn sample_history(
    history: &LagCompensationHistory,
    interpolation_delay: InterpolationDelay,
    current_tick: Tick,
    log_missing_history: bool,
) -> Option<LagCompensationSample> {
    let (interpolation_tick, interpolation_overstep) =
        interpolation_delay.tick_and_overstep(current_tick);

    // The start corresponds to `interpolation_tick`; the query interpolates
    // toward the immediately following history sample.
    let Some((source_idx, (_, (start_position, start_rotation, _)))) = history
        .into_iter()
        .enumerate()
        .find(|(_, (history_tick, _))| *history_tick == interpolation_tick)
    else {
        let oldest_tick = history.oldest().map(|(tick, _)| *tick);
        let recent_tick = history.most_recent().map(|(tick, _)| *tick);
        if log_missing_history {
            error!(
                ?oldest_tick,
                ?recent_tick,
                ?interpolation_tick,
                "Could not find history tick matching interpolation_tick"
            );
        }
        return None;
    };
    let Some((_, (target_position, target_rotation, _))) = history.into_iter().nth(source_idx + 1)
    else {
        if log_missing_history {
            debug!(
                ?interpolation_tick,
                ?source_idx,
                "Could not find history tick after interpolation_tick"
            );
        }
        return None;
    };

    // The collider shape is assumed to be stable; only its pose is sampled.
    let position = start_position.lerp(**target_position, Real::from(interpolation_overstep));
    let rotation = start_rotation.slerp(*target_rotation, interpolation_overstep);
    Some(LagCompensationSample {
        interpolation_tick,
        interpolation_overstep,
        position: Position(position),
        rotation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lag_compensation::history::{LagCompensationPlugin, LagCompensationSystems};
    use crate::plugin::LightyearAvianPlugin;
    use bevy_app::{App, FixedPostUpdate, PluginGroup};
    use bevy_time::TimeUpdateStrategy::FixedTimesteps;
    use core::time::Duration;
    use lightyear_core::plugin::CorePlugins;
    use lightyear_core::time::TickDelta;

    const RADIUS: f32 = 0.5;

    /// Result of the ray casts done during the last tick.
    #[derive(Resource, Default)]
    struct Hits {
        /// Both targets can be hit.
        both: Option<LagCompensationRayHit>,
        /// Only `near` can be hit.
        near: Option<LagCompensationRayHit>,
        /// Only `mover` can be hit.
        mover: Option<LagCompensationRayHit>,
    }

    fn server_app() -> App {
        let mut app = App::new();
        app.add_plugins((
            bevy_app::TaskPoolPlugin::default(),
            bevy_time::TimePlugin,
            bevy_transform::TransformPlugin,
            CorePlugins {
                tick_duration: Duration::from_micros(15_625),
            },
            PhysicsPlugins::default()
                .build()
                .disable::<PhysicsTransformPlugin>()
                .disable::<PhysicsInterpolationPlugin>(),
            LightyearAvianPlugin {
                register_physics_components: false,
                ..Default::default()
            },
            LagCompensationPlugin,
        ));
        app.insert_resource(Gravity::ZERO);
        app.insert_resource(FixedTimesteps(1));
        app.init_resource::<Hits>();
        app.world_mut().spawn(Server);
        app.finish();
        app.cleanup();
        app
    }

    /// Position on the ray, which starts at the origin and points towards +X.
    fn on_ray(x: f32) -> Position {
        Position(RVector::X * Real::from(x))
    }

    /// Spawn a lag-compensated target that spatial queries can hit, but that never collides.
    fn spawn_target(app: &mut App, body: RigidBody, x: f32) -> Entity {
        #[cfg(all(feature = "2d", not(feature = "3d")))]
        let collider = Collider::circle(RADIUS);
        #[cfg(all(feature = "3d", not(feature = "2d")))]
        let collider = Collider::sphere(RADIUS);

        app.world_mut()
            .spawn((
                body,
                collider,
                CollisionLayers::new(LayerMask::DEFAULT, LayerMask::NONE),
                on_ray(x),
                Rotation::default(),
                LagCompensationHistory::default(),
            ))
            .id()
    }

    /// Cast a ray along +X every tick, one tick in the past.
    fn cast_ray_every_tick(app: &mut App, near: Entity, mover: Entity) {
        let cast = move |query: &LagCompensationSpatialQuery, excluded: Option<Entity>| {
            query.cast_ray_with_sample(
                InterpolationDelay {
                    delay: TickDelta::from(1).into(),
                },
                RVector::ZERO,
                Dir::X,
                100.0,
                true,
                &mut SpatialQueryFilter::default().with_excluded_entities(excluded),
            )
        };
        app.add_systems(
            FixedPostUpdate,
            (move |query: LagCompensationSpatialQuery, mut hits: ResMut<Hits>| {
                hits.both = cast(&query, None);
                hits.near = cast(&query, Some(mover));
                hits.mover = cast(&query, Some(near));
            })
            .in_set(LagCompensationSystems::Collisions)
            .after(PhysicsSystems::StepSimulation),
        );
    }

    /// `mover` goes from in front of `near` to behind it. Its envelope then starts in front of
    /// `near`, but the collider that the ray is tested against is behind it: `near` must be hit.
    fn check_nearest_collider_is_hit(near_body: RigidBody, mover_body: RigidBody) {
        let mut app = server_app();
        let near = spawn_target(&mut app, near_body, 6.0);
        let mover = spawn_target(&mut app, mover_body, 4.0);
        cast_ray_every_tick(&mut app, near, mover);
        for _ in 0..3 {
            app.update();
        }
        *app.world_mut().get_mut::<Position>(mover).unwrap() = on_ray(8.0);
        for _ in 0..3 {
            app.update();
        }

        let hits = app.world().resource::<Hits>();
        // Each target can be hit on its own, and the collider of `near` is the nearest one.
        let near_hit = hits.near.expect("the ray should hit `near`");
        assert_eq!(near_hit.hit.entity, near);
        assert!((near_hit.hit.distance - (6.0 - RADIUS)).abs() < 1e-3);
        let mover_hit = hits.mover.expect("the ray should hit `mover`");
        assert_eq!(mover_hit.hit.entity, mover);
        assert!((mover_hit.hit.distance - (8.0 - RADIUS)).abs() < 1e-3);

        assert_eq!(hits.both, Some(near_hit), "the nearest target must be hit");
    }

    // The body types decide which target is visited first: avian traverses the collider tree of
    // dynamic bodies before the one of kinematic bodies.

    /// `mover` is visited first: its envelope must not shorten the ray, which would hide `near`.
    #[test]
    fn nearer_envelope_does_not_hide_nearer_collider() {
        check_nearest_collider_is_hit(RigidBody::Kinematic, RigidBody::Dynamic);
    }

    /// `near` is visited first: the farther hit on `mover` must not replace it.
    #[test]
    fn farther_hit_does_not_replace_nearer_hit() {
        check_nearest_collider_is_hit(RigidBody::Dynamic, RigidBody::Kinematic);
    }
}
