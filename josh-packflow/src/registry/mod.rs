use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::pack::{EntryError, PackDescriptor};
use state::PackCollection;

mod compaction;
mod reclaim;
mod state;

pub use state::ReaderPin;

#[derive(Debug, Clone, Copy)]
pub struct CompactionOptions {
    pub max_inputs: usize,
    pub max_input_bytes: u64,
    pub max_input_objects: u64,
    pub max_object_bytes: usize,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            max_inputs: 8,
            max_input_bytes: 512 * 1024 * 1024,
            max_input_objects: 1_000_000,
            max_object_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub inputs: Vec<crate::PackId>,
    pub output: Option<PackDescriptor>,
    pub reclaimed: Vec<crate::PackId>,
}

pub struct PackRegistry {
    objects_dir: PathBuf,
    packs: Mutex<PackCollection>,
}

impl PackRegistry {
    /// Discover live packs and remove standalone packs whose objects are all present in the MIDX.
    pub fn new(objects_dir: impl Into<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let objects_dir = objects_dir.into();
        let descriptors = crate::storage::reconcile(&objects_dir)?;
        Ok(Arc::new(Self {
            objects_dir,
            packs: Mutex::new(PackCollection::new(descriptors)),
        }))
    }

    /// Write a pack and register it as live.
    pub fn write_pack(
        &self,
        num_entries: u32,
        entries: impl Iterator<Item = Result<Vec<gix_pack::data::output::Entry>, EntryError>>,
        alloc_limit_bytes: Option<usize>,
    ) -> anyhow::Result<PackDescriptor> {
        let descriptor =
            crate::pack::write_entries(&self.objects_dir, num_entries, entries, alloc_limit_bytes)?;
        self.adopt_pack(descriptor.clone())?;
        Ok(descriptor)
    }

    /// Adopt a concrete pack written by an external producer.
    pub fn adopt_pack(&self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        let mut packs = self.packs.lock();
        crate::pack::validate(&descriptor)?;
        packs.register(descriptor)
    }

    /// Keep the current external reader set alive until the returned guard is dropped.
    ///
    /// The guard must live until the Git process exits. Gix readers use their own lazy recovery
    /// and do not need a guard.
    pub fn pin(&self) -> ReaderPin {
        self.packs.lock().pin_reader()
    }

    /// Compact live packs and delete old inputs after all readers of the previous MIDX have exited.
    ///
    /// An error after compaction starts is fatal. The caller must stop housekeeping and let the
    /// proxy exit rather than retrying with a partially committed registry.
    pub fn compact(&self, options: CompactionOptions) -> anyhow::Result<CompactionOutcome> {
        compaction::compact(&self.objects_dir, &self.packs, options)
    }
}
