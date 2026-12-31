//! The engine behind [untoast](https://github.com/Baguetoast/untoast).
//!
//! Everything here works on bytes, never on files, so the same code runs in the
//! command line tool and in the browser.
//!
//! * [`world`] knows where Minecraft keeps things, before and after 26.1.
//! * [`region`] reads and writes `.mca` files.
//! * [`repair`] says what is wrong with them, and puts them right.
//! * [`slim`] decides which chunks nobody has ever visited.

pub mod chunk;
pub mod codec;
pub mod dat;
pub mod nbt;
pub mod pos;
pub mod region;
pub mod repair;
mod salvage;
pub mod slim;
pub mod world;

#[doc(hidden)]
pub mod testkit;

pub use pos::{ChunkPos, ChunkSet, RegionPos};
