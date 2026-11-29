use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, ensure};
use gix_features::threading::OwnShared;
use gix_hash::ObjectId;
use parking_lot::Mutex;

use crate::pack::{PackDescriptor, PackId};

mod storage;
#[cfg(windows)]
mod storage_windows_ext;

#[cfg(test)]
use storage::write_midx;
use storage::{reconcile, remove_if_present, remove_midx, verify_visible, write_replacement};
pub(crate) use storage::{refresh_store, sync_directory};

#[derive(Debug, Clone, Copy)]
pub struct CompactionOptions {
    pub max_inputs: usize,
    pub max_input_bytes: u64,
    pub max_input_objects: u64,
    pub max_object_bytes: usize,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            max_inputs: 8,
            max_input_bytes: 512 * 1024 * 1024,
            max_input_objects: 1_000_000,
            max_object_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub inputs: Vec<PackId>,
    pub output: Option<PackDescriptor>,
    pub reclaimed: Vec<PackId>,
}

pub const DEFAULT_HARD_PACKS: usize = 128;
pub const DEFAULT_MEMORY_HIGH_BYTES: usize = 1024 * 1024 * 1024;
pub const COMPACTOR_OUTPUT_RESERVE: usize = 1;
const STORE_METADATA_RESERVE: usize = 1;
const MAX_MEMORY_WAITERS: usize = 1024;

#[derive(Debug, Clone)]
pub struct PackflowOptions {
    pub hard_packs: usize,
    pub memory_high_bytes: usize,
    pub admission_timeout: Duration,
    pub maintenance_enabled: bool,
}

impl Default for PackflowOptions {
    fn default() -> Self {
        Self {
            hard_packs: DEFAULT_HARD_PACKS,
            memory_high_bytes: DEFAULT_MEMORY_HIGH_BYTES,
            admission_timeout: Duration::from_secs(60),
            maintenance_enabled: false,
        }
    }
}

impl PackflowOptions {
    pub fn validate(&self, slot_capacity: usize) -> anyhow::Result<()> {
        ensure!(self.hard_packs > 0, "packflow hard limit must be positive");
        ensure!(
            self.memory_high_bytes > 0,
            "packflow memory high-water mark must be positive"
        );
        ensure!(
            !self.admission_timeout.is_zero(),
            "packflow admission timeout must be positive"
        );
        ensure!(
            self.hard_packs
                .saturating_add(COMPACTOR_OUTPUT_RESERVE)
                .saturating_add(STORE_METADATA_RESERVE)
                <= slot_capacity,
            "packflow hard limit {} plus one compactor output and one MIDX slot exceeds gitoxide capacity {slot_capacity}",
            self.hard_packs
        );
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PackflowStats {
    pub logical_packs: usize,
    pub live_packs: usize,
    pub claimed_packs: usize,
    pub retired_packs: usize,
    pub physical_packs: usize,
    pub max_physical_packs: usize,
    pub client_reservations: usize,
    pub hard_pack_waiters: usize,
    pub hard_pack_wait_ms: u64,
    pub memory_waiters: usize,
    pub memory_wait_ms: u64,
    pub retained_objects: usize,
    pub retained_bytes: usize,
    pub overflow_chunk_queued: bool,
    pub overflow_chunk_waiting: bool,
    pub oldest_reader_pin_ms: Option<u64>,
    pub compaction_attempts: u64,
    pub compaction_failures: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackState {
    Live,
    Claimed(u64),
    Output(u64),
    Retired(u64),
    Reclaiming(u64),
}

#[derive(Debug, Clone)]
struct PackRecord {
    descriptor: PackDescriptor,
    generation: u64,
    state: PackState,
}

struct State {
    packs: BTreeMap<PackId, PackRecord>,
    active_compaction: Option<CompactionJob>,
    next_job: u64,
    generation: u64,
    readers: BTreeMap<u64, usize>,
    reader_since: BTreeMap<u64, Instant>,
    compaction_attempts: u64,
    compaction_failures: u64,
    startup_error: Option<String>,
    options: PackflowOptions,
    closed: bool,
    client_reservations: usize,
    hard_pack_waiters: usize,
    hard_pack_wait: Duration,
    max_physical_packs: usize,
    memory_waiters: BTreeMap<u64, Waker>,
    memory_wait: Duration,
    memory_generation: u64,
    next_memory_waiter: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            packs: BTreeMap::new(),
            active_compaction: None,
            next_job: 0,
            generation: 0,
            readers: BTreeMap::new(),
            reader_since: BTreeMap::new(),
            compaction_attempts: 0,
            compaction_failures: 0,
            startup_error: None,
            options: PackflowOptions::default(),
            closed: false,
            client_reservations: 0,
            hard_pack_waiters: 0,
            hard_pack_wait: Duration::ZERO,
            max_physical_packs: 0,
            memory_waiters: BTreeMap::new(),
            memory_wait: Duration::ZERO,
            memory_generation: 0,
            next_memory_waiter: 0,
        }
    }
}

#[derive(Clone)]
pub(crate) struct OverflowRetryHook {
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl OverflowRetryHook {
    pub(crate) fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            notify: Arc::new(notify),
        }
    }

    fn notify(&self) {
        (self.notify)();
    }
}

pub(crate) struct PackRegistry {
    objects_dir: PathBuf,
    state: Mutex<State>,
    visibility: Mutex<()>,
    pack_wait: parking_lot::Condvar,
    pack_installed_hook: Mutex<Option<crate::PackInstalledHook>>,
    overflow_retry_hook: Mutex<Option<OverflowRetryHook>>,
    #[cfg(test)]
    test: TestState,
}

impl PackRegistry {
    pub(crate) fn new(objects_dir: PathBuf) -> Arc<Self> {
        let (packs, startup_error) = match reconcile(&objects_dir) {
            Ok(packs) => (packs, None),
            Err(error) => (BTreeMap::new(), Some(format!("{error:#}"))),
        };
        Arc::new(Self {
            objects_dir,
            state: Mutex::new(State {
                max_physical_packs: packs.len(),
                packs,
                startup_error,
                ..State::default()
            }),
            pack_wait: parking_lot::Condvar::new(),
            visibility: Mutex::new(()),
            pack_installed_hook: Mutex::new(None),
            overflow_retry_hook: Mutex::new(None),
            #[cfg(test)]
            test: TestState::default(),
        })
    }

    fn check_startup(state: &State) -> anyhow::Result<()> {
        if let Some(error) = &state.startup_error {
            Err(anyhow!("pack registry reconciliation failed: {error}"))
        } else {
            Ok(())
        }
    }

    pub(crate) fn configure(
        &self,
        options: PackflowOptions,
        slot_capacity: usize,
    ) -> anyhow::Result<()> {
        options.validate(slot_capacity)?;
        let wakers = {
            let mut state = self.state.lock();
            state.options = options;
            state.closed = false;
            state.memory_generation = state.memory_generation.wrapping_add(1);
            state.memory_waiters.values().cloned().collect::<Vec<_>>()
        };
        for waker in wakers {
            waker.wake();
        }
        self.pack_wait.notify_all();
        self.notify_overflow_retry();
        Ok(())
    }

    pub(crate) fn close(&self) {
        let wakers = {
            let mut state = self.state.lock();
            state.closed = true;
            state.options.maintenance_enabled = false;
            state.memory_waiters.values().cloned().collect::<Vec<_>>()
        };
        for waker in wakers {
            waker.wake();
        }
        self.pack_wait.notify_all();
    }

    pub(crate) fn admission_timeout(&self) -> Duration {
        self.state.lock().options.admission_timeout
    }

    pub(crate) fn memory_pressure(&self, retained_bytes: usize) -> bool {
        retained_bytes >= self.state.lock().options.memory_high_bytes
    }

    pub(crate) fn reserve(self: &Arc<Self>) -> anyhow::Result<PackReservation> {
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        let mut waiting_since: Option<Instant> = None;
        loop {
            if state.packs.len() + state.client_reservations < state.options.hard_packs {
                state.client_reservations += 1;
                if let Some(started) = waiting_since {
                    state.hard_pack_waiters -= 1;
                    state.hard_pack_wait = state.hard_pack_wait.saturating_add(started.elapsed());
                }
                return Ok(PackReservation {
                    registry: self.clone(),
                    active: true,
                });
            }
            if state.closed {
                if let Some(started) = waiting_since {
                    state.hard_pack_waiters -= 1;
                    state.hard_pack_wait = state.hard_pack_wait.saturating_add(started.elapsed());
                }
                return Err(anyhow!(
                    "packflow maintenance is shutting down; pack admission for {} was cancelled at the hard limit",
                    self.objects_dir.display()
                ));
            }
            if !state.options.maintenance_enabled {
                if let Some(started) = waiting_since {
                    state.hard_pack_waiters -= 1;
                    state.hard_pack_wait = state.hard_pack_wait.saturating_add(started.elapsed());
                }
                return Err(anyhow!(
                    "pack hard limit {} reached for {} with continuous packflow disabled; refusing pack production",
                    state.options.hard_packs,
                    self.objects_dir.display()
                ));
            }
            if waiting_since.is_none() {
                state.hard_pack_waiters += 1;
                waiting_since = Some(Instant::now());
            }
            let started = waiting_since.expect("pack wait start");
            let elapsed = started.elapsed();
            if elapsed >= state.options.admission_timeout {
                state.hard_pack_waiters -= 1;
                state.hard_pack_wait = state.hard_pack_wait.saturating_add(elapsed);
                return Err(anyhow!(
                    "timed out after {:?} waiting for pack admission in {} (physical packs {}, reservations {}, limit {}); compaction is stalled or readers are retaining packs",
                    elapsed,
                    self.objects_dir.display(),
                    state.packs.len(),
                    state.client_reservations,
                    state.options.hard_packs
                ));
            }
            log::debug!(
                "waiting for pack admission in {}: physical={}, reservations={}, waiters={}, limit={}",
                self.objects_dir.display(),
                state.packs.len(),
                state.client_reservations,
                state.hard_pack_waiters,
                state.options.hard_packs
            );
            let remaining = state.options.admission_timeout.saturating_sub(elapsed);
            self.pack_wait.wait_for(&mut state, remaining);
        }
    }

    pub(crate) fn try_reserve(self: &Arc<Self>) -> anyhow::Result<Option<PackReservation>> {
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        if state.packs.len() + state.client_reservations < state.options.hard_packs {
            state.client_reservations += 1;
            return Ok(Some(PackReservation {
                registry: self.clone(),
                active: true,
            }));
        }
        if state.closed {
            return Err(anyhow!(
                "packflow maintenance is shutting down; pack admission for {} was cancelled at the hard limit",
                self.objects_dir.display()
            ));
        }
        if !state.options.maintenance_enabled {
            return Err(anyhow!(
                "pack hard limit {} reached for {} with continuous packflow disabled; refusing pack production",
                state.options.hard_packs,
                self.objects_dir.display()
            ));
        }
        Ok(None)
    }

    fn release_reservation(&self) {
        {
            let mut state = self.state.lock();
            assert!(
                state.client_reservations > 0,
                "reservation accounting underflow"
            );
            state.client_reservations -= 1;
        }
        self.pack_wait.notify_all();
        self.notify_overflow_retry();
    }

    fn install_reservation(&self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        {
            let mut state = self.state.lock();
            assert!(
                state.client_reservations > 0,
                "reservation accounting underflow"
            );
            Self::register_locked(&mut state, descriptor, 0)?;
            state.client_reservations -= 1;
        }
        self.pack_wait.notify_all();
        Ok(())
    }

    pub(crate) fn poll_memory_admission(
        &self,
        retained_bytes: usize,
        waiter: &mut Option<u64>,
        started: &mut Option<Instant>,
        observed_generation: &mut u64,
        waker: &Waker,
    ) -> Poll<anyhow::Result<()>> {
        let mut state = self.state.lock();
        if *observed_generation != state.memory_generation {
            *observed_generation = state.memory_generation;
            waker.wake_by_ref();
        }
        if retained_bytes < state.options.memory_high_bytes {
            if let Some(id) = waiter.take() {
                state.memory_waiters.remove(&id);
                state.memory_wait = state
                    .memory_wait
                    .saturating_add(started.take().expect("memory wait start").elapsed());
            }
            return Poll::Ready(Ok(()));
        }
        if state.closed {
            if let Some(id) = waiter.take() {
                state.memory_waiters.remove(&id);
            }
            return Poll::Ready(Err(anyhow!(
                "packflow maintenance is shutting down; memory admission for {} was cancelled",
                self.objects_dir.display()
            )));
        }
        if !state.options.maintenance_enabled && state.packs.len() >= state.options.hard_packs {
            return Poll::Ready(Err(anyhow!(
                "memory high-water mark reached in {} while the pack hard limit is closed with continuous packflow disabled",
                self.objects_dir.display()
            )));
        }
        if waiter.is_none() && state.memory_waiters.len() >= MAX_MEMORY_WAITERS {
            return Poll::Ready(Err(anyhow!(
                "memory admission queue is full in {} ({} waiters)",
                self.objects_dir.display(),
                MAX_MEMORY_WAITERS
            )));
        }
        let id = *waiter.get_or_insert_with(|| {
            state.next_memory_waiter = state.next_memory_waiter.wrapping_add(1);
            state.next_memory_waiter
        });
        started.get_or_insert_with(Instant::now);
        state.memory_waiters.insert(id, waker.clone());
        Poll::Pending
    }

    pub(crate) fn cancel_memory_admission(&self, waiter: Option<u64>, started: Option<Instant>) {
        if waiter.is_none() && started.is_none() {
            return;
        }
        let mut state = self.state.lock();
        if let Some(id) = waiter {
            state.memory_waiters.remove(&id);
        }
        if let Some(started) = started {
            state.memory_wait = state.memory_wait.saturating_add(started.elapsed());
        }
    }

    pub(crate) fn memory_changed(&self) {
        let wakers = {
            let mut state = self.state.lock();
            state.memory_generation = state.memory_generation.wrapping_add(1);
            state.memory_waiters.values().cloned().collect::<Vec<_>>()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn set_pack_installed_hook(&self, hook: Option<crate::PackInstalledHook>) {
        *self.pack_installed_hook.lock() = hook;
    }

    pub(crate) fn set_overflow_retry_hook(&self, hook: Option<OverflowRetryHook>) {
        *self.overflow_retry_hook.lock() = hook;
    }

    fn notify_overflow_retry(&self) {
        let hook = self.overflow_retry_hook.lock().clone();
        if let Some(hook) = hook {
            hook.notify();
        }
    }

    pub(crate) fn notify_maintenance(&self) {
        let hook = self.pack_installed_hook.lock().clone();
        if let Some(hook) = hook {
            hook.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn register_flush(&self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        Self::register_locked(&mut state, descriptor, 0)
    }

    fn register_locked(
        state: &mut State,
        descriptor: PackDescriptor,
        generation: u64,
    ) -> anyhow::Result<()> {
        match state.packs.get_mut(&descriptor.id) {
            Some(record) => {
                ensure!(
                    record.descriptor.pack_path == descriptor.pack_path
                        && record.descriptor.index_path == descriptor.index_path,
                    "pack id {} changed paths",
                    descriptor.id
                );
                ensure!(
                    !matches!(record.state, PackState::Reclaiming(_)),
                    "pack {} is being reclaimed",
                    descriptor.id
                );
                record.descriptor = descriptor;
                if matches!(record.state, PackState::Retired(_)) {
                    record.state = PackState::Live;
                    record.generation = generation;
                }
            }
            None => {
                state.packs.insert(
                    descriptor.id,
                    PackRecord {
                        descriptor,
                        generation,
                        state: PackState::Live,
                    },
                );
            }
        }
        state.max_physical_packs = state.max_physical_packs.max(state.packs.len());
        Ok(())
    }

    pub(crate) fn visibility_lock(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.visibility.lock()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().generation
    }

    pub(crate) fn stats(&self) -> PackflowStats {
        let state = self.state.lock();
        let live_packs = state
            .packs
            .values()
            .filter(|record| record.state == PackState::Live)
            .count();
        let claimed_packs = state
            .packs
            .values()
            .filter(|record| matches!(record.state, PackState::Claimed(_)))
            .count();
        PackflowStats {
            logical_packs: live_packs + claimed_packs,
            live_packs,
            claimed_packs,
            retired_packs: state
                .packs
                .values()
                .filter(|record| {
                    matches!(
                        record.state,
                        PackState::Retired(_) | PackState::Reclaiming(_)
                    )
                })
                .count(),
            physical_packs: state.packs.len(),
            max_physical_packs: state.max_physical_packs,
            client_reservations: state.client_reservations,
            hard_pack_waiters: state.hard_pack_waiters,
            hard_pack_wait_ms: duration_millis(state.hard_pack_wait),
            memory_waiters: state.memory_waiters.len(),
            memory_wait_ms: duration_millis(state.memory_wait),
            oldest_reader_pin_ms: state
                .reader_since
                .values()
                .map(|since| duration_millis(since.elapsed()))
                .max(),
            compaction_attempts: state.compaction_attempts,
            compaction_failures: state.compaction_failures,
            ..PackflowStats::default()
        }
    }

    pub(crate) fn pin(self: &Arc<Self>) -> ReaderPin {
        let generation = {
            let mut state = self.state.lock();
            let generation = state.generation;
            *state.readers.entry(generation).or_default() += 1;
            state
                .reader_since
                .entry(generation)
                .or_insert_with(Instant::now);
            generation
        };
        ReaderPin {
            registry: self.clone(),
            generation,
        }
    }

    fn release_pin(&self, generation: u64) {
        let reclaimable = {
            let mut state = self.state.lock();
            let count = state
                .readers
                .get_mut(&generation)
                .expect("reader generation must be pinned");
            *count -= 1;
            if *count == 0 {
                state.readers.remove(&generation);
                state.reader_since.remove(&generation);
                state.packs.values().any(|record| {
                    if let PackState::Retired(retired_generation) = record.state {
                        generation < retired_generation
                            && !state
                                .readers
                                .keys()
                                .any(|reader| *reader < retired_generation)
                    } else {
                        false
                    }
                })
            } else {
                false
            }
        };
        if reclaimable {
            self.notify_maintenance();
        }
    }

    pub(crate) fn compact(
        self: &Arc<Self>,
        stores: &[OwnShared<gix_odb::Store>],
        options: CompactionOptions,
    ) -> anyhow::Result<CompactionOutcome> {
        let Some(job) = self.claim(options)? else {
            return Ok(CompactionOutcome {
                inputs: Vec::new(),
                output: None,
                reclaimed: self.reclaim_retired()?,
            });
        };
        let inputs = job
            .inputs
            .iter()
            .map(|record| record.descriptor.id)
            .collect();
        self.state.lock().compaction_attempts += 1;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.compact_job(&job, stores, options)
        }));
        let result = match result {
            Ok(result) => result,
            Err(payload) => {
                self.finish_failed_compaction(job.id);
                self.state.lock().compaction_failures += 1;
                std::panic::resume_unwind(payload)
            }
        };
        match result {
            Ok(output) => {
                let reclaimed = self.reclaim_retired()?;
                Ok(CompactionOutcome {
                    inputs,
                    output: Some(output),
                    reclaimed,
                })
            }
            Err(error) => {
                self.finish_failed_compaction(job.id);
                self.state.lock().compaction_failures += 1;
                Err(error)
            }
        }
    }

    fn claim(&self, options: CompactionOptions) -> anyhow::Result<Option<CompactionJob>> {
        ensure!(
            options.max_inputs >= 2,
            "compaction needs at least two inputs"
        );
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        if let Some(job) = state.active_compaction.as_mut() {
            if job.running {
                return Ok(None);
            }
            job.running = true;
            return Ok(Some(job.clone()));
        }
        if state.packs.len() >= state.options.hard_packs + COMPACTOR_OUTPUT_RESERVE {
            let candidates = state
                .packs
                .values()
                .filter(|record| record.state == PackState::Live)
                .cloned()
                .collect();
            drop(state);
            return self.claim_installed_replacement(candidates);
        }

        let mut generations: BTreeSet<u64> = state
            .packs
            .values()
            .filter(|record| record.state == PackState::Live)
            .map(|record| record.generation)
            .collect();
        let mut selected = Vec::new();
        for generation in std::mem::take(&mut generations) {
            let mut candidates: Vec<_> = state
                .packs
                .values()
                .filter(|record| record.state == PackState::Live && record.generation == generation)
                .cloned()
                .collect();
            candidates.sort_by_key(|record| (record.descriptor.bytes, record.descriptor.id));
            let mut bytes = 0u64;
            let mut objects = 0u64;
            for record in candidates {
                if selected.len() == options.max_inputs
                    || bytes.saturating_add(record.descriptor.bytes) > options.max_input_bytes
                    || objects.saturating_add(record.descriptor.objects) > options.max_input_objects
                {
                    continue;
                }
                bytes += record.descriptor.bytes;
                objects += record.descriptor.objects;
                selected.push(record);
            }
            if selected.len() >= 2 {
                break;
            }
            selected.clear();
        }
        if selected.len() < 2 {
            let mut candidates: Vec<_> = state
                .packs
                .values()
                .filter(|record| record.state == PackState::Live)
                .cloned()
                .collect();
            candidates.sort_by_key(|record| {
                (
                    record.generation,
                    record.descriptor.bytes,
                    record.descriptor.id,
                )
            });
            let mut bytes = 0u64;
            let mut objects = 0u64;
            for record in candidates {
                if selected.len() == options.max_inputs
                    || bytes.saturating_add(record.descriptor.bytes) > options.max_input_bytes
                    || objects.saturating_add(record.descriptor.objects) > options.max_input_objects
                {
                    continue;
                }
                bytes += record.descriptor.bytes;
                objects += record.descriptor.objects;
                selected.push(record);
            }
        }
        if selected.len() < 2 {
            return Ok(None);
        }

        state.next_job = state.next_job.wrapping_add(1);
        let id = state.next_job;
        for record in &selected {
            state
                .packs
                .get_mut(&record.descriptor.id)
                .expect("selected pack")
                .state = PackState::Claimed(id);
        }
        let generation = selected
            .iter()
            .map(|record| record.generation)
            .max()
            .expect("selected inputs")
            .wrapping_add(1);
        let job = CompactionJob {
            id,
            inputs: selected,
            output_generation: generation,
            output: None,
            running: true,
        };
        state.active_compaction = Some(job.clone());
        Ok(Some(job))
    }

    fn claim_installed_replacement(
        &self,
        candidates: Vec<PackRecord>,
    ) -> anyhow::Result<Option<CompactionJob>> {
        let object_sets = candidates
            .iter()
            .map(|record| {
                let index =
                    gix_pack::index::File::at(&record.descriptor.index_path, gix_hash::Kind::Sha1)
                        .with_context(|| {
                            format!(
                                "opening possible compaction output {}",
                                record.descriptor.id
                            )
                        })?;
                Ok::<_, anyhow::Error>(index.iter().map(|entry| entry.oid).collect::<BTreeSet<_>>())
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut selected = None;
        for (output_index, output_objects) in object_sets.iter().enumerate() {
            let mut inputs = Vec::new();
            let mut union = BTreeSet::new();
            for (input_index, input_objects) in object_sets.iter().enumerate() {
                if input_index != output_index && input_objects.is_subset(output_objects) {
                    inputs.push(candidates[input_index].clone());
                    union.extend(input_objects.iter().copied());
                }
            }
            if inputs.len() >= 2 && union == *output_objects {
                selected = Some((
                    candidates[output_index].clone(),
                    inputs,
                    output_objects.clone(),
                ));
                break;
            }
        }
        let Some((output, inputs, objects)) = selected else {
            return Ok(None);
        };

        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        if state.active_compaction.is_some() {
            return Ok(None);
        }
        for record in inputs.iter().chain(std::iter::once(&output)) {
            ensure!(
                state
                    .packs
                    .get(&record.descriptor.id)
                    .is_some_and(|current| {
                        current.state == PackState::Live && current.descriptor == record.descriptor
                    }),
                "installed replacement candidate {} changed during compaction claim",
                record.descriptor.id
            );
        }
        state.next_job = state.next_job.wrapping_add(1);
        let id = state.next_job;
        let output_generation = inputs
            .iter()
            .map(|record| record.generation)
            .max()
            .expect("selected inputs")
            .wrapping_add(1);
        for record in &inputs {
            state
                .packs
                .get_mut(&record.descriptor.id)
                .expect("selected input")
                .state = PackState::Claimed(id);
        }
        {
            let record = state.packs.get_mut(&output.descriptor.id).expect("output");
            record.state = PackState::Output(id);
            record.generation = output_generation;
        }
        let job = CompactionJob {
            id,
            inputs,
            output_generation,
            output: Some(PendingCompactionOutput {
                descriptor: output.descriptor,
                objects,
            }),
            running: true,
        };
        state.active_compaction = Some(job.clone());
        Ok(Some(job))
    }

    fn compact_job(
        &self,
        job: &CompactionJob,
        stores: &[OwnShared<gix_odb::Store>],
        options: CompactionOptions,
    ) -> anyhow::Result<PackDescriptor> {
        let descriptors: Vec<_> = job
            .inputs
            .iter()
            .map(|record| record.descriptor.clone())
            .collect();
        let (output, objects) = match &job.output {
            Some(output) => (output.descriptor.clone(), output.objects.clone()),
            None => {
                let (output, objects) = write_replacement(&descriptors, options)
                    .context("compaction replacement pack write failed")?;
                {
                    let _visibility = self.visibility.lock();
                    self.register_output(job, output.clone(), objects.clone())?;
                }
                (output, objects)
            }
        };
        #[cfg(test)]
        self.after_output_installed();

        let _visibility = self.visibility.lock();
        #[cfg(test)]
        self.panic(FailurePoint::PanicAfterOutput);
        #[cfg(test)]
        self.fail(FailurePoint::BeforePublication)?;
        self.publication_snapshot(job, &output.id)?;
        #[cfg(test)]
        let _visibility = {
            drop(_visibility);
            self.before_publication();
            self.visibility.lock()
        };
        // Inputs, output, and concurrent arrivals all have individual indices. Removing the MIDX
        // publishes that pack/index-only generation without invalidating an older pinned MIDX view.
        remove_midx(&self.objects_dir)?;

        #[cfg(test)]
        self.fail(FailurePoint::BeforeRefresh)?;
        verify_visible(stores, &objects, output.id)?;
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        Self::verify_claims(&state, job, &output.id)?;
        let retired_generation = state.generation.wrapping_add(1);
        state
            .packs
            .get_mut(&output.id)
            .expect("compaction output")
            .state = PackState::Live;
        for input in &job.inputs {
            state
                .packs
                .get_mut(&input.descriptor.id)
                .expect("claimed input")
                .state = PackState::Retired(retired_generation);
        }
        state.generation = retired_generation;
        state.active_compaction = None;
        drop(state);
        self.pack_wait.notify_all();
        Ok(output)
    }

    fn register_output(
        &self,
        job: &CompactionJob,
        descriptor: PackDescriptor,
        objects: BTreeSet<ObjectId>,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        ensure!(
            state
                .active_compaction
                .as_ref()
                .is_some_and(|active| active.id == job.id && active.running),
            "compaction job {} is no longer running",
            job.id
        );
        Self::register_locked(&mut state, descriptor.clone(), job.output_generation)?;
        state
            .packs
            .get_mut(&descriptor.id)
            .expect("registered compaction output")
            .state = PackState::Output(job.id);
        state
            .active_compaction
            .as_mut()
            .expect("running compaction")
            .output = Some(PendingCompactionOutput {
            descriptor,
            objects,
        });
        Ok(())
    }

    fn publication_snapshot(&self, job: &CompactionJob, output: &PackId) -> anyhow::Result<()> {
        let state = self.state.lock();
        Self::verify_claims(&state, job, output)
    }

    fn verify_claims(state: &State, job: &CompactionJob, output: &PackId) -> anyhow::Result<()> {
        ensure!(
            state
                .active_compaction
                .as_ref()
                .is_some_and(|active| active.id == job.id),
            "compaction job {} is no longer active",
            job.id
        );
        ensure!(
            state.packs.get(output).is_some_and(|record| {
                record.state == PackState::Output(job.id) && record.descriptor.id == *output
            }),
            "compaction output {output} is not owned by job {}",
            job.id
        );
        for input in &job.inputs {
            ensure!(
                state
                    .packs
                    .get(&input.descriptor.id)
                    .is_some_and(|record| record.state == PackState::Claimed(job.id)),
                "compaction input {} is no longer owned by job {}",
                input.descriptor.id,
                job.id
            );
        }
        for record in state.packs.values() {
            if let PackState::Claimed(owner) = record.state {
                ensure!(
                    owner == job.id,
                    "another compaction owns pack {}",
                    record.descriptor.id
                );
            }
        }
        Ok(())
    }

    fn finish_failed_compaction(&self, job: u64) {
        let mut state = self.state.lock();
        let Some(active) = state.active_compaction.as_mut() else {
            return;
        };
        if active.id != job {
            return;
        }
        if active.output.is_some() {
            active.running = false;
            return;
        }
        for record in state.packs.values_mut() {
            if record.state == PackState::Claimed(job) {
                record.state = PackState::Live;
            }
        }
        state.active_compaction = None;
    }

    pub(crate) fn reclaim_retired(&self) -> anyhow::Result<Vec<PackId>> {
        let _visibility = self.visibility.lock();
        let candidates = {
            let state = self.state.lock();
            state
                .packs
                .values()
                .filter(|record| {
                    if let PackState::Retired(generation) = record.state {
                        !state.readers.keys().any(|reader| *reader < generation)
                    } else {
                        false
                    }
                })
                .map(|record| record.descriptor.clone())
                .collect::<Vec<_>>()
        };
        let mut reclaimed = Vec::new();
        for descriptor in candidates {
            let retired_generation = {
                let mut state = self.state.lock();
                let generation = {
                    let Some(record) = state.packs.get(&descriptor.id) else {
                        continue;
                    };
                    let PackState::Retired(generation) = record.state else {
                        continue;
                    };
                    generation
                };
                if state.readers.keys().any(|reader| *reader < generation) {
                    continue;
                }
                state
                    .packs
                    .get_mut(&descriptor.id)
                    .expect("retired pack")
                    .state = PackState::Reclaiming(generation);
                generation
            };
            let result = remove_if_present(&descriptor.index_path)
                .and_then(|()| remove_if_present(&descriptor.pack_path));
            let mut state = self.state.lock();
            if let Err(error) = result {
                if let Some(record) = state.packs.get_mut(&descriptor.id)
                    && record.state == PackState::Reclaiming(retired_generation)
                {
                    record.state = PackState::Retired(retired_generation);
                }
                return Err(error);
            }
            if state
                .packs
                .get(&descriptor.id)
                .is_some_and(|record| record.state == PackState::Reclaiming(retired_generation))
            {
                state.packs.remove(&descriptor.id);
                reclaimed.push(descriptor.id);
            }
            drop(state);
            self.pack_wait.notify_all();
            self.notify_overflow_retry();
        }
        Ok(reclaimed)
    }
}

#[derive(Debug)]
pub(crate) struct PackAdmissionBlocked;

impl std::fmt::Display for PackAdmissionBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("pack admission is at the hard limit")
    }
}

impl std::error::Error for PackAdmissionBlocked {}

pub(crate) struct PackReservation {
    registry: Arc<PackRegistry>,
    active: bool,
}

impl PackReservation {
    pub(crate) fn installed(mut self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        self.registry.install_reservation(descriptor)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for PackReservation {
    fn drop(&mut self) {
        if self.active {
            self.registry.release_reservation();
        }
    }
}

#[derive(Clone)]
struct PendingCompactionOutput {
    descriptor: PackDescriptor,
    objects: BTreeSet<ObjectId>,
}

#[derive(Clone)]
struct CompactionJob {
    id: u64,
    inputs: Vec<PackRecord>,
    output_generation: u64,
    output: Option<PendingCompactionOutput>,
    running: bool,
}

pub struct ReaderPin {
    registry: Arc<PackRegistry>,
    generation: u64,
}

impl ReaderPin {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for ReaderPin {
    fn drop(&mut self) {
        self.registry.release_pin(self.generation);
    }
}

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailurePoint {
    PanicAfterOutput,
    BeforePublication,
    BeforeRefresh,
}

#[cfg(test)]
#[derive(Default)]
struct TestState {
    failure: Mutex<Option<FailurePoint>>,
    after_output: Mutex<Option<Arc<(Mutex<bool>, parking_lot::Condvar)>>>,
    before_publication: Mutex<Option<Arc<(Mutex<bool>, parking_lot::Condvar)>>>,
    publication_snapshots: Mutex<usize>,
}

#[cfg(test)]
impl PackRegistry {
    fn fail_after_output(&self, failure: FailurePoint) {
        *self.test.failure.lock() = Some(failure);
    }

    fn fail(&self, point: FailurePoint) -> anyhow::Result<()> {
        let mut failure = self.test.failure.lock();
        if *failure == Some(point) {
            *failure = None;
            Err(anyhow!("injected compaction failure at {point:?}"))
        } else {
            Ok(())
        }
    }

    fn panic(&self, point: FailurePoint) {
        let mut failure = self.test.failure.lock();
        if *failure == Some(point) {
            *failure = None;
            panic!("injected compaction panic at {point:?}");
        }
    }

    fn pause_after_output(&self) -> Arc<(Mutex<bool>, parking_lot::Condvar)> {
        let pause = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
        *self.test.after_output.lock() = Some(pause.clone());
        pause
    }

    fn after_output_installed(&self) {
        let pause = self.test.after_output.lock().take();
        if let Some(pause) = pause {
            let (entered, condition) = &*pause;
            let mut entered = entered.lock();
            *entered = true;
            condition.notify_all();
            while *entered {
                condition.wait(&mut entered);
            }
        }
    }

    fn pause_before_publication(&self) -> Arc<(Mutex<bool>, parking_lot::Condvar)> {
        let pause = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
        *self.test.before_publication.lock() = Some(pause.clone());
        pause
    }

    fn before_publication(&self) {
        *self.test.publication_snapshots.lock() += 1;
        let pause = self.test.before_publication.lock().take();
        if let Some(pause) = pause {
            let (entered, condition) = &*pause;
            let mut entered = entered.lock();
            *entered = true;
            condition.notify_all();
            while *entered {
                condition.wait(&mut entered);
            }
        }
    }
}

#[cfg(test)]
mod tests;
