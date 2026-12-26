use std::sync::Arc;

use parking_lot::Mutex;

use crate::PackId;

use super::state::{DeletionToken, PackCollection, ReaderSet};

/// Wait without holding the collection lock, so new readers and pack registrations can proceed.
pub(super) fn finalize_packfiles(
    packs: &Mutex<PackCollection>,
    deletion_token: DeletionToken,
    current_readers: Arc<ReaderSet>,
) -> anyhow::Result<Vec<PackId>> {
    current_readers.wait();
    let mut reclaimed = Vec::new();
    for descriptor in deletion_token.packs {
        crate::storage::remove_pack_files(&descriptor)?;
        reclaimed.push(descriptor.id);
    }
    packs.lock().finish_compaction();
    Ok(reclaimed)
}
