use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use super::*;
use crate::MemOdb;
use crate::pack::PackWriteOutcome;
use gix_hash::ObjectId;

struct Fixture {
    _dir: tempfile::TempDir,
    repo: gix::Repository,
    store: Arc<MemOdb>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let store = MemOdb::new(None, repo.objects.store());
        Self {
            _dir: dir,
            repo,
            store,
        }
    }

    fn pack(&self, contents: &[&[u8]]) -> PackDescriptor {
        for content in contents {
            self.store.write(gix_object::Kind::Blob, content);
        }
        match self.store.pack_to_disk().unwrap() {
            PackWriteOutcome::Installed(pack) => pack,
            PackWriteOutcome::NoNewObjects => panic!("expected a pack"),
        }
    }

    fn read(&self, oid: ObjectId) -> Vec<u8> {
        self.repo.find_object(oid).unwrap().data.to_vec()
    }

    fn configure(&self, hard_packs: usize, maintenance_enabled: bool, timeout: Duration) {
        self.store
            .configure_packflow(
                PackflowOptions {
                    hard_packs,
                    memory_high_bytes: 1024 * 1024,
                    admission_timeout: timeout,
                    maintenance_enabled,
                },
                32,
            )
            .unwrap();
    }

    fn wait_for(&self, predicate: impl Fn(PackflowStats) -> bool) -> PackflowStats {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let stats = self.store.packflow_stats();
            if predicate(stats) {
                return stats;
            }
            assert!(
                Instant::now() < deadline,
                "packflow condition timed out: {stats:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn pack_objects(pack: &PackDescriptor) -> BTreeMap<ObjectId, Vec<u8>> {
    let bundle = gix_pack::Bundle::at(&pack.index_path, gix_hash::Kind::Sha1).unwrap();
    let mut objects = BTreeMap::new();
    let mut buffer = Vec::new();
    let mut inflate = gix_zlib::Inflate::default();
    let mut cache = gix_pack::cache::Never;
    for entry in 0..bundle.index.num_objects() {
        let oid = bundle.index.oid_at_index(entry).to_owned();
        let (object, _) = bundle
            .get_object_by_index(entry, &mut buffer, &mut inflate, &mut cache)
            .unwrap();
        objects.insert(oid, object.data.to_vec());
    }
    objects
}

#[test]
fn concurrent_flush_survives_midx_removal() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"unreachable first"]);
    let second = fixture.pack(&[b"pending second", b"pending second tree-ish"]);
    let mut expected = pack_objects(&first);
    expected.extend(pack_objects(&second));
    write_midx(
        fixture.repo.objects.store().path(),
        &[first.index_path.clone(), second.index_path.clone()],
    )
    .unwrap();
    assert_eq!(
        fixture.read(*expected.keys().next().unwrap()),
        b"unreachable first"
    );

    let pause = fixture.store.packs.pause_after_output();
    let compactor = {
        let store = fixture.store.clone();
        std::thread::spawn(move || store.compact().unwrap())
    };
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        while !*entered {
            condition.wait(&mut entered);
        }
    }
    let arrival = fixture.pack(&[b"concurrent arrival"]);
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        *entered = false;
        condition.notify_all();
    }
    let outcome = compactor.join().unwrap();
    let output = outcome.output.unwrap();

    assert_eq!(outcome.inputs, vec![first.id, second.id]);
    assert_eq!(outcome.reclaimed, vec![first.id, second.id]);
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    assert!(arrival.pack_path.exists());
    assert!(output.pack_path.exists());
    assert_eq!(pack_objects(&output), expected);

    assert!(
        !fixture
            .repo
            .objects
            .store()
            .path()
            .join("pack/multi-pack-index")
            .exists()
    );
    for (oid, data) in expected {
        assert_eq!(fixture.read(oid), data);
    }
    assert_eq!(
        fixture.read(*pack_objects(&arrival).keys().next().unwrap()),
        b"concurrent arrival"
    );
}

#[test]
fn arrival_during_publication_survives_pack_index_only_compaction() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"first snapshot input"]);
    let second = fixture.pack(&[b"second snapshot input"]);
    let pause = fixture.store.packs.pause_before_publication();
    let compactor = {
        let store = fixture.store.clone();
        std::thread::spawn(move || store.compact().unwrap())
    };
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        while !*entered {
            condition.wait(&mut entered);
        }
    }
    let arrival = fixture.pack(&[b"during publication"]);
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        *entered = false;
        condition.notify_all();
    }
    let outcome = compactor.join().unwrap();
    let output = outcome.output.unwrap();

    assert_eq!(*fixture.store.packs.test.publication_snapshots.lock(), 1);
    assert_eq!(outcome.inputs, vec![first.id, second.id]);
    assert!(arrival.pack_path.exists());
    assert!(arrival.index_path.exists());
    assert!(output.pack_path.exists());
    assert!(
        !fixture
            .repo
            .objects
            .store()
            .path()
            .join("pack/multi-pack-index")
            .exists()
    );
    assert_eq!(
        fixture.read(*pack_objects(&arrival).keys().next().unwrap()),
        b"during publication"
    );
}

#[test]
fn failures_after_output_install_resume_at_the_hard_limit() {
    for failure in [FailurePoint::BeforePublication, FailurePoint::BeforeRefresh] {
        let fixture = Fixture::new();
        fixture.configure(2, true, Duration::from_secs(5));
        let first = fixture.pack(&[b"first retained input"]);
        let second = fixture.pack(&[b"second retained input"]);
        let expected: BTreeSet<_> = pack_objects(&first)
            .into_keys()
            .chain(pack_objects(&second).into_keys())
            .collect();
        fixture.store.packs.fail_after_output(failure);

        let error = fixture.store.compact().unwrap_err();
        assert!(error.to_string().contains("injected compaction failure"));
        assert!(first.pack_path.exists());
        assert!(second.pack_path.exists());
        let stalled = fixture.store.packflow_stats();
        assert_eq!(stalled.physical_packs, 3);
        assert_eq!(stalled.logical_packs, 2);
        assert_eq!(stalled.claimed_packs, 2);
        assert_eq!(stalled.live_packs, 0);
        for oid in expected {
            assert!(!fixture.read(oid).is_empty());
        }

        let outcome = fixture.store.compact().unwrap();
        assert_eq!(outcome.inputs, vec![first.id, second.id]);
        assert!(!first.pack_path.exists());
        assert!(!second.pack_path.exists());
        assert!(outcome.output.unwrap().pack_path.exists());
    }
}

#[test]
fn panic_after_output_install_leaves_a_retryable_job() {
    let fixture = Fixture::new();
    fixture.configure(2, true, Duration::from_secs(5));
    fixture.pack(&[b"panic input one"]);
    fixture.pack(&[b"panic input two"]);
    fixture
        .store
        .packs
        .fail_after_output(FailurePoint::PanicAfterOutput);

    let store = fixture.store.clone();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || store.compact())).is_err()
    );
    let stalled = fixture.store.packflow_stats();
    assert_eq!(stalled.physical_packs, 3);
    assert_eq!(stalled.claimed_packs, 2);
    assert_eq!(stalled.compaction_failures, 1);

    let outcome = fixture.store.compact().unwrap();
    assert!(outcome.output.is_some());
    assert_eq!(fixture.store.packflow_stats().physical_packs, 1);
}

#[test]
fn old_external_reader_pins_inputs_until_it_exits() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"old reader object"]);
    let second = fixture.pack(&[b"other input"]);
    let oid = *pack_objects(&first).keys().next().unwrap();
    write_midx(
        fixture.repo.objects.store().path(),
        &[first.index_path.clone(), second.index_path.clone()],
    )
    .unwrap();

    let pin = fixture.store.reader_pin();
    let mut child = BatchReader::spawn(fixture.repo.path());
    assert_eq!(child.read(oid), b"old reader object");
    let outcome = fixture.store.compact().unwrap();
    assert!(outcome.reclaimed.is_empty());
    assert!(first.pack_path.exists());
    assert!(second.pack_path.exists());
    assert_eq!(child.read(oid), b"old reader object");

    let new_pin = fixture.store.reader_pin();
    drop(pin);
    child.exit();
    let mut reclaimed = fixture.store.packs.reclaim_retired().unwrap();
    reclaimed.sort();
    let mut expected = vec![first.id, second.id];
    expected.sort();
    assert_eq!(reclaimed, expected);
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    assert_eq!(fixture.read(oid), b"old reader object");
    drop(new_pin);
}

#[test]
fn midx_replacement_installs_over_a_mapped_midx() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"mapped midx first"]);
    let second = fixture.pack(&[b"mapped midx second"]);
    let objects_dir = fixture.repo.objects.store().path().to_path_buf();
    write_midx(&objects_dir, &[first.index_path.clone()]).unwrap();

    let first_oid = *pack_objects(&first).keys().next().unwrap();
    // Load the first MIDX through gix so its mapping is alive during the replacement.
    assert_eq!(fixture.read(first_oid), b"mapped midx first");

    write_midx(
        &objects_dir,
        &[first.index_path.clone(), second.index_path.clone()],
    )
    .unwrap();

    assert!(
        fixture
            .repo
            .objects
            .store()
            .path()
            .join("pack/multi-pack-index")
            .exists()
    );
    assert_eq!(fixture.read(first_oid), b"mapped midx first");
    let second_oid = *pack_objects(&second).keys().next().unwrap();
    assert_eq!(fixture.read(second_oid), b"mapped midx second");
}

#[test]
fn mirror_only_objects_are_not_needed_or_copied() {
    let mirror_dir = tempfile::tempdir().unwrap();
    let mirror = gix::init(mirror_dir.path()).unwrap();
    let mirror_store = MemOdb::new(None, mirror.objects.store());
    let mirror_oid = mirror_store.write(gix_object::Kind::Blob, b"mirror only");
    mirror_store.pack_to_disk().unwrap();

    let fixture = Fixture::new();
    fixture.pack(&[b"overlay one"]);
    fixture.pack(&[b"overlay two"]);
    drop(mirror);
    drop(mirror_store);
    std::fs::remove_dir_all(mirror_dir.path()).unwrap();

    let output = fixture.store.compact().unwrap().output.unwrap();
    assert!(!pack_objects(&output).contains_key(&mirror_oid));
}

#[test]
fn startup_reconciliation_adopts_installed_packs() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"reconciled one"]);
    let second = fixture.pack(&[b"reconciled two"]);
    let attached = MemOdb::new(None, fixture.repo.objects.store());
    let output = attached.compact().unwrap().output.unwrap();
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    assert_eq!(pack_objects(&output).len(), 2);
}

#[test]
fn startup_adopts_installed_replacement_without_extra_headroom() {
    let fixture = Fixture::new();
    fixture.configure(2, true, Duration::from_secs(5));
    let first = fixture.pack(&[b"restart input one"]);
    let second = fixture.pack(&[b"restart input two"]);
    let expected: BTreeMap<_, _> = pack_objects(&first)
        .into_iter()
        .chain(pack_objects(&second))
        .collect();
    fixture
        .store
        .packs
        .fail_after_output(FailurePoint::BeforeRefresh);
    assert!(fixture.store.compact().is_err());
    assert_eq!(fixture.store.packflow_stats().physical_packs, 3);
    drop(fixture.store);

    let restarted = MemOdb::new(None, fixture.repo.objects.store());
    restarted
        .configure_packflow(
            PackflowOptions {
                hard_packs: 2,
                memory_high_bytes: 1024 * 1024,
                admission_timeout: Duration::from_secs(5),
                maintenance_enabled: true,
            },
            32,
        )
        .unwrap();
    let outcome = restarted.compact().unwrap();
    assert_eq!(outcome.inputs.len(), 2);
    assert_eq!(outcome.output.unwrap().objects, 2);
    assert_eq!(restarted.packflow_stats().physical_packs, 1);
    assert_eq!(restarted.packflow_stats().max_physical_packs, 3);
    for (oid, data) in expected {
        assert_eq!(fixture.repo.find_object(oid).unwrap().data, data);
    }
}

#[test]
fn refresh_is_forced_before_inputs_are_reclaimed() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"refresh one"]);
    fixture.pack(&[b"refresh two"]);
    let oid = *pack_objects(&first).keys().next().unwrap();
    assert_eq!(fixture.read(oid), b"refresh one");
    let before = fixture.repo.objects.store().metrics().num_refreshes;

    fixture.store.compact().unwrap();

    let after = fixture.repo.objects.store().metrics().num_refreshes;
    assert!(
        after > before,
        "compaction did not refresh the attached store"
    );
    assert_eq!(fixture.read(oid), b"refresh one");
}

#[test]
fn refresh_failure_retains_inputs_and_buffered_objects() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"refresh failure one"]);
    let second = fixture.pack(&[b"refresh failure two"]);
    let buffered = fixture
        .store
        .write(gix_object::Kind::Blob, b"still buffered");
    let options =
        gix::open::Options::isolated().object_store_slots(gix::odb::store::init::Slots::Given(1));
    let constrained = gix::ThreadSafeRepository::open_opts(fixture.repo.path(), options).unwrap();
    fixture.store.attach_disk_store(constrained.objects.clone());

    let error = fixture.store.compact().unwrap_err();
    assert!(format!("{error:#}").contains("slotmap turned out to be too small"));
    assert!(first.pack_path.exists());
    assert!(second.pack_path.exists());
    let stalled = fixture.store.packflow_stats();
    assert_eq!(stalled.claimed_packs, 2);
    assert_eq!(stalled.logical_packs, 2);
    assert!(fixture.store.contains(&buffered));
}

#[test]
fn duplicate_input_objects_are_written_once() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"duplicate"]);
    let mut entries = Vec::new();
    for data in [b"duplicate".as_slice(), b"unique".as_slice()] {
        let oid =
            gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, data).unwrap();
        entries.push(
            gix_pack::data::output::Entry::from_data(
                &gix_pack::data::output::Count::from_data(oid, None),
                &gix_object::Data::new(data, gix_object::Kind::Blob, gix_hash::Kind::Sha1),
                gix_zlib::Compression::BEST_SPEED,
            )
            .unwrap(),
        );
    }
    let second = crate::pack::write_entries(
        fixture.repo.objects.store().path(),
        2,
        entries
            .into_iter()
            .map(|entry| Ok(vec![entry]))
            .collect::<Vec<Result<_, crate::pack::EntryError>>>()
            .into_iter(),
        None,
    )
    .unwrap();
    fixture.store.packs.register_flush(second.clone()).unwrap();

    let output = fixture.store.compact().unwrap().output.unwrap();
    assert_eq!(output.objects, 2);
    assert_eq!(pack_objects(&output).len(), 2);
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
}

#[test]
fn deduplicated_flush_does_not_need_capacity_at_the_hard_limit() {
    let fixture = Fixture::new();
    fixture.configure(1, false, Duration::from_millis(20));
    fixture.pack(&[b"already durable"]);
    fixture
        .store
        .write(gix_object::Kind::Blob, b"already durable");

    assert_eq!(
        fixture.store.pack_to_disk().unwrap(),
        PackWriteOutcome::NoNewObjects
    );
    let stats = fixture.store.packflow_stats();
    assert_eq!(stats.physical_packs, 1);
    assert_eq!(stats.client_reservations, 0);
    assert_eq!(stats.retained_bytes, 0);
}

#[test]
fn noop_and_failed_packs_release_reservations_before_retry() {
    let fixture = Fixture::new();
    fixture.configure(2, false, Duration::from_millis(20));
    let first = fixture.pack(&[b"deduplicated input"]);
    fixture
        .store
        .write(gix_object::Kind::Blob, b"deduplicated input");
    assert_eq!(
        fixture.store.pack_to_disk().unwrap(),
        PackWriteOutcome::NoNewObjects
    );
    assert_eq!(fixture.store.packflow_stats().client_reservations, 0);

    let retry = fixture
        .store
        .write(gix_object::Kind::Blob, b"retry after failure");
    fixture.store.fail_next_pack();
    assert!(
        fixture
            .store
            .pack_to_disk()
            .unwrap_err()
            .to_string()
            .contains("injected pack write failure")
    );
    assert!(fixture.store.contains(&retry));
    assert_eq!(fixture.store.packflow_stats().client_reservations, 0);
    assert_eq!(fixture.store.packflow_stats().physical_packs, 1);

    fixture.store.pack_to_disk().unwrap();
    assert_eq!(fixture.store.packflow_stats().client_reservations, 0);
    assert_eq!(fixture.store.packflow_stats().physical_packs, 2);
    assert_eq!(fixture.read(retry), b"retry after failure");
    assert_eq!(
        fixture.read(*pack_objects(&first).keys().next().unwrap()),
        b"deduplicated input"
    );
}

#[test]
fn concurrent_producers_recover_after_compaction_and_reader_drain() {
    let fixture = Fixture::new();
    fixture.configure(4, true, Duration::from_secs(5));
    let mut initial = BTreeMap::new();
    for index in 0..4 {
        let pack = fixture.pack(&[format!("initial {index}").as_bytes()]);
        initial.extend(pack_objects(&pack));
    }
    let pin = fixture.store.reader_pin();
    let pause = fixture.store.packs.pause_after_output();
    let compactor = {
        let store = fixture.store.clone();
        std::thread::spawn(move || store.compact().unwrap())
    };
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        while !*entered {
            condition.wait(&mut entered);
        }
    }

    let producers: Vec<_> = (0..6)
        .map(|index| {
            let store = fixture.store.clone();
            std::thread::spawn(move || {
                let oid = store.write(
                    gix_object::Kind::Blob,
                    format!("concurrent producer {index}").as_bytes(),
                );
                store.pack_to_disk().map(|_| (index, oid))
            })
        })
        .collect();
    fixture.wait_for(|stats| stats.hard_pack_waiters == 1);
    assert_eq!(fixture.store.packflow_stats().physical_packs, 5);
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        *entered = false;
        condition.notify_all();
    }
    compactor.join().unwrap();
    let stalled = fixture.store.packflow_stats();
    assert_eq!(stalled.physical_packs, 5);
    assert_eq!(stalled.retired_packs, 4);
    assert_eq!(stalled.hard_pack_waiters, 1);
    drop(pin);
    fixture.store.packs.reclaim_retired().unwrap();

    for (oid, data) in initial {
        assert_eq!(fixture.read(oid), data);
    }
    for producer in producers {
        let (index, oid) = producer.join().unwrap().unwrap();
        assert_eq!(
            fixture.read(oid),
            format!("concurrent producer {index}").as_bytes()
        );
    }
    let stats = fixture.store.packflow_stats();
    assert!(stats.max_physical_packs <= 5, "{stats:?}");
    assert_eq!(stats.client_reservations, 0);
    assert_eq!(stats.hard_pack_waiters, 0);
}

#[test]
fn overflow_snapshot_stays_buffered_until_compaction_admits_it() {
    let fixture = Fixture::new();
    fixture.configure(2, true, Duration::from_secs(5));
    fixture.pack(&[b"overflow input one"]);
    fixture.pack(&[b"overflow input two"]);
    fixture.store.tighten_limit(Some(1));
    let oid = fixture
        .store
        .write(gix_object::Kind::Blob, b"queued overflow snapshot");
    fixture.wait_for(|stats| stats.overflow_chunk_waiting && stats.retained_bytes > 0);
    assert!(fixture.store.contains(&oid));
    assert_eq!(fixture.store.packflow_stats().hard_pack_waiters, 0);
    assert_eq!(fixture.store.packflow_stats().physical_packs, 2);

    fixture.store.compact().unwrap();

    fixture.wait_for(|stats| !stats.overflow_chunk_queued && stats.retained_bytes == 0);
    assert_eq!(fixture.read(oid), b"queued overflow snapshot");
    assert!(fixture.store.packflow_stats().max_physical_packs <= 3);
}

#[test]
fn stuck_reader_retains_physical_pressure_until_reclamation() {
    let fixture = Fixture::new();
    fixture.configure(2, true, Duration::from_secs(5));
    let first = fixture.pack(&[b"reader retained one"]);
    fixture.pack(&[b"reader retained two"]);
    let pin = fixture.store.reader_pin();
    let producer = {
        let store = fixture.store.clone();
        std::thread::spawn(move || {
            store.write(gix_object::Kind::Blob, b"admitted after reader drain");
            store.pack_to_disk()
        })
    };
    fixture.wait_for(|stats| stats.hard_pack_waiters == 1);
    fixture.store.compact().unwrap();
    let stalled = fixture.store.packflow_stats();
    assert_eq!(stalled.physical_packs, 3);
    assert_eq!(stalled.retired_packs, 2);
    assert_eq!(stalled.hard_pack_waiters, 1);
    assert!(stalled.oldest_reader_pin_ms.is_some());
    assert!(first.pack_path.exists());
    let deferred = fixture.store.compact().unwrap();
    assert!(deferred.output.is_none());
    assert_eq!(fixture.store.packflow_stats().physical_packs, 3);

    drop(pin);
    fixture.store.packs.reclaim_retired().unwrap();
    producer.join().unwrap().unwrap();
    let stats = fixture.store.packflow_stats();
    assert_eq!(stats.physical_packs, 2);
    assert_eq!(stats.hard_pack_waiters, 0);
}

#[test]
fn stalled_compaction_times_out_without_losing_buffered_objects() {
    let fixture = Fixture::new();
    fixture.configure(2, true, Duration::from_millis(40));
    fixture.pack(&[b"stalled one"]);
    fixture.pack(&[b"stalled two"]);
    let pause = fixture.store.packs.pause_after_output();
    let compactor = {
        let store = fixture.store.clone();
        std::thread::spawn(move || store.compact().unwrap())
    };
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        while !*entered {
            condition.wait(&mut entered);
        }
    }
    let oid = fixture
        .store
        .write(gix_object::Kind::Blob, b"bounded waiter");
    let error = fixture.store.pack_to_disk().unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error:#}");
    assert!(fixture.store.contains(&oid));
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        *entered = false;
        condition.notify_all();
    }
    compactor.join().unwrap();
    fixture.store.pack_to_disk().unwrap();
    assert_eq!(fixture.read(oid), b"bounded waiter");
}

#[test]
fn blocked_drain_does_not_head_of_line_other_stores() {
    let blocked = Fixture::new();
    blocked.configure(1, true, Duration::from_secs(5));
    blocked.pack(&[b"blocking input"]);
    let blocked_oid = blocked
        .store
        .write(gix_object::Kind::Blob, b"blocked drain");
    let waiting = {
        let store = blocked.store.clone();
        std::thread::spawn(move || store.flush())
    };
    blocked.wait_for(|stats| stats.hard_pack_waiters == 1);

    let independent = Fixture::new();
    let independent_oid = independent
        .store
        .write(gix_object::Kind::Blob, b"independent drain");
    let (sender, receiver) = std::sync::mpsc::channel();
    let store = independent.store.clone();
    std::thread::spawn(move || sender.send(store.flush()).unwrap());
    receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("independent store queued behind another store's admission wait")
        .unwrap();
    assert_eq!(independent.read(independent_oid), b"independent drain");

    blocked.store.close_packflow();
    waiting.join().unwrap().unwrap_err();
    assert!(blocked.store.contains(&blocked_oid));
}

#[test]
fn shutdown_and_disabled_maintenance_wake_or_reject_producers() {
    let fixture = Fixture::new();
    fixture.configure(1, true, Duration::from_secs(5));
    fixture.pack(&[b"shutdown input"]);
    let producer = {
        let store = fixture.store.clone();
        std::thread::spawn(move || {
            let oid = store.write(gix_object::Kind::Blob, b"shutdown waiter");
            (store.pack_to_disk(), oid)
        })
    };
    fixture.wait_for(|stats| stats.hard_pack_waiters == 1);
    fixture.store.close_packflow();
    let (result, oid) = producer.join().unwrap();
    assert!(result.unwrap_err().to_string().contains("shutting down"));
    assert!(fixture.store.contains(&oid));
    assert_eq!(fixture.store.packflow_stats().hard_pack_waiters, 0);

    let disabled = Fixture::new();
    disabled.configure(1, false, Duration::from_secs(5));
    disabled.pack(&[b"disabled input"]);
    let oid = disabled
        .store
        .write(gix_object::Kind::Blob, b"disabled overflow");
    let error = disabled.store.pack_to_disk().unwrap_err();
    assert!(error.to_string().contains("continuous packflow disabled"));
    assert!(disabled.store.contains(&oid));
}

struct BatchReader {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl BatchReader {
    fn spawn(repo: &Path) -> Self {
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn read(&mut self, oid: ObjectId) -> Vec<u8> {
        writeln!(self.stdin, "{oid}").unwrap();
        self.stdin.flush().unwrap();
        let mut header = String::new();
        self.stdout.read_line(&mut header).unwrap();
        let size = header
            .split_whitespace()
            .nth(2)
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let mut data = vec![0; size];
        std::io::Read::read_exact(&mut self.stdout, &mut data).unwrap();
        let mut newline = [0];
        std::io::Read::read_exact(&mut self.stdout, &mut newline).unwrap();
        data
    }

    fn exit(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}
