use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, anyhow, ensure};
use gix_features::threading::OwnShared;
use parking_lot::Mutex;

use crate::pack::{PackDescriptor, PackId};

mod storage;
#[cfg(windows)]
mod storage_windows_ext;

use storage::{reconcile, remove_if_present, verify_visible, write_midx, write_replacement};
pub(crate) use storage::{refresh_store, sync_directory};

const MAX_MIDX_PUBLICATION_ATTEMPTS: usize = 4;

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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PackflowStats {
    pub logical_packs: usize,
    pub retired_packs: usize,
    pub compaction_attempts: u64,
    pub compaction_failures: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackState {
    Live,
    Claimed(u64),
    Retired(u64),
    Reclaiming(u64),
}

#[derive(Debug, Clone)]
struct PackRecord {
    descriptor: PackDescriptor,
    generation: u64,
    state: PackState,
}

#[derive(Default)]
struct State {
    packs: BTreeMap<PackId, PackRecord>,
    active_compaction: Option<u64>,
    next_job: u64,
    generation: u64,
    readers: BTreeMap<u64, usize>,
    compaction_attempts: u64,
    compaction_failures: u64,
    startup_error: Option<String>,
}

pub(crate) struct PackRegistry {
    objects_dir: PathBuf,
    state: Mutex<State>,
    pack_installed_hook: Mutex<Option<crate::PackInstalledHook>>,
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
                packs,
                startup_error,
                ..State::default()
            }),
            pack_installed_hook: Mutex::new(None),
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

    pub(crate) fn set_pack_installed_hook(&self, hook: Option<crate::PackInstalledHook>) {
        *self.pack_installed_hook.lock() = hook;
    }

    pub(crate) fn notify_maintenance(&self) {
        let hook = self.pack_installed_hook.lock().clone();
        if let Some(hook) = hook {
            hook.notify();
        }
    }

    pub(crate) fn register_flush(&self, descriptor: PackDescriptor) -> anyhow::Result<()> {
        self.register(descriptor, 0)
    }

    fn register(&self, descriptor: PackDescriptor, generation: u64) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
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
        Ok(())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().generation
    }

    pub(crate) fn stats(&self) -> PackflowStats {
        let state = self.state.lock();
        PackflowStats {
            logical_packs: state
                .packs
                .values()
                .filter(|record| matches!(record.state, PackState::Live | PackState::Claimed(_)))
                .count(),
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
            compaction_attempts: state.compaction_attempts,
            compaction_failures: state.compaction_failures,
        }
    }

    pub(crate) fn pin(self: &Arc<Self>) -> ReaderPin {
        let generation = {
            let mut state = self.state.lock();
            let generation = state.generation;
            *state.readers.entry(generation).or_default() += 1;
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
        let result = self.compact_job(&job, stores, options);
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
                self.release_claim(job.id);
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
        if state.active_compaction.is_some() {
            return Ok(None);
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
        state.active_compaction = Some(id);
        let generation = selected
            .iter()
            .map(|record| record.generation)
            .max()
            .expect("selected inputs")
            .wrapping_add(1);
        Ok(Some(CompactionJob {
            id,
            inputs: selected,
            output_generation: generation,
        }))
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
        let (output, objects) = write_replacement(&descriptors, options)
            .context("compaction replacement pack write failed")?;
        self.register(output.clone(), job.output_generation)?;
        #[cfg(test)]
        self.after_output_installed();

        #[cfg(test)]
        self.fail(FailurePoint::BeforeMidx)?;
        let index_paths = self.midx_snapshot(job, &output.id)?;
        write_midx(&self.objects_dir, &index_paths)?;

        #[cfg(test)]
        self.fail(FailurePoint::BeforeRefresh)?;
        verify_visible(stores, &objects, output.id)?;
        let mut state = self.state.lock();
        Self::check_startup(&state)?;
        Self::verify_claims(&state, job, &output.id)?;
        let retired_generation = state.generation.wrapping_add(1);
        for input in &job.inputs {
            state
                .packs
                .get_mut(&input.descriptor.id)
                .expect("claimed input")
                .state = PackState::Retired(retired_generation);
        }
        state.generation = retired_generation;
        state.active_compaction = None;
        Ok(output)
    }

    fn midx_snapshot(&self, job: &CompactionJob, output: &PackId) -> anyhow::Result<Vec<PathBuf>> {
        let paths = {
            let state = self.state.lock();
            Self::verify_claims(&state, job, output)?;
            state
                .packs
                .values()
                .filter(|record| record.state == PackState::Live)
                .map(|record| record.descriptor.index_path.clone())
                .collect()
        };
        #[cfg(test)]
        self.after_midx_snapshot();
        Ok(paths)
    }

    fn verify_claims(state: &State, job: &CompactionJob, output: &PackId) -> anyhow::Result<()> {
        ensure!(
            state.active_compaction == Some(job.id),
            "compaction job {} is no longer active",
            job.id
        );
        ensure!(
            state.packs.get(output).is_some_and(|record| {
                record.state == PackState::Live && record.descriptor.id == *output
            }),
            "compaction output {output} is not live"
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

    fn release_claim(&self, job: u64) {
        let mut state = self.state.lock();
        for record in state.packs.values_mut() {
            if record.state == PackState::Claimed(job) {
                record.state = PackState::Live;
            }
        }
        if state.active_compaction == Some(job) {
            state.active_compaction = None;
        }
    }

    pub(crate) fn reclaim_retired(&self) -> anyhow::Result<Vec<PackId>> {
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
        }
        Ok(reclaimed)
    }

    #[cfg(test)]
    fn live_ids(&self) -> BTreeSet<PackId> {
        self.state
            .lock()
            .packs
            .values()
            .filter(|record| record.state == PackState::Live)
            .map(|record| record.descriptor.id)
            .collect()
    }
}

struct CompactionJob {
    id: u64,
    inputs: Vec<PackRecord>,
    output_generation: u64,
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

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailurePoint {
    BeforeMidx,
    BeforeRefresh,
}

#[cfg(test)]
#[derive(Default)]
struct TestState {
    failure: Mutex<Option<FailurePoint>>,
    after_output: Mutex<Option<Arc<(Mutex<bool>, parking_lot::Condvar)>>>,
    after_midx: Mutex<Option<Arc<(Mutex<bool>, parking_lot::Condvar)>>>,
    midx_snapshots: Mutex<usize>,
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

    fn pause_after_midx_snapshot(&self) -> Arc<(Mutex<bool>, parking_lot::Condvar)> {
        let pause = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
        *self.test.after_midx.lock() = Some(pause.clone());
        pause
    }

    fn after_midx_snapshot(&self) {
        *self.test.midx_snapshots.lock() += 1;
        let pause = self.test.after_midx.lock().take();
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
