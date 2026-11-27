use gix::diff::{blob, tree::recorder::Change};
use gix_object::tree::EntryKind;
use josh_memodb::Odb;

use crate::{
    filter::tree,
    git::repository::{read_parent_ids, read_tree_id},
};

/// A per-file line-count summary for a commit diff.
#[derive(Debug, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub adds: usize,
    pub dels: usize,
}

/// Compare `commit_oid` with its first parent and count changed lines per path.
pub fn file_stats(
    transaction: &crate::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<FileStat>> {
    let odb = transaction.odb();

    // The tree iterators borrow these buffers until the diff walk is finished.
    let mut old_tree_bytes = Vec::new();
    let mut new_tree_bytes = Vec::new();

    let Some((old_tree_oid, new_tree_oid)) = trees_for_commit_diff(odb, commit_oid)? else {
        // Match git diff-tree's default behavior of skipping merge commits.
        return Ok(Vec::new());
    };

    let old_tree = gix_object::FindExt::find_tree_iter(odb, &old_tree_oid, &mut old_tree_bytes)?;
    let new_tree = gix_object::FindExt::find_tree_iter(odb, &new_tree_oid, &mut new_tree_bytes)?;

    // Collect changed paths, modes, and object IDs for the per-file content diffs.
    // The default recorder retains full paths relative to the root trees.
    let mut recorder = gix::diff::tree::Recorder::default();
    gix::diff::tree(
        old_tree,
        new_tree,
        gix::diff::tree::State::default(),
        odb,
        &mut recorder,
    )?;

    let mut stats = recorder
        .records
        .iter()
        .filter(|change| {
            // gix recorder also records the trees containing changed blobs, which we don't need.
            let (Change::Addition { entry_mode, .. }
            | Change::Deletion { entry_mode, .. }
            | Change::Modification { entry_mode, .. }) = change;
            !entry_mode.is_tree()
        })
        .map(|change| file_stat_of(change, odb))
        .collect::<anyhow::Result<Vec<_>>>()?;
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

fn file_stat_of(change: &Change, odb: &Odb) -> anyhow::Result<FileStat> {
    let (path, old_entry, new_entry) = match change {
        Change::Addition {
            path,
            entry_mode,
            oid,
            ..
        } => (path, None, Some((entry_mode, oid))),
        Change::Deletion {
            path,
            entry_mode,
            oid,
            ..
        } => (path, Some((entry_mode, oid)), None),
        Change::Modification {
            path,
            previous_entry_mode,
            previous_oid,
            entry_mode,
            oid,
            ..
        } => (
            path,
            Some((previous_entry_mode, previous_oid)),
            Some((entry_mode, oid)),
        ),
    };

    let old_content = old_entry
        .map(|(mode, oid)| read_diff_content(odb, mode, *oid))
        .transpose()?;
    let new_content = new_entry
        .map(|(mode, oid)| read_diff_content(odb, mode, *oid))
        .transpose()?;

    let old_bytes = old_content.as_deref().unwrap_or(&[]);
    let new_bytes = new_content.as_deref().unwrap_or(&[]);

    let (adds, dels) = if is_binary_blob(old_bytes) || is_binary_blob(new_bytes) {
        (0, 0)
    } else {
        let input = blob::InternedInput::new(old_bytes, new_bytes);
        let diff = blob::Diff::compute(gix::diff::blob::Algorithm::Myers, &input);
        (
            diff.count_additions() as usize,
            diff.count_removals() as usize,
        )
    };

    Ok(FileStat {
        path: path.to_string(),
        adds,
        dels,
    })
}

/// One line from a commit's patch, or a hunk header when `origin` is `@`.
#[derive(Debug, PartialEq, Eq)]
pub struct PatchLine {
    pub origin: char,
    pub content: String,
}

/// Compare `commit_oid` with its first parent and return the patch for `path`.
/// `path` must be an exact file path, not a pathspec. Directories, merge commits,
/// unchanged paths will produce an empty patch.
pub fn file_patch(
    transaction: &crate::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
    path: &std::path::Path,
    context_lines: u32,
) -> anyhow::Result<Vec<PatchLine>> {
    let odb = transaction.odb();

    let Some((old_tree_oid, new_tree_oid)) = trees_for_commit_diff(odb, commit_oid)? else {
        // Match git diff-tree's default behavior of skipping merge commits.
        return Ok(Vec::new());
    };

    let old_entry = tree::get_path_entry(transaction, odb, old_tree_oid, path)?
        .filter(|entry| !entry.mode.is_tree())
        .map(|entry| read_diff_content(odb, &entry.mode, entry.oid))
        .transpose()?;
    let new_entry = tree::get_path_entry(transaction, odb, new_tree_oid, path)?
        .filter(|entry| !entry.mode.is_tree())
        .map(|entry| read_diff_content(odb, &entry.mode, entry.oid))
        .transpose()?;

    let old_bytes = old_entry.as_deref().unwrap_or(&[]);
    let new_bytes = new_entry.as_deref().unwrap_or(&[]);

    if is_binary_blob(old_bytes) || is_binary_blob(new_bytes) {
        return Ok(Vec::new());
    }

    let input = blob::InternedInput::new(old_bytes, new_bytes);
    let diff = blob::Diff::compute(gix::diff::blob::Algorithm::Myers, &input);

    // The patch lines are assembled using a custom consumer of gix unified diff hunks.
    let lines = blob::UnifiedDiff::new(
        &diff,
        &input,
        PatchLines::default(),
        blob::unified_diff::ContextSize::symmetrical(context_lines),
    )
    .consume()?;

    Ok(lines)
}

#[derive(Default)]
struct PatchLines(Vec<PatchLine>);
// Format hunk headers by hand to match Git where gix differs:
// - single-line ranges should omit ",1",
// - empty ranges should use the preceding line number.
impl gix::diff::blob::unified_diff::ConsumeHunk for PatchLines {
    type Out = Vec<PatchLine>;

    fn consume_hunk(
        &mut self,
        header: gix::diff::blob::unified_diff::HunkHeader,
        lines: &[(gix::diff::blob::unified_diff::DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        // First the hunk header ..
        let format_range = |start: u32, len: u32| match len {
            0 => format!("{},0", start.saturating_sub(1)),
            1 => start.to_string(),
            _ => format!("{start},{len}"),
        };

        let old_range = format_range(header.before_hunk_start, header.before_hunk_len);
        let new_range = format_range(header.after_hunk_start, header.after_hunk_len);

        self.0.push(PatchLine {
            origin: '@',
            content: format!("@@ -{old_range} +{new_range} @@\n"),
        });

        // .. and then the patch contents.
        for &(kind, bytes) in lines {
            let mut content = String::from_utf8_lossy(bytes).into_owned();
            let missing_newline = !bytes.ends_with(b"\n");

            // A source line without a trailing newline gets one ..
            if missing_newline {
                content.push('\n');
            }

            self.0.push(PatchLine {
                origin: kind.to_prefix(),
                content,
            });

            // .. and a marker at the end, denoting the lack of the final newline.
            if missing_newline {
                self.0.push(PatchLine {
                    origin: '\\',
                    content: " No newline at end of file\n".into(),
                });
            }
        }

        Ok(())
    }

    fn finish(self) -> Self::Out {
        self.0
    }
}

fn trees_for_commit_diff(
    odb: &Odb,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Option<(gix_hash::ObjectId, gix_hash::ObjectId)>> {
    let parents = read_parent_ids(odb, commit_oid)?;

    let old_tree_oid = match parents.as_slice() {
        [] => gix_hash::ObjectId::empty_tree(commit_oid.kind()),
        [parent] => read_tree_id(odb, *parent)?,
        _ => return Ok(None),
    };

    let new_tree_oid = read_tree_id(odb, commit_oid)?;

    Ok(Some((old_tree_oid, new_tree_oid)))
}

fn read_diff_content(
    odb: &Odb,
    mode: &gix_object::tree::EntryMode,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<u8>> {
    match mode.kind() {
        EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
            let (kind, bytes) = odb.read(oid)?;
            anyhow::ensure!(kind == gix_object::Kind::Blob, "expected blob {oid}");
            Ok(bytes.to_vec())
        }
        EntryKind::Commit => Ok(format!("Subproject commit {oid}\n").into_bytes()),
        EntryKind::Tree => {
            unreachable!("directory records were filtered out")
        }
    }
}

fn is_binary_blob(bytes: &[u8]) -> bool {
    const CHECK_LEN: usize = 8000; // Same limit as git's FIRST_FEW_BYTES.
    bytes[..bytes.len().min(CHECK_LEN)].contains(&0)
}

#[cfg(test)]
mod tests {
    mod file_stats {
        use super::super::file_stats;
        use crate::git::{
            FileStat,
            test_support::{commit, open_transaction, test_repo, tree_with_file, tree_with_files},
        };

        macro_rules! file_stat {
            ($path:expr, adds: $adds:expr, dels: $dels:expr) => {
                FileStat {
                    path: ($path).into(),
                    adds: $adds,
                    dels: $dels,
                }
            };
        }

        #[test]
        fn added_deleted_and_modified_files_have_expected_line_counts() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-removed", b"file will be removed\n"),
                    ("changed", b"old content\n"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("changed", b"new content\n"),
                    ("added", b"file was added\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");

            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, commit);

            assert_eq!(
                file_stats.unwrap(),
                vec![
                    file_stat!("added", adds: 1, dels: 0),
                    file_stat!("changed", adds: 1, dels: 1),
                    file_stat!("to-be-removed", adds: 0, dels: 1),
                ]
            );
        }

        #[test]
        fn root_commit_counts_all_file_lines_as_added() {
            let (_dir, repo) = test_repo();
            let new_tree = tree_with_file(&repo, b"first line\nsecond line\n");
            let root_commit = commit(&repo, new_tree, &[], "commit");

            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, root_commit);

            assert_eq!(
                file_stats.unwrap(),
                vec![file_stat!("file", adds: 2, dels: 0)]
            );
        }

        #[test]
        fn merge_commit_returns_no_file_stats() {
            let (_dir, repo) = test_repo();
            let root_tree = tree_with_file(&repo, b"original content\n");
            let root = commit(&repo, root_tree, &[], "root");
            let left_tree = tree_with_file(&repo, b"left branch content\n");
            let left = commit(&repo, left_tree, &[root], "left");
            let right_tree = tree_with_file(&repo, b"right branch content\n");
            let right = commit(&repo, right_tree, &[root], "right");
            let merge_tree = tree_with_file(&repo, b"merged content\n");
            let merge_commit = commit(&repo, merge_tree, &[left, right], "merge");

            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, merge_commit);

            assert!(file_stats.unwrap().is_empty());
        }

        #[test]
        fn directory_entries_are_omitted() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(&repo, &[("src/file.txt", b"old content\n")]);
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(&repo, &[("src/file.txt", b"new content\n")]);
            let commit = commit(&repo, new_tree, &[parent], "commit");

            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, commit);

            assert_eq!(
                file_stats.unwrap(),
                vec![file_stat!("src/file.txt", adds: 1, dels: 1),] // Only the file itself is present.
            );
        }

        #[test]
        fn changed_files_are_sorted_by_path() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("z.txt", b"old content\n"),
                    ("a/file.txt", b"old content\n"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("z.txt", b"new content\n"),
                    ("a/file.txt", b"new content\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");

            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, commit);

            assert_eq!(
                file_stats.unwrap(),
                vec![
                    file_stat!("a/file.txt", adds: 1, dels: 1),
                    file_stat!("z.txt", adds: 1, dels: 1)
                ]
            );
        }

        #[test]
        fn binary_changes_are_listed_with_zero_line_counts() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-binaried", b"text will turn to binary\n"),
                    ("changed-binary", b"old binary data\0"),
                    ("to-be-texted", b"binary will turn to text\0"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-binaried", b"text is now binary\0"),
                    ("changed-binary", b"new binary data\0"),
                    ("to-be-texted", b"binary is now text\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);
            let file_stats = file_stats(&transaction, commit);

            assert_eq!(
                file_stats.unwrap(),
                vec![
                    file_stat!("changed-binary", adds: 0, dels: 0),
                    file_stat!("to-be-binaried", adds: 0, dels: 0),
                    file_stat!("to-be-texted", adds: 0, dels: 0),
                ]
            );
        }

        #[test]
        fn missing_commit_tree_returns_an_error() {
            let (_dir, repo) = test_repo();
            let missing_tree =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let broken_commit = commit(
                &repo,
                missing_tree,
                &[],
                "commit referencing a missing tree",
            );
            let transaction = open_transaction(&repo);

            file_stats(&transaction, broken_commit)
                .expect_err("a commit referencing a missing tree must return an error");
        }

        #[test]
        fn missing_file_blob_returns_an_error() {
            let (_dir, repo) = test_repo();
            let missing_blob =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let tree = gix_object::Write::write(
                &repo.objects,
                &gix_object::Tree {
                    entries: vec![gix_object::tree::Entry {
                        mode: gix_object::tree::EntryKind::Blob.into(),
                        filename: "file.txt".into(),
                        oid: missing_blob,
                    }],
                },
            )
            .unwrap();
            let broken_commit = commit(&repo, tree, &[], "commit referencing a missing blob");
            let transaction = open_transaction(&repo);

            file_stats(&transaction, broken_commit)
                .expect_err("a commit referencing a missing blob must return an error");
        }
    }

    mod file_patch {
        use super::super::file_patch;
        use crate::git::{
            PatchLine,
            test_support::{commit, open_transaction, test_repo, tree_with_file, tree_with_files},
        };
        use std::path::Path;

        fn patch_lines(lines: &[(char, &str)]) -> Vec<PatchLine> {
            lines
                .iter()
                .map(|&(origin, content)| PatchLine {
                    origin,
                    content: content.into(),
                })
                .collect()
        }

        #[test]
        fn added_deleted_and_modified_files_produce_expected_patch_lines() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-removed", b"file will be removed\n"),
                    ("changed", b"old content\n"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("changed", b"new content\n"),
                    ("added", b"file was added\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert_eq!(
                file_patch(&transaction, commit, Path::new("added"), 3).unwrap(),
                patch_lines(&[('@', "@@ -0,0 +1 @@\n"), ('+', "file was added\n"),])
            );
            assert_eq!(
                file_patch(&transaction, commit, Path::new("changed"), 3).unwrap(),
                patch_lines(&[
                    ('@', "@@ -1 +1 @@\n"),
                    ('-', "old content\n"),
                    ('+', "new content\n"),
                ])
            );
            assert_eq!(
                file_patch(&transaction, commit, Path::new("to-be-removed"), 3).unwrap(),
                patch_lines(&[('@', "@@ -1 +0,0 @@\n"), ('-', "file will be removed\n"),])
            );
        }

        #[test]
        fn multiple_hunks_preserve_their_headers_and_requested_context() {
            let (_dir, repo) = test_repo();
            let old_tree =
                tree_with_file(&repo, b"some\nexisting\ncontent\nthat\nwill\nbe\nchanged\n");
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(
                &repo,
                b"some\nchanged\nexisting\ncontent\nthat\nwas\nchanged\n",
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert_eq!(
                file_patch(&transaction, commit, Path::new("file"), 1).unwrap(),
                patch_lines(&[
                    ('@', "@@ -1,2 +1,3 @@\n"),
                    (' ', "some\n"),
                    ('+', "changed\n"),
                    (' ', "existing\n"),
                    ('@', "@@ -4,4 +5,3 @@\n"),
                    (' ', "that\n"),
                    ('-', "will\n"),
                    ('-', "be\n"),
                    ('+', "was\n"),
                    (' ', "changed\n"),
                ])
            );
        }

        #[test]
        fn lines_without_final_newlines_have_explicit_markers() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_file(&repo, b"some\ncontent\n");
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(&repo, b"some\ncontent");
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert_eq!(
                file_patch(&transaction, commit, Path::new("file"), 3).unwrap(),
                patch_lines(&[
                    ('@', "@@ -1,2 +1,2 @@\n"),
                    (' ', "some\n"),
                    ('-', "content\n"),
                    ('+', "content\n"),
                    ('\\', " No newline at end of file\n"),
                ])
            );
        }

        #[test]
        fn invalid_utf8_is_replaced_in_patch_text() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_file(&repo, b"old content\n");
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(&repo, b"new content: \xff\n");
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert_eq!(
                file_patch(&transaction, commit, Path::new("file"), 3).unwrap(),
                patch_lines(&[
                    ('@', "@@ -1 +1 @@\n"),
                    ('-', "old content\n"),
                    ('+', "new content: \u{fffd}\n"),
                ])
            );
        }

        #[test]
        fn binary_changes_produce_no_patch() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-binaried", b"text will turn to binary\n"),
                    ("changed-binary", b"old binary data\0"),
                    ("to-be-texted", b"binary will turn to text\0"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("to-be-binaried", b"text is now binary\0"),
                    ("changed-binary", b"new binary data\0"),
                    ("to-be-texted", b"binary is now text\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert!(
                file_patch(&transaction, commit, Path::new("to-be-binaried"), 3)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                file_patch(&transaction, commit, Path::new("changed-binary"), 3)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                file_patch(&transaction, commit, Path::new("to-be-texted"), 3)
                    .unwrap()
                    .is_empty()
            );
        }

        #[test]
        fn missing_paths_and_directories_produce_no_patch() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(&repo, &[("src/file.txt", b"old content\n")]);
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(&repo, &[("src/file.txt", b"new content\n")]);
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            assert!(
                file_patch(&transaction, commit, Path::new("src"), 3)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                file_patch(&transaction, commit, Path::new("src/missing.txt"), 3)
                    .unwrap()
                    .is_empty()
            );
        }

        #[test]
        fn root_commit_produces_an_addition_patch() {
            let (_dir, repo) = test_repo();
            let new_tree = tree_with_file(&repo, b"first line\nsecond line\n");
            let root_commit = commit(&repo, new_tree, &[], "commit");
            let transaction = open_transaction(&repo);

            assert_eq!(
                file_patch(&transaction, root_commit, Path::new("file"), 3).unwrap(),
                patch_lines(&[
                    ('@', "@@ -0,0 +1,2 @@\n"),
                    ('+', "first line\n"),
                    ('+', "second line\n")
                ])
            );
        }

        #[test]
        fn merge_commit_produces_no_patch() {
            let (_dir, repo) = test_repo();
            let root_tree = tree_with_file(&repo, b"original content\n");
            let root = commit(&repo, root_tree, &[], "root");
            let left_tree = tree_with_file(&repo, b"left branch content\n");
            let left = commit(&repo, left_tree, &[root], "left");
            let right_tree = tree_with_file(&repo, b"right branch content\n");
            let right = commit(&repo, right_tree, &[root], "right");
            let merge_tree = tree_with_file(&repo, b"merged content\n");
            let merge_commit = commit(&repo, merge_tree, &[left, right], "merge");
            let transaction = open_transaction(&repo);

            assert!(
                file_patch(&transaction, merge_commit, Path::new("file"), 3)
                    .unwrap()
                    .is_empty(),
            );
        }

        #[test]
        fn missing_commit_tree_returns_an_error() {
            let (_dir, repo) = test_repo();
            let missing_tree =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let broken_commit = commit(
                &repo,
                missing_tree,
                &[],
                "commit referencing a missing tree",
            );

            let cache = std::sync::Arc::new(crate::cache::CacheStack::new());
            let transaction = crate::cache::TransactionContext::new(repo.path(), cache)
                .open()
                .unwrap();

            file_patch(&transaction, broken_commit, Path::new("file"), 3)
                .expect_err("a commit referencing a missing tree must return an error");
        }

        #[test]
        fn missing_file_blob_returns_an_error() {
            let (_dir, repo) = test_repo();
            let missing_blob =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let tree = gix_object::Write::write(
                &repo.objects,
                &gix_object::Tree {
                    entries: vec![gix_object::tree::Entry {
                        mode: gix_object::tree::EntryKind::Blob.into(),
                        filename: "file.txt".into(),
                        oid: missing_blob,
                    }],
                },
            )
            .unwrap();
            let broken_commit = commit(&repo, tree, &[], "commit referencing a missing blob");
            let transaction = open_transaction(&repo);

            file_patch(&transaction, broken_commit, Path::new("file.txt"), 3)
                .expect_err("a commit referencing a missing blob must return an error");
        }
    }
}
