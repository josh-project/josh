use crate::shell;
use josh_core::cache::{CacheStack, TransactionContext};
use josh_core::housekeeping;
use std::path::{Path, PathBuf};

const OVERLAY_PACK_GC_THRESHOLD: usize = (josh_core::cache::GIX_PACK_SLOTS as usize)
    .div_ceil(10)
    .next_multiple_of(100);
const PERIODIC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const GC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

#[derive(Debug)]
pub enum Request {
    RepackIfNeeded,
    Shutdown(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    PeriodicMaintenance,
    PeriodicGc,
    RepackIfNeeded,
}

pub struct Actor {
    repo_path: PathBuf,
    gc: bool,
    background: bool,
    cache: std::sync::Arc<CacheStack>,
    receiver: tokio::sync::mpsc::Receiver<Request>,
}

impl Actor {
    pub fn new(
        repo_path: PathBuf,
        gc: bool,
        background: bool,
    ) -> (Self, tokio::sync::mpsc::Sender<Request>) {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        (
            Self {
                repo_path,
                gc,
                background,
                cache: std::sync::Arc::new(CacheStack::default()),
                receiver,
            },
            sender,
        )
    }

    pub async fn run(mut self) -> anyhow::Result<()> {
        let mut maintenance = tokio::time::interval(PERIODIC_INTERVAL);
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut gc = tokio::time::interval(GC_INTERVAL);
        gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = maintenance.tick(), if self.background => {
                    execute_periodic(
                        Operation::PeriodicMaintenance,
                        &mut maintenance,
                        &self.repo_path,
                        &self.cache,
                    ).await?;
                }
                _ = gc.tick(), if self.background && self.gc => {
                    if let Err(error) = execute_periodic(
                        Operation::PeriodicGc,
                        &mut gc,
                        &self.repo_path,
                        &self.cache,
                    ).await {
                        tracing::error!("periodic repack failed: {error:#}");
                    }
                }
                request = self.receiver.recv() => {
                    match request {
                        Some(Request::RepackIfNeeded) => {
                            if let Err(error) = execute(
                                Operation::RepackIfNeeded,
                                &self.repo_path,
                                &self.cache,
                            ).await {
                                tracing::error!("on-demand housekeeping failed: {error:#}");
                            }
                        }
                        Some(Request::Shutdown(reply)) => {
                            // The final repack is not throttled, but still only repacks once
                            // the pack count crosses the threshold.
                            if let Err(error) = execute(
                                Operation::RepackIfNeeded,
                                &self.repo_path,
                                &self.cache,
                            ).await {
                                tracing::error!("shutdown repack failed: {error:#}");
                            }
                            let _ = reply.send(());
                            return Ok(());
                        }
                        None => return Ok(()),
                    }
                }
            }
        }
    }
}

async fn execute(
    operation: Operation,
    repo_path: &Path,
    cache: &std::sync::Arc<CacheStack>,
) -> anyhow::Result<()> {
    let repo_path = repo_path.to_owned();
    let cache = cache.clone();
    tokio::task::spawn_blocking(move || match operation {
        Operation::PeriodicMaintenance => run_maintenance(&repo_path, cache),
        Operation::PeriodicGc => run_repack(&repo_path, cache),
        Operation::RepackIfNeeded => repack_if_needed(&repo_path, cache),
    })
    .await??;
    Ok(())
}

async fn execute_periodic(
    operation: Operation,
    timer: &mut tokio::time::Interval,
    repo_path: &Path,
    cache: &std::sync::Arc<CacheStack>,
) -> anyhow::Result<()> {
    let result = execute(operation, repo_path, cache).await;
    timer.reset();
    result
}

macro_rules! trace_object_count {
    ($object_count:expr, $repo:expr) => {
        match $object_count {
            ParsedCommandResult::Parsed { value } => {
                tracing::info!(
                    repo = $repo,
                    "count" = value.count,
                    "size" = value.size,
                    "in_pack" = value.in_pack,
                    "packs" = value.packs,
                    "size_pack" = value.size_pack,
                    "prune_packable" = value.prune_packable,
                    "garbage" = value.garbage,
                    "size_garbage" = value.size_garbage,
                    "count_objects"
                )
            }
            ParsedCommandResult::Fallback { stdout } => {
                tracing::info!(repo = $repo, fallback = stdout, "count_objects")
            }
            ParsedCommandResult::Error { code, stderr } => {
                tracing::error!(
                    repo = $repo,
                    code = code.get(),
                    stderr = stderr,
                    "count_objects"
                )
            }
        }
    };
}

macro_rules! trace_command_result {
    ($command_result:expr, $repo:expr, $operation:expr) => {
        match $command_result {
            CommandResult::Ok { stdout } => {
                tracing::info!(repo = $repo, stdout = stdout, $operation)
            }
            CommandResult::Err { code, stderr } => {
                tracing::error!(repo = $repo, code = code.get(), stderr = stderr, $operation)
            }
        }
    };
}

enum CommandResult {
    Ok {
        stdout: String,
    },
    Err {
        code: std::num::NonZero<i32>,
        stderr: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CountObjectsOutput {
    count: usize,
    size: usize,
    in_pack: usize,
    packs: usize,
    size_pack: usize,
    prune_packable: usize,
    garbage: usize,
    size_garbage: usize,
}

enum ParsedCommandResult<T> {
    Parsed {
        value: T,
    },
    Fallback {
        stdout: String,
    },
    Error {
        code: std::num::NonZero<i32>,
        stderr: String,
    },
}

fn try_parse_count_objects_output(value: &str) -> Option<CountObjectsOutput> {
    let map = value
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|value| value.split_once(':').map(|(k, v)| (k.trim(), v.trim())))
        .collect::<Option<std::collections::HashMap<_, _>>>()?;

    let try_get =
        |key: &str| -> Option<usize> { map.get(key).and_then(|v| v.parse::<usize>().ok()) };

    Some(CountObjectsOutput {
        count: try_get("count")?,
        size: try_get("size")?,
        in_pack: try_get("in-pack")?,
        packs: try_get("packs")?,
        size_pack: try_get("size-pack")?,
        prune_packable: try_get("prune-packable")?,
        garbage: try_get("garbage")?,
        size_garbage: try_get("size-garbage")?,
    })
}

impl From<CommandResult> for ParsedCommandResult<CountObjectsOutput> {
    fn from(value: CommandResult) -> Self {
        match value {
            CommandResult::Ok { stdout } => match try_parse_count_objects_output(&stdout) {
                Some(value) => ParsedCommandResult::Parsed { value },
                None => ParsedCommandResult::Fallback { stdout },
            },
            CommandResult::Err { code, stderr } => ParsedCommandResult::Error { code, stderr },
        }
    }
}

fn run_command(path: &Path, cmd: &[&str]) -> CommandResult {
    run_command_env(path, cmd, &[])
}

fn run_command_env(path: &Path, cmd: &[&str], env: &[(&str, &str)]) -> CommandResult {
    let shell = shell::Shell {
        cwd: path.to_owned(),
    };

    let (stdout, stderr, code) = if env.is_empty() {
        shell.command(cmd)
    } else {
        shell.command_env(cmd, env, &[])
    };

    if let Some(code) = std::num::NonZero::new(code) {
        CommandResult::Err { code, stderr }
    } else {
        CommandResult::Ok { stdout }
    }
}

fn repack_needed(object_count: &ParsedCommandResult<CountObjectsOutput>) -> bool {
    matches!(
        object_count,
        ParsedCommandResult::Parsed { value } if value.packs >= OVERLAY_PACK_GC_THRESHOLD
    )
}

#[tracing::instrument(name = "housekeeping_repack_if_needed", skip_all)]
fn repack_if_needed(repo_path: &Path, cache: std::sync::Arc<CacheStack>) -> anyhow::Result<()> {
    let mirror_objects = repo_path.join("mirror").join("objects").canonicalize()?;
    let mirror_objects = mirror_objects.to_str().unwrap();
    let overlay_git_env = [("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects)];
    let object_count: ParsedCommandResult<CountObjectsOutput> = run_command_env(
        &repo_path.join("overlay"),
        &["git", "count-objects", "-v"],
        &overlay_git_env,
    )
    .into();
    let repack_needed = repack_needed(&object_count);
    trace_object_count!(object_count, "overlay");

    if repack_needed {
        run_repack(repo_path, cache)?;
    }
    Ok(())
}

#[tracing::instrument(name = "housekeeping_run", skip_all)]
fn run_maintenance(
    repo_path: &std::path::Path,
    cache: std::sync::Arc<josh_core::cache::CacheStack>,
) -> anyhow::Result<()> {
    let transaction_mirror = TransactionContext::new(repo_path.join("mirror"), cache.clone())
        .with_mem_odb_limit(crate::MAX_MEM_PACK_SIZE)
        .open()?;
    let transaction_overlay = TransactionContext::new(repo_path.join("overlay"), cache)
        .with_mem_odb_limit(crate::MAX_MEM_PACK_SIZE)
        .open()?;

    let mirror_objects = repo_path.join("mirror").join("objects").canonicalize()?;
    let mirror_objects = mirror_objects.to_str().unwrap();
    transaction_overlay.add_disk_alternate(mirror_objects)?;
    let overlay_git_env = [("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects)];

    let mirror_object_count: ParsedCommandResult<CountObjectsOutput> =
        run_command(transaction_mirror.path(), &["git", "count-objects", "-v"]).into();

    trace_object_count!(mirror_object_count, "mirror");

    let overlay_object_count: ParsedCommandResult<CountObjectsOutput> = run_command_env(
        transaction_overlay.path(),
        &["git", "count-objects", "-v"],
        &overlay_git_env,
    )
    .into();

    trace_object_count!(overlay_object_count, "overlay");

    if std::env::var("JOSH_NO_DISCOVER").is_err() {
        housekeeping::discover_filter_candidates(&transaction_mirror)?;
    }

    if std::env::var("JOSH_NO_REFRESH").is_err() {
        josh_core::housekeeping::refresh_known_filters(&transaction_mirror, &transaction_overlay)?;
    }

    Ok(())
}

/// Whether the repository has any pack files. `git multi-pack-index write` fails on
/// repositories without packs, so it is only run when this is the case.
fn has_packs(repo_path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(repo_path.join("objects").join("pack")) else {
        return false;
    };
    entries
        .filter_map(std::io::Result::ok)
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
}

#[tracing::instrument(name = "housekeeping_repack", skip_all)]
fn run_repack(repo_path: &Path, cache: std::sync::Arc<CacheStack>) -> anyhow::Result<()> {
    let mirror_path = repo_path.join("mirror");
    let overlay_path = repo_path.join("overlay");

    trace_command_result!(
        run_command(
            &mirror_path,
            &[
                "git",
                "repack",
                "-adn",
                "--keep-unreachable",
                "--pack-kept-objects",
                "--no-write-bitmap-index",
                "--threads=4",
            ]
        ),
        "mirror",
        "repack"
    );

    if has_packs(&mirror_path) {
        trace_command_result!(
            run_command(
                &mirror_path,
                &["git", "multi-pack-index", "write", "--bitmap"]
            ),
            "mirror",
            "multi_pack_index"
        );
    }

    let transaction_overlay = TransactionContext::new(&overlay_path, cache)
        .with_mem_odb_limit(crate::MAX_MEM_PACK_SIZE)
        .open()?;
    let outcome = transaction_overlay.compact_mem_odb()?;
    tracing::info!(
        repo = "overlay",
        inputs = ?outcome.inputs,
        output = ?outcome.output,
        reclaimed = ?outcome.reclaimed,
        "in_process_compaction"
    );

    let final_object_count: ParsedCommandResult<CountObjectsOutput> =
        run_command(&mirror_path, &["git", "count-objects", "-v"]).into();

    trace_object_count!(final_object_count, "mirror");

    Ok(())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    #[test]
    fn overlay_repack_uses_in_process_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mirror = gix::init(dir.path().join("mirror")).unwrap();
        let overlay = gix::init(dir.path().join("overlay")).unwrap();
        let store = josh_memodb::registry::shared(None, overlay.objects.store());
        let first = store.write(gix::object::Kind::Blob, b"overlay input one");
        store.flush().unwrap();
        let second = store.write(gix::object::Kind::Blob, b"overlay input two");
        store.flush().unwrap();

        super::run_repack(
            dir.path(),
            std::sync::Arc::new(super::CacheStack::default()),
        )
        .unwrap();

        let indices: Vec<_> = std::fs::read_dir(overlay.objects.store().path().join("pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .collect();
        assert_eq!(indices.len(), 1);
        assert!(
            overlay
                .objects
                .store()
                .path()
                .join("pack/multi-pack-index")
                .exists()
        );
        assert_eq!(
            overlay.find_object(first).unwrap().data,
            b"overlay input one"
        );
        assert_eq!(
            overlay.find_object(second).unwrap().data,
            b"overlay input two"
        );
        drop(mirror);
    }

    #[test]
    fn test_parse_count_objects() {
        let output = indoc! {r#"
            count: 0
            size: 0
            in-pack: 17267
            packs: 1
            size-pack: 10890
            prune-packable: 0
            garbage: 0
            size-garbage: 0
        "#};

        let result = super::try_parse_count_objects_output(output);

        let expected = super::CountObjectsOutput {
            count: 0,
            size: 0,
            in_pack: 17267,
            packs: 1,
            size_pack: 10890,
            prune_packable: 0,
            garbage: 0,
            size_garbage: 0,
        };

        assert_eq!(result, Some(expected));
    }

    #[test]
    fn test_repack_if_needed_threshold() {
        assert_eq!(super::OVERLAY_PACK_GC_THRESHOLD, 500);
        let mut value = super::CountObjectsOutput {
            count: 0,
            size: 0,
            in_pack: 0,
            packs: super::OVERLAY_PACK_GC_THRESHOLD - 1,
            size_pack: 0,
            prune_packable: 0,
            garbage: 0,
            size_garbage: 0,
        };
        let object_count = super::ParsedCommandResult::Parsed {
            value: value.clone(),
        };
        assert!(!super::repack_needed(&object_count));

        value.packs = super::OVERLAY_PACK_GC_THRESHOLD;
        let object_count = super::ParsedCommandResult::Parsed { value };
        assert!(super::repack_needed(&object_count));
    }

    #[tokio::test]
    async fn actor_handles_full_and_closed_request_channels() {
        let tmp = tempfile::tempdir().unwrap();
        gix::init_bare(tmp.path().join("mirror")).unwrap();
        gix::init_bare(tmp.path().join("overlay")).unwrap();
        let (actor, request) = super::Actor::new(tmp.path().to_owned(), false, false);

        // Fill the capacity-one channel; the second request is dropped because it is full.
        request.try_send(super::Request::RepackIfNeeded).unwrap();
        request
            .try_send(super::Request::RepackIfNeeded)
            .unwrap_err();

        let task = tokio::spawn(actor.run());
        // The shutdown request is delivered even though a request is still queued, and the
        // actor terminates once it is handled. The empty repositories need no repack.
        let (reply, result) = tokio::sync::oneshot::channel();
        request.send(super::Request::Shutdown(reply)).await.unwrap();
        result.await.unwrap();
        task.await.unwrap().unwrap();

        let (actor, request) = super::Actor::new(tmp.path().join("missing"), false, false);
        drop(request);
        actor.run().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_operations_follow_background_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let (actor, request) = super::Actor::new(tmp.path().join("missing"), true, false);
        let task = tokio::spawn(actor.run());

        // Let far more than one interval elapse. A periodic operation would fail on the
        // missing repository and terminate the actor with an error.
        tokio::time::advance(super::GC_INTERVAL * 2).await;

        // The actor is still alive to attempt the final repack. Its failure is logged, and
        // shutdown is still acknowledged, proving no periodic operation ran before it.
        let (reply, result) = tokio::sync::oneshot::channel();
        request.send(super::Request::Shutdown(reply)).await.unwrap();
        result.await.unwrap();
        task.await.unwrap().unwrap();

        let (actor, _request) = super::Actor::new(tmp.path().join("missing"), false, true);
        // Periodic maintenance fails on the missing repository and terminates the actor,
        // proving the periodic timers are active in background mode.
        actor.run().await.unwrap_err();
    }

    fn init_repo_with_loose_blob(repo_path: &std::path::Path) {
        let repo = gix::init_bare(repo_path).unwrap();
        repo.write_blob(b"hello").unwrap();
    }

    #[test]
    fn run_repack_packs_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        let overlay = tmp.path().join("overlay");
        init_repo_with_loose_blob(&mirror);
        gix::init_bare(&overlay).unwrap();

        super::run_repack(
            tmp.path(),
            std::sync::Arc::new(super::CacheStack::default()),
        )
        .unwrap();

        assert!(super::has_packs(&mirror));
        assert!(mirror.join("objects/pack/multi-pack-index").exists());
        assert!(!super::has_packs(&overlay));
    }

    #[test]
    fn run_repack_continues_after_command_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        std::fs::create_dir(&mirror).unwrap();
        gix::init_bare(tmp.path().join("overlay")).unwrap();

        super::run_repack(
            tmp.path(),
            std::sync::Arc::new(super::CacheStack::default()),
        )
        .unwrap();

        // The mirror failure was only logged, and overlay compaction still ran.
        assert!(!super::has_packs(&mirror));
    }
}
