use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::ensure;
use parking_lot::{Condvar, Mutex};

use crate::pack::{PackDescriptor, PackId};
use crate::storage::PendingMidx;

use super::CompactionOptions;

// External producers only add packs. Packflow is the only pack reclaimer, and producers register
// concrete paths rather than offering arbitrary packs found on disk. Compaction and storage
// failures are fatal to the caller; there is no rollback or local retry.
pub(crate) struct PackCollection {
    packs: BTreeMap<PackId, PackDescriptor>,
    compacting: bool,
    current_readers: Arc<ReaderSet>,
}

pub(crate) struct CompactionToken {
    inputs: Vec<PackDescriptor>,
    rest: Vec<PackDescriptor>,
}

pub(crate) struct DeletionToken {
    pub(super) packs: Vec<PackDescriptor>,
}

#[derive(Default)]
pub(crate) struct ReaderSet {
    readers: Mutex<usize>,
    drained: Condvar,
}

pub struct ReaderPin {
    readers: Arc<ReaderSet>,
}

impl PackCollection {
    pub(crate) fn new(descriptors: BTreeMap<PackId, PackDescriptor>) -> Self {
        Self {
            packs: descriptors,
            compacting: false,
            current_readers: Arc::new(ReaderSet::default()),
        }
    }

    pub(crate) fn register(&mut self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        if let Some(existing) = self.packs.get(&descriptor.id) {
            ensure!(
                existing.pack_path == descriptor.pack_path
                    && existing.index_path == descriptor.index_path,
                "pack id {} changed paths",
                descriptor.id
            );
        }
        self.packs.insert(descriptor.id, descriptor);
        Ok(())
    }

    pub(crate) fn pin_reader(&self) -> ReaderPin {
        self.current_readers.pin()
    }

    /// Move every current pack into a compaction token. Only packs registered after this call
    /// remain in the collection while the output and replacement MIDX are being written.
    pub(crate) fn start_compact(&mut self, options: &CompactionOptions) -> Option<CompactionToken> {
        if self.compacting {
            return None;
        }
        let mut candidates: Vec<_> = self.packs.values().cloned().collect();
        candidates.sort_by_key(|pack| (pack.bytes, pack.id));
        let mut inputs = Vec::new();
        let mut bytes = 0u64;
        let mut objects = 0u64;
        for pack in candidates {
            if inputs.len() == options.max_inputs
                || bytes.saturating_add(pack.bytes) > options.max_input_bytes
                || objects.saturating_add(pack.objects) > options.max_input_objects
            {
                continue;
            }
            bytes += pack.bytes;
            objects += pack.objects;
            inputs.push(pack.id);
        }
        if inputs.len() < 2 {
            return None;
        }

        let input_ids: BTreeSet<_> = inputs.into_iter().collect();
        let (inputs, rest) = std::mem::take(&mut self.packs)
            .into_values()
            .partition(|pack| input_ids.contains(&pack.id));
        self.compacting = true;
        Some(CompactionToken { inputs, rest })
    }

    pub(crate) fn finish_compaction(&mut self) {
        self.compacting = false;
    }

    /// Install the prepared MIDX and switch reader sets while external reader admission is held
    /// off by the collection lock. Concurrent arrivals stay out of this MIDX but remain in `packs`.
    pub(crate) fn commit_midx(
        &mut self,
        midx: PendingMidx,
        token: CompactionToken,
        output: PackDescriptor,
    ) -> anyhow::Result<(DeletionToken, Arc<ReaderSet>)> {
        ensure!(self.compacting, "no compaction is active");
        midx.install()?;
        self.register(output)?;
        for pack in &token.rest {
            self.register(pack.clone())?;
        }
        let current_readers =
            std::mem::replace(&mut self.current_readers, Arc::new(ReaderSet::default()));
        let packs = token
            .inputs
            .into_iter()
            .filter(|input| !self.packs.contains_key(&input.id))
            .collect();
        Ok((DeletionToken { packs }, current_readers))
    }
}

impl CompactionToken {
    pub(crate) fn inputs(&self) -> &[PackDescriptor] {
        &self.inputs
    }

    pub(crate) fn midx_paths(&self, output: &PackDescriptor) -> Vec<PathBuf> {
        std::iter::once(output.index_path.clone())
            .chain(
                self.rest
                    .iter()
                    .filter(|pack| pack.id != output.id)
                    .map(|pack| pack.index_path.clone()),
            )
            .collect()
    }
}

impl ReaderSet {
    fn pin(self: &Arc<Self>) -> ReaderPin {
        *self.readers.lock() += 1;
        ReaderPin {
            readers: self.clone(),
        }
    }

    pub(crate) fn wait(&self) {
        let mut readers = self.readers.lock();
        while *readers != 0 {
            self.drained.wait(&mut readers);
        }
    }
}

impl Drop for ReaderPin {
    fn drop(&mut self) {
        let mut readers = self.readers.readers.lock();
        *readers = readers
            .checked_sub(1)
            .expect("external reader guard released twice");
        if *readers == 0 {
            self.readers.drained.notify_all();
        }
    }
}
