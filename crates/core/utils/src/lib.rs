//! Contains a set of useful utilities

#![no_std]

extern crate alloc;
extern crate core;
#[cfg(feature = "std")]
extern crate std;

pub mod free_list;

pub mod ready_buffer;

pub mod sequence_buffer;

pub mod captures;
#[cfg(feature = "bevy")]
pub mod collections;

#[cfg(feature = "bevy")]
pub mod ecs;
#[cfg(feature = "bevy")]
pub mod registry;
pub mod wrapping_id;

#[cfg(feature = "metrics")]
pub mod metrics;
