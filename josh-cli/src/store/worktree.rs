use super::*;
pub(super) fn configure_worktree_remote(
    store: &Store,
    worktree: &Path,
    projection: &str,
    remote: &str,
) -> anyhow::Result<()> {
    let store_repo = store.git_dir();
    let store_url = url::Url::from_file_path(&store_repo)
        .map_err(|_| anyhow!("Failed to create store URL for {}", store_repo.display()))?
        .to_string();
    run_git(worktree, ["remote", "add", remote, &store_url])?;
    let namespace = format!("{projection}/{remote}");
    let upload = format!("josh serve-worktree --namespace {namespace} upload-pack");
    let receive = format!("josh serve-worktree --namespace {namespace} receive-pack");
    run_git(
        worktree,
        ["config", &format!("remote.{remote}.uploadpack"), &upload],
    )?;
    run_git(
        worktree,
        ["config", &format!("remote.{remote}.receivepack"), &receive],
    )?;
    Ok(())
}
pub(super) fn set_worktree_remote_head(
    store: &Store,
    worktree: &Path,
    projection: &str,
    remote: &str,
) -> anyhow::Result<()> {
    let head_path = store
        .git_dir()
        .join(namespace_prefix(projection, remote))
        .join("HEAD");
    if let Ok(contents) = std::fs::read_to_string(head_path)
        && let Some(branch) = contents.trim().strip_prefix("ref: refs/heads/")
    {
        run_git(
            worktree,
            [
                "symbolic-ref",
                &format!("refs/remotes/{remote}/HEAD"),
                &format!("refs/remotes/{remote}/{branch}"),
            ],
        )?;
    }
    Ok(())
}
fn copy_store_state_to_worktree(
    transaction: &josh_core::cache::Transaction,
    worktree: &Path,
) -> anyhow::Result<()> {
    for prefix in [josh_view::LINKS_REF_PREFIX, "refs/josh/submodules/"] {
        let mut desired = BTreeMap::new();
        transaction.for_each_ref_prefixed(prefix, |name, oid| {
            desired.insert(name.to_owned(), oid);
            Ok(())
        })?;
        let existing = ensure_success(
            git_output(worktree, ["for-each-ref", "--format=%(refname)", prefix])?,
            "Failed to list materialized store refs",
        )?;
        for name in existing.lines() {
            if !desired.contains_key(name) {
                run_git(worktree, ["update-ref", "-d", name])?;
            }
        }
        for (name, oid) in desired {
            run_git(worktree, ["update-ref", &name, &oid.to_string()])?;
        }
    }
    let mut desired = BTreeMap::new();
    for scope in josh_changes::all_changes_refs(transaction)? {
        let name = scope.ref_name();
        if let Some(oid) = transaction.resolve_ref(&name)? {
            desired.insert(name, oid);
        }
    }
    let existing = ensure_success(
        git_output(
            worktree,
            [
                "for-each-ref",
                "--format=%(refname)",
                "refs/josh/changes/",
                "refs/josh/remotes/",
            ],
        )?,
        "Failed to list materialized change refs",
    )?;
    for name in existing.lines().filter(|name| {
        name.starts_with("refs/josh/changes/")
            || name
                .strip_prefix("refs/josh/remotes/")
                .is_some_and(|name| name.contains("/changes/"))
    }) {
        if !desired.contains_key(name) {
            run_git(worktree, ["update-ref", "-d", name])?;
        }
    }
    for (name, oid) in desired {
        run_git(worktree, ["update-ref", &name, &oid.to_string()])?;
    }
    Ok(())
}

pub fn handle_link(
    store: &Store,
    args: &crate::commands::link::LinkArgs,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    crate::commands::link::handle_link(args, transaction)?;
    josh_changes::sync_link_refs_into_superhistory(transaction)?;
    josh_changes::materialize_link_refs_from_superhistory(transaction)?;
    transaction.flush_mem_odb()?;
    for worktree in store.config.worktrees.values() {
        if worktree.path.exists() {
            copy_store_state_to_worktree(transaction, &worktree.path)?;
        }
    }
    Ok(())
}

pub fn add_worktree(
    store: &mut Store,
    path: &Path,
    filter: &str,
    branch: Option<&str>,
    requested_ref: &str,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<PathBuf> {
    if path.exists() && path.read_dir()?.next().is_some() {
        bail!("Worktree path {} is not empty", path.display());
    }
    let projection = store.ensure_projection(filter)?;
    materialize_projections(store, transaction)?;
    let checkout = select_checkout(store, &projection, requested_ref, transaction)?;
    josh_changes::sync_link_refs_into_superhistory(transaction)?;
    update_super_ref(store, transaction, &[])?;
    transaction.flush_mem_odb()?;
    std::fs::create_dir_all(path)?;
    run_git(path, ["init", "--quiet"])?;
    let absolute = dunce::canonicalize(path)?;
    let store_path = store
        .root
        .to_str()
        .context("Josh store path must be UTF-8")?;
    run_git(&absolute, ["config", "josh.store", store_path])?;
    run_git(&absolute, ["config", "josh.projection", &projection])?;

    let alternates = absolute
        .join(".git")
        .join("objects")
        .join("info")
        .join("alternates");
    let store_objects = store.git_dir().join("objects");
    std::fs::write(&alternates, format!("{}\n", store_objects.display()))?;

    for remote in store.config.remotes.keys() {
        configure_worktree_remote(store, &absolute, &projection, remote)?;
        let output = git_output(&absolute, ["fetch", "--quiet", remote])?;
        ensure_success(output, &format!("Failed to fetch store remote '{remote}'"))?;
        set_worktree_remote_head(store, &absolute, &projection, remote)?;
    }
    copy_store_state_to_worktree(transaction, &absolute)?;

    let default_branch = match &checkout.upstream {
        Some((_, branch)) => branch.clone(),
        None => ensure_success(
            git_output(&absolute, ["symbolic-ref", "--short", "HEAD"])?,
            "Failed to resolve initial worktree branch",
        )?
        .trim()
        .to_owned(),
    };
    let local_branch = branch.unwrap_or(&default_branch);
    run_git(
        &absolute,
        [
            "checkout",
            "--quiet",
            "--no-track",
            "-b",
            local_branch,
            &checkout.commit.to_string(),
        ],
    )?;
    if let Some((remote, upstream_branch)) = checkout.upstream {
        run_git(
            &absolute,
            [
                "branch",
                "--set-upstream-to",
                &format!("{remote}/{upstream_branch}"),
                local_branch,
            ],
        )?;
    }

    let key = absolute.to_string_lossy().into_owned();
    store.config.worktrees.insert(
        key,
        WorktreeRecord {
            path: absolute.clone(),
            projection,
        },
    );
    update_super_ref(store, transaction, &[])?;
    transaction.flush_mem_odb()?;
    Ok(absolute)
}

struct Checkout {
    commit: gix_hash::ObjectId,
    upstream: Option<(String, String)>,
}

fn select_checkout(
    store: &Store,
    projection: &str,
    requested_ref: &str,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<Checkout> {
    if let Some(remote_ref) = requested_ref.strip_prefix("refs/remotes/") {
        let (remote, branch) = remote_ref
            .split_once('/')
            .ok_or_else(|| anyhow!("Invalid remote-tracking ref '{}'", requested_ref))?;
        let placement =
            store.config.remotes.get(remote).with_context(|| {
                format!("Unknown remote '{}' in ref '{}'", remote, requested_ref)
            })?;
        let branch = if branch == "HEAD" {
            placement
                .head
                .as_deref()
                .with_context(|| format!("Remote '{}' has no HEAD", remote))?
        } else {
            branch
        };
        let commit = transaction
            .resolve_ref(&(namespace_heads_prefix(projection, remote) + branch))?
            .with_context(|| {
                format!(
                    "Ref '{}' is not available at projection '{}'",
                    requested_ref, projection
                )
            })?;
        return Ok(Checkout {
            commit,
            upstream: Some((remote.to_owned(), branch.to_owned())),
        });
    }

    let repo = gix::open(store.git_dir())?;
    let source = repo
        .rev_parse_single(requested_ref)
        .with_context(|| format!("Unknown store revision '{}'", requested_ref))?
        .detach();
    let source = josh_core::objects::peel_to_commit(transaction.odb(), source)?;
    // Superhistory records remote tips as gitlinks, not as commit parents.
    // Its content checkout joins those histories without exposing the registry.
    let source = if git_success(
        &store.git_dir(),
        [
            "merge-base",
            "--is-ancestor",
            &source.to_string(),
            SUPER_REF,
        ],
    )? {
        super::projection::compose_store_content(transaction, source)?
    } else {
        source
    };
    let filter = josh_core::filter::parse(&store.config.projections[projection].filter)?;
    let commit = josh_core::filter_commit(transaction, filter, source)?;
    let commit = if commit == gix_hash::ObjectId::null(gix_hash::Kind::Sha1) {
        // A projection with no visible history still has a valid empty checkout.
        let original = josh_core::objects::CommitData::read(transaction.odb(), source)?;
        josh_core::history::rewrite_commit(
            transaction.odb(),
            &original,
            &[],
            josh_core::filter::Rewrite::from_tree(josh_core::filter::tree::empty_id()),
            josh_core::history::GpgsigMode::Remove,
        )?
    } else {
        commit
    };
    Ok(Checkout {
        commit,
        upstream: None,
    })
}

pub fn list_worktrees(store: &Store) {
    for record in store.config.worktrees.values() {
        let filter = &store.config.projections[&record.projection].filter;
        println!(
            "{}\t{}\t{}",
            record.path.display(),
            record.projection,
            filter
        );
    }
}

pub fn remove_worktree(
    store: &mut Store,
    path: &Path,
    force: bool,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    let absolute = if path.exists() {
        dunce::canonicalize(path)?
    } else if path.is_absolute() {
        path.to_owned()
    } else {
        store.root.join(path)
    };
    let key = absolute.to_string_lossy().into_owned();
    let record = store
        .config
        .worktrees
        .get(&key)
        .ok_or_else(|| anyhow!("{} is not a registered worktree", absolute.display()))?;
    if record.path.exists() && !force {
        let status = git_output(&record.path, ["status", "--porcelain"])?;
        let status = ensure_success(status, "Failed to inspect worktree status")?;
        if !status.trim().is_empty() {
            bail!(
                "Worktree {} has uncommitted changes; use --force",
                record.path.display()
            );
        }
    }
    if record.path.exists() {
        std::fs::remove_dir_all(&record.path)
            .with_context(|| format!("Failed to remove {}", record.path.display()))?;
    }
    let removed = store
        .config
        .worktrees
        .remove(&key)
        .expect("registered worktree disappeared");
    if removed.projection != ROOT_PROJECTION
        && !store
            .config
            .worktrees
            .values()
            .any(|worktree| worktree.projection == removed.projection)
    {
        store.config.projections.remove(&removed.projection);
    }
    update_super_ref(store, transaction, &[])?;
    transaction.flush_mem_odb()
}

pub(super) fn fetch_worktrees(
    store: &Store,
    transaction: &josh_core::cache::Transaction,
) -> anyhow::Result<()> {
    for worktree in store.config.worktrees.values() {
        if !worktree.path.exists() {
            continue;
        }
        let output = git_output(&worktree.path, ["fetch", "--all", "--prune", "--quiet"])?;
        ensure_success(
            output,
            &format!("Failed to update worktree {}", worktree.path.display()),
        )?;
        for remote in store.config.remotes.keys() {
            set_worktree_remote_head(store, &worktree.path, &worktree.projection, remote)?;
        }
        copy_store_state_to_worktree(transaction, &worktree.path)?;
    }
    Ok(())
}

pub fn current_projection(path: &Path) -> anyhow::Result<String> {
    let repo = gix::discover(path)?;
    repo.config_snapshot()
        .string("josh.projection")
        .map(|value| String::from_utf8_lossy(value.as_ref()).into_owned())
        .ok_or_else(|| anyhow!("Command must be run in a josh worktree"))
}

pub fn validate_worktree_service(repository: &Path, namespace: &str) -> anyhow::Result<PathBuf> {
    let mut components = namespace.split('/');
    let projection = components.next().unwrap_or_default();
    let remote = components.next().unwrap_or_default();
    if projection.is_empty()
        || remote.is_empty()
        || components.next().is_some()
        || [projection, remote].iter().any(|component| {
            *component == "." || *component == ".." || component.chars().any(char::is_control)
        })
    {
        bail!("Invalid worktree namespace '{}'", namespace);
    }

    let root = if repository.file_name().is_some_and(|name| name == ".josh") {
        repository
            .parent()
            .ok_or_else(|| anyhow!("Josh repository has no store directory"))?
    } else {
        repository
    };
    let store = Store::load(root.to_owned()).with_context(|| {
        format!(
            "Worktree service repository '{}' is not a josh store",
            repository.display()
        )
    })?;
    if !store.config.projections.contains_key(projection)
        || !store.config.remotes.contains_key(remote)
    {
        bail!("Unknown worktree namespace '{}'", namespace);
    }
    Ok(store.git_dir())
}

pub fn namespace_prefix(projection: &str, remote: &str) -> String {
    format!("refs/namespaces/{projection}/refs/namespaces/{remote}/")
}

pub fn namespace_heads_prefix(projection: &str, remote: &str) -> String {
    namespace_prefix(projection, remote) + "refs/heads/"
}
