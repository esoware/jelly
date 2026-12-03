#![deny(clippy::float_arithmetic)]
mod factory;
mod probe;
mod table;

pub use crate::factory::AdapterFactory;
pub use crate::probe::probe;
pub use crate::table::chains;
