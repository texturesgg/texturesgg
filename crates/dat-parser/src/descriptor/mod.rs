//! Parsers for serialized HSD descriptors (JObj, DObj, PObj, MObj, TObj
//! and animation structures) inside a parsed DAT archive.
//!
//! Raw archive primitives and core descriptors (`DObj`, `MObj`, `TObj`,
//! `MapHead`, `DescriptorReader`) are provided by `tgg-hsd`.

pub mod animation;
pub mod aobj;
pub mod generic_animation;
pub mod jobj;
pub mod material_animation;
pub mod pobj;
pub mod traversal;

pub use tgg_hsd::hsd::{DescriptorParseError, DescriptorReader, dobj, map_head, mobj, tobj};

pub(crate) use tgg_hsd::DatFile;
