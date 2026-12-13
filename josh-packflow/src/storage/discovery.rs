use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, anyhow};
use gix_hash::ObjectId;

use crate::pack::{PackDescriptor, PackId};

pub(crate) fn reconcile(objects_dir: &Path) -> anyhow::Result<BTreeMap<PackId, PackDescriptor>> {
    let pack_dir = objects_dir.join("pack");
    let entries = match std::fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).context("reading pack directory"),
    };
    let midx_path = pack_dir.join("multi-pack-index");
    let midx = if midx_path.try_exists().context("checking MIDX")? {
        Some(
            gix_pack::multi_index::File::at(&midx_path, None)
                .with_context(|| format!("opening MIDX {}", midx_path.display()))?,
        )
    } else {
        None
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
        let descriptor = PackDescriptor {
            id,
            pack_path,
            index_path: path,
            objects: index.num_objects().into(),
            bytes,
        };
        let redundant = midx.as_ref().is_some_and(|midx| {
            !midx.index_names().iter().any(|name| {
                Some(name.as_path()) == descriptor.index_path.file_name().map(Path::new)
            }) && index.iter().all(|entry| midx.lookup(entry.oid).is_some())
        });
        drop(index);
        if redundant {
            crate::storage::remove_pack_files(&descriptor)
                .with_context(|| format!("removing redundant startup pack {id}"))?;
        } else {
            packs.insert(id, descriptor);
        }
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
