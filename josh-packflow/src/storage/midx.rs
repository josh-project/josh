use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::Context;

use crate::platform::{persist_temp_file, sync_directory};

pub(crate) struct PendingMidx {
    file: tempfile::NamedTempFile,
    path: PathBuf,
}

/// Write and sync a replacement MIDX without installing it. In particular, packs registered
/// after compaction starts are deliberately absent from `index_paths`.
pub(crate) fn create_midx(
    objects_dir: &Path,
    index_paths: &[PathBuf],
) -> anyhow::Result<PendingMidx> {
    let pack_dir = objects_dir.join("pack");
    let mut file = tempfile::NamedTempFile::new_in(&pack_dir).context("creating temporary MIDX")?;
    gix_pack::multi_index::write_from_index_paths(
        index_paths.to_vec(),
        file.as_file_mut(),
        &mut gix_features::progress::Discard,
        &AtomicBool::new(false),
        gix_pack::multi_index::write::Options {
            object_hash: gix_hash::Kind::Sha1,
        },
    )
    .context("writing replacement MIDX")?;
    file.as_file_mut()
        .flush()
        .context("flushing replacement MIDX")?;
    let midx_path = pack_dir.join("multi-pack-index");
    let now = std::time::SystemTime::now();
    let modified = std::fs::metadata(&midx_path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .filter(|previous| *previous >= now)
        .map(|previous| previous + std::time::Duration::from_nanos(1))
        .unwrap_or(now);
    file.as_file()
        .set_modified(modified)
        .context("setting replacement MIDX modification time")?;
    file.as_file()
        .sync_all()
        .context("syncing replacement MIDX")?;
    Ok(PendingMidx {
        file,
        path: midx_path,
    })
}

impl PendingMidx {
    pub(crate) fn install(self) -> anyhow::Result<()> {
        persist_temp_file(self.file, &self.path).context("installing replacement MIDX")?;
        let pack_dir = self.path.parent().context("MIDX has no pack directory")?;
        sync_directory(pack_dir).context("syncing pack directory after MIDX replacement")
    }
}
