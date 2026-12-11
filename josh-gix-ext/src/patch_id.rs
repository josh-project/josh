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
    Binary,
}

/// Compute the patch ID for a patch.
/// Differs slightly from Git's own implementation:
/// - Git hashes the index hashes for binary files as they are written (might be abbreviated);
/// - Git hashes a file without hunks together with the next file;
/// - Git quotes paths with non-ASCII bytes, we hash them raw;
/// - Git's chosen hunks might differ from the ones gix chooses;
/// - Git writes a file type change (e.g. file to symlink) as deletion + addition, we hash one change with both modes.
pub fn stable(files: &[FileChange]) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    if files.is_empty() {
        return Ok(None);
    }

    let mut total = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
    for file in files {
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);

        let header = file_header(&file)?;
        for line in header {
            hasher.update(&normalize_line(&line));
        }

        match &file.content {
            Content::Text(lines) => {
                for (kind, text) in lines {
                    hasher.update(&normalize_line(&[kind.to_prefix() as u8]));
                    hasher.update(&normalize_line(&text));
                }
            }
            Content::Binary => {
                let null = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
                let id_of = |side: &Option<Side>| side.as_ref().map_or(null, |side| side.id);

                hasher.update(id_of(&file.before).to_string().as_bytes());
                hasher.update(id_of(&file.after).to_string().as_bytes());
            }
        }

        let file_hash = hasher.try_finalize()?;
        total = add_digests(total, file_hash);
    }

    Ok(Some(total))
}

fn file_header(file: &FileChange) -> anyhow::Result<Vec<BString>> {
    let mut diff_git_line = BString::from("diff --git a/");
    diff_git_line.extend_from_slice(&file.path);
    diff_git_line.extend_from_slice(b" b/");
    diff_git_line.extend_from_slice(&file.path);
    let mut lines = vec![diff_git_line];

    lines.extend(file_mode(file)?);
    lines.extend(file_paths(file)?);

    Ok(lines)
}

fn file_mode(file: &FileChange) -> anyhow::Result<Vec<BString>> {
    let octal = |side: &Side| side.mode.kind().as_octal_str();

    let mode_lines: Vec<BString> = match (&file.before, &file.after) {
        (None, Some(after)) => vec![format!("new file mode {}", octal(&after)).into()],
        (Some(before), None) => vec![format!("deleted file mode {}", octal(&before)).into()],
        (Some(before), Some(after)) => {
            if before.mode.kind() != after.mode.kind() {
                vec![
                    format!("old mode {}", octal(&before)).into(),
                    format!("new mode {}", octal(&after)).into(),
                ]
            } else {
                vec![]
            }
        }
        (None, None) => anyhow::bail!("expected at least one side for diff for {}", file.path),
    };

    Ok(mode_lines)
}

fn file_paths(file: &FileChange) -> anyhow::Result<Vec<BString>> {
    let Content::Text(lines) = &file.content else {
        return Ok(vec![]);
    };
    if lines.is_empty() {
        return Ok(vec![]);
    }

    anyhow::ensure!(file.before.is_some() || file.after.is_some(), "");
    let before_line: BString = if file.before.is_none() {
        "--- /dev/null".into()
    } else {
        [b"--- a/", file.path.as_slice()].concat().into()
    };
    let after_line: BString = if file.after.is_none() {
        "+++ /dev/null".into()
    } else {
        [b"+++ b/", file.path.as_slice()].concat().into()
    };

    Ok(vec![before_line, after_line])
}

/// Normalize line in terms of whitespace. Notably Git does not clear vertical tabs and form feeds,
/// as well as non-ASCII whitespace, leaving only spaces, tabs, CR, and LF for removal.
fn normalize_line(line: &[u8]) -> Vec<u8> {
    let mut normalized = line.to_vec();
    normalized.retain(|byte| !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r'));

    normalized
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

    fn hex(hex: &[u8; 40]) -> Option<gix_hash::ObjectId> {
        Some(gix_hash::ObjectId::from_hex(hex).unwrap())
    }

    fn side(kind: EntryKind) -> Option<Side> {
        Some(Side {
            mode: kind.into(),
            id: gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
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
    fn text_changes_produce_expected_patch_ids() {
        let patch = [
            FileChange {
                path: "greeting.txt".into(),
                before: side(EntryKind::Blob),
                after: side(EntryKind::Blob),
                content: text(&[
                    (' ', "hello"),
                    ('-', "old"),
                    ('+', "new"),
                    (' ', "keep"),
                    (' ', "last"),
                    ('+', "extra"),
                ]),
            },
            FileChange {
                path: "notes.txt".into(),
                before: None,
                after: side(EntryKind::Blob),
                content: text(&[('+', "A note")]),
            },
        ];

        assert_eq!(
            stable(&patch).unwrap(),
            hex(b"1f6c93ce41a43c2688fc984a148f90c3d7517c7c")
        );
    }

    #[test]
    fn deleted_files_produce_expected_patch_ids() {
        let patch = [FileChange {
            path: "removed.txt".into(),
            before: side(EntryKind::Blob),
            after: None,
            content: text(&[('-', "first line"), ('-', "second line")]),
        }];

        assert_eq!(
            stable(&patch).unwrap(),
            hex(b"e2b13141e7207efb5944fb30953320fe55dc9e1a")
        );
    }

    #[test]
    fn mode_only_changes_produce_expected_patch_ids() {
        let patch = [FileChange {
            path: "script.sh".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::BlobExecutable),
            content: text(&[]),
        }];

        assert_eq!(
            stable(&patch).unwrap(),
            hex(b"f741098537f91368d4443068bff9a205fd97731d")
        );
    }

    #[test]
    fn mode_and_content_changes_produce_expected_patch_ids() {
        let patch = [FileChange {
            path: "run.sh".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::BlobExecutable),
            content: text(&[('-', "echo one"), ('+', "echo two")]),
        }];

        assert_eq!(
            stable(&patch).unwrap(),
            hex(b"804349e534f3857e7bdcb909163a5f0844d577d4")
        );
    }

    #[test]
    fn whitespace_differences_do_not_affect_the_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::Blob),
            content: text(&[(' ', ""), ('-', "old value"), ('+', "new value")]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::Blob),
            content: text(&[(' ', ""), ('-', "old\tvalue"), ('+', "new \tvalue\n")]),
        }];

        assert_eq!(stable(&patch).unwrap(), stable(&other_patch).unwrap());
    }

    #[test]
    fn non_utf8_content_bytes_affect_the_id() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::Blob),
            content: Content::Text(vec![
                (DiffLineKind::Remove, "before".into()),
                (DiffLineKind::Add, b"+after \xff".into()),
            ]),
        }];
        let other_patch = [FileChange {
            path: "file.txt".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::Blob),
            content: Content::Text(vec![
                (DiffLineKind::Remove, "before".into()),
                (DiffLineKind::Add, b"+after \xfe".into()),
            ]),
        }];

        assert_ne!(stable(&patch).unwrap(), stable(&other_patch).unwrap());
    }

    #[test]
    fn binary_content_changes_affect_the_id() {
        let first_patch = [FileChange {
            path: "image.bin".into(),
            before: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"3333333333333333333333333333333333333333")
                    .unwrap(),
            }),
            after: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"4444444444444444444444444444444444444444")
                    .unwrap(),
            }),
            content: Content::Binary,
        }];
        let second_patch = [FileChange {
            path: "image.bin".into(),
            before: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"3333333333333333333333333333333333333333")
                    .unwrap(),
            }),
            after: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"5555555555555555555555555555555555555555")
                    .unwrap(),
            }),
            content: Content::Binary,
        }];

        assert_ne!(
            stable(&first_patch).unwrap(),
            stable(&second_patch).unwrap(),
        )
    }

    #[test]
    fn added_binary_file_hashes_a_null_id_for_the_missing_side() {
        let added_patch = [FileChange {
            path: "image.bin".into(),
            before: None,
            after: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"4444444444444444444444444444444444444444")
                    .unwrap(),
            }),
            content: Content::Binary,
        }];

        assert_eq!(
            stable(&added_patch).unwrap(),
            hex(b"af94e1ff72802822e5866f9aba39a4161a781436")
        );
    }

    #[test]
    fn file_order_does_not_affect_the_id() {
        let text_file = FileChange {
            path: "message.txt".into(),
            before: side(EntryKind::Blob),
            after: side(EntryKind::Blob),
            content: text(&[('-', "hello"), ('+', "goodbye")]),
        };
        let binary_file = FileChange {
            path: "image.bin".into(),
            before: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"82a60be24cca2564698a3dcb697f3a4e6ee59a39")
                    .unwrap(),
            }),
            after: Some(Side {
                mode: EntryKind::Blob.into(),
                id: gix_hash::ObjectId::from_hex(b"843f4dc3361ee83756fe8121154cd4b9b69b9b5a")
                    .unwrap(),
            }),
            content: Content::Binary,
        };
        let mut files = [text_file, binary_file];
        let text_first_patch_id = stable(&files).unwrap();
        files.reverse();
        let binary_first_patch_id = stable(&files).unwrap();

        assert_eq!(text_first_patch_id, binary_first_patch_id);
    }

    #[test]
    fn empty_patch_has_no_id() {
        assert_eq!(stable(&[]).unwrap(), None)
    }

    #[test]
    fn change_without_either_side_returns_an_error() {
        let patch = [FileChange {
            path: "file.txt".into(),
            before: None,
            after: None,
            content: text(&[('+', "new")]),
        }];

        stable(&patch).expect_err("a change with neither side must return an error");
    }
}
