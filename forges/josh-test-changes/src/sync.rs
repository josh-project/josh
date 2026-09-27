//! Synchronize change state from a test-forge remote.
//!
//! The test forge is push-based: `josh changes publish` pushes the branch
//! as-is, so the whole stack lives on the remote's branch. Sync fetches that
//! branch (into the same `refs/josh/remotes/<name>/*` namespace the
//! remote-config refspec uses) plus the forge-state ref, walks the branch's
//! commits for `Change:` trailers (the same discovery `josh changes sync`
//! uses for the Local scope), and folds the `josh forge` state tree into the
//! forge-neutral `ChangeData`/`AdmissionData` shapes from josh-changes, in
//! the `test*` namespaces of `refs/josh/remotes/<remote>/changes/<branch>`.
//!
//! Sync treats the forge state as a complete snapshot: its test-owned
//! namespaces are replaced exactly, and core data for vanished changes is
//! retracted with whole-change exclude-filter deletions.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, anyhow};
use josh_changes::{AdmissionData, ChangeData, RequiredStatusCheck};
use josh_core::cache::{Expected, Transaction};
use josh_core::objects;

use crate::layout::{
    ChangeDataByChange, TEST_ADMISSION_PATH, read_all_change_data, replace_admission_data,
    replace_all_change_data,
};
use crate::{TEST_FORGE_REF, TestForgeState, read_state_at};

/// Where the remote's forge-state ref ([`TEST_FORGE_REF`]) lands locally when
/// fetched: `refs/josh/remotes/<remote>/forges/test`, inside the remote's
/// namespace like its unfiltered branch refs and changes refs.
pub fn local_state_ref(remote_name: &str) -> String {
    format!("refs/josh/remotes/{remote_name}/forges/test")
}

/// Options for a test-forge sync. `--no-cache`/`--cache-ttl` from the CLI are
/// accepted but meaningless: there is no cache to bypass or expire yet.
pub struct SyncOptions {
    /// Remove the remote's existing changes refs before syncing.
    pub clean: bool,
    /// Post local feedback to the forge; unsupported for the test forge.
    pub push: bool,
}

/// Synchronize a test-forge remote into its changes ref for `branch`.
/// `remote_name` must be a configured test-forge remote; `url` is its
/// configured fetch URL.
pub fn sync(
    transaction: &Transaction,
    remote_name: &str,
    branch: &str,
    url: &str,
    opts: SyncOptions,
) -> anyhow::Result<()> {
    if opts.push {
        return Err(anyhow!("--push is not supported for the test forge"));
    }

    let scope = josh_changes::ChangesRef::Remote {
        remote: remote_name.to_string(),
        branch: branch.to_string(),
    };

    if opts.clean {
        transaction.delete_ref(&scope.ref_name(), Expected::Any)?;
    }

    // Pull the branch into the remote's unfiltered namespace (the same spot
    // the remote-config refspec and `josh fetch` use) and the forge-state
    // ref alongside it.
    let branch_ref = format!("refs/josh/remotes/{remote_name}/{branch}");
    transaction
        .spawn_git(
            &[
                "fetch",
                "-q",
                url,
                "--no-tags",
                &format!("+refs/heads/{branch}:{branch_ref}"),
            ],
            &[],
        )
        .context("Failed to fetch the branch from the remote")?;

    let state_ref = local_state_ref(remote_name);
    let state_present = remote_has_ref(transaction, url, TEST_FORGE_REF)?;
    let state = if state_present {
        transaction
            .spawn_git(
                &[
                    "fetch",
                    "-q",
                    url,
                    "--no-tags",
                    &format!("+{TEST_FORGE_REF}:{state_ref}"),
                ],
                &[],
            )
            .context("Failed to fetch the forge-state ref")?;
        read_state_at(transaction, &state_ref)?
    } else {
        // No `josh forge` state written yet: sync with empty state, and drop
        // any stale local copy from an earlier sync.
        transaction.delete_ref(&state_ref, Expected::Any)?;
        TestForgeState::default()
    };

    let tip = transaction
        .resolve_ref(&branch_ref)?
        .with_context(|| format!("{branch_ref} missing after fetch"))?;

    // Every commit with a Change: trailer on the branch is a change; each
    // change-id appears once, at its tip commit.
    let changes = josh_changes::get_change_tips(
        transaction,
        tip,
        gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
    )?;

    // Build the fresh per-change data from the discovered changes and the
    // fetched forge state.
    let mut fresh: ChangeDataByChange = ChangeDataByChange::default();
    for change in &changes {
        let change_id = change
            .id()
            .expect("get_change_tips only returns changes with an id");
        fresh.insert(
            change_id.to_string(),
            build_change_data(transaction, &state, change)?,
        );
    }
    // The fresh admission data; None when it should be absent from the ref:
    // either the remote has no forge-state ref (mergeability degrades to
    // "unknown", like the GitHub path with a failed admission fetch) or the
    // branch carries no changes at all.
    let fresh_admission = if state_present && !changes.is_empty() {
        Some(build_admission_data(&state, branch)?)
    } else {
        None
    };

    // The forge state is a complete snapshot: replace its namespaces exactly,
    // and exclude all core data belonging to changes that vanished.
    let old_data = read_all_change_data(transaction, &scope)?;
    let stored_ids: BTreeSet<String> = josh_changes::list_changes(transaction, &scope)?
        .into_iter()
        .filter_map(|change| change.id().map(str::to_string))
        .chain(old_data.keys().cloned())
        .collect();
    apply_fresh_state(
        transaction,
        &stored_ids,
        &fresh,
        fresh_admission.as_ref(),
        &scope,
    )?;

    if changes.is_empty() {
        eprintln!("No published changes found on the test forge.");
        return Ok(());
    }
    eprintln!(
        "Found {} published changes on the test forge.",
        changes.len()
    );

    for change in &changes {
        // Populate diffs/ too: `josh changes list --remote` enumerates
        // changes from it, like it does for the Local scope.
        josh_changes::store_diff_data(transaction, change, &scope)?;
    }

    Ok(())
}

fn apply_fresh_state(
    transaction: &Transaction,
    stored_ids: &BTreeSet<String>,
    fresh: &ChangeDataByChange,
    fresh_admission: Option<&AdmissionData>,
    scope: &josh_changes::ChangesRef,
) -> anyhow::Result<()> {
    let delete_paths: Vec<_> = stored_ids
        .iter()
        .filter(|change_id| !fresh.contains_key(*change_id))
        .flat_map(|change_id| josh_changes::change_paths(change_id, &[]))
        .collect();
    if !delete_paths.is_empty() {
        josh_changes::delete_filtered(transaction, &delete_paths, scope)?;
    }

    replace_all_change_data(transaction, fresh, scope)?;
    if let Some(data) = fresh_admission {
        replace_admission_data(transaction, data, scope)?;
    } else {
        josh_changes::delete_filtered(
            transaction,
            &[std::path::PathBuf::from(TEST_ADMISSION_PATH)],
            scope,
        )?;
    }
    Ok(())
}

/// Does the remote currently have `ref_name`? Used to tolerate a missing
/// forge-state ref without a failing (and noisy) fetch.
fn remote_has_ref(transaction: &Transaction, url: &str, ref_name: &str) -> anyhow::Result<bool> {
    let output = transaction
        .git_command(&["ls-remote", url, ref_name], &[])?
        .spawn()
        .context("Failed to query remote refs")?;
    Ok(output.status.success() && !output.stdout.is_empty())
}

/// Fold one discovered change and the forge state into the `ChangeData`
/// shape the read path consumes. The test forge has no forge URL; its title
/// comes from the change commit and its checks attach to the change's tip.
fn build_change_data(
    transaction: &Transaction,
    state: &TestForgeState,
    change: &josh_changes::Change,
) -> anyhow::Result<ChangeData> {
    let head_oid = change.commit();
    let commit = objects::CommitData::read(transaction.odb(), head_oid)?;
    let message = std::str::from_utf8(commit.message()?.as_ref())
        .unwrap_or("")
        .trim_end();
    let title = message.lines().next().unwrap_or("").trim().to_string();
    let change_id = change.id().expect("caller filters to changes with an id");

    Ok(ChangeData {
        title,
        url: None,
        state: "Open".to_string(),
        reviews: state.reviews.get(change_id).cloned().unwrap_or_default(),
        checks: state
            .checks
            .get(&head_oid.to_string())
            .cloned()
            .unwrap_or_default(),
        comments: Vec::new(),
    })
}

/// Build one target branch's `AdmissionData` from the forge state: the
/// maintainer set as-is, the branch's required-check markers as
/// `RequiredStatusCheck`s (no integration id), and the decimal-string
/// approvals bar parsed back to a number. `fetched_at` follows josh's actor
/// time, so tests pinning `JOSH_COMMIT_TIME` get a deterministic value.
fn build_admission_data(state: &TestForgeState, branch: &str) -> anyhow::Result<AdmissionData> {
    let branch_admission = state.admission.get(branch);
    let required_checks: BTreeMap<String, RequiredStatusCheck> = branch_admission
        .map(|admission| {
            admission
                .required_checks
                .keys()
                .map(|name| {
                    (
                        name.clone(),
                        RequiredStatusCheck {
                            context: name.clone(),
                            integration_id: None,
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let required_approvals = match branch_admission {
        Some(admission) if !admission.required_approvals.is_empty() => {
            admission.required_approvals.parse::<u32>().map_err(|_| {
                anyhow!(
                    "invalid required_approvals '{}' for branch '{branch}' in the forge state",
                    admission.required_approvals
                )
            })?
        }
        _ => 0,
    };

    Ok(AdmissionData {
        fetched_at: josh_core::git::josh_actor_signature()?.time.seconds.max(0) as u64,
        maintainers: state.maintainers.clone(),
        required_checks,
        required_approvals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{read_admission_data, store_admission_data, store_change_data};
    use crate::{CheckState, ReviewState};
    use josh_changes::layout::ChangesRefData;
    use josh_changes::{Change, CommentMeta, CommentNamespace, VoteNamespace};
    use josh_core::cache::{CacheStack, SledCacheBackend, TransactionContext};

    fn open_transaction(td: &tempfile::TempDir) -> Transaction {
        gix::init_bare(td.path()).unwrap();
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(td.path().join("config"))
            .unwrap()
            .write_all(b"\n[user]\n\tname = test\n\temail = test@example.com\n")
            .unwrap();

        let cachestack =
            std::sync::Arc::new(CacheStack::new().with_backend(SledCacheBackend::new(td.path())));
        TransactionContext::new(td.path(), cachestack)
            .open()
            .unwrap()
    }

    fn scope() -> josh_changes::ChangesRef {
        josh_changes::ChangesRef::Remote {
            remote: "origin".to_string(),
            branch: "main".to_string(),
        }
    }

    fn change(td: &tempfile::TempDir, t: &Transaction, change_id: &str) -> Change {
        let repo = gix::open(td.path()).unwrap();
        let sig = gix_actor::Signature {
            name: "test".into(),
            email: "test@example.com".into(),
            time: gix_actor::date::Time {
                seconds: 0,
                offset: 0,
            },
        };
        let oid = josh_gix_ext::write_commit(
            &repo.objects,
            josh_core::filter::tree::empty_id(),
            &[],
            &sig,
            &sig,
            &format!("subject\n\nChange-Id: {change_id}\n"),
        )
        .unwrap();
        Change::new(t, oid).unwrap()
    }

    fn change_data(reviews: &[(&str, ReviewState)], checks: &[(&str, CheckState)]) -> ChangeData {
        ChangeData {
            title: String::new(),
            url: None,
            state: "Open".to_string(),
            reviews: reviews
                .iter()
                .map(|(user, state)| (user.to_string(), state.clone()))
                .collect(),
            checks: checks
                .iter()
                .map(|(name, state)| (name.to_string(), *state))
                .collect(),
            comments: Vec::new(),
        }
    }

    fn admission(maintainers: &[&str], required: &[&str]) -> AdmissionData {
        AdmissionData {
            fetched_at: 0,
            maintainers: maintainers
                .iter()
                .map(|user| (user.to_string(), ()))
                .collect(),
            required_checks: required
                .iter()
                .map(|context| {
                    (
                        context.to_string(),
                        RequiredStatusCheck {
                            context: context.to_string(),
                            integration_id: None,
                        },
                    )
                })
                .collect(),
            required_approvals: 0,
        }
    }

    fn seed_core_data(t: &Transaction, scope: &josh_changes::ChangesRef, change: &Change) {
        josh_changes::store_diff_data(t, change, scope).unwrap();
        let meta = CommentMeta {
            message: "comment".to_string(),
            file: None,
            location: None,
            reply_to: None,
            update_of: None,
        };
        for namespace in [CommentNamespace::Default, CommentNamespace::Outbox] {
            josh_changes::write_comment(t, change, &meta, None, None, scope, namespace).unwrap();
        }
        for namespace in [VoteNamespace::Default, VoteNamespace::Outbox] {
            josh_changes::write_vote(t, change, "approve", None, None, scope, namespace).unwrap();
        }
    }

    fn read_core(t: &Transaction, scope: &josh_changes::ChangesRef) -> ChangesRefData {
        let mut combined = ChangesRefData::default();
        for namespace in ["diffs", "comments", "votes", "outbox"] {
            let part: ChangesRefData =
                josh_changes::read_filtered(t, scope, josh_changes::namespace_filter(namespace))
                    .unwrap()
                    .unwrap_or_default();
            combined.diffs.extend(part.diffs);
            combined.comments.extend(part.comments);
            combined.votes.extend(part.votes);
            combined.outbox.comments.extend(part.outbox.comments);
            combined.outbox.votes.extend(part.outbox.votes);
        }
        combined
    }

    fn assert_core_change_absent(data: &ChangesRefData, change_id: &str) {
        assert!(!data.diffs.contains_key(change_id));
        assert!(!data.comments.contains_key(change_id));
        assert!(!data.votes.contains_key(change_id));
        assert!(!data.outbox.comments.contains_key(change_id));
        assert!(!data.outbox.votes.contains_key(change_id));
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct UnrelatedData {
        other: BTreeMap<String, String>,
    }

    fn store_unrelated(t: &Transaction, scope: &josh_changes::ChangesRef) {
        let data = UnrelatedData {
            other: [("key".to_string(), "value".to_string())].into(),
        };
        josh_changes::write_filtered(
            t,
            scope,
            josh_changes::namespace_filter("other"),
            &data,
            None,
            None,
        )
        .unwrap();
    }

    fn assert_unrelated_survives(t: &Transaction, scope: &josh_changes::ChangesRef) {
        let data: UnrelatedData =
            josh_changes::read_filtered(t, scope, josh_changes::namespace_filter("other"))
                .unwrap()
                .unwrap();
        assert_eq!(data.other["key"], "value");
    }

    #[test]
    fn fresh_state_replaces_shrunken_data_and_deletes_vanished_changes() {
        let td = tempfile::tempdir().unwrap();
        let t = open_transaction(&td);
        let scope = scope();
        let gone = change(&td, &t, "gone");
        let keep = change(&td, &t, "keep");
        seed_core_data(&t, &scope, &gone);
        josh_changes::store_diff_data(&t, &keep, &scope).unwrap();

        let old_gone = change_data(&[("alice", ReviewState::Approve)], &[]);
        let old_keep = change_data(
            &[
                ("alice", ReviewState::Approve),
                ("bob", ReviewState::Discuss),
            ],
            &[
                ("build", CheckState::Success),
                ("lint", CheckState::Pending),
            ],
        );
        store_change_data(&t, "gone", &old_gone, &scope).unwrap();
        store_change_data(&t, "keep", &old_keep, &scope).unwrap();
        store_admission_data(
            &t,
            &admission(&["alice", "bob"], &["build", "test"]),
            &scope,
        )
        .unwrap();
        store_unrelated(&t, &scope);

        let fresh_keep = change_data(
            &[("alice", ReviewState::Approve)],
            &[("build", CheckState::Success)],
        );
        let fresh = [("keep".to_string(), fresh_keep)].into();
        let fresh_admission = admission(&["alice"], &["build"]);
        let stored_ids = ["gone".to_string(), "keep".to_string()].into();
        apply_fresh_state(&t, &stored_ids, &fresh, Some(&fresh_admission), &scope).unwrap();

        let stored = read_all_change_data(&t, &scope).unwrap();
        assert_eq!(stored.len(), 1);
        let keep = &stored["keep"];
        assert_eq!(keep.reviews.len(), 1);
        assert!(keep.reviews.contains_key("alice"));
        assert_eq!(keep.checks.len(), 1);
        assert!(keep.checks.contains_key("build"));

        let stored_admission = read_admission_data(&t, &scope).unwrap().unwrap();
        assert_eq!(stored_admission.maintainers.len(), 1);
        assert!(stored_admission.maintainers.contains_key("alice"));
        assert_eq!(stored_admission.required_checks.len(), 1);
        assert!(stored_admission.required_checks.contains_key("build"));

        let core = read_core(&t, &scope);
        assert_core_change_absent(&core, "gone");
        assert!(core.diffs.contains_key("keep"));
        assert_unrelated_survives(&t, &scope);

        let tip = t.resolve_ref(&scope.ref_name()).unwrap();
        apply_fresh_state(&t, &stored_ids, &fresh, Some(&fresh_admission), &scope).unwrap();
        assert_eq!(tip, t.resolve_ref(&scope.ref_name()).unwrap());
    }

    #[test]
    fn empty_admission_is_present_but_none_is_absent() {
        let td = tempfile::tempdir().unwrap();
        let t = open_transaction(&td);
        let scope = scope();
        let data = change_data(&[], &[]);
        store_change_data(&t, "keep", &data, &scope).unwrap();
        store_admission_data(&t, &admission(&["alice", "bob"], &["build"]), &scope).unwrap();
        let fresh = [("keep".to_string(), data)].into();
        let stored_ids = ["keep".to_string()].into();

        apply_fresh_state(
            &t,
            &stored_ids,
            &fresh,
            Some(&AdmissionData::default()),
            &scope,
        )
        .unwrap();
        let empty = read_admission_data(&t, &scope)
            .unwrap()
            .expect("empty admission is structurally present");
        assert!(empty.maintainers.is_empty());
        assert!(empty.required_checks.is_empty());
        assert!(
            read_all_change_data(&t, &scope)
                .unwrap()
                .contains_key("keep")
        );

        apply_fresh_state(&t, &stored_ids, &fresh, None, &scope).unwrap();
        assert!(read_admission_data(&t, &scope).unwrap().is_none());
        assert!(
            read_all_change_data(&t, &scope)
                .unwrap()
                .contains_key("keep")
        );

        let tip = t.resolve_ref(&scope.ref_name()).unwrap();
        apply_fresh_state(&t, &stored_ids, &fresh, None, &scope).unwrap();
        assert_eq!(tip, t.resolve_ref(&scope.ref_name()).unwrap());
    }

    #[test]
    fn empty_fresh_state_retracts_all_synced_data() {
        let td = tempfile::tempdir().unwrap();
        let t = open_transaction(&td);
        let scope = scope();
        let gone = change(&td, &t, "gone");
        seed_core_data(&t, &scope, &gone);
        let data = change_data(&[("alice", ReviewState::Approve)], &[]);
        store_change_data(&t, "gone", &data, &scope).unwrap();
        store_change_data(&t, "test-only", &data, &scope).unwrap();
        store_admission_data(&t, &admission(&["alice"], &["build"]), &scope).unwrap();
        store_unrelated(&t, &scope);
        let stored_ids = ["gone".to_string(), "test-only".to_string()].into();

        apply_fresh_state(
            &t,
            &stored_ids,
            &ChangeDataByChange::default(),
            None,
            &scope,
        )
        .unwrap();

        assert!(read_all_change_data(&t, &scope).unwrap().is_empty());
        assert!(read_admission_data(&t, &scope).unwrap().is_none());
        let core = read_core(&t, &scope);
        assert_core_change_absent(&core, "gone");
        assert_unrelated_survives(&t, &scope);
    }
}
