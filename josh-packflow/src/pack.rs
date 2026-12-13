//! Writing packfile-plus-index pairs to an on-disk object store with gix-pack.

use std::io::{Seek, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, ensure};
use gix_pack::data::output;

pub type PackId = gix_hash::ObjectId;

#[derive(Debug)]
pub struct EntryError(pub anyhow::Error);

impl std::fmt::Display for EntryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for EntryError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDescriptor {
    pub id: PackId,
    pub pack_path: std::path::PathBuf,
    pub index_path: std::path::PathBuf,
    pub objects: u64,
    pub bytes: u64,
}

pub(crate) fn validate(descriptor: &PackDescriptor) -> anyhow::Result<()> {
    for path in [&descriptor.pack_path, &descriptor.index_path] {
        ensure!(
            path.try_exists()
                .with_context(|| format!("checking pack file {}", path.display()))?,
            "pack file {} is missing during registration",
            path.display()
        );
    }
    Ok(())
}

/// Compress and write `entries` as a single packfile-plus-index pair in `objects_dir/pack`.
///
/// Files are written via tempfile-and-rename, index last, so a concurrent reader never sees a
/// torn pair.
pub fn write_entries(
    objects_dir: &Path,
    num_entries: u32,
    entries: impl Iterator<Item = Result<Vec<output::Entry>, EntryError>>,
    alloc_limit_bytes: Option<usize>,
) -> anyhow::Result<PackDescriptor> {
    let pack_dir = objects_dir.join("pack");
    std::fs::create_dir_all(&pack_dir).context("pack write failed")?;

    let outcome = {
        // Objects are compressed one at a time as the serializer pulls them. The spool bounds the
        // compressed stream to disk rather than memory in both flush and compaction paths.
        let mut spool =
            std::io::BufWriter::new(tempfile::tempfile_in(&pack_dir).context("pack write failed")?);
        {
            let mut iter = output::bytes::FromEntriesIter::new(
                entries,
                &mut spool,
                num_entries,
                gix_pack::data::Version::V2,
                gix_hash::Kind::Sha1,
            );
            for written in &mut iter {
                written.context("pack write failed")?;
            }
        }
        spool.flush().context("pack write failed")?;
        let mut spool = spool.into_inner().context("pack write failed")?;
        spool.rewind().context("pack write failed")?;

        gix_pack::Bundle::write_to_directory(
            &mut std::io::BufReader::new(spool),
            Some(&pack_dir),
            &mut gix_features::progress::Discard,
            &AtomicBool::new(false),
            None::<gix_object::find::Never>,
            gix_pack::bundle::write::Options {
                thread_limit: None,
                iteration_mode: gix_pack::data::input::Mode::Verify,
                index_version: gix_pack::index::Version::V2,
                object_hash: gix_hash::Kind::Sha1,
                alloc_limit_bytes,
                compression: gix_zlib::Compression::BEST_SPEED,
            },
        )
        .context("pack write failed")?
    };
    if let Some(data_path) = &outcome.data_path
        && let Err(error) = std::fs::remove_file(data_path.with_extension("keep"))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("pack write failed");
    }
    let pack_path = outcome
        .data_path
        .context("pack write returned no pack path")?;
    let index_path = outcome
        .index_path
        .context("pack write returned no index path")?;
    let bytes = std::fs::metadata(&pack_path)
        .context("pack metadata failed")?
        .len();
    for path in [&pack_path, &index_path] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("syncing pack file {}", path.display()))?;
    }
    crate::platform::sync_directory(&pack_dir).context("syncing pack directory")?;
    Ok(PackDescriptor {
        id: outcome.index.data_hash,
        pack_path,
        index_path,
        objects: outcome.index.num_objects.into(),
        bytes,
    })
}
