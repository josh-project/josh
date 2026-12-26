use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gix_features::threading::OwnShared;
use gix_hash::ObjectId;
use josh_packflow::{
    CompactionOptions, CompactionOutcome, EntryError, PackDescriptor, PackRegistry,
};

struct Fixture {
    _dir: tempfile::TempDir,
    repo: gix::Repository,
    store: OwnShared<gix_odb::Store>,
    registry: Arc<PackRegistry>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let store = repo.objects.store();
        let registry = PackRegistry::new(store.path()).unwrap();
        Self {
            _dir: dir,
            repo,
            store,
            registry,
        }
    }

    fn pack(&self, contents: &[&[u8]]) -> PackDescriptor {
        write_test_pack(&self.registry, contents)
    }

    fn compact(&self) -> anyhow::Result<CompactionOutcome> {
        self.registry.compact(CompactionOptions::default())
    }

    fn read(&self, oid: ObjectId) -> Vec<u8> {
        self.repo.find_object(oid).unwrap().data.to_vec()
    }
}

fn write_test_pack(registry: &PackRegistry, contents: &[&[u8]]) -> PackDescriptor {
    write_test_pack_with_compression(registry, contents, gix_zlib::Compression::BEST_SPEED)
}

fn write_test_pack_with_compression(
    registry: &PackRegistry,
    contents: &[&[u8]],
    compression: gix_zlib::Compression,
) -> PackDescriptor {
    let entries = contents
        .iter()
        .map(|content| {
            let oid =
                gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, content)
                    .unwrap();
            gix_pack::data::output::Entry::from_data(
                &gix_pack::data::output::Count::from_data(oid, None),
                &gix_object::Data::new(content, gix_object::Kind::Blob, gix_hash::Kind::Sha1),
                compression,
            )
            .map(|entry| vec![entry])
            .map_err(anyhow::Error::from)
            .map_err(EntryError)
        })
        .collect::<Vec<_>>();
    registry
        .write_pack(
            u32::try_from(entries.len()).unwrap(),
            entries.into_iter(),
            None,
        )
        .unwrap()
}

fn write_delta_pack(fixture: &Fixture, ref_delta: bool) -> (PackDescriptor, ObjectId) {
    let base = b"hello world".as_slice();
    let target = b"hello rust".as_slice();
    let base_oid =
        gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, base).unwrap();
    let target_oid =
        gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, target).unwrap();
    let base_entry = gix_pack::data::output::Entry::from_data(
        &gix_pack::data::output::Count::from_data(base_oid, None),
        &gix_object::Data::new(base, gix_object::Kind::Blob, gix_hash::Kind::Sha1),
        gix_zlib::Compression::DEFAULT,
    )
    .unwrap();

    // Copy "hello " from the base, then insert "rust".
    let instructions = [11, 10, 0x91, 0, 6, 4, b'r', b'u', b's', b't'];
    let mut compressed =
        gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::DEFAULT);
    compressed.write_all(&instructions).unwrap();
    compressed.flush().unwrap();
    let delta_entry = gix_pack::data::output::Entry {
        id: target_oid,
        kind: if ref_delta {
            gix_pack::data::output::entry::Kind::DeltaOid { id: base_oid }
        } else {
            gix_pack::data::output::entry::Kind::DeltaRef { object_index: 0 }
        },
        decompressed_size: instructions.len(),
        compressed_data: compressed.into_inner(),
    };
    let entries = vec![Ok(vec![base_entry]), Ok(vec![delta_entry])];
    let descriptor = if ref_delta {
        let descriptor = write_ref_delta_pack(fixture.store.path(), entries);
        fixture.registry.adopt_pack(descriptor.clone()).unwrap();
        descriptor
    } else {
        fixture
            .registry
            .write_pack(2, entries.into_iter(), None)
            .unwrap()
    };
    (descriptor, target_oid)
}

fn write_ref_delta_pack(
    objects_dir: &Path,
    entries: Vec<Result<Vec<gix_pack::data::output::Entry>, EntryError>>,
) -> PackDescriptor {
    let mut bytes = Vec::new();
    let mut pack = gix_pack::data::output::bytes::FromEntriesIter::new(
        entries.into_iter(),
        &mut bytes,
        2,
        gix_pack::data::Version::V2,
        gix_hash::Kind::Sha1,
    );
    for written in &mut pack {
        written.unwrap();
    }
    drop(pack);

    let pack_dir = objects_dir.join("pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    let pack_path = pack_dir.join("ref-delta.pack");
    let index_path = pack_dir.join("ref-delta.idx");
    std::fs::write(&pack_path, bytes).unwrap();
    let output = Command::new("git")
        .arg("index-pack")
        .arg("-o")
        .arg(&index_path)
        .arg(&pack_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git index-pack failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let index = gix_pack::index::File::at(&index_path, gix_hash::Kind::Sha1).unwrap();
    let id = index.pack_checksum();
    let objects = index.num_objects().into();
    drop(index);
    let final_pack_path = pack_dir.join(format!("pack-{id}.pack"));
    let final_index_path = final_pack_path.with_extension("idx");
    std::fs::rename(&pack_path, &final_pack_path).unwrap();
    std::fs::rename(&index_path, &final_index_path).unwrap();
    let bytes = std::fs::metadata(&final_pack_path).unwrap().len();
    PackDescriptor {
        id,
        pack_path: final_pack_path,
        index_path: final_index_path,
        objects,
        bytes,
    }
}

fn entry_header(pack: &PackDescriptor, oid: ObjectId) -> gix_pack::data::entry::Header {
    let bundle = gix_pack::Bundle::at(&pack.index_path, gix_hash::Kind::Sha1).unwrap();
    let index = bundle.index.lookup(oid).unwrap();
    bundle
        .pack
        .entry(bundle.index.pack_offset_at_index(index))
        .unwrap()
        .header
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

fn write_midx(repo: &Path) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["multi-pack-index", "write"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git multi-pack-index write failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_midx_indices(objects_dir: &Path, index_paths: &[PathBuf]) {
    let mut file = std::fs::File::create(objects_dir.join("pack/multi-pack-index")).unwrap();
    gix_pack::multi_index::write_from_index_paths(
        index_paths.to_vec(),
        &mut file,
        &mut gix_features::progress::Discard,
        &AtomicBool::new(false),
        gix_pack::multi_index::write::Options {
            object_hash: gix_hash::Kind::Sha1,
        },
    )
    .unwrap();
}

fn midx_names(objects_dir: &Path) -> anyhow::Result<BTreeSet<String>> {
    let midx = gix_pack::multi_index::File::at(objects_dir.join("pack/multi-pack-index"), None)?;
    Ok(midx
        .index_names()
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}

fn wait_for_midx_replacement(objects_dir: &Path, inputs: &[&PackDescriptor]) -> BTreeSet<String> {
    let input_names: BTreeSet<_> = inputs
        .iter()
        .map(|pack| {
            pack.index_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Ok(names) = midx_names(objects_dir)
            && input_names.iter().all(|name| !names.contains(name))
        {
            return names;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "compaction did not replace the MIDX"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn external_reader_sets_switch_before_old_inputs_are_deleted() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"old reader object"]);
    let second = fixture.pack(&[b"other input"]);
    let oid = *pack_objects(&first).keys().next().unwrap();
    write_midx(fixture.repo.path());

    let old_pin = fixture.registry.pin();
    let mut old_reader = BatchReader::spawn(fixture.repo.path());
    assert_eq!(old_reader.read(oid), b"old reader object");
    let compactor = {
        let registry = fixture.registry.clone();
        std::thread::spawn(move || registry.compact(CompactionOptions::default()).unwrap())
    };
    let committed_names = wait_for_midx_replacement(fixture.store.path(), &[&first, &second]);

    let new_pin = fixture.registry.pin();
    let mut new_reader = BatchReader::spawn(fixture.repo.path());
    assert_eq!(new_reader.read(oid), b"old reader object");
    assert_eq!(old_reader.read(oid), b"old reader object");
    assert!(first.pack_path.exists());
    assert!(second.pack_path.exists());
    assert!(fixture.compact().unwrap().output.is_none());

    let arrival = fixture.pack(&[b"arrival after MIDX commit"]);
    let arrival_oid = *pack_objects(&arrival).keys().next().unwrap();
    let arrival_name = arrival
        .index_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(!committed_names.contains(&arrival_name));

    old_reader.exit();
    drop(old_pin);
    let outcome = compactor.join().unwrap();
    let output = outcome.output.unwrap();
    let mut reclaimed = outcome.reclaimed;
    reclaimed.sort();
    let mut expected = vec![first.id, second.id];
    expected.sort();
    assert_eq!(reclaimed, expected);
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    assert!(arrival.pack_path.exists());

    let names = midx_names(fixture.store.path()).unwrap();
    assert!(names.contains(output.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(!names.contains(&arrival_name));
    assert_eq!(new_reader.read(oid), b"old reader object");
    assert_eq!(fixture.read(arrival_oid), b"arrival after MIDX commit");

    new_reader.exit();
    drop(new_pin);
}

#[test]
fn midx_replacement_installs_over_a_mapped_midx() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"mapped midx first"]);
    let second = fixture.pack(&[b"mapped midx second"]);
    let first_oid = *pack_objects(&first).keys().next().unwrap();
    let second_oid = *pack_objects(&second).keys().next().unwrap();
    fixture.compact().unwrap();

    // Load the first MIDX through gix so its mapping is alive during the replacement.
    assert_eq!(fixture.read(first_oid), b"mapped midx first");

    let third = fixture.pack(&[b"replacement midx first"]);
    let fourth = fixture.pack(&[b"replacement midx second"]);
    let third_oid = *pack_objects(&third).keys().next().unwrap();
    let fourth_oid = *pack_objects(&fourth).keys().next().unwrap();
    fixture.compact().unwrap();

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
    assert_eq!(fixture.read(second_oid), b"mapped midx second");
    assert_eq!(fixture.read(third_oid), b"replacement midx first");
    assert_eq!(fixture.read(fourth_oid), b"replacement midx second");
}

#[test]
fn mirror_only_objects_are_not_needed_or_copied() {
    let mirror_dir = tempfile::tempdir().unwrap();
    let mirror = gix::init(mirror_dir.path()).unwrap();
    let mirror_registry = PackRegistry::new(mirror.objects.store().path()).unwrap();
    let mirror_pack = write_test_pack(&mirror_registry, &[b"mirror only"]);
    let mirror_oid = *pack_objects(&mirror_pack).keys().next().unwrap();
    drop(mirror);
    std::fs::remove_dir_all(mirror_dir.path()).unwrap();

    let fixture = Fixture::new();
    fixture.pack(&[b"overlay one"]);
    fixture.pack(&[b"overlay two"]);
    let output = fixture.compact().unwrap().output.unwrap();
    assert!(!pack_objects(&output).contains_key(&mirror_oid));
}

#[test]
fn adopt_pack_rejects_files_missing_after_reclaim() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"missing after reclaim"]);
    fixture.pack(&[b"other reclaimed input"]);
    fixture.compact().unwrap();
    assert!(!first.pack_path.exists());
    assert!(!first.index_path.exists());

    let error = fixture.registry.adopt_pack(first).unwrap_err();

    assert!(format!("{error:#}").contains("missing during registration"));
    assert!(fixture.compact().unwrap().output.is_none());
}

#[test]
fn startup_reconciliation_rejects_invalid_pack() {
    let dir = tempfile::tempdir().unwrap();
    let repo = gix::init(dir.path()).unwrap();
    let pack_dir = repo.objects.store().path().join("pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    std::fs::write(pack_dir.join("pack-invalid.idx"), b"invalid").unwrap();

    let error = PackRegistry::new(repo.objects.store().path())
        .err()
        .expect("invalid pack index should fail reconciliation");

    assert!(format!("{error:#}").contains("opening pack index"));
    assert_eq!(std::fs::read_dir(pack_dir).unwrap().count(), 1);
}

#[test]
fn startup_reconciliation_adopts_installed_packs() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"reconciled one"]);
    let second = fixture.pack(&[b"reconciled two"]);
    let attached = PackRegistry::new(fixture.store.path()).unwrap();
    let output = attached
        .compact(CompactionOptions::default())
        .unwrap()
        .output
        .unwrap();
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    assert_eq!(pack_objects(&output).len(), 2);
}

#[test]
fn startup_cleanup_only_removes_packs_redundant_with_the_midx() {
    let fixture = Fixture::new();
    let shared = vec![b'x'; 4096];
    let original = write_test_pack_with_compression(
        &fixture.registry,
        &[&shared],
        gix_zlib::Compression::BEST_SPEED,
    );
    let duplicate = write_test_pack_with_compression(
        &fixture.registry,
        &[&shared],
        gix_zlib::Compression::DEFAULT,
    );
    assert_ne!(original.id, duplicate.id);
    let standalone = fixture.pack(&[b"standalone startup object"]);
    let shared_oid = *pack_objects(&original).keys().next().unwrap();
    let standalone_oid = *pack_objects(&standalone).keys().next().unwrap();
    write_midx_indices(
        fixture.store.path(),
        std::slice::from_ref(&original.index_path),
    );

    PackRegistry::new(fixture.store.path()).unwrap();

    assert!(original.pack_path.exists());
    assert!(!duplicate.pack_path.exists());
    assert!(!duplicate.index_path.exists());
    assert!(standalone.pack_path.exists());
    assert!(standalone.index_path.exists());
    assert_eq!(fixture.read(shared_oid), shared);
    assert_eq!(fixture.read(standalone_oid), b"standalone startup object");
}

#[test]
fn unselected_packs_survive_and_join_the_replacement_midx() {
    let fixture = Fixture::new();
    let packs = [
        fixture.pack(&[b"first bounded input"]),
        fixture.pack(&[b"second bounded input"]),
        fixture.pack(&[b"unselected pack"]),
    ];
    let oids: Vec<_> = packs
        .iter()
        .map(|pack| *pack_objects(pack).keys().next().unwrap())
        .collect();
    let outcome = fixture
        .registry
        .compact(CompactionOptions {
            max_inputs: 2,
            ..CompactionOptions::default()
        })
        .unwrap();
    assert_eq!(outcome.inputs.len(), 2);
    let output = outcome.output.unwrap();
    assert_eq!(output.objects, 2);
    let rest = packs
        .iter()
        .find(|pack| !outcome.inputs.contains(&pack.id))
        .unwrap();
    assert!(rest.pack_path.exists());
    let names = midx_names(fixture.store.path()).unwrap();
    assert_eq!(names.len(), 2);
    assert!(names.contains(output.index_path.file_name().unwrap().to_str().unwrap()));
    assert!(names.contains(rest.index_path.file_name().unwrap().to_str().unwrap()));
    for oid in oids {
        fixture.read(oid);
    }
}

#[test]
fn output_matching_an_unselected_pack_appears_once_in_midx() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"duplicate"]);
    let rest = fixture.pack(&[b"duplicate", b"unique"]);
    let second = fixture.pack(&[b"unique"]);
    let outcome = fixture
        .registry
        .compact(CompactionOptions {
            max_inputs: 2,
            ..CompactionOptions::default()
        })
        .unwrap();
    assert_eq!(outcome.inputs.len(), 2);
    assert!(!outcome.inputs.contains(&rest.id));
    let output = outcome.output.unwrap();
    assert_eq!(output.id, rest.id);

    let midx =
        gix_pack::multi_index::File::at(fixture.store.path().join("pack/multi-pack-index"), None)
            .unwrap();
    assert_eq!(midx.num_indices(), 1);
    assert_eq!(
        midx.index_names()[0],
        Path::new(rest.index_path.file_name().unwrap())
    );
    assert!(rest.pack_path.exists());
    assert!(!first.pack_path.exists());
    assert!(!second.pack_path.exists());
    for data in [b"duplicate".as_slice(), b"unique".as_slice()] {
        let oid =
            gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, data).unwrap();
        assert_eq!(fixture.read(oid), data);
    }
}

#[test]
fn old_and_new_gix_handles_use_lazy_recovery() {
    let fixture = Fixture::new();
    let first = fixture.pack(&[b"mapped old pack"]);
    let second = fixture.pack(&[b"unmapped old pack"]);
    let first_oid = *pack_objects(&first).keys().next().unwrap();
    let second_oid = *pack_objects(&second).keys().next().unwrap();

    // Map one input pack and leave the other input's pack data unmapped.
    assert_eq!(fixture.read(first_oid), b"mapped old pack");
    let before = fixture.repo.objects.store().metrics().num_refreshes;
    fixture.compact().unwrap();
    assert_eq!(fixture.repo.objects.store().metrics().num_refreshes, before);

    assert_eq!(fixture.read(first_oid), b"mapped old pack");
    assert_eq!(fixture.read(second_oid), b"unmapped old pack");

    let fresh = gix::open(fixture.repo.path()).unwrap();
    assert_eq!(
        fresh.find_object(first_oid).unwrap().data.as_slice(),
        b"mapped old pack"
    );
    assert_eq!(
        fresh.find_object(second_oid).unwrap().data.as_slice(),
        b"unmapped old pack"
    );
}

#[test]
fn ofs_deltas_are_copied_with_their_base() {
    let fixture = Fixture::new();
    let (delta_pack, target_oid) = write_delta_pack(&fixture, false);
    fixture.pack(&[b"unrelated input"]);

    let output = fixture.compact().unwrap().output.unwrap();

    assert!(!delta_pack.pack_path.exists());
    assert!(matches!(
        entry_header(&output, target_oid),
        gix_pack::data::entry::Header::OfsDelta { .. }
    ));
    assert_eq!(pack_objects(&output)[&target_oid], b"hello rust");
}

#[test]
fn ref_deltas_are_expanded_instead_of_creating_a_thin_pack() {
    let fixture = Fixture::new();
    let (_delta_pack, target_oid) = write_delta_pack(&fixture, true);
    fixture.pack(&[b"unrelated input"]);

    let output = fixture.compact().unwrap().output.unwrap();

    assert!(matches!(
        entry_header(&output, target_oid),
        gix_pack::data::entry::Header::Blob
    ));
    assert_eq!(pack_objects(&output)[&target_oid], b"hello rust");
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
    let second = fixture
        .registry
        .write_pack(
            2,
            entries
                .into_iter()
                .map(|entry| Ok(vec![entry]))
                .collect::<Vec<Result<_, EntryError>>>()
                .into_iter(),
            None,
        )
        .unwrap();

    let outcome = fixture.compact().unwrap();
    assert_eq!(outcome.reclaimed, vec![first.id]);
    let output = outcome.output.unwrap();
    assert_eq!(output.objects, 2);
    assert_eq!(pack_objects(&output).len(), 2);
    assert_eq!(output.id, second.id);
    assert!(!first.pack_path.exists());
    assert!(second.pack_path.exists());
}

struct BatchReader {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl BatchReader {
    fn spawn(repo: &Path) -> Self {
        let mut child = Command::new("git")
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

impl Drop for BatchReader {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
        }
        self.child.wait().unwrap();
    }
}
