pub mod descriptor;
pub mod hsd;
pub mod math;

/// GameCube/Wii GX enums, display-list decoder, vertex decoder, and textures.
pub use tgg_hsd::gx;
/// Raw DAT archive primitives (bytes, header, relocation, roots, externs).
pub use tgg_hsd::raw;
pub use tgg_hsd::{DatExternError, DatFile, DatParseError, DatPointerError, DatResource};
