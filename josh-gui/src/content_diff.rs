use std::ops::ControlFlow;
use std::str::FromStr;

use gix::diff::blob::platform::prepare_diff::Operation;
use gix::diff::blob::platform::set_resource::Error as SetResourceError;
use gix::diff::blob::unified_diff::{
    ConsumeHunk, ContextSize, DiffLineKind as HunkLineKind, HunkHeader,
};

use crate::detail::FileStat;
use crate::diff::{DiffLine, DiffLineKind};

pub fn file_stats(
    transaction: &josh_core::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<FileStat>> {
    let mut stats: Vec<FileStat> = Vec::new();
    for_each_changed_file(transaction, commit_oid, |change, cache| {
        let (adds, dels) = match line_diff(&change, cache)? {
            Some((diff, _)) => (
                diff.count_additions() as usize,
                diff.count_removals() as usize,
            ),
            None => (0, 0),
        };

        stats.push(FileStat {
            path: change.location().to_string(),
            adds,
            dels,
        });

        Ok(())
    })?;

    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

pub fn file_diff(sha: &str, path: &str, context_lines: u32) -> anyhow::Result<Vec<DiffLine>> {
    let transaction = crate::common::open_transaction()?;
    let oid = gix_hash::ObjectId::from_str(sha)?;

    let mut lines = Vec::new();
    for_each_changed_file(&transaction, oid, |change, cache| {
        if change.location() == path {
            lines = hunk_lines(change, cache, context_lines)?;
        }
        Ok(())
    })?;

    Ok(lines)
}

fn for_each_changed_file(
    transaction: &josh_core::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
    mut visit: impl FnMut(
        gix::object::tree::diff::Change<'_, '_, '_>,
        &mut gix::diff::blob::Platform,
    ) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let repo = transaction.repo();
    let commit = repo.find_commit(commit_oid)?;
    if commit.parent_ids().count() > 1 {
        return Ok(());
    }

    let old_tree = if let Some(id) = commit.parent_ids().next() {
        repo.find_commit(id)?.tree()?
    } else {
        repo.empty_tree()
    };
    let new_tree = commit.tree()?;

    let mut cache = repo.diff_resource_cache_for_tree_diff()?;
    cache.options.skip_internal_diff_if_external_is_configured = false;

    old_tree
        .changes()?
        .options(|o| {
            o.track_path().track_rewrites(None);
        })
        .for_each_to_obtain_tree(&new_tree, |change| -> anyhow::Result<_> {
            if change.entry_mode().is_tree() {
                return Ok(ControlFlow::Continue(()));
            }
            // Never break: gix reports a stopped walk as a "delegate cancelled" error.
            visit(change, &mut cache)?;
            cache.clear_resource_cache_keep_allocation();
            Ok(ControlFlow::Continue(()))
        })?;

    Ok(())
}

fn hunk_lines(
    change: gix::object::tree::diff::Change<'_, '_, '_>,
    cache: &mut gix::diff::blob::Platform,
    context_lines: u32,
) -> anyhow::Result<Vec<DiffLine>> {
    let Some((diff, input)) = line_diff(&change, cache)? else {
        return Ok(Vec::new()); // submodule or binary
    };
    let lines = gix::diff::blob::UnifiedDiff::new(
        &diff,
        &input,
        DiffLines::default(),
        ContextSize::symmetrical(context_lines),
    )
    .consume()?;
    Ok(lines)
}

/// Diff the two sides of `change` line by line. `None` for submodules and binary files.
fn line_diff<'a>(
    change: &gix::object::tree::diff::Change<'_, '_, '_>,
    cache: &'a mut gix::diff::blob::Platform,
) -> anyhow::Result<
    Option<(
        gix::diff::blob::Diff,
        gix::diff::blob::InternedInput<&'a [u8]>,
    )>,
> {
    match change.diff(cache) {
        Ok(_) => {}
        Err(SetResourceError::InvalidMode { .. }) => return Ok(None), // submodule
        Err(err) => return Err(err.into()),
    }
    let prep = cache.prepare_diff()?;
    let Operation::InternalDiff { algorithm } = prep.operation else {
        return Ok(None); // binary
    };
    let input =
        gix::diff::blob::InternedInput::new(prep.old.intern_source(), prep.new.intern_source());
    let diff = gix::diff::blob::Diff::compute(algorithm, &input);
    Ok(Some((diff, input)))
}

#[derive(Default)]
struct DiffLines(Vec<DiffLine>);

impl DiffLines {
    fn push(
        &mut self,
        kind: DiffLineKind,
        text: String,
        old_ln: Option<usize>,
        new_ln: Option<usize>,
    ) {
        let line_number = self.0.len() + 1;
        self.0.push(DiffLine {
            kind,
            text,
            old_ln,
            new_ln,
            line_number,
        });
    }
}

impl ConsumeHunk for DiffLines {
    type Out = Vec<DiffLine>;

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(HunkLineKind, &[u8])],
    ) -> std::io::Result<()> {
        self.push(DiffLineKind::Hunk, header.to_string(), None, None);

        let mut old_ln = header.before_hunk_start as usize;
        let mut new_ln = header.after_hunk_start as usize;
        for &(kind, bytes) in lines {
            let (bytes, missing_newline) = match bytes.strip_suffix(b"\n") {
                Some(rest) => (rest, false),
                None => (bytes, true),
            };
            let text = String::from_utf8_lossy(bytes).into_owned();
            match kind {
                HunkLineKind::Context => {
                    self.push(DiffLineKind::Context, text, Some(old_ln), Some(new_ln));
                    old_ln += 1;
                    new_ln += 1;
                }
                HunkLineKind::Add => {
                    self.push(DiffLineKind::Add, text, None, Some(new_ln));
                    new_ln += 1;
                }
                HunkLineKind::Remove => {
                    self.push(DiffLineKind::Del, text, Some(old_ln), None);
                    old_ln += 1;
                }
            }

            if missing_newline {
                self.push(
                    DiffLineKind::Context,
                    "\\ No newline at end of file".into(),
                    None,
                    None,
                );
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {
        self.0
    }
}
