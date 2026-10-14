use super::*;
use std::io::Write;

fn legacy_remote_names(repository: &gix::Repository) -> anyhow::Result<Vec<String>> {
    let remotes_dir = repository.common_dir().join("josh").join("remotes");
    let mut names = BTreeSet::new();
    match std::fs::read_dir(remotes_dir) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("josh")
                    && let Some(name) = path.file_stem().and_then(|name| name.to_str())
                {
                    names.insert(name.to_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let snapshot = repository.config_snapshot();
    if let Some(sections) = snapshot.plumbing().sections_by_name("josh-remote") {
        for section in sections {
            if let Some(name) = section.header().subsection_name() {
                names.insert(name.to_str()?.to_owned());
            }
        }
    }
    Ok(names.into_iter().collect())
}

fn migrated_config(
    mut config: gix_config::File,
    store: &Store,
    projection: &str,
    old_remote: &str,
    remote: &str,
) -> anyhow::Result<gix_config::File> {
    while config.remove_section("remote", old_remote).is_some() {}
    while config.remove_section("josh-remote", old_remote).is_some() {}

    let store_path = store
        .root
        .to_str()
        .context("Josh store path must be UTF-8")?;
    config.set_raw_value("josh.store", store_path)?;
    config.set_raw_value("josh.projection", projection)?;
    let store_url = url::Url::from_file_path(store.git_dir())
        .map_err(|_| anyhow!("Failed to create store URL"))?;
    for name in store.config.remotes.keys() {
        if config.section("remote", name.as_str()).is_ok() {
            bail!("Remote '{name}' already exists in the checkout");
        }
        let namespace = format!("{projection}/{name}");
        let mut section = config.new_section("remote", name.as_str())?;
        section.set("url", store_url.as_str())?;
        section.set("fetch", format!("+refs/heads/*:refs/remotes/{name}/*"))?;
        section.set(
            "uploadpack",
            format!("josh serve-worktree --namespace {namespace} upload-pack"),
        )?;
        section.set(
            "receivepack",
            format!("josh serve-worktree --namespace {namespace} receive-pack"),
        )?;
    }

    let branches = config
        .sections_by_name("branch")
        .into_iter()
        .flatten()
        .filter_map(|section| section.header().subsection_name())
        .map(|name| name.to_str().map(ToOwned::to_owned))
        .collect::<Result<Vec<_>, _>>()?;
    for branch in branches {
        for setting in ["remote", "pushRemote"] {
            let key = format!("branch.{branch}.{setting}");
            if config
                .string(&key)
                .is_some_and(|value| value.as_bstr() == old_remote)
            {
                config.set_raw_value(&key, remote)?;
            }
        }
    }
    if config
        .string("remote.pushDefault")
        .is_some_and(|value| value.as_bstr() == old_remote)
    {
        config.set_raw_value("remote.pushDefault", remote)?;
    }
    Ok(config)
}

pub fn migrate(
    path: &Path,
    store_override: Option<&Path>,
    mount_override: Option<&Path>,
    cache_policy: CachePolicy,
) -> anyhow::Result<PathBuf> {
    let repo = gix::discover(path).context("Not in a Git repository")?;
    let root = dunce::canonicalize(
        repo.workdir()
            .ok_or_else(|| anyhow!("Cannot migrate a bare repository"))?,
    )?;
    if repo.config_snapshot().string("josh.store").is_some() {
        bail!("Repository is already a josh worktree");
    }
    let git_dir = dunce::canonicalize(repo.common_dir())?;
    if !root.join(".git").is_dir()
        || git_dir.join("worktrees").is_dir()
            && std::fs::read_dir(git_dir.join("worktrees"))?
                .next()
                .is_some()
    {
        bail!("Cannot migrate a repository with Git linked worktrees; use a separate clone");
    }

    let names = legacy_remote_names(&repo)?;
    let [old_remote] = names.as_slice() else {
        bail!("Migration requires exactly one old-style josh remote");
    };
    let mut legacy = read_legacy_remote_config(&root, old_remote)?;
    if !legacy.url.contains("://") {
        legacy.url = root.join(&legacy.url).to_string_lossy().into_owned();
    }
    legacy.url = to_absolute_remote_url(&legacy.url)?;
    if let Some(push_url) = &mut legacy.push_url {
        if !push_url.contains("://") {
            *push_url = root.join(&*push_url).to_string_lossy().into_owned();
        }
        *push_url = to_absolute_remote_url(push_url)?;
    }
    let github = legacy.forge == Some(Forge::Github)
        || crate::forge::guess_forge(&legacy.url) == Some(Forge::Github);
    let mount = mount_override
        .map(Path::to_path_buf)
        .map(Ok)
        .unwrap_or_else(|| clone_mount(&legacy.url, github))?;

    let backup = git_dir.join("josh").join("migration-backup");
    if backup.exists() {
        bail!(
            "Migration backup already exists at {}; restore or move it before retrying",
            backup.display()
        );
    }
    let config_path = git_dir.join("config");
    let mut config_lock = gix::lock::File::acquire_to_update_resource(
        &config_path,
        gix::lock::acquire::Fail::Immediately,
        None,
    )?;
    let config =
        gix_config::File::from_path_no_includes(config_path.clone(), gix_config::Source::Local)?;

    let mut store = Store::resolve(&std::env::current_dir()?, store_override, true)?;
    if store.root.starts_with(&git_dir) {
        bail!("The shared store must be outside the checkout's .git directory");
    }
    let store_git_dir = store.git_dir();
    let context = cache_policy.open(&store_git_dir, &store_git_dir, true, false)?;
    let transaction = context.transaction();
    let (remote, added) = match store.remote_name_at_mount(&mount)? {
        Some(remote) => {
            let existing = store.remote_config(&remote)?;
            if existing.url != legacy.url
                || existing.forge != legacy.forge
                || existing.push_url != legacy.push_url
                || existing.gerrit_mode != legacy.gerrit_mode
            {
                bail!(
                    "Mount '{}' has different remote configuration; pass --mount to choose another path",
                    mount.display()
                );
            }
            (remote, false)
        }
        None => (
            add_remote(
                &mut store,
                &legacy.url,
                &mount,
                legacy.forge,
                legacy.push_url.as_deref(),
                Some(legacy.gerrit_mode),
            )?,
            true,
        ),
    };

    let result = (|| -> anyhow::Result<()> {
        let filter = josh_core::filter::spec(
            josh_core::filter::to_filter(josh_core::filter::Op::Subdir(mount))
                .chain(legacy.semantic_filter()),
        );
        let projection = store.ensure_projection(&filter)?;
        let config = migrated_config(config, &store, &projection, old_remote, &remote)?;
        config.write_to(&mut config_lock)?;
        fetch_quiet(&mut store, &context, Some(&remote))?;

        // Retain the local ODB and all refs/reflogs: reflog-only objects and local edits
        // must not depend on what the upstream happened to advertise.
        std::fs::create_dir_all(backup.parent().expect("backup has a parent"))?;
        std::fs::create_dir(&backup)?;
        std::fs::copy(&config_path, backup.join("config"))?;
        let alternates = git_dir.join("objects").join("info").join("alternates");
        let mut alternate_lock = gix::lock::File::acquire_to_update_resource(
            &alternates,
            gix::lock::acquire::Fail::Immediately,
            None,
        )?;
        let previous_alternates = match std::fs::read(&alternates) {
            Ok(contents) => {
                std::fs::write(backup.join("alternates"), &contents)?;
                contents
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        alternate_lock.write_all(&previous_alternates)?;
        if !previous_alternates.is_empty() && !previous_alternates.ends_with(b"\n") {
            alternate_lock.write_all(b"\n")?;
        }
        writeln!(
            alternate_lock,
            "{}",
            store.git_dir().join("objects").display()
        )?;
        alternate_lock.commit()?;

        let store_url = url::Url::from_file_path(store.git_dir())
            .map_err(|_| anyhow!("Failed to create store URL"))?;
        for name in store.config.remotes.keys() {
            let service = format!(
                "--upload-pack=josh serve-worktree --namespace {projection}/{name} upload-pack"
            );
            let refspec = format!("+refs/heads/*:refs/remotes/{name}/*");
            run_git(
                &root,
                [
                    "-c",
                    "gc.auto=0",
                    "-c",
                    "maintenance.auto=false",
                    "fetch",
                    "--atomic",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--no-recurse-submodules",
                    &service,
                    store_url.as_str(),
                    &refspec,
                ],
            )?;
            super::worktree::set_worktree_remote_head(&store, &root, &projection, name)?;
        }

        let key = root.to_string_lossy().into_owned();
        let previous = store.config.worktrees.insert(
            key.clone(),
            WorktreeRecord {
                path: root.clone(),
                projection,
            },
        );
        let finish = (|| -> anyhow::Result<()> {
            update_super_ref(&store, transaction, &[])?;
            transaction.flush_mem_odb()?;
            let sidecars = git_dir.join("josh").join("remotes");
            let has_sidecars = sidecars.exists();
            if has_sidecars {
                std::fs::rename(&sidecars, backup.join("remotes"))?;
            }
            if let Err(error) = config_lock.commit() {
                if has_sidecars {
                    std::fs::rename(backup.join("remotes"), &sidecars).with_context(|| {
                        format!("Restore legacy remotes from {}", backup.display())
                    })?;
                }
                return Err(error.into());
            }
            Ok(())
        })();
        if let Err(error) = finish {
            if let Some(previous) = previous {
                store.config.worktrees.insert(key, previous);
            } else {
                store.config.worktrees.remove(&key);
            }
            update_super_ref(&store, transaction, &[])?;
            transaction.flush_mem_odb()?;
            return Err(error);
        }
        Ok(())
    })();
    if let Err(error) = result {
        if added {
            rollback_remote(&mut store, &remote, transaction)
                .context("Failed to roll back migration's new remote")?;
        }
        return Err(error).with_context(|| {
            format!(
                "Migration did not switch the checkout; configuration backups, if created, are at {}",
                backup.display()
            )
        });
    }
    Ok(root)
}
