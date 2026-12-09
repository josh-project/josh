use gix::bstr::BString;
use gix::diff::blob;
use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::objs::tree::EntryKind;
use josh_core::git::EntryChange;
use josh_core::memodb::Odb;
use josh_gix_ext::patch_id::{Content, FileChange, Side};

const DIFF_CONTEXT_SIZE: u32 = 3;

/// Compare `commit_oid` with its first parent and list the changed files with their hunk lines.
pub fn file_changes(
    transaction: &josh_core::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<FileChange>> {
    let entries = josh_core::git::changed_entries(transaction, commit_oid)?;

    entries
        .iter()
        .map(|change| file_change_of(change, transaction.odb()))
        .collect()
}

/// A per-file line-count summary for a commit diff.
#[derive(Debug, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub adds: usize,
    pub dels: usize,
}

/// Compare `commit_oid` with its first parent and count changed lines per path.
pub fn file_stats(
    transaction: &josh_core::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<FileStat>> {
    let entries = josh_core::git::changed_entries(transaction, commit_oid)?;

    let mut stats = entries
        .iter()
        .map(|entry| file_stat_of(entry, transaction.odb()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

fn file_change_of(change: &EntryChange, odb: &Odb) -> anyhow::Result<FileChange> {
    let (path, before, after) = sides_of(change);
    if before.is_none() || after.is_none() {
        // Added or removed files can just be indicated by their IDs.
        return Ok(FileChange {
            path: path.clone(),
            before,
            after,
            content: Content::ObjectIds,
        });
    }

    let old_content = before
        .as_ref()
        .map(|side| read_diff_content(odb, &side.mode, side.id))
        .transpose()?;
    let new_content = after
        .as_ref()
        .map(|side| read_diff_content(odb, &side.mode, side.id))
        .transpose()?;

    let old_bytes = old_content.as_deref().unwrap_or(&[]);
    let new_bytes = new_content.as_deref().unwrap_or(&[]);

    let content = if is_binary_blob(old_bytes) || is_binary_blob(new_bytes) {
        Content::ObjectIds
    } else {
        Content::Text(hunk_lines(old_bytes, new_bytes)?)
    };

    Ok(FileChange {
        path: path.clone(),
        before,
        after,
        content,
    })
}

fn file_stat_of(change: &EntryChange, odb: &Odb) -> anyhow::Result<FileStat> {
    let (path, old_entry, new_entry) = sides_of(change);

    let old_content = old_entry
        .map(|Side { mode, id }| read_diff_content(odb, &mode, id))
        .transpose()?;
    let new_content = new_entry
        .map(|Side { mode, id }| read_diff_content(odb, &mode, id))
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

fn sides_of(change: &EntryChange) -> (&BString, Option<Side>, Option<Side>) {
    match change {
        EntryChange::Addition {
            path,
            entry_mode,
            oid,
            ..
        } => (
            path,
            None,
            Some(Side {
                mode: *entry_mode,
                id: *oid,
            }),
        ),
        EntryChange::Deletion {
            path,
            entry_mode,
            oid,
            ..
        } => (
            path,
            Some(Side {
                mode: *entry_mode,
                id: *oid,
            }),
            None,
        ),
        EntryChange::Modification {
            path,
            previous_entry_mode,
            previous_oid,
            entry_mode,
            oid,
            ..
        } => (
            path,
            Some(Side {
                mode: *previous_entry_mode,
                id: *previous_oid,
            }),
            Some(Side {
                mode: *entry_mode,
                id: *oid,
            }),
        ),
    }
}

fn read_diff_content(
    odb: &Odb,
    mode: &gix::objs::tree::EntryMode,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<u8>> {
    match mode.kind() {
        EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
            let (kind, bytes) = odb.read(oid)?;
            anyhow::ensure!(kind == gix::objs::Kind::Blob, "expected blob {oid}");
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

fn hunk_lines(old: &[u8], new: &[u8]) -> anyhow::Result<Vec<(DiffLineKind, BString)>> {
    let input = blob::InternedInput::new(old, new);
    let diff = blob::diff_with_slider_heuristics(blob::Algorithm::Myers, &input);
    let lines = blob::UnifiedDiff::new(
        &diff,
        &input,
        HunkLines::default(),
        ContextSize::symmetrical(DIFF_CONTEXT_SIZE),
    )
    .consume()?;
    Ok(lines)
}

#[derive(Default)]
struct HunkLines(Vec<(DiffLineKind, BString)>);

impl ConsumeHunk for HunkLines {
    type Out = Vec<(DiffLineKind, BString)>;

    fn consume_hunk(
        &mut self,
        _header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        self.0
            .extend(lines.iter().map(|&(kind, bytes)| (kind, bytes.into())));
        Ok(())
    }

    fn finish(self) -> Self::Out {
        self.0
    }
}

#[cfg(test)]
mod tests {

    use josh_core::cache;

    pub fn open_transaction(repo: &gix::Repository) -> cache::Transaction {
        let cache = std::sync::Arc::new(cache::CacheStack::new());
        cache::TransactionContext::new(repo.path(), cache)
            .open()
            .unwrap()
    }

    mod file_changes {
        use gix::diff::blob::unified_diff::DiffLineKind;
        use gix::objs::tree::EntryKind;
        use josh_gix_ext::patch_id::Content;
        use josh_test_support::fixtures::{commit, test_repo, tree_with_file, tree_with_files};

        use super::open_transaction;
        use crate::content_diff::file_changes;

        fn text(lines: &[(char, &str)]) -> Content {
            Content::Text(
                lines
                    .iter()
                    .map(|&(prefix, line)| {
                        let kind = match prefix {
                            '+' => DiffLineKind::Add,
                            '-' => DiffLineKind::Remove,
                            _ => DiffLineKind::Context,
                        };
                        (kind, line.into())
                    })
                    .collect(),
            )
        }

        #[test]
        fn distant_edits_are_reported_without_the_lines_between_them() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_file(
                &repo,
                b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n",
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(
                &repo,
                b"1\n2\n3\nfour\n5\n6\n7\n8\n9\n10\n11\n12\nthirteen\n14\n15\n16\n",
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let changes = file_changes(&transaction, commit).unwrap();

            assert_eq!(changes.len(), 1);
            assert_eq!(
                changes[0].content,
                text(&[
                    (' ', "1\n"),
                    (' ', "2\n"),
                    (' ', "3\n"),
                    ('-', "4\n"),
                    ('+', "four\n"),
                    (' ', "5\n"),
                    (' ', "6\n"),
                    (' ', "7\n"),
                    (' ', "10\n"),
                    (' ', "11\n"),
                    (' ', "12\n"),
                    ('-', "13\n"),
                    ('+', "thirteen\n"),
                    (' ', "14\n"),
                    (' ', "15\n"),
                    (' ', "16\n"),
                ])
            );
        }

        #[test]
        fn changing_only_the_final_newline_produces_a_diff() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_file(&repo, b"hello\n");
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(&repo, b"hello");
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let changes = file_changes(&transaction, commit).unwrap();

            assert_eq!(changes.len(), 1);
            assert_eq!(
                changes[0].content,
                text(&[('-', "hello\n"), ('+', "hello")])
            )
        }

        #[test]
        fn added_and_deleted_files_have_one_side() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(&repo, &[("deleted.txt", b"going\naway\n")]);
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(&repo, &[("added.txt", b"brand\nnew\n")]);
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let mut changes = file_changes(&transaction, commit).unwrap();
            changes.sort_by(|a, b| a.path.cmp(&b.path));

            assert_eq!(changes.len(), 2);
            assert_eq!(changes[0].path, "added.txt");
            assert!(changes[0].before.is_none());
            assert!(changes[0].after.is_some());
            assert_eq!(changes[0].content, Content::ObjectIds);
            assert_eq!(changes[1].path, "deleted.txt");
            assert!(changes[1].before.is_some());
            assert!(changes[1].after.is_none());
            assert_eq!(changes[1].content, Content::ObjectIds);
        }

        #[test]
        fn binary_files_are_reported_without_lines() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(
                &repo,
                &[
                    ("becomes-binary", b"text will turn to binary\n"),
                    ("becomes-text", b"binary will turn to text\0"),
                ],
            );
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(
                &repo,
                &[
                    ("becomes-binary", b"text is now binary\0"),
                    ("becomes-text", b"binary is now text\n"),
                ],
            );
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let mut changes = file_changes(&transaction, commit).unwrap();
            changes.sort_by(|a, b| a.path.cmp(&b.path));

            assert_eq!(changes.len(), 2);
            assert_eq!(changes[0].path, "becomes-binary");
            assert_eq!(changes[0].content, Content::ObjectIds);
            assert_eq!(changes[1].path, "becomes-text");
            assert_eq!(changes[1].content, Content::ObjectIds);
        }

        #[test]
        fn sides_carry_the_blob_ids() {
            let (_dir, repo) = test_repo();
            let old_blob = josh_gix_ext::write_blob(&repo.objects, b"old binary data\0").unwrap();
            let new_blob = josh_gix_ext::write_blob(&repo.objects, b"new binary data\0").unwrap();
            let old_tree = tree_with_file(&repo, b"old binary data\0");
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_file(&repo, b"new binary data\0");
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let changes = file_changes(&transaction, commit).unwrap();

            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].before.as_ref().unwrap().id, old_blob);
            assert_eq!(changes[0].after.as_ref().unwrap().id, new_blob);
        }

        #[test]
        fn submodule_change_is_reported_as_subproject_commit_lines() {
            let (_dir, repo) = test_repo();
            let old_submodule_commit =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let new_submodule_commit =
                gix_hash::ObjectId::from_hex(b"2222222222222222222222222222222222222222").unwrap();
            let old_tree = gix::objs::Write::write(
                &repo.objects,
                &gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: gix::objs::tree::EntryKind::Commit.into(),
                        filename: "submodule".into(),
                        oid: old_submodule_commit,
                    }],
                },
            )
            .unwrap();
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = gix::objs::Write::write(
                &repo.objects,
                &gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: gix::objs::tree::EntryKind::Commit.into(),
                        filename: "submodule".into(),
                        oid: new_submodule_commit,
                    }],
                },
            )
            .unwrap();
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let changes = file_changes(&transaction, commit).unwrap();

            assert_eq!(changes.len(), 1);
            assert_eq!(
                changes[0].content,
                text(&[
                    (
                        '-',
                        "Subproject commit 1111111111111111111111111111111111111111\n"
                    ),
                    (
                        '+',
                        "Subproject commit 2222222222222222222222222222222222222222\n"
                    ),
                ])
            );
        }

        #[test]
        fn mode_only_change_has_both_modes_and_no_lines() {
            let (_dir, repo) = test_repo();
            let blob = josh_gix_ext::write_blob(&repo.objects, b"#!/bin/sh\n").unwrap();
            let old_tree = gix::objs::Write::write(
                &repo.objects,
                &gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: EntryKind::Blob.into(),
                        filename: "script.sh".into(),
                        oid: blob,
                    }],
                },
            )
            .unwrap();
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = gix::objs::Write::write(
                &repo.objects,
                &gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: EntryKind::BlobExecutable.into(),
                        filename: "script.sh".into(),
                        oid: blob,
                    }],
                },
            )
            .unwrap();
            let commit = commit(&repo, new_tree, &[parent], "commit");
            let transaction = open_transaction(&repo);

            let changes = file_changes(&transaction, commit).unwrap();

            assert_eq!(changes.len(), 1);
            assert_eq!(
                changes[0].before.as_ref().unwrap().mode.kind(),
                EntryKind::Blob
            );
            assert_eq!(
                changes[0].after.as_ref().unwrap().mode.kind(),
                EntryKind::BlobExecutable
            );
            assert_eq!(changes[0].content, text(&[]));
        }
    }

    mod file_stats {
        use josh_test_support::fixtures::{commit, test_repo, tree_with_files};

        use super::open_transaction;
        use crate::content_diff::{FileStat, file_stats};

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
        fn missing_file_blob_returns_an_error() {
            let (_dir, repo) = test_repo();
            let missing_blob =
                gix_hash::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
            let tree = gix::objs::Write::write(
                &repo.objects,
                &gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: gix::objs::tree::EntryKind::Blob.into(),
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
}
