//! Overlay pack compaction and packfile writing with gix-pack.
//!
//! [`PackRegistry`] compacts tracked packs into one replacement pack, publishes a multi-pack
//! index, and waits for external readers before deleting the old inputs. Packs written during
//! compaction remain available through their standalone indices until a later compaction.

pub mod pack;
mod platform;
mod registry;
mod storage;

pub use pack::{EntryError, PackDescriptor, PackId, write_entries};
pub use registry::{CompactionOptions, CompactionOutcome, PackRegistry, ReaderPin};
