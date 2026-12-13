//! Writing a snapshot of in-memory objects to an on-disk packfile with gix-pack.
//!
//! This is the flusher-side half of [`MemOdb`](crate::mem_odb::MemOdb): it takes a `Send` snapshot
//! of `(oid, kind, bytes)` tuples and produces a `pack-<checksum>.pack`/`.idx` pair in the
//! repository's pack directory, without ever opening a repository handle. Objects already present
//! on disk are filtered out first, so a pack contains only genuinely-new objects and the on-disk
//! layout stays deterministic.

use anyhow::Context;
use std::io::{Seek, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix_object::Exists;
use gix_pack::data::output;

use crate::mem_odb::Snapshot;

pub type PackId = gix_hash::ObjectId;

#[derive(Debug)]
pub(crate) struct EntryError(pub anyhow::Error);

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackWriteOutcome {
    NoNewObjects,
    Installed(PackDescriptor),
}

#[cfg(test)]
pub(crate) fn objects_dir(repo: &gix::Repository) -> std::path::PathBuf {
    repo.common_dir().join("objects")
}

/// Compress and write the objects of `snapshot` that are not already present in `objects_dir`
/// (loose, packed, or via alternates) as a single packfile-plus-index pair in
/// `objects_dir/pack`. A no-op if every object is already on disk. Capacity is reserved only after
/// that filtering and before any pack file is written; the reservation is returned with the outcome
/// so installation can atomically convert it into registry pressure.
///
/// The pack is deterministic for a given snapshot: entries use the fastest zlib level and are
/// serialized single-threaded in snapshot order, and the file pair is named after the pack
/// trailer checksum, so identical snapshots produce identical packs. Files are written via
/// tempfile-and-rename, index last, so a concurrent reader never sees a torn pair.
pub(crate) fn write_snapshot(
    objects_dir: &Path,
    snapshot: &Snapshot,
    packs: &std::sync::Arc<crate::packflow::PackRegistry>,
    reservation: Option<crate::packflow::PackReservation>,
    wait_for_admission: bool,
    fail_pack: bool,
) -> anyhow::Result<(PackWriteOutcome, Option<crate::packflow::PackReservation>)> {
    // A fresh store handle per flush observes every pack written by previous flushes. Misses are
    // the expected case below, and the default refresh mode re-lists the pack directory on every
    // miss — disable it; the first lookup still loads all indices present now, and loose-object
    // probes stat the filesystem directly either way.
    let mut odb = gix_odb::at(objects_dir.to_owned()).context("mem-odb pack write failed")?;
    odb.refresh = gix_odb::store::RefreshMode::Never;

    let to_pack: Vec<_> = snapshot
        .iter()
        .filter(|(oid, _, _)| !odb.exists(oid))
        .map(|(oid, kind, data)| (*oid, *kind, data))
        .collect();
    if to_pack.is_empty() {
        return Ok((PackWriteOutcome::NoNewObjects, reservation));
    }
    let reservation = match reservation {
        Some(reservation) => reservation,
        None if wait_for_admission => packs.reserve()?,
        None => packs
            .try_reserve()?
            .ok_or(crate::packflow::PackAdmissionBlocked)?,
    };
    if fail_pack {
        return Err(anyhow::anyhow!("injected pack write failure"));
    }
    let num_entries = u32::try_from(to_pack.len()).context("mem-odb pack write failed")?;
    let descriptor = write_entries(
        objects_dir,
        num_entries,
        to_pack.iter().map(|(oid, kind, data)| {
            output::Entry::from_data(
                &output::Count::from_data(*oid, None),
                // Favor request latency; maintenance repacks can optimize the durable ratio.
                &gix_object::Data::new(data, *kind, gix_hash::Kind::Sha1),
                gix_zlib::Compression::BEST_SPEED,
            )
            .map(|entry| vec![entry])
            .map_err(anyhow::Error::from)
            .map_err(EntryError)
        }),
        None,
    )?;
    Ok((PackWriteOutcome::Installed(descriptor), Some(reservation)))
}

pub(crate) fn write_entries(
    objects_dir: &Path,
    num_entries: u32,
    entries: impl Iterator<Item = Result<Vec<output::Entry>, EntryError>>,
    alloc_limit_bytes: Option<usize>,
) -> anyhow::Result<PackDescriptor> {
    let pack_dir = objects_dir.join("pack");
    std::fs::create_dir_all(&pack_dir).context("mem-odb pack write failed")?;

    // Objects are compressed one at a time as the serializer pulls them. The spool bounds the
    // compressed stream to disk rather than memory in both flush and compaction paths.
    let mut spool = std::io::BufWriter::new(
        tempfile::tempfile_in(&pack_dir).context("mem-odb pack write failed")?,
    );
    let mut iter = output::bytes::FromEntriesIter::new(
        entries,
        &mut spool,
        num_entries,
        gix_pack::data::Version::V2,
        gix_hash::Kind::Sha1,
    );
    for written in &mut iter {
        written.context("mem-odb pack write failed")?;
    }
    drop(iter);
    spool.flush().context("mem-odb pack write failed")?;
    let mut spool = spool.into_inner().context("mem-odb pack write failed")?;
    spool.rewind().context("mem-odb pack write failed")?;

    let outcome = gix_pack::Bundle::write_to_directory(
        &mut std::io::BufReader::new(spool),
        Some(&pack_dir),
        &mut gix_features::progress::Discard,
        &AtomicBool::new(false),
        None::<gix_object::find::Never>,
        gix_pack::bundle::write::Options {
            thread_limit: Some(1),
            iteration_mode: gix_pack::data::input::Mode::Verify,
            index_version: gix_pack::index::Version::V2,
            object_hash: gix_hash::Kind::Sha1,
            alloc_limit_bytes,
            compression: gix_zlib::Compression::BEST_SPEED,
        },
    )
    .context("mem-odb pack write failed")?;
    if let Some(data_path) = &outcome.data_path
        && let Err(error) = std::fs::remove_file(data_path.with_extension("keep"))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("mem-odb pack write failed");
    }
    let pack_path = outcome
        .data_path
        .context("mem-odb pack write returned no pack path")?;
    let index_path = outcome
        .index_path
        .context("mem-odb pack write returned no index path")?;
    let bytes = std::fs::metadata(&pack_path)
        .context("mem-odb pack metadata failed")?
        .len();
    for path in [&pack_path, &index_path] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("syncing pack file {}", path.display()))?;
    }
    crate::packflow::sync_directory(&pack_dir).context("syncing pack directory")?;
    Ok(PackDescriptor {
        id: outcome.index.data_hash,
        pack_path,
        index_path,
        objects: outcome.index.num_objects.into(),
        bytes,
    })
}
