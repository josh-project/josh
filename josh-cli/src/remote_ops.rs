use std::collections::HashSet;

use anyhow::Context;

use josh_core::filter::{self, Filter, flatten_chain};

use crate::porcelain::RefUpdate;

/// Parse the symref output from `git ls-remote --symref` to extract the default branch.
/// Returns `(branch_name, full_ref)` e.g. `("master", "refs/remotes/origin/master")`.
pub fn try_parse_symref(remote: &str, output: &str) -> Option<(String, String)> {
    let line = output.lines().next()?;
    let symref_part = line.split('\t').next()?;

    let default_branch = symref_part.strip_prefix("ref: refs/heads/")?;
    let default_branch_ref = format!("refs/remotes/{}/{}", remote, default_branch);

    Some((default_branch.to_string(), default_branch_ref))
}

/// Query the remote's HEAD branch via `git ls-remote --symref`.
/// Falls back to `"master"` if the remote does not advertise a symref.
pub fn get_head_branch(
    url: &str,
    repo_path: &std::path::Path,
    remote_name: &str,
) -> anyhow::Result<String> {
    let output = std::process::Command::new("git")
        .args(["ls-remote", "--symref", url, "HEAD"])
        .current_dir(repo_path)
        .output()
        .context("Failed to run git ls-remote")?;

    if output.status.success() {
        let text = String::from_utf8(output.stdout).context("Invalid ls-remote output")?;
        if let Some((branch, _)) = try_parse_symref(remote_name, &text) {
            return Ok(branch);
        }
    }

    Ok("master".to_string())
}

/// Resolve the default branch name from the locally stored
/// `refs/remotes/{remote_name}/HEAD` symref.
///
/// Returns an error if the symref cannot be resolved (e.g. the remote
/// has not been fetched yet or does not advertise HEAD).
pub fn resolve_default_branch(
    transaction: &josh_core::cache::Transaction,
    remote_name: &str,
) -> anyhow::Result<String> {
    let head_symref = format!("refs/remotes/{}/HEAD", remote_name);
    transaction
        .symref_target(&head_symref)
        .ok()
        .flatten()
        .and_then(|target| {
            target
                .strip_prefix(&format!("refs/remotes/{}/", remote_name))
                .map(|s| s.to_string())
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Could not resolve default branch from '{}'. \
                 Has the remote been fetched?",
                head_symref
            )
        })
}

/// Return raw `(refname, oid)` pairs for all refs under
/// `refs/josh/remotes/{remote_name}/*`, suitable as input to
/// `josh_core::filter_refs`.  Errors if no refs are found.
pub fn get_backing_refs(
    transaction: &josh_core::cache::Transaction,
    remote_name: &str,
) -> anyhow::Result<Vec<(String, gix_hash::ObjectId)>> {
    let mut input_refs = Vec::new();
    transaction.for_each_ref_prefixed(
        &format!("refs/josh/remotes/{}/", remote_name),
        |name, oid| {
            input_refs.push((name.to_string(), oid));
            Ok(())
        },
    )?;

    if input_refs.is_empty() {
        return Err(anyhow::anyhow!(
            "No remote references found for '{}'",
            remote_name
        ));
    }

    Ok(input_refs)
}

/// Build the ref-path prefix for step `step_idx` in a chain.
///
/// The path encodes the filter history newest-first so that each ref path
/// uniquely identifies both *what* was applied and *to what* it was applied:
///
/// - step 0 of [A, B, C] → `"{A_id}"`
/// - step 1 of [A, B, C] → `"{B_id}/{A_id}"`
/// - step 2 of [A, B, C] → `"{C_id}/{B_id}/{A_id}"`
pub fn step_ref_prefix(step_idx: usize, steps: &[Filter]) -> String {
    (0..=step_idx)
        .rev()
        .map(|i| steps[i].id().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// Apply a josh filter to all refs under `refs/josh/remotes/{remote_name}/*` and write
/// the filtered commits to `refs/namespaces/josh-{remote_name}/refs/heads/*`.
/// Also writes `refs/josh/filtered/` refs for the default branch and persists filter tree objects.
/// Stages remote-tracking ref updates in the transaction and returns the resulting changes
/// without flushing buffered objects or pending refs.
pub fn apply_josh_filtering(
    transaction: &josh_core::cache::Transaction,
    filter: josh_core::filter::Filter,
    remote_name: &str,
    default_branch: &str,
) -> anyhow::Result<Vec<RefUpdate>> {
    let prefix = format!("refs/josh/remotes/{}/", remote_name);

    let steps = flatten_chain(filter);

    // Seed with the raw backing refs
    let mut current_commits: Vec<(String, gix_hash::ObjectId)> =
        get_backing_refs(transaction, remote_name)?
            .into_iter()
            .map(|(refname, oid)| {
                let branch = refname
                    .strip_prefix(&prefix)
                    .unwrap_or(&refname)
                    .to_string();
                (branch, oid)
            })
            .collect();

    // Apply each step, writing filtered refs along the way
    for (step_idx, step_filter) in steps.iter().enumerate() {
        let (filtered, errors) =
            josh_core::filter_refs(transaction, *step_filter, &current_commits);

        if let Some(error) = errors.into_iter().next() {
            return Err(anyhow::anyhow!("josh filter error: {}", error.1));
        }

        // Persist the filter tree object to ODB so cache build can reconstruct it
        filter::as_tree(transaction, *step_filter)?;

        let prefix_path = step_ref_prefix(step_idx, &steps);
        let mut next_commits = Vec::new();

        for (branch_name, filtered_oid) in &filtered {
            if *filtered_oid == gix_hash::ObjectId::null(gix_hash::Kind::Sha1) {
                continue;
            }

            // Write refs/josh/filtered/ ref only for the default branch
            if branch_name == default_branch {
                let filtered_ref =
                    format!("refs/josh/filtered/{}/heads/{}", prefix_path, branch_name);
                transaction
                    .update_ref(
                        &filtered_ref,
                        josh_core::cache::Expected::Any,
                        *filtered_oid,
                        "josh filter",
                    )
                    .with_context(|| format!("failed to write filtered ref '{}'", filtered_ref))?;
            }

            next_commits.push((branch_name.clone(), *filtered_oid));
        }

        current_commits = next_commits;
    }

    // Write namespace refs from the final step results (existing behavior)
    for (branch_name, filtered_oid) in &current_commits {
        let ns_ref = format!(
            "refs/namespaces/josh-{}/refs/heads/{}",
            remote_name, branch_name
        );
        transaction
            .update_ref(
                &ns_ref,
                josh_core::cache::Expected::Any,
                *filtered_oid,
                "josh filter",
            )
            .context("failed to create filtered reference")?;
    }

    let checked_out_refs = josh_core::git::checked_out_refs(&transaction.repo())?;
    // Update remote-tracking refs to point at the filtered tips and collect changes.
    let mut ref_updates: Vec<RefUpdate> = Vec::new();
    for (filtered_branch_name, new_tip) in &current_commits {
        let Some(ref_update) = update_remote_tracking_ref(
            transaction,
            &checked_out_refs,
            remote_name,
            filtered_branch_name,
            *new_tip,
        )?
        else {
            continue;
        };
        ref_updates.push(ref_update);
    }

    Ok(ref_updates)
}

fn update_remote_tracking_ref(
    transaction: &josh_core::cache::Transaction,
    checked_out_refs: &HashSet<String>,
    remote_name: &str,
    filtered_branch_name: &str,
    new_tip: gix_hash::ObjectId,
) -> anyhow::Result<Option<RefUpdate>> {
    let reference = format!("refs/remotes/{remote_name}/{filtered_branch_name}");

    // Skip symbolic destinations so a branch named HEAD cannot cause the entire
    // fetch to fail when publishing remote-tracking refs.
    if transaction.symref_target(&reference)?.is_some() {
        return Ok(None);
    }

    let Some(previous_tip) = transaction.resolve_ref(&reference)? else {
        transaction
            .update_ref(
                &reference,
                josh_core::cache::Expected::Absent,
                new_tip,
                "josh filter",
            )
            .with_context(|| format!("failed to create remote-tracking ref '{reference}'"))?;

        return Ok(Some(RefUpdate::New {
            new: new_tip,
            reference,
        }));
    };

    if previous_tip == new_tip {
        return Ok(None);
    }

    if checked_out_refs.contains(&reference) {
        anyhow::bail!("refusing to update checked-out ref '{reference}'");
    }

    let is_fast_forward =
        josh_core::objects::is_descendant_of(transaction.odb(), new_tip, previous_tip)?;

    transaction
        .update_ref(
            &reference,
            josh_core::cache::Expected::At(previous_tip),
            new_tip,
            "josh filter",
        )
        .with_context(|| format!("failed to update remote-tracking ref '{reference}'"))?;
    let ref_update = if is_fast_forward {
        RefUpdate::FastForward {
            old: previous_tip,
            new: new_tip,
            reference,
        }
    } else {
        RefUpdate::Forced {
            old: previous_tip,
            new: new_tip,
            reference,
        }
    };

    Ok(Some(ref_update))
}

pub fn add_git_remote(
    repo: &gix::Repository,
    name: &str,
    url: &str,
    uploadpack: &str,
) -> anyhow::Result<()> {
    // Validate the remote name to gitoxide's standards.
    gix::remote::name::validated(name)?;

    let config_path = repo.common_dir().join("config");
    let mut lock = gix::lock::File::acquire_to_update_resource(
        &config_path,
        gix::lock::acquire::Fail::Immediately,
        None,
    )?;
    let mut config =
        gix::config::File::from_path_no_includes(config_path, gix::config::Source::Local)?;

    if config.section("remote", name).is_ok() {
        anyhow::bail!("remote '{name}' already exists")
    }

    let mut new_remote_section = config.new_section("remote", name)?;
    new_remote_section.set("url", url)?;
    new_remote_section.set("fetch", format!("+refs/heads/*:refs/remotes/{name}/*"))?;
    new_remote_section.set("uploadpack", uploadpack)?;

    config.write_to(&mut lock)?;
    lock.commit()?;

    Ok(())
}

pub fn set_branch_upstream(
    repo: &gix::Repository,
    branch: &str,
    remote: &str,
) -> anyhow::Result<()> {
    let config_path = repo.common_dir().join("config");
    let mut lock = gix::lock::File::acquire_to_update_resource(
        &config_path,
        gix::lock::acquire::Fail::Immediately,
        None,
    )?;
    let mut config =
        gix::config::File::from_path_no_includes(config_path, gix::config::Source::Local)?;

    let mut branch_section = config.section_mut_or_create_new("branch", branch)?;
    branch_section.set("remote", remote)?;
    branch_section.set("merge", format!("refs/heads/{branch}"))?;

    config.write_to(&mut lock)?;
    lock.commit()?;

    Ok(())
}

#[cfg(test)]
mod tests {

    use josh_core::objects::{CommitData, write_commit_with_signatures_of};
    use josh_test_support::fixtures::{commit, empty_tree, test_repo};

    use super::*;

    fn open_transaction(repo: &gix::Repository) -> josh_core::cache::Transaction {
        let cache = std::sync::Arc::new(josh_core::cache::CacheStack::new());
        josh_core::cache::TransactionContext::new(repo.path(), cache)
            .open()
            .unwrap()
    }

    fn set_remote_tracking_ref(
        transaction: &josh_core::cache::Transaction,
        refname: &str,
        commit: gix_hash::ObjectId,
    ) {
        transaction
            .update_ref(refname, josh_core::cache::Expected::Any, commit, "")
            .unwrap();
        transaction.flush_mem_odb().unwrap();
    }

    #[test]
    fn missing_remote_tracking_ref_is_created_at_the_new_tip() {
        let (_dir, repo) = test_repo();
        let new_tip = commit(&repo, empty_tree(&repo), &[], "initial");
        let transaction = open_transaction(&repo);

        let updated_ref =
            update_remote_tracking_ref(&transaction, &HashSet::new(), "origin", "main", new_tip)
                .unwrap();

        assert_eq!(
            updated_ref,
            Some(RefUpdate::New {
                new: new_tip,
                reference: "refs/remotes/origin/main".to_string()
            })
        );
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(new_tip)
        );
    }

    #[test]
    fn unflushed_descendant_is_reported_as_a_fast_forward() {
        let (_dir, repo) = test_repo();
        let previous_tip = commit(&repo, empty_tree(&repo), &[], "initial");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", previous_tip);
        // Create a descendant tip that only exists in MemOdb.
        let parent = CommitData::read(transaction.odb(), previous_tip).unwrap();
        let new_tip = write_commit_with_signatures_of(
            transaction.odb(),
            &parent,
            empty_tree(&repo),
            &[previous_tip],
            "descendant",
        )
        .unwrap();
        assert!(!repo.has_object(new_tip));

        let updated_ref =
            update_remote_tracking_ref(&transaction, &HashSet::new(), "origin", "main", new_tip)
                .unwrap();

        assert_eq!(
            updated_ref,
            Some(RefUpdate::FastForward {
                old: previous_tip,
                new: new_tip,
                reference: "refs/remotes/origin/main".to_string()
            })
        );
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(new_tip)
        );
    }

    #[test]
    fn divergent_history_is_reported_as_a_forced_update() {
        let (_dir, repo) = test_repo();
        let parent = commit(&repo, empty_tree(&repo), &[], "initial");
        let previous_tip = commit(&repo, empty_tree(&repo), &[parent], "previous tip");
        let new_tip = commit(&repo, empty_tree(&repo), &[parent], "new tip");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", previous_tip);

        let updated_ref =
            update_remote_tracking_ref(&transaction, &HashSet::new(), "origin", "main", new_tip)
                .unwrap();

        assert_eq!(
            updated_ref,
            Some(RefUpdate::Forced {
                old: previous_tip,
                new: new_tip,
                reference: "refs/remotes/origin/main".to_string()
            })
        );
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(new_tip)
        );
    }

    #[test]
    fn unchanged_tip_produces_no_update() {
        let (_dir, repo) = test_repo();
        let original_tip = commit(&repo, empty_tree(&repo), &[], "initial");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", original_tip);

        let updated_ref = update_remote_tracking_ref(
            &transaction,
            &HashSet::new(),
            "origin",
            "main",
            original_tip,
        )
        .unwrap();

        assert_eq!(updated_ref, None);
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(original_tip)
        );
    }

    #[test]
    fn unchanged_checked_out_remote_tracking_ref_produces_no_update() {
        let (_dir, repo) = test_repo();
        let original_tip = commit(&repo, empty_tree(&repo), &[], "initial");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", original_tip);
        let checked_out_refs = HashSet::from(["refs/remotes/origin/main".to_string()]);

        let updated_ref = update_remote_tracking_ref(
            &transaction,
            &checked_out_refs,
            "origin",
            "main",
            original_tip,
        )
        .unwrap();

        assert_eq!(updated_ref, None);
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(original_tip)
        );
    }

    #[test]
    fn updating_a_checked_out_remote_tracking_ref_fails() {
        let (_dir, repo) = test_repo();
        let previous_tip = commit(&repo, empty_tree(&repo), &[], "initial");
        let new_tip = commit(&repo, empty_tree(&repo), &[previous_tip], "descendant");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", previous_tip);
        let checked_out_refs = HashSet::from(["refs/remotes/origin/main".to_string()]);

        let err =
            update_remote_tracking_ref(&transaction, &checked_out_refs, "origin", "main", new_tip)
                .expect_err("updating a checked-out remote-tracking ref should fail");

        assert!(err.to_string().contains("refs/remotes/origin/main"));
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(previous_tip)
        );
    }

    #[test]
    fn symbolic_remote_tracking_refs_are_left_untouched() {
        let (_dir, repo) = test_repo();
        let main_tip = commit(&repo, empty_tree(&repo), &[], "main");
        let head_branch_tip = commit(&repo, empty_tree(&repo), &[main_tip], "HEAD");
        let transaction = open_transaction(&repo);
        set_remote_tracking_ref(&transaction, "refs/remotes/origin/main", main_tip);
        // origin/HEAD serves as a symbolic ref to the remote's default branch.
        transaction
            .create_symref("refs/remotes/origin/HEAD", "refs/remotes/origin/main", "")
            .unwrap();

        // Fetching a branch literally named HEAD would update that same ref.
        let updated_ref = update_remote_tracking_ref(
            &transaction,
            &HashSet::new(),
            "origin",
            "HEAD",
            head_branch_tip,
        )
        .unwrap();

        assert_eq!(updated_ref, None);
        assert_eq!(
            transaction.resolve_ref("refs/remotes/origin/main").unwrap(),
            Some(main_tip)
        );
        assert_eq!(
            transaction
                .symref_target("refs/remotes/origin/HEAD")
                .unwrap(),
            Some("refs/remotes/origin/main".to_string())
        );
    }
}
