pub mod descriptor;
pub mod gx;
pub mod hsd;
pub mod math;

/// Raw DAT archive primitives (bytes, header, relocation, roots, externs).
pub use tgg_hsd::raw;
pub use tgg_hsd::{DatExternError, DatFile, DatParseError, DatPointerError, DatResource};
