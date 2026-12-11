use std::collections::HashSet;

use anyhow::anyhow;

use crate::{commands::scope::ScopeArgs, content_diff};

/// Arguments for `josh changes list`.
#[derive(Debug, clap::Parser)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// Arguments for `josh changes show`.
#[derive(Debug, clap::Parser)]
pub struct ShowArgs {
    /// Change-Id to display.
    #[arg()]
    pub change_id: String,

    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// Arguments for `josh changes deps`.
#[derive(Debug, clap::Parser)]
pub struct DepsArgs {
    /// Change-Id whose dependencies to print.
    #[arg()]
    pub change_id: String,

    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// Print one summary row per change stored on the resolved changes ref.
pub fn handle_list(
    args: &ListArgs,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    let odb = transaction.odb();
    let scope = args.scope.resolve(transaction)?;
    let changes = josh_changes::list_changes(transaction, &scope)?;

    let scope_label = scope_label(&scope);

    if changes.is_empty() {
        println!("No changes found on {}.", scope_label);
        return Ok(());
    }

    let known = known_change_ids(&changes);

    let admission = read_forge_admission_data(transaction, &scope)
        .ok()
        .flatten();

    struct Row {
        id: String,
        commit_sha: String,
        subject: String,
        deps_count: usize,
        comments_count: usize,
        vote: String,
        mergeable: String,
    }

    let mut rows: Vec<Row> = Vec::with_capacity(changes.len());
    for change in &changes {
        let id = change.id().unwrap_or("<no-change-id>").to_string();
        let commit_sha = change.commit().to_string();
        let commit = josh_core::objects::CommitData::read(odb, change.commit())?;
        let subject = commit.summary().unwrap_or_default();

        let deps_count = change
            .dependency_ids(transaction, &known)
            .unwrap_or_default()
            .len();

        let comments_count = change
            .id()
            .map(|cid| {
                josh_changes::read_comments(transaction, cid, &scope)
                    .map(|v| v.len())
                    .unwrap_or(0)
            })
            .unwrap_or(0);

        let vote = change
            .id()
            .and_then(|cid| {
                josh_changes::read_vote(transaction, cid, None, &scope)
                    .ok()
                    .flatten()
            })
            .map(|v| v.state)
            .unwrap_or_default();

        let mergeable = change
            .id()
            .and_then(|cid| {
                read_forge_change_data(transaction, &scope, cid)
                    .ok()
                    .flatten()
            })
            .and_then(|pr| {
                admission
                    .as_ref()
                    .map(|data| josh_changes::evaluate(&pr, data).admissible)
            })
            .map(|admissible| if admissible { "yes" } else { "no" })
            .unwrap_or("-")
            .to_string();

        rows.push(Row {
            id,
            commit_sha,
            subject,
            deps_count,
            comments_count,
            vote,
            mergeable,
        });
    }

    // Fewest deps last; tiebreak by subject for deterministic output.
    rows.sort_by(|a, b| {
        b.deps_count
            .cmp(&a.deps_count)
            .then_with(|| a.subject.cmp(&b.subject))
    });

    let id_w = rows.iter().map(|r| r.id.len()).max().unwrap_or(8);
    let vote_w = rows.iter().map(|r| r.vote.len()).max().unwrap_or(0).max(4);

    println!("Changes on {}:\n", scope_label);
    for r in &rows {
        println!(
            "{:<7}  {:<id_w$}  D={:>3}  C={:>3}  V={:<vote_w$}  M={:<3}  {}",
            &r.commit_sha[..7],
            r.id,
            r.deps_count,
            r.comments_count,
            r.vote,
            r.mergeable,
            r.subject,
            id_w = id_w,
            vote_w = vote_w,
        );
    }

    Ok(())
}

/// Print full detail for one change: metadata, commit message, file stats, comments.
pub fn handle_show(
    args: &ShowArgs,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    let odb = transaction.odb();
    let scope = args.scope.resolve(transaction)?;
    let change = resolve_change_by_id(transaction, &scope, &args.change_id)?;

    let commit = josh_core::objects::CommitData::read(odb, change.commit())?;
    let subject = commit.summary().unwrap_or_default();
    let parsed = commit.parsed()?;
    let author = parsed.author()?.email.to_string();
    let date = chrono::DateTime::from_timestamp(parsed.time()?.seconds, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();

    println!("Change-Id: {}", args.change_id);
    println!("Commit:    {}", change.commit());
    println!("Author:    {}", author);
    println!("Date:      {}", date);
    let series = change.series().join(", ");
    if !series.is_empty() {
        println!("Series:    {}", series);
    }

    if let Ok(Some(pr)) = read_forge_change_data(transaction, &scope, &args.change_id) {
        print!("PR:        {} [{}]", pr.title, pr.state);
        if let Some(url) = &pr.url {
            print!(" {url}");
        }
        println!();

        match read_forge_admission_data(transaction, &scope) {
            Ok(Some(data)) => {
                let status = josh_changes::evaluate(&pr, &data);
                println!(
                    "Admission: {}",
                    if status.admissible {
                        "admissible"
                    } else {
                        "not admissible"
                    }
                );
                if !status.approved_by.is_empty() {
                    println!("  approved by: {}", status.approved_by.join(", "));
                }
                if !status.changes_requested_by.is_empty() {
                    println!(
                        "  changes requested by: {}",
                        status.changes_requested_by.join(", ")
                    );
                }
                if !status.unmet_checks.is_empty() {
                    let checks = status
                        .unmet_checks
                        .iter()
                        .map(|c| c.context.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("  unmet checks: {}", checks);
                }
            }
            _ => {
                if let Some(rd) = pr.review_decision_rollup() {
                    println!("Review:    {}", rd);
                }
                if let Some(cs) = pr.check_status_rollup() {
                    println!("Checks:    {}", cs);
                }
            }
        }
    }

    if let Some(vote) = josh_changes::read_vote(transaction, &args.change_id, None, &scope)?
        .map(|v| v.state)
        .filter(|s| !s.is_empty())
    {
        println!("Vote:      {}", vote);
    }

    println!();
    println!("Subject:   {}", subject);

    println!();
    let files = content_diff::file_stats(transaction, change.commit())?;
    let total_adds: usize = files.iter().map(|f| f.adds).sum();
    let total_dels: usize = files.iter().map(|f| f.dels).sum();
    println!(
        "Files ({}, +{} / -{}):",
        files.len(),
        total_adds,
        total_dels
    );
    for f in &files {
        println!("  +{:<4} -{:<4}  {}", f.adds, f.dels, f.path);
    }

    let comments =
        josh_changes::read_comments(transaction, &args.change_id, &scope).unwrap_or_default();
    println!();
    println!("Comments ({}):", comments.len());
    if comments.is_empty() {
        return Ok(());
    }
    print_comment_threads(&comments);

    Ok(())
}

/// Print just the change-ids this change depends on (stored changes whose
/// commits appear in this change's first-parent walk to base).
pub fn handle_deps(
    args: &DepsArgs,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    let odb = transaction.odb();
    let scope = args.scope.resolve(transaction)?;
    let changes = josh_changes::list_changes(transaction, &scope)?;
    let known = known_change_ids(&changes);

    let change = changes
        .iter()
        .find(|c| c.id() == Some(args.change_id.as_str()))
        .ok_or_else(|| {
            anyhow!(
                "change-id '{}' not found on {}",
                args.change_id,
                scope_label(&scope)
            )
        })?;

    let mut deps: Vec<(String, String)> = Vec::new();
    for dep_id in change.dependency_ids(transaction, &known)? {
        let subject = changes
            .iter()
            .find(|c| c.id() == Some(dep_id.as_str()))
            .and_then(|c| josh_core::objects::CommitData::read(odb, c.commit()).ok())
            .and_then(|c| c.summary())
            .unwrap_or_default();
        deps.push((dep_id, subject));
    }

    if deps.is_empty() {
        println!("{} has no dependencies on stored changes.", args.change_id);
        return Ok(());
    }

    let w = deps.iter().map(|(id, _)| id.len()).max().unwrap_or(0);
    println!("Depends on:");
    for (id, subject) in &deps {
        println!("  {:<w$}  {}", id, subject, w = w);
    }
    Ok(())
}

fn scope_label(scope: &josh_changes::ChangesRef) -> String {
    match scope {
        josh_changes::ChangesRef::Local { branch } => format!("Local [{}]", branch),
        josh_changes::ChangesRef::Remote { remote, branch } => {
            format!("remote '{}' [{}]", remote, branch)
        }
    }
}

/// The forge of a Remote scope's remote, read from its config. Local scopes
/// and unreadable configs get `None`, which selects the GitHub layout below
/// (absent in practice, preserving the previous behavior).
fn scope_forge(
    transaction: &josh_core::cache::Transaction,
    scope: &josh_changes::ChangesRef,
) -> Option<crate::forge::Forge> {
    let josh_changes::ChangesRef::Remote { remote, .. } = scope else {
        return None;
    };
    let repo_path = josh_core::git::normalize_repo_path(transaction.path());
    josh_changes::remote_config::read_remote_config(&repo_path, remote)
        .ok()
        .and_then(|config| config.forge)
}

/// The stored per-change data for `change_id`, from the namespace of the
/// scope's forge: GitHub sync stores `gh/`, test-forge sync stores `test/`.
fn read_forge_change_data(
    transaction: &josh_core::cache::Transaction,
    scope: &josh_changes::ChangesRef,
    change_id: &str,
) -> anyhow::Result<Option<josh_changes::ChangeData>> {
    match scope_forge(transaction, scope) {
        Some(crate::forge::Forge::Test) => {
            josh_test_changes::layout::read_all_change_data(transaction, scope)
                .map(|mut data| data.remove(change_id))
        }
        _ => josh_github_changes::read_pr_data(transaction, change_id, scope),
    }
}

/// The branch's stored admission data, from the namespace of the scope's
/// forge (`gh_admission/` vs `test_admission/`). Both feed the same
/// `josh_changes::evaluate`.
fn read_forge_admission_data(
    transaction: &josh_core::cache::Transaction,
    scope: &josh_changes::ChangesRef,
) -> anyhow::Result<Option<josh_changes::AdmissionData>> {
    match scope_forge(transaction, scope) {
        Some(crate::forge::Forge::Test) => {
            josh_test_changes::layout::read_admission_data(transaction, scope)
        }
        _ => josh_github_changes::read_admission_data(transaction, scope),
    }
}

fn known_change_ids(changes: &[josh_changes::Change]) -> HashSet<String> {
    changes
        .iter()
        .filter_map(|c| c.id().map(|s| s.to_string()))
        .collect()
}

fn resolve_change_by_id(
    transaction: &josh_core::cache::Transaction,
    scope: &josh_changes::ChangesRef,
    change_id: &str,
) -> anyhow::Result<josh_changes::Change> {
    josh_changes::list_changes(transaction, scope)?
        .into_iter()
        .find(|c| c.id() == Some(change_id))
        .ok_or_else(|| {
            anyhow!(
                "change-id '{}' not found on {}",
                change_id,
                scope_label(scope)
            )
        })
}

fn print_comment_threads(comments: &[josh_changes::Comment]) {
    let mut roots: Vec<usize> = comments
        .iter()
        .enumerate()
        .filter(|(_, c)| c.meta.reply_to.is_none())
        .map(|(i, _)| i)
        .collect();
    roots.sort_by(|&a, &b| {
        comments[a]
            .timestamp
            .as_deref()
            .unwrap_or("")
            .cmp(comments[b].timestamp.as_deref().unwrap_or(""))
    });
    for root in roots {
        print_comment(comments, root, 0);
    }
}

fn print_comment(comments: &[josh_changes::Comment], idx: usize, depth: usize) {
    let c = &comments[idx];
    let indent = "  ".repeat(depth + 1);
    let author = c.author.as_deref().unwrap_or("?");
    let ts = c
        .timestamp
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let loc = c
        .meta
        .file
        .as_deref()
        .map(|f| {
            let line = c
                .meta
                .location
                .as_ref()
                .map(|l| format!(":{}", l.start_line))
                .unwrap_or_default();
            format!("  ({}{})", f, line)
        })
        .unwrap_or_default();
    println!("{}[{}] {}{}", indent, author, ts, loc);
    for line in c.meta.message.lines() {
        println!("{}  {}", indent, line);
    }
    let children: Vec<usize> = comments
        .iter()
        .enumerate()
        .filter(|(_, child)| child.meta.reply_to.as_deref() == Some(&c.id))
        .map(|(i, _)| i)
        .collect();
    for child in children {
        print_comment(comments, child, depth + 1);
    }
}
