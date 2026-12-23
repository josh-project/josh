use std::sync::atomic::AtomicBool;

use anyhow::Context;
use gix::refs::{self, transaction};
use gix::worktree;

/// Check out the initial branch of a newly cloned repository.
///
/// Takes ownership of the repo handle so that fallback committer identity
/// that we configure for reflog updates is scoped to this checkout.
pub fn initial(
    mut repo: gix::Repository,
    branch: &str,
    commit_id: gix_hash::ObjectId,
) -> anyhow::Result<()> {
    let branch_ref: refs::FullName = format!("refs/heads/{branch}").try_into()?;

    // Like `git checkout -b`, allow checkout without a configured user identity.
    // Gix requires a committer for reflog updates.
    repo.committer_or_set_generic_fallback()?;

    // First we populate the working tree from the commit ..
    let tree_id = repo.find_commit(commit_id)?.tree_id()?;
    let mut index = repo.index_from_tree(&tree_id)?;
    let options = worktree::state::checkout::Options {
        destination_is_initially_empty: true, // Require exclusive file creation so existing files are reported as collisions.
        ..repo.checkout_options(worktree::stack::state::attributes::Source::IdMapping)?
    };
    let outcome = worktree::state::checkout(
        &mut index,
        repo.workdir()
            .context("cannot checkout into a bare repository")?,
        repo.objects.clone(),
        &gix::progress::Discard,
        &gix::progress::Discard,
        &AtomicBool::new(false),
        options,
    )?;

    if !outcome.collisions.is_empty() {
        let paths = outcome
            .collisions
            .iter()
            .map(|collision| format!("\t{}", collision.path))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("Checkout encountered conflicting paths:\n{paths}");
    }
    if !outcome.delayed_paths_unprocessed.is_empty() {
        let paths = outcome
            .delayed_paths_unprocessed
            .iter()
            .map(|path| format!("\t{path}"))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("Checkout filter did not return the following files:\n{paths}");
    }
    index.write(Default::default())?;

    // .. then prepare the local branch creation ..
    let create_branch = transaction::RefEdit {
        change: transaction::Change::Update {
            expected: transaction::PreviousValue::MustNotExist,
            new: refs::Target::Object(commit_id),
            log: transaction::LogChange::default(),
        },
        name: branch_ref.clone(),
        deref: false,
    };
    // .. and point HEAD to it.
    let update_head = transaction::RefEdit {
        change: transaction::Change::Update {
            expected: transaction::PreviousValue::Any,
            new: refs::Target::Symbolic(branch_ref),
            log: transaction::LogChange::default(),
        },
        name: "HEAD".try_into()?,
        deref: false,
    };
    repo.edit_references([create_branch, update_head])?;

    // Symbolic HEAD updates don't produce a reflog entry in gix, so we write one
    // explicitly, following gix's own clone implementation.
    repo.edit_reference(transaction::RefEdit {
        change: transaction::Change::Update {
            expected: transaction::PreviousValue::Any,
            new: refs::Target::Object(commit_id),
            log: transaction::LogChange {
                mode: transaction::RefLog::Only,
                force_create_reflog: false,
                message: Default::default(),
            },
        },
        name: "HEAD".try_into()?,
        deref: false,
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;
    use josh_test_support::fixtures::{commit, test_repo, tree_with_file};

    #[test]
    fn initial_checkout_populates_worktree_and_index() {
        let (dir, repo) = test_repo();
        let tree_id = tree_with_file(&repo, b"remote content\n");
        let commit_id = commit(&repo, tree_id, &[], "initial commit");

        initial(repo.clone(), "weird", commit_id).unwrap();

        let contents = std::fs::read(dir.path().join("file")).unwrap();
        assert_eq!(contents, b"remote content\n");
        assert_eq!(repo.head_id().unwrap().detach(), commit_id);
        assert_eq!(
            repo.head_name().unwrap().unwrap().as_bstr(),
            "refs/heads/weird"
        );

        // The index should reference the same blob as the committed tree.
        let index = repo.open_index().unwrap();
        let index_file_entry = index.entry_by_path("file".into()).unwrap();
        let expected_blob_id = repo
            .find_tree(tree_id)
            .unwrap()
            .find_entry("file")
            .unwrap()
            .object_id();
        assert_eq!(index_file_entry.id, expected_blob_id);
    }

    #[test]
    fn initial_checkout_preserves_conflicting_files_and_refs() {
        let (dir, repo) = test_repo();
        let file_path = dir.path().join("file");
        std::fs::write(&file_path, b"local content\n").unwrap();
        let tree = tree_with_file(&repo, b"remote content\n");
        let commit_id = commit(&repo, tree, &[], "initial commit");

        let original_head = repo.head_name().unwrap();
        initial(repo.clone(), "main", commit_id)
            .expect_err("checkout must fail when a local file would be overwritten");

        let contents = std::fs::read(&file_path).unwrap();
        assert_eq!(contents, b"local content\n");
        assert_eq!(repo.head_name().unwrap(), original_head);
        assert!(
            repo.try_find_reference("refs/heads/main")
                .unwrap()
                .is_none()
        );
    }
}
