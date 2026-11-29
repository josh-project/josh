use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::io::Write;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::AtomicBool;

use anyhow::{Context, anyhow, ensure};
use gix_features::threading::OwnShared;
use gix_hash::ObjectId;

use super::{CompactionOptions, PackRecord, PackState};
use crate::pack::{PackDescriptor, PackId};

pub(super) fn reconcile(objects_dir: &Path) -> anyhow::Result<BTreeMap<PackId, PackRecord>> {
    let pack_dir = objects_dir.join("pack");
    let entries = match std::fs::read_dir(pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).context("reading pack directory"),
    };
    let mut packs = BTreeMap::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("idx") {
            continue;
        }
        let index = gix_pack::index::File::at(&path, gix_hash::Kind::Sha1)
            .with_context(|| format!("opening pack index {}", path.display()))?;
        let pack_path = path.with_extension("pack");
        let bytes = std::fs::metadata(&pack_path)
            .with_context(|| format!("reading pack metadata {}", pack_path.display()))?
            .len();
        let id = pack_id(&path)?;
        packs.insert(
            id,
            PackRecord {
                descriptor: PackDescriptor {
                    id,
                    pack_path,
                    index_path: path,
                    objects: index.num_objects().into(),
                    bytes,
                },
                generation: 0,
                state: PackState::Live,
            },
        );
    }
    Ok(packs)
}

fn pack_id(index_path: &Path) -> anyhow::Result<PackId> {
    let name = index_path
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("pack-"))
        .ok_or_else(|| anyhow!("invalid pack index name {}", index_path.display()))?;
    ObjectId::from_hex(name.as_bytes()).context("parsing pack id")
}

pub(super) fn write_replacement(
    inputs: &[PackDescriptor],
    options: CompactionOptions,
) -> anyhow::Result<(PackDescriptor, BTreeSet<ObjectId>)> {
    let mut bundles = Vec::with_capacity(inputs.len());
    let mut locations = BTreeMap::<ObjectId, (usize, u32)>::new();
    for (pack, descriptor) in inputs.iter().enumerate() {
        let mut bundle = gix_pack::Bundle::at(&descriptor.index_path, gix_hash::Kind::Sha1)
            .with_context(|| format!("opening compaction input {}", descriptor.id))?;
        bundle.pack = bundle
            .pack
            .with_alloc_limit_bytes(Some(options.max_object_bytes));
        for (entry, index_entry) in bundle.index.iter().enumerate() {
            locations
                .entry(index_entry.oid)
                .or_insert((pack, entry as u32));
        }
        bundles.push(bundle);
    }
    ensure!(!locations.is_empty(), "cannot compact empty input packs");
    let objects = locations.keys().copied().collect::<BTreeSet<_>>();
    let num_entries = u32::try_from(locations.len()).context("too many compaction objects")?;
    let mut buffer = Vec::new();
    let mut inflate = gix_zlib::Inflate::default();
    let mut cache = gix_pack::cache::Never;
    let entries = locations.into_iter().map(|(oid, (pack, entry))| {
        (|| -> anyhow::Result<Vec<gix_pack::data::output::Entry>> {
            let (object, _) = bundles[pack]
                .get_object_by_index(entry, &mut buffer, &mut inflate, &mut cache)
                .with_context(|| format!("reading object {oid} from compaction input"))?;
            ensure!(
                gix_object::compute_hash(gix_hash::Kind::Sha1, object.kind, object.data)? == oid,
                "compaction input object hash mismatch for {oid}"
            );
            let entry = gix_pack::data::output::Entry::from_data(
                &gix_pack::data::output::Count::from_data(oid, None),
                &object,
                gix_zlib::Compression::DEFAULT,
            )?;
            Ok(vec![entry])
        })()
        .map_err(crate::pack::EntryError)
    });
    let objects_dir = inputs[0]
        .pack_path
        .parent()
        .and_then(Path::parent)
        .context("compaction input has no objects directory")?;
    let output = crate::pack::write_entries(
        objects_dir,
        num_entries,
        entries,
        Some(options.max_object_bytes),
    )?;
    verify_replacement(&output, &objects, options.max_object_bytes)?;
    Ok((output, objects))
}

fn verify_replacement(
    output: &PackDescriptor,
    objects: &BTreeSet<ObjectId>,
    max_object_bytes: usize,
) -> anyhow::Result<()> {
    let mut bundle = gix_pack::Bundle::at(&output.index_path, gix_hash::Kind::Sha1)?;
    bundle.pack = bundle.pack.with_alloc_limit_bytes(Some(max_object_bytes));
    let actual = bundle
        .index
        .iter()
        .map(|entry| entry.oid)
        .collect::<BTreeSet<_>>();
    ensure!(
        actual == *objects,
        "compaction output object set differs from inputs"
    );
    let mut buffer = Vec::new();
    let mut inflate = gix_zlib::Inflate::default();
    let mut cache = gix_pack::cache::Never;
    for entry in 0..bundle.index.num_objects() {
        let oid = bundle.index.oid_at_index(entry).to_owned();
        let (object, _) =
            bundle.get_object_by_index(entry, &mut buffer, &mut inflate, &mut cache)?;
        ensure!(
            gix_object::compute_hash(gix_hash::Kind::Sha1, object.kind, object.data)? == oid,
            "compaction output object hash mismatch for {oid}"
        );
    }
    Ok(())
}

pub(super) fn verify_visible(
    stores: &[OwnShared<gix_odb::Store>],
    objects: &BTreeSet<ObjectId>,
    output: PackId,
) -> anyhow::Result<()> {
    for store in stores {
        refresh_store(store)?;
        let handle = store.to_handle();
        let mut buffer = Vec::new();
        for oid in objects {
            let object = gix_object::Find::try_find(&handle, oid, &mut buffer)
                .map_err(|error| anyhow!(error.to_string()))
                .with_context(|| {
                    format!(
                        "refreshing store {} for pack {output}",
                        store.path().display()
                    )
                })?
                .ok_or_else(|| {
                    anyhow!(
                        "compaction output {output} object {oid} is not visible in store {}",
                        store.path().display()
                    )
                })?;
            ensure!(
                gix_object::compute_hash(gix_hash::Kind::Sha1, object.kind, object.data)? == *oid,
                "store {} returned wrong contents for compaction object {oid}",
                store.path().display()
            );
        }
    }
    Ok(())
}

pub(crate) fn refresh_store(store: &OwnShared<gix_odb::Store>) -> anyhow::Result<()> {
    let handle = store.to_handle();
    let mut buffer = Vec::new();
    // Existing objects can be served from an old generation without refreshing. A guaranteed miss
    // drives gix's disk consolidation and propagates slot and changed-MIDX loading errors.
    let null = ObjectId::null(gix_hash::Kind::Sha1);
    ensure!(
        gix_object::Find::try_find(&handle, &null, &mut buffer)
            .map_err(|error| anyhow!(error.to_string()))
            .with_context(|| format!("refreshing store {}", store.path().display()))?
            .is_none(),
        "null object unexpectedly exists in store {}",
        store.path().display()
    );
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn sync_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::File::open(path).and_then(|directory| directory.sync_all())?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn sync_directory(path: &Path) -> anyhow::Result<()> {
    super::storage_windows_ext::sync_directory(path);
    Ok(())
}

pub(super) fn remove_midx(objects_dir: &Path) -> anyhow::Result<()> {
    let pack_dir = objects_dir.join("pack");
    remove_if_present(&pack_dir.join("multi-pack-index"))?;
    sync_directory(&pack_dir).context("syncing pack directory after MIDX removal")?;
    Ok(())
}

#[cfg(test)]
pub(super) fn write_midx(objects_dir: &Path, index_paths: &[PathBuf]) -> anyhow::Result<()> {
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
    #[cfg(not(windows))]
    file.persist(midx_path)
        .map_err(|error| error.error)
        .context("installing replacement MIDX")?;
    #[cfg(windows)]
    super::storage_windows_ext::persist_midx(file, &midx_path)
        .context("installing replacement MIDX")?;
    sync_directory(&pack_dir).context("syncing pack directory after MIDX replacement")?;
    Ok(())
}

pub(super) fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("removing retired pack file {}", path.display()))
        }
    }
}
