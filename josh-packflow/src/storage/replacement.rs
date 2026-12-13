use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, ensure};

use crate::pack::PackDescriptor;

pub(crate) fn write_replacement(
    inputs: &[PackDescriptor],
    max_object_bytes: usize,
) -> anyhow::Result<PackDescriptor> {
    let mut objects = BTreeSet::new();
    for descriptor in inputs {
        let index = gix_pack::index::File::at(&descriptor.index_path, gix_hash::Kind::Sha1)
            .with_context(|| format!("opening compaction input {}", descriptor.id))?;
        objects.extend(index.iter().map(|entry| entry.oid));
    }
    ensure!(!objects.is_empty(), "cannot compact empty input packs");
    let num_entries = u32::try_from(objects.len()).context("too many compaction objects")?;
    let counts = objects
        .iter()
        .map(|oid| gix_pack::data::output::Count {
            id: *oid,
            entry_pack_location: gix_pack::data::output::count::PackLocation::NotLookedUp,
        })
        .collect();
    let objects_dir = inputs[0]
        .pack_path
        .parent()
        .and_then(Path::parent)
        .context("compaction input has no objects directory")?;
    let mut db = gix_odb::at(objects_dir.to_owned()).context("opening compaction object store")?;
    db.prevent_pack_unload();
    db.refresh_never();
    db.ignore_replacements = true;
    let entries = gix_pack::data::output::entry::iter_from_counts(
        counts,
        db,
        Box::new(gix_features::progress::Discard),
        gix_pack::data::output::entry::iter_from_counts::Options {
            version: gix_pack::data::Version::V2,
            mode: gix_pack::data::output::entry::iter_from_counts::Mode::PackCopyAndBaseObjects,
            allow_thin_pack: false,
            thread_limit: None,
            ..Default::default()
        },
    );
    let entries = gix_features::parallel::InOrderIter::from(entries)
        .map(|result| result.map_err(|error| crate::pack::EntryError(error.into())));
    let output =
        crate::pack::write_entries(objects_dir, num_entries, entries, Some(max_object_bytes))?;
    Ok(output)
}
