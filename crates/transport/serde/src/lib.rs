//! # Lightyear Serde
//!
//! This crate provides serialization and deserialization utilities for Lightyear.
//! It defines the [`ToBytes`] trait for converting types to and from byte representations,
//! along with [`Reader`] and [`Writer`](writer::Writer) utilities for handling byte streams.
//!
//! It includes implementations for common types and collections, and utilities for
//! efficient serialization, such as varint encoding.
//!
//! This crate is fundamental for preparing data to be sent over the network and for
//! reconstructing data received from remote peers.
#![no_std]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

use crate::reader::{ReadInteger, ReadVarInt, Reader};
use crate::varint::varint_len;
use alloc::vec::Vec;
#[cfg(feature = "bevy")]
use bevy_platform::collections::HashMap;
use bytes::Bytes;
#[cfg(feature = "bevy")]
use core::hash::{BuildHasher, Hash};
use no_std_io2::io;
use smallvec::{Array, SmallVec};

/// Utilities for mapping entities during serialization and deserialization.
#[cfg(feature = "bevy")]
pub mod entity_map;
mod postcard_utils;
/// Provides the [`Reader`] struct and traits for deserializing data from a byte stream.
pub mod reader;
/// Defines traits and structures for registering serializable types.
#[cfg(feature = "bevy")]
pub mod registry;
/// Utilities for variable-length integer encoding and decoding.
pub mod varint;
/// Provides the [`Writer`](writer::Writer) struct and traits for serializing data into a byte stream.
pub mod writer;

/// Commonly used items from the `lightyear_serde` crate.
pub mod prelude {
    pub use crate::SerializationError;
    #[cfg(feature = "bevy")]
    pub use crate::entity_map::{
        ReceiveEntityMap, ReceiveMapView, RemoteEntityMap, SendEntityMap, SendMapView,
    };
    pub use no_std_io2::io::{Seek, SeekFrom};
}

use crate::writer::WriteInteger;

pub type RawData = Vec<u8>;

/// Errors that can occur during serialization or deserialization.
#[non_exhaustive]
#[derive(thiserror::Error, Debug)]
pub enum SerializationError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Invalid packet type")]
    InvalidPacketType,
    #[error("Invalid value")]
    InvalidValue,
    #[error("Subtraction overflow")]
    SubtractionOverflow,
    #[error(transparent)]
    Postcard(#[from] postcard::Error),
}

/// Trait for types that can be serialized to and deserialized from a byte stream.
///
/// This trait provides methods to:
/// - Calculate the number of bytes required for serialization (`bytes_len`).
/// - Serialize the type into a buffer (`to_bytes`).
/// - Deserialize the type from a buffer (`from_bytes`).
///
/// It is implemented for various primitive types, collections, and [`Bytes`].
#[allow(clippy::len_without_is_empty)]
pub trait ToBytes {
    fn bytes_len(&self) -> usize;
    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError>;

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized;
}

impl<M: ToBytes> ToBytes for Option<M> {
    fn bytes_len(&self) -> usize {
        match self {
            Some(value) => 1 + value.bytes_len(),
            None => 1,
        }
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        match self {
            Some(value) => {
                buffer.write_u8(1)?;
                value.to_bytes(buffer)?;
            }
            None => {
                buffer.write_u8(0)?;
            }
        }
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        let has_value = buffer.read_u8()? != 0;
        if has_value {
            Ok(Some(M::from_bytes(buffer)?))
        } else {
            Ok(None)
        }
    }
}

/// When we read, instead of allocating we just create a new Bytes by slicing the buffer
impl ToBytes for Bytes {
    fn bytes_len(&self) -> usize {
        varint_len(self.len() as u64) + self.len()
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_varint(self.len() as u64)?;
        buffer.write_all(self.as_ref())?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        let len = buffer.read_varint()? as usize;
        let bytes = buffer.split_len(len)?;
        Ok(bytes)
    }
}

impl ToBytes for u8 {
    fn bytes_len(&self) -> usize {
        1
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_u8(*self)?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        Ok(buffer.read_u8()?)
    }
}

impl ToBytes for u16 {
    fn bytes_len(&self) -> usize {
        varint_len(*self as u64)
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_varint(*self as u64)?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        Ok(buffer.read_varint()? as u16)
    }
}

macro_rules! impl_tuple_query_data {
    ($($name: ident),*) => {

        #[allow(non_snake_case)]
        #[allow(clippy::unused_unit)]
        // SAFETY: defers to soundness `$name: WorldQuery` impl
        impl<$($name: ToBytes),*> ToBytes for ($($name,)*) {
            fn bytes_len(&self) -> usize {
                let ($($name,)*) = self;
                let mut len = 0;
                $(len += $name.bytes_len();)*
                len
            }

            fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
                let ($($name,)*) = self;
                $($name.to_bytes(buffer)?;)*
                Ok(())
            }

            fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError> {
                Ok(($($name::from_bytes(buffer)?,)*))
            }
        }
    };
}

variadics_please::all_tuples!(impl_tuple_query_data, 1, 8, P);

impl<M: ToBytes> ToBytes for Vec<M> {
    fn bytes_len(&self) -> usize {
        varint_len(self.len() as u64) + self.iter().map(ToBytes::bytes_len).sum::<usize>()
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_varint(self.len() as u64)?;
        self.iter().try_for_each(|item| item.to_bytes(buffer))?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        let len = buffer.read_varint()? as usize;
        // TODO: if we know the MIN_LEN we can preallocate
        let mut vec = Vec::with_capacity(len);
        for _ in 0..len {
            vec.push(M::from_bytes(buffer)?);
        }
        Ok(vec)
    }
}

impl<A> ToBytes for SmallVec<A>
where
    A: Array,
    A::Item: ToBytes,
{
    // Match Vec's framing exactly so changing an in-memory collection to SmallVec does not change
    // the wire format.
    fn bytes_len(&self) -> usize {
        varint_len(self.len() as u64) + self.iter().map(ToBytes::bytes_len).sum::<usize>()
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_varint(self.len() as u64)?;
        self.iter().try_for_each(|item| item.to_bytes(buffer))?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        let len = buffer.read_varint()? as usize;
        let mut values = SmallVec::with_capacity(len);
        for _ in 0..len {
            values.push(A::Item::from_bytes(buffer)?);
        }
        Ok(values)
    }
}

#[cfg(feature = "bevy")]
impl<K: ToBytes + Eq + Hash, V: ToBytes, S: Default + BuildHasher> ToBytes for HashMap<K, V, S> {
    fn bytes_len(&self) -> usize {
        varint_len(self.len() as u64)
            + self
                .iter()
                .map(|(k, v)| k.bytes_len() + v.bytes_len())
                .sum::<usize>()
    }

    fn to_bytes(&self, buffer: &mut impl WriteInteger) -> Result<(), SerializationError> {
        buffer.write_varint(self.len() as u64)?;
        self.iter().try_for_each(|(k, v)| {
            k.to_bytes(buffer)?;
            v.to_bytes(buffer)?;
            Ok::<(), SerializationError>(())
        })?;
        Ok(())
    }

    fn from_bytes(buffer: &mut Reader) -> Result<Self, SerializationError>
    where
        Self: Sized,
    {
        let len = buffer.read_varint()? as usize;
        // TODO: if we know the MIN_LEN we can preallocate
        let mut res = HashMap::with_capacity_and_hasher(len, S::default());
        for _ in 0..len {
            let key = K::from_bytes(buffer)?;
            let value = V::from_bytes(buffer)?;
            res.insert(key, value);
        }
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::Writer;
    use alloc::vec;
    #[cfg(feature = "bevy")]
    use bevy_ecs::entity::Entity;

    #[test]
    fn test_serialize_bytes() {
        let a: Bytes = vec![7; 100].into();
        let mut writer = Writer::with_capacity(5);
        a.to_bytes(&mut writer).unwrap();

        let mut reader = Reader::from(writer.into_bytes());
        let read = Bytes::from_bytes(&mut reader).unwrap();
        assert_eq!(a, read);
    }

    #[test]
    fn test_deserialize_truncated_bytes_returns_error() {
        let mut writer = Writer::default();
        writer.write_varint(10).unwrap();
        writer.extend_from_slice(&[7]);

        let mut reader = Reader::from(writer.into_bytes());
        assert!(Bytes::from_bytes(&mut reader).is_err());
    }

    #[test]
    fn test_serialize_vec() {
        let a = [5; 10].to_vec();
        let mut writer = Writer::with_capacity(5);
        a.to_bytes(&mut writer).unwrap();
        let b: Vec<u8> = vec![];
        b.to_bytes(&mut writer).unwrap();

        let mut reader = Reader::from(writer.into_bytes());
        let a_read = Vec::<u8>::from_bytes(&mut reader).unwrap();
        let b_read = Vec::<u8>::from_bytes(&mut reader).unwrap();
        assert_eq!(a, a_read);
        assert_eq!(b, b_read);
    }

    #[test]
    fn smallvec_uses_vec_wire_format() {
        let vec = (0..6_u8).collect::<Vec<_>>();
        let small = SmallVec::<[u8; 4]>::from_vec(vec.clone());

        let mut vec_writer = Writer::default();
        vec.to_bytes(&mut vec_writer).unwrap();
        let mut small_writer = Writer::default();
        small.to_bytes(&mut small_writer).unwrap();
        let vec_bytes = vec_writer.into_bytes();
        let small_bytes = small_writer.into_bytes();
        assert_eq!(vec_bytes, small_bytes);

        let mut reader = Reader::from(small_bytes);
        assert_eq!(SmallVec::<[u8; 4]>::from_bytes(&mut reader).unwrap(), small);
    }

    #[cfg(feature = "bevy")]
    #[test]
    fn test_serialize_map() {
        let mut a = HashMap::default();
        a.insert(1, 2);
        a.insert(3, 4);
        let mut writer = Writer::with_capacity(5);
        a.to_bytes(&mut writer).unwrap();

        let mut reader = Reader::from(writer.into_bytes());
        let read = HashMap::<u8, u8>::from_bytes(&mut reader).unwrap();
        assert_eq!(a, read);
    }

    #[cfg(feature = "bevy")]
    #[test]
    fn test_serialize_entity() {
        let a = Entity::from_raw_u32(0).unwrap();
        let b = Entity::from_raw_u32(23).unwrap();
        let c = Entity::from_raw_u32(u32::MAX - 1).unwrap();
        let mut writer = Writer::with_capacity(5);
        a.to_bytes(&mut writer).unwrap();
        b.to_bytes(&mut writer).unwrap();
        c.to_bytes(&mut writer).unwrap();

        let mut reader = Reader::from(writer.into_bytes());
        let read_a = Entity::from_bytes(&mut reader).unwrap();
        let read_b = Entity::from_bytes(&mut reader).unwrap();
        let read_c = Entity::from_bytes(&mut reader).unwrap();
        assert_eq!(a, read_a);
        assert_eq!(b, read_b);
        assert_eq!(c, read_c);
    }
}
