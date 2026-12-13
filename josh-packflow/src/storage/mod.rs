use std::path::Path;

use anyhow::Context;

use crate::pack::PackDescriptor;

mod discovery;
mod midx;
mod replacement;

pub(crate) use discovery::reconcile;
pub(crate) use midx::{PendingMidx, create_midx};
pub(crate) use replacement::write_replacement;

pub(crate) fn remove_pack_files(descriptor: &PackDescriptor) -> anyhow::Result<()> {
    remove_file(&descriptor.index_path)?;
    remove_file(&descriptor.pack_path)
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    std::fs::remove_file(path).with_context(|| format!("removing pack file {}", path.display()))
}
