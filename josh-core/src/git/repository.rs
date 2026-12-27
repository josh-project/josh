use anyhow::{Context, anyhow};
pub use gix::diff::tree::recorder::Change as EntryChange;
use josh_gix_ext::peel_to_commit;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::str::FromStr;

/// Resolve the `input_ref` argument to a commit OID.
///
/// - `"+"`: Creates a temporary commit from the current index (staged changes
///   on top of HEAD).
/// - `"."`: Creates a temporary commit from the working tree (all tracked and
///   untracked files under the repo root).
/// - A raw SHA hex string: resolves the object and peels to its commit.
/// - Anything else: treated as a ref name.
pub fn resolve_snapshot_input(
    transaction: &crate::cache::Transaction,
    input_ref: &str,
) -> anyhow::Result<gix_hash::ObjectId> {
    if input_ref == "+" || input_ref == "." {
        let tree = if input_ref == "+" {
            parse_oid(&git_stdout(transaction, &["write-tree"], &[])?)?
        } else {
            let temp = tempfile::tempdir()?;
            let index = temp.path().join("index");
            let index = index
                .to_str()
                .context("temporary index path is not valid UTF-8")?;
            let env = [("GIT_INDEX_FILE", index)];
            git_stdout(transaction, &["read-tree", "HEAD"], &env)?;
            git_stdout(transaction, &["add", "--all"], &env)?;
            parse_oid(&git_stdout(transaction, &["write-tree"], &env)?)?
        };
        let head = transaction.head().context("could not resolve HEAD")?.commit;
        let signature = josh_actor_signature()?;
        crate::objects::write_commit(
            transaction.odb(),
            tree,
            &[head],
            &signature,
            &signature,
            "WIP",
        )
    } else {
        let oid = if is_abbreviated_sha(input_ref) {
            resolve_abbreviated_sha(transaction, input_ref)?
                .with_context(|| format!("could not resolve abbreviated input: {input_ref:?}"))?
        } else {
            transaction
                .rev_parse(input_ref)?
                .with_context(|| format!("could not resolve input: {input_ref:?}"))?
        };
        crate::objects::peel_to_commit(transaction.odb(), oid)
            .with_context(|| format!("could not peel input to a commit: {input_ref:?}"))
    }
}

fn is_abbreviated_sha(value: &str) -> bool {
    value.len() >= gix_hash::Prefix::MIN_HEX_LEN
        && value.len() < gix_hash::Kind::Sha1.len_in_hex()
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn resolve_abbreviated_sha(
    transaction: &crate::cache::Transaction,
    value: &str,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    let prefix = gix_hash::Prefix::from_hex(value).context("invalid abbreviated SHA")?;
    match transaction.repo().objects.lookup_prefix(prefix, None)? {
        Some(Ok(oid)) => Ok(Some(oid)),
        Some(Err(())) => Err(anyhow!("ambiguous abbreviated input: {value:?}")),
        None => Ok(None),
    }
}

const JOSH_COMMIT_TIME_ENV: &str = "JOSH_COMMIT_TIME";
const JOSH_COMMIT_NAME: &str = "JOSH";
const JOSH_COMMIT_EMAIL: &str = "josh@josh-project.dev";

fn parse_oid(bytes: &[u8]) -> anyhow::Result<gix_hash::ObjectId> {
    gix_hash::ObjectId::from_str(
        std::str::from_utf8(bytes)
            .context("git returned a non-UTF-8 object ID")?
            .trim(),
    )
    .context("git returned an invalid object ID")
}

/// Josh's fixed commit identity for commits written through the object store.
pub fn josh_actor_signature() -> anyhow::Result<gix_actor::Signature> {
    let time = match std::env::var(JOSH_COMMIT_TIME_ENV) {
        Ok(time) => gix_actor::date::Time {
            seconds: time.parse()?,
            offset: 0,
        },
        Err(_) => gix_actor::date::Time::now_local_or_utc(),
    };
    Ok(gix_actor::Signature {
        name: JOSH_COMMIT_NAME.into(),
        email: JOSH_COMMIT_EMAIL.into(),
        time,
    })
}

/// Parse a date string from `GIT_COMMITTER_DATE` / `GIT_AUTHOR_DATE`. Accepts the
/// formats git typically uses: raw (`<unix> <offset>`), RFC 2822 (what `date -R`
/// emits) and RFC 3339 / ISO 8601.
fn parse_git_env_date(s: &str) -> Option<gix_actor::date::Time> {
    let s = s.trim();
    if let Some((secs, offset)) = s.split_once(' ') {
        if let (Ok(seconds), Ok(offset)) = (secs.parse::<i64>(), offset.parse::<i32>()) {
            let offset_minutes = (offset / 100) * 60 + (offset % 100);
            return Some(gix_actor::date::Time {
                seconds,
                offset: offset_minutes * 60,
            });
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(gix_actor::date::Time {
            seconds: dt.timestamp(),
            offset: dt.offset().local_minus_utc(),
        });
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(gix_actor::date::Time {
            seconds: dt.timestamp(),
            offset: dt.offset().local_minus_utc(),
        });
    }
    None
}

/// Like [`crate::cache::Transaction::signature`] but honors
/// `GIT_COMMITTER_*` / `GIT_AUTHOR_*` environment variables, including the date.
pub fn user_signature(
    transaction: &crate::cache::Transaction,
) -> anyhow::Result<gix_actor::Signature> {
    let default = transaction.signature()?;
    let name = std::env::var("GIT_COMMITTER_NAME")
        .or_else(|_| std::env::var("GIT_AUTHOR_NAME"))
        .map(Into::into)
        .unwrap_or(default.name);
    let email = std::env::var("GIT_COMMITTER_EMAIL")
        .or_else(|_| std::env::var("GIT_AUTHOR_EMAIL"))
        .map(Into::into)
        .unwrap_or(default.email);
    let time = std::env::var("GIT_COMMITTER_DATE")
        .ok()
        .or_else(|| std::env::var("GIT_AUTHOR_DATE").ok())
        .as_deref()
        .and_then(parse_git_env_date)
        .unwrap_or(default.time);

    Ok(gix_actor::Signature { name, email, time })
}

/// Resolve a repository path to its working directory.
///
/// Callers typically pass a gitdir (e.g. `repo.path()`) and want the working
/// tree to use as a cwd for git commands. Opening the repository yields the
/// correct working directory even for linked worktrees, where the gitdir is
/// `<main>/.git/worktrees/<name>` and naively stripping a trailing `.git`
/// would not produce the worktree. The function is idempotent on an
/// already-normalized working directory.
///
/// Falls back to stripping a trailing `.git` component when the path cannot be
/// opened as a repository or the repository is bare (no working tree).
pub fn normalize_repo_path(repo_path: &std::path::Path) -> PathBuf {
    if let Ok(repo) = gix::open(repo_path)
        && let Some(workdir) = repo.workdir()
    {
        let workdir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.into());
        let mut workdir = workdir.into_os_string();
        workdir.push(std::path::MAIN_SEPARATOR_STR);
        return workdir.into();
    }

    let components = repo_path.components().collect::<Vec<_>>();

    if let Some((last, components)) = components.split_last()
        && last == &std::path::Component::Normal(".git".as_ref())
    {
        components.iter().collect()
    } else {
        repo_path.into()
    }
}

pub(crate) fn map_discovery_error(error: gix::discover::Error) -> anyhow::Error {
    // Preserve the long-standing CLI error for "not in a repository"; gix's discovery error
    // embeds the absolute current directory, which makes the message unstable.
    if error
        .to_string()
        .starts_with("Could not find a git repository")
    {
        anyhow!("could not find repository at '.'; class=Repository (6); code=NotFound (-3)")
    } else {
        anyhow::Error::new(error)
    }
}

/// Repository paths discovered with Git's environment overrides.
pub struct RepositoryPaths {
    pub workdir_or_gitdir: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

pub fn discover_repository_paths() -> anyhow::Result<RepositoryPaths> {
    let repo = gix::discover_with_environment_overrides(std::env::current_dir()?)
        .map_err(map_discovery_error)?;
    Ok(RepositoryPaths {
        workdir_or_gitdir: repo.workdir().unwrap_or_else(|| repo.path()).to_owned(),
        git_dir: repo.path().to_owned(),
        common_dir: repo.common_dir().to_owned(),
    })
}

/// Collect the refs checked out in the main and linked worktrees.
pub fn checked_out_refs(repo: &gix::Repository) -> anyhow::Result<HashSet<String>> {
    let checked_out_ref = |repo: &gix::Repository| -> anyhow::Result<Option<String>> {
        let Some(mut reference) = repo.head_ref()? else {
            return Ok(None);
        };
        reference.follow_to_object()?;
        Ok(Some(reference.name().to_string()))
    };

    let mut refs = HashSet::new();

    let main_repo = repo.main_repo()?;
    // A bare repository's HEAD identifies its default branch, not a checked-out branch.
    if main_repo.workdir().is_some()
        && let Some(name) = checked_out_ref(&main_repo)?
    {
        refs.insert(name);
    }

    for worktree in repo.worktrees()? {
        // Gives us access to the worktree's metadata even when the working directory is unavailable.
        let worktree_repo = worktree.into_repo_with_possibly_inaccessible_worktree()?;

        if let Some(name) = checked_out_ref(&worktree_repo)? {
            refs.insert(name);
        }
    }

    Ok(refs)
}

/// Safely update the worktree to `commit_oid` without overwriting conflicting changes.
pub fn checkout_commit(
    transaction: &crate::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<()> {
    let oid = commit_oid.to_string();
    transaction.spawn_git(&["read-tree", "-m", "-u", "HEAD", &oid], &[])?;
    Ok(())
}

/// Whether tracked files differ from the index or worktree.
pub fn has_tracked_changes(transaction: &crate::cache::Transaction) -> anyhow::Result<bool> {
    Ok(!git_stdout(
        transaction,
        &["status", "--porcelain", "--untracked-files=no"],
        &[],
    )?
    .is_empty())
}

pub fn note_message(
    repo: &gix::Repository,
    notes_ref: &str,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<String> {
    let hash = commit_oid.to_string();
    let mut tree = repo.find_reference(notes_ref)?.peel_to_tree()?;
    let mut remaining = hash.as_str();

    while remaining.len() >= 2 {
        if let Some(entry) = tree.find_entry(remaining) {
            let mut blob = entry.object()?.try_into_blob()?;
            return String::from_utf8(blob.take_data()).context("git note is not valid UTF-8");
        }

        // Let's split the hash into a directory portion and a remaining hash and try again.
        let (prefix, rest) = remaining.split_at(2);
        let Some(subtree) = tree.find_entry(prefix) else {
            break;
        };

        tree = subtree.object()?.try_into_tree()?;
        remaining = rest;
    }

    Err(anyhow!(
        "missing git note for commit {commit_oid} in {notes_ref}"
    ))
}

/// Spawn a git command. By default, when used in TTY environment,
/// forwards stdout/stderr to user's TTY
pub struct GitCommand {
    repo_path: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    stderr: Option<std::process::Stdio>,
    stdout: Option<std::process::Stdio>,

    // Temp folder used in tests: used for having predictable output in prysk harnesses
    test_tmp: Option<String>,
}

impl GitCommand {
    pub fn new(
        repo_path: impl AsRef<std::path::Path>,
        args: impl IntoIterator<Item = impl AsRef<str>>,
        env: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>,
    ) -> GitCommand {
        static TEST_TMP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let test_tmp = TEST_TMP.get_or_init(|| std::env::var("TESTTMP").ok());

        GitCommand {
            repo_path: repo_path.as_ref().into(),
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            env: env
                .into_iter()
                .map(|(a, b)| (a.as_ref().to_owned(), b.as_ref().to_owned()))
                .collect(),
            stderr: None,
            stdout: None,
            test_tmp: test_tmp.clone(),
        }
    }

    pub fn with_stdout(mut self, stdout: std::process::Stdio) -> Self {
        self.stdout = Some(stdout);
        self
    }

    pub fn with_stderr(mut self, stderr: std::process::Stdio) -> Self {
        self.stderr = Some(stderr);
        self
    }

    pub fn spawn(self) -> anyhow::Result<std::process::Output> {
        tracing::debug!(args = ?self.args, "spawn");

        // Does not flush any in-memory ODB; callers with a transaction in scope must use
        // `Transaction::spawn_git` instead so the spawned `git` can see in-flight objects.
        let cwd = normalize_repo_path(&self.repo_path);

        let mut command = std::process::Command::new("git");
        command.current_dir(cwd).args(&self.args);

        for (key, value) in self.env {
            command.env(key, value);
        }

        let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

        let stdout = match self.stdout {
            Some(stdout) => stdout,
            None if is_tty => std::process::Stdio::inherit(),
            None => std::process::Stdio::piped(),
        };

        let stderr = match self.stderr {
            Some(stderr) => stderr,
            None if is_tty => std::process::Stdio::inherit(),
            None => std::process::Stdio::piped(),
        };

        command.stdout(stdout);
        command.stderr(stderr);

        let completion = command.output().context("failed to execute git command")?;

        if !is_tty && !completion.stderr.is_empty() {
            let stderr = String::from_utf8_lossy(&completion.stderr);
            let stderr = if let Some(test_tmp) = self.test_tmp {
                stderr.replace(&test_tmp, "${TESTTMP}")
            } else {
                stderr.to_string()
            };

            eprintln!("{}", stderr);
        }

        match completion.status.code().unwrap_or(1) {
            0 => Ok(completion),
            code => {
                let command = self.args.join(" ");
                Err(anyhow!(
                    "Command exited with code {}: git {}",
                    code,
                    command
                ))
            }
        }
    }
}
fn git_stdout(
    transaction: &crate::cache::Transaction,
    args: &[&str],
    env: &[(&str, &str)],
) -> anyhow::Result<Vec<u8>> {
    Ok(transaction
        .git_command(args, env)?
        .with_stdout(std::process::Stdio::piped())
        .spawn()?
        .stdout)
}

/// Resolve the commit selected by Git's `FETCH_HEAD` pseudo-ref.
pub fn resolve_fetch_head(
    transaction: &crate::cache::Transaction,
) -> anyhow::Result<gix_hash::ObjectId> {
    let fetch_head_oid = transaction
        .resolve_ref("FETCH_HEAD")?
        .context("FETCH_HEAD is missing or dangling")?;

    peel_to_commit(transaction.odb(), fetch_head_oid)
}

/// Read a commit's parent OIDs directly from the raw object bytes, parsing only the parent
/// lines via `gix_object::CommitRefIter`; memory-store hits are zero-copy.
pub fn read_parent_ids(
    odb: &josh_memodb::Odb,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<gix_hash::ObjectId>> {
    let (kind, bytes) = odb.read(oid)?;
    // A hard error rather than an assert because repository corruption is user input.
    if kind != gix_object::Kind::Commit {
        return Err(anyhow::anyhow!(
            "object {} is not a commit but a {:?}",
            oid,
            kind
        ));
    }
    Ok(
        gix_object::CommitRefIter::from_bytes(&bytes, gix_hash::Kind::Sha1)
            .parent_ids()
            .collect(),
    )
}

/// Sibling of [`read_parent_ids`]: read a commit's tree OID without touching libgit2's
/// commit parse cache.
pub fn read_tree_id(
    odb: &josh_memodb::Odb,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<gix_hash::ObjectId> {
    let (kind, bytes) = odb.read(oid)?;
    // Same hard-error rationale as read_parent_ids.
    if kind != gix_object::Kind::Commit {
        return Err(anyhow::anyhow!(
            "object {} is not a commit but a {:?}",
            oid,
            kind
        ));
    }
    Ok(gix_object::CommitRefIter::from_bytes(&bytes, gix_hash::Kind::Sha1).tree_id()?)
}

/// List entries the commit changed: files, symlinks, submodules.
/// Paths are relative to the repository root, directories are omitted, order is unspecified.
pub fn changed_entries(
    transaction: &crate::cache::Transaction,
    commit_oid: gix_hash::ObjectId,
) -> anyhow::Result<Vec<EntryChange>> {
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

    let changes = recorder
        .records
        .into_iter()
        .filter(|change| {
            // gix recorder also records the trees containing changed blobs, which we don't need.
            let (EntryChange::Addition { entry_mode, .. }
            | EntryChange::Deletion { entry_mode, .. }
            | EntryChange::Modification { entry_mode, .. }) = change;
            !entry_mode.is_tree()
        })
        .collect();

    Ok(changes)
}

fn trees_for_commit_diff(
    odb: &josh_memodb::Odb,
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeadRef {
    ExplicitHead,
    ExplicitRef(String),
    ExplicitSha(String, gix_hash::ObjectId),
    Implicit,
}

impl HeadRef {
    // Sometimes we don't care about whether it's implicit or explicit
    pub fn get(&self) -> &str {
        match self {
            HeadRef::ExplicitRef(r) => r,
            HeadRef::ExplicitHead | HeadRef::Implicit => "HEAD",
            HeadRef::ExplicitSha(sha, _) => sha,
        }
    }
}

impl FromStr for HeadRef {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let result = s.trim_start_matches(['@', '^']);

        let result = match result {
            "" => HeadRef::Implicit,
            "HEAD" => HeadRef::ExplicitHead,
            r if r.starts_with("refs/") => HeadRef::ExplicitRef(r.into()),
            r => {
                if let Ok(oid) = gix_hash::ObjectId::from_str(&r) {
                    HeadRef::ExplicitSha(r.to_string(), oid)
                } else {
                    return Err(anyhow!("failed to parse ref"));
                }
            }
        };

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use josh_test_support::fixtures::{commit, empty_tree, test_repo, tree_with_file};

    use crate::git::test_support::open_transaction;

    #[test]
    fn resolve_fetch_head_returns_fetched_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let commit_id = commit(&repo, empty_tree(&repo), &[], "test");
        std::fs::write(
            repo.path().join("FETCH_HEAD"),
            format!("{commit_id}\t\tbranch 'master' of https://example.com/repo\n"),
        )
        .unwrap();
        let cache = std::sync::Arc::new(crate::cache::CacheStack::new());
        let transaction = crate::cache::TransactionContext::new(repo.path(), cache)
            .open()
            .unwrap();

        assert_eq!(super::resolve_fetch_head(&transaction).unwrap(), commit_id);
    }

    #[test]
    fn snapshot_input_resolves_abbreviated_sha() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let commit_id = commit(&repo, empty_tree(&repo), &[], "test");
        let transaction = open_transaction(&repo);
        let oid = commit_id.to_string();

        assert_eq!(
            super::resolve_snapshot_input(&transaction, &oid[..10]).unwrap(),
            commit_id
        );
    }

    #[test]
    fn read_tree_id_matches_find_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let tree = empty_tree(&repo);
        let commit_id = commit(&repo, tree, &[], "test");

        let objects_dir = repo.path().join("objects");
        let store = josh_memodb::MemOdb::new(None, objects_dir.clone());
        let odb = josh_memodb::Odb::at(store, &objects_dir).unwrap();
        assert_eq!(super::read_tree_id(&odb, commit_id).unwrap(), tree);
    }

    #[test]
    fn worktree_porcelain_preserves_local_changes() {
        let (dir, repo) = test_repo();
        let path = dir.path().join("file");

        let old_tree = tree_with_file(&repo, b"old\n");
        let old = commit(&repo, old_tree, &[], "old");
        let new_tree = tree_with_file(&repo, b"new\n");
        let new = commit(&repo, new_tree, &[old], "new");
        std::fs::write(repo.path().join("HEAD"), format!("{new}\n")).unwrap();

        let transaction = open_transaction(&repo);
        super::checkout_commit(&transaction, new).unwrap();
        assert!(!super::has_tracked_changes(&transaction).unwrap());

        super::checkout_commit(&transaction, old).unwrap();
        let head = transaction.head().unwrap();
        transaction
            .update_ref(
                &head.reference,
                crate::cache::Expected::At(new),
                old,
                "test checkout",
            )
            .unwrap();
        assert!(!super::has_tracked_changes(&transaction).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"old\n");

        std::fs::write(&path, b"local\n").unwrap();
        assert!(super::has_tracked_changes(&transaction).unwrap());
        let snapshot = super::resolve_snapshot_input(&transaction, ".").unwrap();
        let tree = crate::objects::CommitData::read(transaction.odb(), snapshot)
            .unwrap()
            .tree_id()
            .unwrap();
        let entry =
            crate::objects::path_entry(transaction.odb(), tree, std::path::Path::new("file"))
                .unwrap()
                .unwrap();
        assert_eq!(
            crate::objects::blob_text(transaction.odb(), entry.oid),
            "local\n"
        );

        assert!(
            super::checkout_commit(&transaction, new).is_err(),
            "checkout must not overwrite a conflicting local edit"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"local\n");
    }

    mod changed_entries {
        use gix_object::tree::EntryKind;
        use josh_test_support::fixtures::{
            commit, empty_tree, test_repo, tree_with_file, tree_with_files,
        };

        use crate::git::{EntryChange, changed_entries, test_support::open_transaction};

        fn name_status(entries: &[EntryChange]) -> Vec<String> {
            let mut lines: Vec<String> = entries
                .iter()
                .map(|entry| match entry {
                    EntryChange::Addition { path, .. } => format!("A {path}"),
                    EntryChange::Deletion { path, .. } => format!("D {path}"),
                    EntryChange::Modification { path, .. } => format!("M {path}"),
                })
                .collect();
            lines.sort();
            lines
        }

        #[test]
        fn added_deleted_and_modified_files_are_reported() {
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

            let changed_entries = changed_entries(&transaction, commit).unwrap();

            assert_eq!(
                name_status(&changed_entries),
                vec!["A added", "D to-be-removed", "M changed"]
            );
        }

        #[test]
        fn merge_commit_has_no_entries() {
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
            let changed_entries = changed_entries(&transaction, merge_commit);

            assert!(changed_entries.unwrap().is_empty());
        }

        #[test]
        fn directory_entries_are_omitted() {
            let (_dir, repo) = test_repo();
            let old_tree = tree_with_files(&repo, &[("src/file.txt", b"old content\n")]);
            let parent = commit(&repo, old_tree, &[], "parent");
            let new_tree = tree_with_files(&repo, &[("src/file.txt", b"new content\n")]);
            let commit = commit(&repo, new_tree, &[parent], "commit");

            let transaction = open_transaction(&repo);
            let changed_entries = changed_entries(&transaction, commit);

            assert_eq!(
                name_status(&changed_entries.unwrap()),
                vec!["M src/file.txt"] // Only the file itself is present.
            );
        }

        #[test]
        fn root_commit_reports_its_files_as_added() {
            let (_dir, repo) = test_repo();
            let new_tree = tree_with_file(&repo, b"first line\nsecond line\n");
            let root_commit = commit(&repo, new_tree, &[], "commit");

            let transaction = open_transaction(&repo);
            let changed_entries = changed_entries(&transaction, root_commit).unwrap();

            assert_eq!(name_status(&changed_entries), vec!["A file"]);
        }

        #[test]
        fn mode_only_change_is_reported_as_modified() {
            let (_dir, repo) = test_repo();
            let blob = josh_gix_ext::write_blob(&repo.objects, b"#!/bin/sh\n").unwrap();
            let tree_with_mode = |kind: EntryKind| {
                let mut builder = repo.edit_tree(empty_tree(&repo)).unwrap();
                builder.upsert("script.sh", kind, blob).unwrap();
                builder.write().unwrap().detach()
            };
            let parent = commit(&repo, tree_with_mode(EntryKind::Blob), &[], "parent");
            let commit = commit(
                &repo,
                tree_with_mode(EntryKind::BlobExecutable),
                &[parent],
                "commit",
            );

            let transaction = open_transaction(&repo);
            let changed_entries = changed_entries(&transaction, commit).unwrap();

            assert_eq!(name_status(&changed_entries), vec!["M script.sh"]);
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

            changed_entries(&transaction, broken_commit)
                .expect_err("a commit referencing a missing tree must return an error");
        }
    }

    mod note_message {
        use crate::git::note_message;
        use josh_test_support::fixtures::{commit, test_repo, tree_with_files};

        fn create_notes_ref(repo: &gix::Repository, notes_ref: &str, files: &[(&str, &[u8])]) {
            let tree = tree_with_files(repo, files);
            let commit = commit(repo, tree, &[], "commit");

            std::fs::create_dir_all(repo.path().join("refs/notes")).unwrap();
            std::fs::write(repo.path().join(notes_ref), format!("{commit}\n")).unwrap();
        }

        #[test]
        fn reads_note_for_requested_commit() {
            let (_dir, repo) = test_repo();
            let commit_oid =
                gix_hash::ObjectId::from_hex(b"abcdef0123456789abcdef0123456789abcdef01").unwrap();
            let notes_ref = "refs/notes/commits";
            create_notes_ref(
                &repo,
                notes_ref,
                &[
                    (
                        "1234567890abcdef1234567890abcdef12345678",
                        b"unrelated note\n",
                    ),
                    (
                        "abcdef0123456789abcdef0123456789abcdef01",
                        b"hello\nworld\n",
                    ),
                ],
            );

            let note = note_message(&repo, notes_ref, commit_oid).unwrap();

            assert_eq!(note, "hello\nworld\n")
        }

        #[test]
        fn reads_note_with_two_character_filename() {
            let (_dir, repo) = test_repo();
            let commit_oid =
                gix_hash::ObjectId::from_hex(b"abcdef0123456789abcdef0123456789abcdef01").unwrap();
            let notes_ref = "refs/notes/commits";
            create_notes_ref(
                &repo,
                notes_ref,
                &[(
                    "ab/cd/ef/01/23/45/67/89/ab/cd/ef/01/23/45/67/89/ab/cd/ef/01",
                    b"hello\nworld\n",
                )],
            );

            let note = note_message(&repo, notes_ref, commit_oid).unwrap();

            assert_eq!(note, "hello\nworld\n")
        }

        #[test]
        fn reads_note_from_requested_ref() {
            let (_dir, repo) = test_repo();
            let filename = "abcdef0123456789abcdef0123456789abcdef01";
            let commit_oid = gix_hash::ObjectId::from_hex(filename.as_bytes()).unwrap();
            create_notes_ref(
                &repo,
                "refs/notes/commits",
                &[(filename, b"default note\n")],
            );
            create_notes_ref(&repo, "refs/notes/custom", &[(filename, b"custom note\n")]);

            let note = note_message(&repo, "refs/notes/custom", commit_oid).unwrap();

            assert_eq!(note, "custom note\n")
        }

        #[test]
        fn missing_note_returns_an_error() {
            let (_dir, repo) = test_repo();
            let commit_oid =
                gix_hash::ObjectId::from_hex(b"abcdaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
            let notes_ref = "refs/notes/commits";
            create_notes_ref(
                &repo,
                notes_ref,
                &[(
                    "ab/cd/ef0123456789abcdef0123456789abcdef02",
                    b"unrelated note\n",
                )],
            );

            note_message(&repo, notes_ref, commit_oid)
                .expect_err("a missing note should return an error");
        }

        #[test]
        fn non_utf8_note_returns_an_error() {
            let (_dir, repo) = test_repo();
            let commit_oid =
                gix_hash::ObjectId::from_hex(b"abcdef0123456789abcdef0123456789abcdef01").unwrap();
            let notes_ref = "refs/notes/commits";
            create_notes_ref(
                &repo,
                notes_ref,
                &[(
                    "abcdef0123456789abcdef0123456789abcdef01",
                    b"hello\nworld\xff\n",
                )],
            );
            note_message(&repo, notes_ref, commit_oid)
                .expect_err("a non-utf8 note should return an error");
        }
    }

    mod checked_out_refs {
        use std::collections::HashSet;

        use crate::git::{GitCommand, checked_out_refs};
        use gix::refs::{
            Target,
            transaction::{Change, RefEdit},
        };
        use josh_test_support::fixtures::{commit, empty_tree, test_repo};

        fn set_ref(repo: &gix::Repository, name: &str, target: gix::refs::Target) {
            let edit = RefEdit {
                change: Change::Update {
                    log: Default::default(),
                    expected: gix::refs::transaction::PreviousValue::Any,
                    new: target,
                },
                name: name.try_into().unwrap(),
                deref: false,
            };
            repo.edit_reference(edit).unwrap();
        }

        #[test]
        fn includes_the_branch_checked_out_in_the_main_worktree() {
            let (_dir, mut repo) = test_repo();
            repo.committer_or_set_generic_fallback().unwrap();
            let tip = commit(&repo, empty_tree(&repo), &[], "initial");
            // HEAD -> refs/heads/main -> tip
            set_ref(&repo, "refs/heads/main", Target::Object(tip));
            set_ref(
                &repo,
                "HEAD",
                Target::Symbolic("refs/heads/main".try_into().unwrap()),
            );

            let checked_out_refs = checked_out_refs(&repo).unwrap();

            assert_eq!(
                checked_out_refs,
                HashSet::from(["refs/heads/main".to_string()])
            );
        }

        #[test]
        fn includes_branches_checked_out_in_linked_worktrees() {
            let (_dir, mut repo) = test_repo();
            repo.committer_or_set_generic_fallback().unwrap();
            let tip = commit(&repo, empty_tree(&repo), &[], "initial");
            set_ref(&repo, "HEAD", Target::Object(tip));
            // Create a worktree with a branch named feature.
            GitCommand::new(
                repo.path(),
                ["worktree", "add", "-b", "feature", "feature-worktree"],
                [] as [(&str, &str); 0],
            )
            .spawn()
            .unwrap();
            // Create another worktree with a branch named feature.
            GitCommand::new(
                repo.path(),
                [
                    "worktree",
                    "add",
                    "-b",
                    "other-feature",
                    "other-feature-worktree",
                ],
                [] as [(&str, &str); 0],
            )
            .spawn()
            .unwrap();

            let checked_out_refs = checked_out_refs(&repo).unwrap();

            assert_eq!(
                checked_out_refs,
                HashSet::from([
                    "refs/heads/feature".to_string(),
                    "refs/heads/other-feature".to_string()
                ])
            );
        }

        #[test]
        fn ignores_detached_heads() {
            let (_dir, mut repo) = test_repo();
            repo.committer_or_set_generic_fallback().unwrap();
            let tip = commit(&repo, empty_tree(&repo), &[], "initial");
            set_ref(&repo, "refs/heads/main", Target::Object(tip));
            // HEAD points to the same commit as main, but independently (detached).
            set_ref(&repo, "HEAD", Target::Object(tip));

            let checked_out_refs = checked_out_refs(&repo).unwrap();

            assert_eq!(checked_out_refs, HashSet::new());
        }

        #[test]
        fn ignores_the_head_of_a_bare_repository() {
            let dir = tempfile::tempdir().unwrap();
            let repo = gix::init_bare(dir.path()).unwrap();
            let tip = commit(&repo, empty_tree(&repo), &[], "initial");
            set_ref(&repo, "refs/heads/main", Target::Object(tip));
            set_ref(
                &repo,
                "HEAD",
                Target::Symbolic("refs/heads/main".try_into().unwrap()),
            );

            let checked_out_refs = checked_out_refs(&repo).unwrap();

            assert_eq!(checked_out_refs, HashSet::new());
        }

        #[test]
        fn returns_the_terminal_ref_for_a_chain_of_symbolic_refs() {
            let (_dir, mut repo) = test_repo();
            repo.committer_or_set_generic_fallback().unwrap();
            let tip = commit(&repo, empty_tree(&repo), &[], "initial");
            // A chain of refs going HEAD -> refs/heads/alias -> refs/heads/main ..
            set_ref(&repo, "refs/heads/main", Target::Object(tip));
            set_ref(
                &repo,
                "refs/heads/alias",
                Target::Symbolic("refs/heads/main".try_into().unwrap()),
            );
            set_ref(
                &repo,
                "HEAD",
                Target::Symbolic("refs/heads/alias".try_into().unwrap()),
            );

            let checked_out_refs = checked_out_refs(&repo).unwrap();

            assert_eq!(
                checked_out_refs,
                HashSet::from(["refs/heads/main".to_string()]) // .. resolves to just the final ref.
            );
        }
    }
}
