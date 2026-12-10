//! Shared hex and byte serde helpers for federation wire and config types.

/// Hex serde for fixed-length `[u8; N]` byte arrays.
pub mod fixed_array;

/// Hex serde for `BTreeMap<MemberId, [u8; 33]>` compressed secp256k1 point maps.
pub mod point_map;

/// Hex serde for variable-length `Vec<u8>` byte buffers.
pub mod bytes;

/// Compact binary serde for variable-length `Vec<u8>` byte buffers.
pub mod compact_bytes;
