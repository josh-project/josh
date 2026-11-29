use crate::shell;
use backon::BackoffBuilder;
use josh_core::cache::{CacheStack, TransactionContext};
use josh_core::housekeeping;
use josh_memodb::{CompactionOptions, PackInstalledHook};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const PERIODIC_INTERVAL: Duration = Duration::from_secs(60);
const GC_INTERVAL: Duration = Duration::from_secs(60 * 60);
const COMPACTION_RETRY_MAX: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct PackflowConfig {
    pub soft_packs: usize,
    pub hard_packs: usize,
    pub memory_high_mib: usize,
    pub admission_timeout: Duration,
    pub compaction: CompactionOptions,
    pub retry_base: Duration,
}

impl Default for PackflowConfig {
    fn default() -> Self {
        Self {
            soft_packs: 32,
            hard_packs: josh_memodb::DEFAULT_HARD_PACKS,
            memory_high_mib: 1024,
            admission_timeout: Duration::from_secs(60),
            compaction: CompactionOptions::default(),
            retry_base: Duration::from_secs(1),
        }
    }
}

impl PackflowConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.soft_packs > 0 && self.soft_packs < self.hard_packs,
            "packflow limits must satisfy 0 < soft ({}) < hard ({})",
            self.soft_packs,
            self.hard_packs
        );
        self.options(true)
            .validate(josh_core::cache::GIX_PACK_SLOTS as usize)?;
        anyhow::ensure!(
            self.memory_high_mib.checked_mul(1024 * 1024).is_some(),
            "packflow memory high-water mark overflows this platform"
        );
        anyhow::ensure!(
            self.compaction.max_inputs >= 2,
            "packflow must compact at least two inputs"
        );
        anyhow::ensure!(
            !self.retry_base.is_zero(),
            "packflow retry base must be positive"
        );
        Ok(())
    }

    fn options(&self, maintenance_enabled: bool) -> josh_memodb::PackflowOptions {
        josh_memodb::PackflowOptions {
            hard_packs: self.hard_packs,
            memory_high_bytes: self.memory_high_mib.saturating_mul(1024 * 1024),
            admission_timeout: self.admission_timeout,
            maintenance_enabled,
        }
    }
}

struct CompactionBackoff {
    config: PackflowConfig,
    delays: backon::ExponentialBackoff,
}

impl CompactionBackoff {
    fn new(config: PackflowConfig) -> Self {
        Self::with_jitter_seed(config, None)
    }

    fn with_jitter_seed(config: PackflowConfig, seed: Option<u64>) -> Self {
        let mut builder = backon::ExponentialBuilder::default()
            .with_min_delay(config.retry_base)
            .with_max_delay(COMPACTION_RETRY_MAX)
            .without_max_times()
            .with_jitter();
        if let Some(seed) = seed {
            builder = builder.with_jitter_seed(seed);
        }
        let delays = builder.build();
        Self { config, delays }
    }

    fn next_delay(&mut self) -> Duration {
        self.delays.next().expect("unbounded compaction backoff")
    }

    fn reset(&mut self) {
        *self = Self::new(self.config.clone());
    }
}

#[derive(Debug)]
pub enum Request {
    Notification,
    Shutdown(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    PeriodicMaintenance,
    PeriodicGc,
}

pub struct Actor {
    repo_path: PathBuf,
    gc: bool,
    background: bool,
    cache: Arc<CacheStack>,
    overlay: Arc<josh_memodb::MemOdb>,
    receiver: tokio::sync::mpsc::Receiver<Request>,
    config: PackflowConfig,
    legacy_maintenance: bool,
}

impl Actor {
    pub fn new(
        repo_path: PathBuf,
        gc: bool,
        background: bool,
        config: PackflowConfig,
    ) -> anyhow::Result<(Self, tokio::sync::mpsc::Sender<Request>)> {
        config.validate()?;
        let overlay = open_overlay(&repo_path)?;
        overlay.configure_packflow(
            config.options(true),
            josh_core::cache::GIX_PACK_SLOTS as usize,
        )?;
        Ok(Self::with_store(repo_path, gc, background, overlay, config))
    }

    fn with_store(
        repo_path: PathBuf,
        gc: bool,
        background: bool,
        overlay: Arc<josh_memodb::MemOdb>,
        config: PackflowConfig,
    ) -> (Self, tokio::sync::mpsc::Sender<Request>) {
        overlay
            .configure_packflow(
                config.options(true),
                josh_core::cache::GIX_PACK_SLOTS as usize,
            )
            .expect("valid packflow test configuration");
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let shutdown = sender.clone();
        let disconnected_logged = Arc::new(AtomicBool::new(false));
        let logged = disconnected_logged.clone();
        let overlay_path = repo_path.join("overlay");
        overlay.set_pack_installed_hook(Some(PackInstalledHook::new(move || {
            match sender.try_send(Request::Notification) {
                Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    if !logged.swap(true, Ordering::AcqRel) {
                        tracing::warn!(
                            repo = ?overlay_path,
                            "packflow notification channel disconnected; maintenance is not running"
                        );
                    }
                }
            }
        })));
        (
            Self {
                repo_path,
                gc,
                background,
                cache: Arc::new(CacheStack::default()),
                overlay,
                receiver,
                config,
                legacy_maintenance: true,
            },
            shutdown,
        )
    }

    pub async fn run(mut self) -> anyhow::Result<()> {
        let mut maintenance = tokio::time::interval(PERIODIC_INTERVAL);
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut gc = tokio::time::interval(GC_INTERVAL);
        gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut notifications_open = true;
        let mut packflow_task = None;
        let mut reclaim_requested = false;
        let mut retry_at = None;
        let mut retry_is_failure = false;
        let mut backoff = CompactionBackoff::new(self.config.clone());

        loop {
            let stats = self.overlay.packflow_stats();
            let should_compact = stats.logical_packs >= self.config.soft_packs;
            if packflow_task.is_none()
                && retry_at.is_none()
                && (should_compact || (reclaim_requested && stats.retired_packs > 0))
            {
                reclaim_requested = false;
                let overlay = self.overlay.clone();
                let options = self.config.compaction;
                packflow_task = Some(tokio::task::spawn_blocking(move || {
                    if should_compact {
                        (true, overlay.compact_with_options(options))
                    } else {
                        (
                            false,
                            overlay.reclaim_retired_packs().map(|reclaimed| {
                                josh_memodb::CompactionOutcome {
                                    inputs: Vec::new(),
                                    output: None,
                                    reclaimed,
                                }
                            }),
                        )
                    }
                }));
            }

            tokio::select! {
                result = async { packflow_task.as_mut().expect("packflow task is running").await }, if packflow_task.is_some() => {
                    packflow_task = None;
                    match result {
                        Ok((_, Ok(outcome))) if !outcome.inputs.is_empty() => {
                            let stats = self.overlay.packflow_stats();
                            tracing::info!(
                                repo = ?self.repo_path,
                                inputs = ?outcome.inputs,
                                output = ?outcome.output,
                                reclaimed = ?outcome.reclaimed,
                                logical_packs = stats.logical_packs,
                                physical_packs = stats.physical_packs,
                                reservations = stats.client_reservations,
                                hard_pack_waiters = stats.hard_pack_waiters,
                                retained_bytes = stats.retained_bytes,
                                memory_waiters = stats.memory_waiters,
                                "in_process_compaction"
                            );
                            backoff.reset();
                        }
                        Ok((_, Ok(outcome))) if !outcome.reclaimed.is_empty() => {
                            let stats = self.overlay.packflow_stats();
                            tracing::info!(
                                repo = ?self.repo_path,
                                reclaimed = ?outcome.reclaimed,
                                physical_packs = stats.physical_packs,
                                hard_pack_waiters = stats.hard_pack_waiters,
                                oldest_reader_pin_ms = stats.oldest_reader_pin_ms,
                                "in_process_reclamation"
                            );
                            backoff.reset();
                        }
                        Ok((compacted, Ok(_))) => {
                            if compacted && self.overlay.packflow_stats().logical_packs >= self.config.soft_packs {
                                let delay = backoff.next_delay();
                                tracing::warn!(repo = ?self.repo_path, ?delay, "overlay compaction found no usable inputs; retrying later");
                                retry_is_failure = false;
                                retry_at = Some(tokio::time::Instant::now() + delay);
                            } else {
                                backoff.reset();
                            }
                        }
                        Ok((_, Err(error))) => {
                            reclaim_requested |= self.overlay.packflow_stats().retired_packs > 0;
                            let delay = backoff.next_delay();
                            tracing::error!(repo = ?self.repo_path, ?delay, "overlay compaction failed: {error:#}");
                            retry_is_failure = true;
                            retry_at = Some(tokio::time::Instant::now() + delay);
                        }
                        Err(error) => {
                            reclaim_requested |= self.overlay.packflow_stats().retired_packs > 0;
                            let delay = backoff.next_delay();
                            tracing::error!(repo = ?self.repo_path, ?delay, "overlay compaction task failed: {error}");
                            retry_is_failure = true;
                            retry_at = Some(tokio::time::Instant::now() + delay);
                        }
                    }
                }
                _ = async { tokio::time::sleep_until(retry_at.expect("retry is scheduled")).await }, if retry_at.is_some() => {
                    retry_at = None;
                }
                _ = maintenance.tick(), if self.background && self.legacy_maintenance => {
                    execute_periodic(
                        Operation::PeriodicMaintenance,
                        &mut maintenance,
                        &self.repo_path,
                        &self.cache,
                    ).await?;
                    reclaim_requested = true;
                }
                _ = gc.tick(), if self.background && self.gc && self.legacy_maintenance => {
                    if let Err(error) = execute_periodic(
                        Operation::PeriodicGc,
                        &mut gc,
                        &self.repo_path,
                        &self.cache,
                    ).await {
                        tracing::error!("periodic repack failed: {error:#}");
                    }
                }
                request = self.receiver.recv(), if notifications_open && packflow_task.is_none() => {
                    match request {
                        Some(Request::Notification) => {
                            if !retry_is_failure {
                                retry_at = None;
                            }
                            reclaim_requested |= self.overlay.packflow_stats().retired_packs > 0;
                        }
                        Some(Request::Shutdown(reply)) => {
                            let _ = reply.send(());
                            return Ok(());
                        }
                        None => notifications_open = false,
                    }
                }
            }
        }
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        self.overlay.close_packflow();
    }
}

fn open_overlay(repo_path: &Path) -> anyhow::Result<Arc<josh_memodb::MemOdb>> {
    let options = gix::open::Options::isolated().object_store_slots(
        gix::odb::store::init::Slots::Given(josh_core::cache::GIX_PACK_SLOTS),
    );
    let overlay = gix::ThreadSafeRepository::open_opts(repo_path.join("overlay"), options)?;
    Ok(josh_memodb::registry::shared(None, overlay.objects.clone()))
}

pub fn configure_without_maintenance(
    repo_path: &Path,
    config: PackflowConfig,
) -> anyhow::Result<()> {
    config.validate()?;
    open_overlay(repo_path)?.configure_packflow(
        config.options(false),
        josh_core::cache::GIX_PACK_SLOTS as usize,
    )
}

async fn execute(
    operation: Operation,
    repo_path: &Path,
    cache: &Arc<CacheStack>,
) -> anyhow::Result<()> {
    let repo_path = repo_path.to_owned();
    let cache = cache.clone();
    tokio::task::spawn_blocking(move || match operation {
        Operation::PeriodicMaintenance => run_maintenance(&repo_path, cache),
        Operation::PeriodicGc => run_repack(&repo_path),
    })
    .await??;
    Ok(())
}

async fn execute_periodic(
    operation: Operation,
    timer: &mut tokio::time::Interval,
    repo_path: &Path,
    cache: &Arc<CacheStack>,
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

fn has_packs(repo_path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(repo_path.join("objects").join("pack")) else {
        return false;
    };
    entries
        .filter_map(std::io::Result::ok)
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
}

#[tracing::instrument(name = "housekeeping_repack", skip_all)]
fn run_repack(repo_path: &Path) -> anyhow::Result<()> {
    let mirror_path = repo_path.join("mirror");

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
                "--threads=4"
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

    let final_object_count: ParsedCommandResult<CountObjectsOutput> =
        run_command(&mirror_path, &["git", "count-objects", "-v"]).into();

    trace_object_count!(final_object_count, "mirror");

    Ok(())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    struct Fixture {
        _dir: tempfile::TempDir,
        _mirror: gix::Repository,
        repo: gix::Repository,
        store: std::sync::Arc<josh_memodb::MemOdb>,
        shutdown: Option<tokio::sync::mpsc::Sender<super::Request>>,
    }

    impl Fixture {
        fn new(gc: bool, config: super::PackflowConfig) -> (Self, super::Actor) {
            let dir = tempfile::tempdir().unwrap();
            let mirror = gix::init(dir.path().join("mirror")).unwrap();
            let repo = gix::init(dir.path().join("overlay")).unwrap();
            let store = josh_memodb::registry::shared(None, repo.objects.store());
            let (mut actor, shutdown) =
                super::Actor::with_store(dir.path().to_owned(), gc, true, store.clone(), config);
            actor.legacy_maintenance = false;
            (
                Self {
                    _dir: dir,
                    _mirror: mirror,
                    repo,
                    store,
                    shutdown: Some(shutdown),
                },
                actor,
            )
        }

        fn pack(&self, contents: &[u8]) -> gix_hash::ObjectId {
            let oid = self.store.write(gix::object::Kind::Blob, contents);
            self.store.flush().unwrap();
            oid
        }

        async fn wait_for(
            &self,
            predicate: impl Fn(josh_memodb::PackflowStats) -> bool,
        ) -> josh_memodb::PackflowStats {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let stats = self.store.packflow_stats();
                    if predicate(stats) {
                        return stats;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap()
        }
    }

    fn test_config() -> super::PackflowConfig {
        super::PackflowConfig {
            soft_packs: 3,
            compaction: josh_memodb::CompactionOptions {
                max_inputs: 3,
                ..Default::default()
            },
            retry_base: std::time::Duration::from_millis(10),
            ..Default::default()
        }
    }

    #[test]
    fn production_actor_store_has_capacity_beyond_default_soft_limit() {
        let dir = tempfile::tempdir().unwrap();
        gix::init(dir.path().join("overlay")).unwrap();
        let (_actor, _shutdown) = super::Actor::new(
            dir.path().to_owned(),
            false,
            true,
            super::PackflowConfig::default(),
        )
        .unwrap();
        let options = gix::open::Options::isolated().object_store_slots(
            gix::odb::store::init::Slots::Given(josh_core::cache::GIX_PACK_SLOTS),
        );
        let repo =
            gix::ThreadSafeRepository::open_opts(dir.path().join("overlay"), options).unwrap();
        let store = josh_memodb::registry::shared(None, repo.objects.clone());

        for index in 0..=super::PackflowConfig::default().soft_packs {
            store.write(
                gix::object::Kind::Blob,
                format!("production store pack {index}").as_bytes(),
            );
            store.flush().unwrap();
        }
    }

    #[tokio::test]
    async fn automatic_compaction_repeats_below_soft_limit_independent_of_gc() {
        for gc in [false, true] {
            let (fixture, actor) = Fixture::new(gc, test_config());
            let objects: Vec<_> = (0..9)
                .map(|index| fixture.pack(format!("gc {gc}, pack {index}").as_bytes()))
                .collect();
            assert_eq!(fixture.store.packflow_stats().logical_packs, 9);

            let task = tokio::spawn(actor.run());
            let stats = fixture.wait_for(|stats| stats.logical_packs < 3).await;
            assert!(stats.compaction_attempts > 1, "only one job ran: {stats:?}");
            for (index, oid) in objects.into_iter().enumerate() {
                assert_eq!(
                    fixture.repo.find_object(oid).unwrap().data,
                    format!("gc {gc}, pack {index}").as_bytes()
                );
            }
            task.abort();
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_queued_compaction() {
        let (mut fixture, actor) = Fixture::new(false, test_config());
        for index in 0..3 {
            fixture.pack(format!("shutdown pack {index}").as_bytes());
        }
        assert_eq!(fixture.store.packflow_stats().logical_packs, 3);

        let task = tokio::spawn(actor.run());
        let (reply, result) = tokio::sync::oneshot::channel();
        fixture
            .shutdown
            .take()
            .unwrap()
            .send(super::Request::Shutdown(reply))
            .await
            .unwrap();
        result.await.unwrap();
        task.await.unwrap().unwrap();

        assert!(fixture.store.packflow_stats().logical_packs < 3);
    }

    #[tokio::test]
    async fn final_reader_pin_drop_wakes_reclamation_below_soft_limit() {
        let (fixture, actor) = Fixture::new(false, test_config());
        let objects: Vec<_> = (0..3)
            .map(|index| fixture.pack(format!("pinned pack {index}").as_bytes()))
            .collect();
        let pin = fixture.store.reader_pin();
        let pack_dir = fixture.repo.objects.store().path().join("pack");
        let physical_packs = || {
            std::fs::read_dir(&pack_dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
                .count()
        };
        let task = tokio::spawn(actor.run());
        fixture
            .wait_for(|stats| stats.logical_packs < 3 && stats.retired_packs == 3)
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(physical_packs(), 4);

        drop(pin);

        fixture.wait_for(|stats| stats.retired_packs == 0).await;
        assert_eq!(physical_packs(), 1);
        for (index, oid) in objects.into_iter().enumerate() {
            assert_eq!(
                fixture.repo.find_object(oid).unwrap().data,
                format!("pinned pack {index}").as_bytes()
            );
        }
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn reader_drain_releases_hard_limit_waiter_without_extra_output() {
        let mut config = test_config();
        config.soft_packs = 2;
        config.hard_packs = 2;
        let (fixture, actor) = Fixture::new(false, config);
        fixture.pack(b"hard reader one");
        fixture.pack(b"hard reader two");
        let pin = fixture.store.reader_pin();
        let task = tokio::spawn(actor.run());
        let store = fixture.store.clone();
        let producer = tokio::task::spawn_blocking(move || {
            let oid = store.write(gix::object::Kind::Blob, b"hard reader released");
            store.flush().unwrap();
            oid
        });
        fixture
            .wait_for(|stats| {
                stats.physical_packs == 3
                    && stats.retired_packs == 2
                    && stats.hard_pack_waiters == 1
            })
            .await;
        drop(pin);
        let oid = tokio::time::timeout(std::time::Duration::from_secs(10), producer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fixture.repo.find_object(oid).unwrap().data,
            b"hard reader released"
        );
        let stats = fixture.store.packflow_stats();
        assert!(stats.max_physical_packs <= 3, "{stats:?}");
        assert_eq!(stats.physical_packs, 2);
        task.abort();
        let _ = task.await;
    }

    #[test]
    fn disconnected_actor_does_not_break_common_flush() {
        let (fixture, actor) = Fixture::new(false, test_config());
        drop(actor);
        let oid = fixture.pack(b"flush after maintenance disconnect");
        assert_eq!(
            fixture.repo.find_object(oid).unwrap().data,
            b"flush after maintenance disconnect"
        );
    }

    #[tokio::test]
    async fn automatic_compaction_releases_sustained_overload_at_hard_limit() {
        let mut config = test_config();
        config.soft_packs = 2;
        config.hard_packs = 4;
        config.compaction.max_inputs = 4;
        config.admission_timeout = std::time::Duration::from_secs(5);
        let (fixture, actor) = Fixture::new(false, config);
        for index in 0..4 {
            fixture.pack(format!("initial overload {index}").as_bytes());
        }
        assert_eq!(fixture.store.packflow_stats().physical_packs, 4);
        let task = tokio::spawn(actor.run());
        let store = fixture.store.clone();
        let producer = tokio::task::spawn_blocking(move || {
            (0..24)
                .map(|index| {
                    let oid = store.write(
                        gix::object::Kind::Blob,
                        format!("sustained overload {index}").as_bytes(),
                    );
                    store.flush().unwrap();
                    oid
                })
                .collect::<Vec<_>>()
        });
        let objects = tokio::time::timeout(std::time::Duration::from_secs(30), producer)
            .await
            .unwrap()
            .unwrap();
        let stats = fixture.store.packflow_stats();
        assert!(stats.max_physical_packs <= 5, "{stats:?}");
        assert!(stats.hard_pack_wait_ms > 0, "{stats:?}");
        assert_eq!(stats.client_reservations, 0);
        assert_eq!(stats.hard_pack_waiters, 0);
        for (index, oid) in objects.into_iter().enumerate() {
            assert_eq!(
                fixture.repo.find_object(oid).unwrap().data,
                format!("sustained overload {index}").as_bytes()
            );
        }
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn memory_high_water_waits_while_reads_and_compaction_proceed() {
        let mut config = test_config();
        config.soft_packs = 2;
        config.hard_packs = 2;
        let (fixture, actor) = Fixture::new(false, config);
        fixture
            .store
            .configure_packflow(
                josh_memodb::PackflowOptions {
                    hard_packs: 2,
                    memory_high_bytes: 1,
                    admission_timeout: std::time::Duration::from_secs(5),
                    maintenance_enabled: true,
                },
                josh_core::cache::GIX_PACK_SLOTS as usize,
            )
            .unwrap();
        let first = fixture.pack(b"memory read one");
        fixture.pack(b"memory read two");
        let buffered = fixture
            .store
            .write(gix::object::Kind::Blob, b"memory admission snapshot");
        fixture.store.pack_in_background();
        fixture
            .wait_for(|stats| stats.overflow_chunk_waiting && stats.retained_bytes > 0)
            .await;
        assert_eq!(fixture.store.packflow_stats().hard_pack_waiters, 0);
        let admission = tokio::spawn(fixture.store.clone().wait_for_memory());
        fixture.wait_for(|stats| stats.memory_waiters == 1).await;
        assert_eq!(
            fixture.repo.find_object(first).unwrap().data,
            b"memory read one"
        );
        assert!(fixture.store.contains(&buffered));

        let store = fixture.store.clone();
        let compaction = tokio::task::spawn_blocking(move || store.compact());
        tokio::time::timeout(std::time::Duration::from_secs(10), admission)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        compaction.await.unwrap().unwrap();
        assert_eq!(
            fixture.repo.find_object(buffered).unwrap().data,
            b"memory admission snapshot"
        );
        assert_eq!(fixture.store.packflow_stats().memory_waiters, 0);
        drop(actor);
    }

    #[tokio::test]
    async fn cancelled_memory_admission_unregisters_and_shutdown_wakes_waiters() {
        let (fixture, actor) = Fixture::new(false, test_config());
        fixture
            .store
            .configure_packflow(
                josh_memodb::PackflowOptions {
                    memory_high_bytes: 1,
                    admission_timeout: std::time::Duration::from_secs(5),
                    maintenance_enabled: true,
                    ..Default::default()
                },
                josh_core::cache::GIX_PACK_SLOTS as usize,
            )
            .unwrap();
        fixture
            .store
            .write(gix::object::Kind::Blob, b"cancel memory waiter");
        let admission = tokio::spawn(fixture.store.clone().wait_for_memory());
        fixture.wait_for(|stats| stats.memory_waiters == 1).await;
        admission.abort();
        let _ = admission.await;
        fixture.wait_for(|stats| stats.memory_waiters == 0).await;

        let admission = tokio::spawn(fixture.store.clone().wait_for_memory());
        fixture.wait_for(|stats| stats.memory_waiters == 1).await;
        drop(actor);
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), admission)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("shutting down"));
    }

    #[tokio::test]
    async fn memory_admission_rejects_waiters_beyond_the_cap() {
        let (fixture, actor) = Fixture::new(false, test_config());
        fixture
            .store
            .configure_packflow(
                josh_memodb::PackflowOptions {
                    memory_high_bytes: 1,
                    admission_timeout: std::time::Duration::from_secs(5),
                    maintenance_enabled: true,
                    ..Default::default()
                },
                josh_core::cache::GIX_PACK_SLOTS as usize,
            )
            .unwrap();
        fixture
            .store
            .write(gix::object::Kind::Blob, b"memory waiter cap");
        let waiters: Vec<_> = (0..1024)
            .map(|_| tokio::spawn(fixture.store.clone().wait_for_memory()))
            .collect();
        fixture.wait_for(|stats| stats.memory_waiters == 1024).await;

        let error = fixture.store.clone().wait_for_memory().await.unwrap_err();
        assert!(error.to_string().contains("queue is full"), "{error:#}");
        assert_eq!(fixture.store.packflow_stats().memory_waiters, 1024);

        for waiter in &waiters {
            waiter.abort();
        }
        for waiter in waiters {
            let _ = waiter.await;
        }
        fixture.wait_for(|stats| stats.memory_waiters == 0).await;
        drop(actor);
    }

    #[tokio::test]
    async fn failed_compaction_waits_for_backoff() {
        let mut config = test_config();
        config.soft_packs = 2;
        config.retry_base = std::time::Duration::from_secs(5);
        let (fixture, actor) = Fixture::new(false, config);
        fixture.pack(b"first input");
        fixture.pack(b"second input");
        let options = gix::open::Options::isolated()
            .object_store_slots(gix::odb::store::init::Slots::Given(1));
        let constrained =
            gix::ThreadSafeRepository::open_opts(fixture.repo.path(), options).unwrap();
        josh_memodb::registry::shared(None, constrained.objects.clone());

        let task = tokio::spawn(actor.run());
        let failed = fixture
            .wait_for(|stats| stats.compaction_failures == 1)
            .await;
        assert_eq!(failed.compaction_attempts, 1);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(fixture.store.packflow_stats().compaction_attempts, 1);
        task.abort();
        let _ = task.await;
    }

    #[test]
    fn compaction_backoff_is_bounded_and_has_deterministic_jitter_for_tests() {
        let mut config = test_config();
        config.retry_base = std::time::Duration::from_millis(10);
        let mut backoff = super::CompactionBackoff::with_jitter_seed(config, Some(7));
        let first = backoff.next_delay();
        let second = backoff.next_delay();
        assert!((10..=20).contains(&first.as_millis()));
        assert!((20..=40).contains(&second.as_millis()));
        for _ in 0..20 {
            assert!(backoff.next_delay() <= super::COMPACTION_RETRY_MAX * 2);
        }
    }

    #[test]
    fn packflow_config_rejects_unsatisfiable_limits_and_zero_retry() {
        let mut config = test_config();
        config.soft_packs = 0;
        assert!(config.validate().is_err());
        config.soft_packs = config.hard_packs;
        assert!(config.validate().is_err());
        config.soft_packs = 2;
        config.hard_packs = josh_core::cache::GIX_PACK_SLOTS as usize;
        assert!(config.validate().is_err());
        config.hard_packs = 4;
        config.memory_high_mib = 0;
        assert!(config.validate().is_err());
        config.memory_high_mib = 1024;
        config.retry_base = std::time::Duration::ZERO;
        assert!(config.validate().is_err());
    }

    #[test]
    fn mirror_repack_does_not_compete_with_continuous_overlay_compaction() {
        let (fixture, actor) = Fixture::new(false, test_config());
        drop(actor);
        fixture.pack(b"overlay input one");
        fixture.pack(b"overlay input two");

        super::run_repack(fixture._dir.path()).unwrap();

        assert_eq!(fixture.store.packflow_stats().logical_packs, 2);
        assert_eq!(fixture.store.packflow_stats().compaction_attempts, 0);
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
}
