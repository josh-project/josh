use gix_diff::blob::unified_diff::DiffLineKind;
use gix_object::bstr::BString;

pub struct FileChange {
    pub path: BString,
    pub before: Option<Side>, // None if the file was added.
    pub after: Option<Side>,  // None if the file was deleted.
    pub content: Content,
}
pub struct Side {
    pub mode: gix_object::tree::EntryMode,
    pub id: gix_hash::ObjectId,
}
#[derive(Debug, PartialEq)]
pub enum Content {
    /// Hunk lines in order, context included, without headers.
    Text(Vec<(DiffLineKind, BString)>),
    /// Use the object IDs from the before and after sides directly.
    /// Relevant for binary changes and whole-file additions/deletions.
    ObjectIds,
}

/// Compute the patch ID for a set of file changes.
/// The patch ID is independent of file ordering, commit metadata and line numbers.
/// Each file contributes only its path, mode changes and content changes.
///
/// - Text changes include context lines and preserve whitespace and line endings.
/// - Binary changes, pure file additions and deletions are identified by their object IDs.
/// - Mode-only changes are independent of the file contents.
/// - Content-only changes are independent of unchanged file modes.
///
/// A rebase preserves the same patch ID as long as the changes AND the surrounding
/// context remain identical.
pub fn compute(files: &[FileChange]) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    if files.is_empty() {
        return Ok(None);
    }

    let mut total = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
    for file in files {
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);

        hasher.update(&file.path);
        hasher.update(&[0]); // Terminate the variable-length path unambiguously.

        anyhow::ensure!(
            file.before.is_some() || file.after.is_some(),
            "expected at least one side of the change for {}",
            file.path
        );

        let before_mode = file.before.as_ref().map_or(0, |s| s.mode.value());
        let after_mode = file.after.as_ref().map_or(0, |s| s.mode.value());

        if before_mode == after_mode {
            // A rebase may change the file's permissions without changing the patch itself.
            // Encode unchanged modes as zeroes, so they don't affect the patch ID.
            hasher.update(&[0; 4]);
        } else {
            hasher.update(&before_mode.to_le_bytes());
            hasher.update(&after_mode.to_le_bytes());
        }

        let mode_only = matches!((&file.before, &file.after), (Some(before), Some(after)) if before.id == after.id);
        // Only hash content when it changes. A rebase can change the underlying file
        // contents without affecting a mode-only patch.
        if !mode_only {
            let content_type = if matches!(file.content, Content::Text(_)) {
                [0]
            } else {
                [1]
            };
            hasher.update(&content_type);

            match &file.content {
                Content::Text(lines) => {
                    for (kind, text) in lines {
                        hasher.update(&[kind.to_prefix() as u8]);
                        hasher.update(&(text.len() as u64).to_le_bytes());
                        hasher.update(text);
                    }
                }
                Content::ObjectIds => {
                    let null = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
                    let id_of = |side: &Option<Side>| side.as_ref().map_or(null, |side| side.id);

                    hasher.update(id_of(&file.before).as_slice());
                    hasher.update(id_of(&file.after).as_slice());
                }
            }
        }

        let file_hash = hasher.try_finalize()?;
        total = add_digests(total, file_hash);
    }

    Ok(Some(total))
}

/// Simple bytewise addition with carry.
fn add_digests(left: gix_hash::ObjectId, right: gix_hash::ObjectId) -> gix_hash::ObjectId {
    let mut result = left;
    let mut carry: u16 = 0;

    for (result_byte, right_byte) in result.as_mut_slice().iter_mut().zip(right.as_slice()) {
        let sum = u16::from(*result_byte) + u16::from(*right_byte) + carry;
        *result_byte = sum as u8;
        carry = sum >> 8;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix_object::tree::EntryKind;

    fn side(kind: EntryKind, id: u8) -> Option<Side> {
        Some(Side {
            mode: kind.into(),
            id: gix_hash::ObjectId::Sha1([id; 20]),
        })
    }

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
    fn whitespace_differences_affect_the_patch_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "hello world\n")]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "hello  world\n")]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn missing_final_newline_affects_the_patch_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "goodbye\n")]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "goodbye")]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn line_boundaries_affect_the_patch_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "a+b"), ('+', "c")]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "a"), ('+', "b+c")]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn non_utf8_content_bytes_affect_the_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: Content::Text(vec![
                (DiffLineKind::Remove, "before".into()),
                (DiffLineKind::Add, b"+after \xff".into()),
            ]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: Content::Text(vec![
                (DiffLineKind::Remove, "before".into()),
                (DiffLineKind::Add, b"+after \xfe".into()),
            ]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn different_context_lines_affect_the_patch_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[
                (' ', "fn foo() {\n"),
                ('-', "    false\n"),
                ('+', "    true\n"),
            ]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[
                (' ', "fn bar() {\n"),
                ('-', "    false\n"),
                ('+', "    true\n"),
            ]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn identical_text_changes_to_different_file_versions_have_the_same_patch_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "goodbye\n")]),
        }];
        let rebased_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 3),
            after: side(EntryKind::Blob, 4),
            content: text(&[('-', "hello\n"), ('+', "goodbye\n")]),
        }];

        assert_eq!(compute(&patch).unwrap(), compute(&rebased_patch).unwrap());
    }

    #[test]
    fn unchanged_file_permissions_do_not_affect_content_changes() {
        let patch = [FileChange {
            path: "script.sh".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "echo one\n"), ('+', "echo two\n")]),
        }];
        let rebased_patch = [FileChange {
            path: "script.sh".into(),
            before: side(EntryKind::BlobExecutable, 1),
            after: side(EntryKind::BlobExecutable, 2),
            content: text(&[('-', "echo one\n"), ('+', "echo two\n")]),
        }];

        assert_eq!(compute(&patch).unwrap(), compute(&rebased_patch).unwrap());
    }

    #[test]
    fn mode_only_changes_are_independent_of_file_contents() {
        let patch = [FileChange {
            path: "program".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::BlobExecutable, 1),
            content: text(&[]),
        }];
        let rebased_patch = [FileChange {
            path: "program".into(),
            before: side(EntryKind::Blob, 2),
            after: side(EntryKind::BlobExecutable, 2),
            content: Content::ObjectIds,
        }];

        assert_eq!(compute(&patch).unwrap(), compute(&rebased_patch).unwrap());
    }

    #[test]
    fn identical_changes_to_different_paths_produce_different_patch_ids() {
        let patch = [FileChange {
            path: "first.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "goodbye\n")]),
        }];
        let other_patch = [FileChange {
            path: "second.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello\n"), ('+', "goodbye\n")]),
        }];

        assert_ne!(compute(&patch).unwrap(), compute(&other_patch).unwrap());
    }

    #[test]
    fn file_order_does_not_affect_the_id() {
        let text_file = FileChange {
            path: "message.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: text(&[('-', "hello"), ('+', "goodbye")]),
        };
        let binary_file = FileChange {
            path: "image.bin".into(),
            before: side(EntryKind::Blob, 3),
            after: side(EntryKind::Blob, 4),
            content: Content::ObjectIds,
        };
        let mut files = [text_file, binary_file];
        let text_first_patch_id = compute(&files).unwrap();
        files.reverse();
        let binary_first_patch_id = compute(&files).unwrap();

        assert_eq!(text_first_patch_id, binary_first_patch_id);
    }

    #[test]
    fn adding_and_deleting_the_same_file_produce_different_patch_ids() {
        let addition = [FileChange {
            path: "file.txt".into(),
            before: None,
            after: side(EntryKind::Blob, 1),
            content: Content::ObjectIds,
        }];
        let deletion = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob, 1),
            after: None,
            content: Content::ObjectIds,
        }];

        assert_ne!(compute(&addition).unwrap(), compute(&deletion).unwrap());
    }

    #[test]
    fn binary_content_changes_affect_the_id() {
        let first_patch = [FileChange {
            path: "image.bin".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 2),
            content: Content::ObjectIds,
        }];
        let second_patch = [FileChange {
            path: "image.bin".into(),
            before: side(EntryKind::Blob, 1),
            after: side(EntryKind::Blob, 3),
            content: Content::ObjectIds,
        }];

        assert_ne!(
            compute(&first_patch).unwrap(),
            compute(&second_patch).unwrap(),
        )
    }

    #[test]
    fn empty_patch_has_no_id() {
        assert_eq!(compute(&[]).unwrap(), None)
    }

    #[test]
    fn change_without_either_side_returns_an_error() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: None,
            after: None,
            content: text(&[('+', "new")]),
        }];

        compute(&patch).expect_err("a change with neither side must return an error");
    }
}
