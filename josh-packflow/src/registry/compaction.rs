use std::path::Path;

use anyhow::{Context, ensure};
use parking_lot::Mutex;

use super::reclaim::finalize_packfiles;
use super::state::PackCollection;
use super::{CompactionOptions, CompactionOutcome};

pub(super) fn compact(
    objects_dir: &Path,
    packs: &Mutex<PackCollection>,
    options: CompactionOptions,
) -> anyhow::Result<CompactionOutcome> {
    ensure!(
        options.max_inputs >= 2,
        "compaction needs at least two inputs"
    );
    let Some(token) = packs.lock().start_compact(&options) else {
        return Ok(CompactionOutcome {
            inputs: Vec::new(),
            output: None,
            reclaimed: Vec::new(),
        });
    };
    let inputs = token.inputs().iter().map(|pack| pack.id).collect();
    let output = crate::storage::write_replacement(token.inputs(), options.max_object_bytes)
        .context("compaction replacement pack write failed")?;
    crate::pack::validate(&output)?;
    let midx = crate::storage::create_midx(objects_dir, &token.midx_paths(&output))?;
    let (deletion_token, current_readers) = {
        let mut packs = packs.lock();
        packs.commit_midx(midx, token, output.clone())?
    };
    let reclaimed = finalize_packfiles(packs, deletion_token, current_readers)?;
    Ok(CompactionOutcome {
        inputs,
        output: Some(output),
        reclaimed,
    })
}
