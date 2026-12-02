//! Parsers for serialized HSD descriptors (`JObj`, `DObj`, `PObj`, `MObj`, `TObj`,
//! `MapHead`, and animation structures) inside a parsed DAT archive.
//!
//! Raw archive primitives and core descriptors are provided by `tgg-hsd`.

pub mod animation;
pub mod aobj;
pub mod generic_animation;
pub mod traversal;

pub use tgg_hsd::hsd::anim as material_animation;
pub use tgg_hsd::hsd::{
    DescriptorParseError, DescriptorReader, anim, dobj, jobj, map_head, mobj, pobj, tobj,
};

pub(crate) use tgg_hsd::DatFile;
