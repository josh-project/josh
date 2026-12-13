use std::path::Path;

use anyhow::Context;

pub(crate) fn sync_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::File::open(path).and_then(|directory| directory.sync_all())?;
    Ok(())
}

pub(crate) fn persist_temp_file(file: tempfile::NamedTempFile, path: &Path) -> anyhow::Result<()> {
    file.persist(path)
        .map_err(|error| error.error)
        .context("installing replacement MIDX")?;
    Ok(())
}
