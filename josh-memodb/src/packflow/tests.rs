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

fn midx_names(objects_dir: &Path) -> BTreeSet<String> {
    gix_pack::multi_index::File::at(objects_dir.join("pack/multi-pack-index"), None)
        .unwrap()
        .index_names()
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn concurrent_flush_survives_and_joins_replacement_midx() {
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

    let names = midx_names(fixture.repo.objects.store().path());
    assert!(names.contains(output.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(names.contains(arrival.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(!names.contains(first.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(!names.contains(second.index_path.file_name().unwrap().to_str().unwrap()));
    for (oid, data) in expected {
        assert_eq!(fixture.read(oid), data);
    }
    assert_eq!(
        fixture.read(*pack_objects(&arrival).keys().next().unwrap()),
        b"concurrent arrival"
    );
}

#[test]
fn arrival_after_midx_snapshot_survives_without_republishing() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"first snapshot input"]);
    let second = fixture.pack(&[b"second snapshot input"]);
    let pause = fixture.store.packs.pause_after_midx_snapshot();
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
    let arrival = fixture.pack(&[b"after MIDX snapshot"]);
    {
        let (entered, condition) = &*pause;
        let mut entered = entered.lock();
        *entered = false;
        condition.notify_all();
    }
    let outcome = compactor.join().unwrap();
    let output = outcome.output.unwrap();

    assert_eq!(*fixture.store.packs.test.midx_snapshots.lock(), 1);
    assert_eq!(outcome.inputs, vec![first.id, second.id]);
    assert!(arrival.pack_path.exists());
    assert!(arrival.index_path.exists());
    let names = midx_names(fixture.repo.objects.store().path());
    assert!(names.contains(output.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(!names.contains(arrival.index_path.file_name().unwrap().to_str().unwrap()));
    assert_eq!(
        fixture.read(*pack_objects(&arrival).keys().next().unwrap()),
        b"after MIDX snapshot"
    );
}

#[test]
fn failures_after_output_install_keep_inputs_live_and_retryable() {
    for failure in [FailurePoint::BeforeMidx, FailurePoint::BeforeRefresh] {
        let fixture = Fixture::new();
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
        let live = fixture.store.packs.live_ids();
        assert!(live.contains(&first.id));
        assert!(live.contains(&second.id));
        assert_eq!(live.len(), 3, "installed output remains a live duplicate");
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
    assert!(fixture.store.packs.live_ids().contains(&first.id));
    assert!(fixture.store.packs.live_ids().contains(&second.id));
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
