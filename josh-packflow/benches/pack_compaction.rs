//! Comparative end-to-end pack compaction benchmark: `josh-packflow` (gix) vs. native `git`.
//!
//! Usage:
//!   cargo bench -p josh-packflow
//!   JOSH_PACKFLOW_BENCH_SOURCE=/path/to/repo cargo bench -p josh-packflow
//!   JOSH_PACKFLOW_BENCH_ITERATIONS=1 cargo bench -p josh-packflow
//!
//! Setup (untimed): the source repository (default: the Josh checkout containing
//! `CARGO_MANIFEST_DIR`, resolved through Git so linked worktrees without a `.git` directory work)
//! is cloned bare with `git clone --bare --no-local`, so no object files or hardlinks are shared
//! with the source. Its reachable history is repacked with `git repack -adn --no-write-bitmap-index
//! --max-pack-size=4m` (falling back to a smaller limit for small repositories) and indexed with
//! `git multi-pack-index write --no-bitmap`.
//!
//! Measurement: every implementation and iteration gets an identical fresh copy of the prepared
//! fixture. The gix run constructs a `PackRegistry` over the objects directory and compacts the
//! entire fixture in one job (with input limits sized to the fixture), including replacement-pack
//! writing, hash verification, MIDX publication, and reclamation. The native run executes
//! `git repack -adn --no-write-bitmap-index` followed by `git multi-pack-index write --no-bitmap`.
//!
//! Correctness checks (untimed) require fewer output packs than inputs, an identical object-ID set,
//! valid pack/index checksums, a valid non-empty MIDX covering exactly the remaining packs, and
//! readability of every object through both native Git and gix.
//!
//! Note: this compares practical end-to-end compaction flows, not identical compression or delta
//! algorithms (gix writes full objects without delta compression; native Git uses its own delta
//! search and threading).

use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use gix_hash::ObjectId;
use gix_pack::Bundle;
use gix_pack::multi_index::File as MultiIndexFile;
use josh_packflow::{CompactionOptions, PackRegistry};

const BENCH: &str = "pack_compaction";
const ENV_SOURCE: &str = "JOSH_PACKFLOW_BENCH_SOURCE";
const ENV_ITERATIONS: &str = "JOSH_PACKFLOW_BENCH_ITERATIONS";
const DEFAULT_ITERATIONS: usize = 3;
const FIXTURE_MAX_PACK_SIZE: &str = "4m";
// `git pack-objects` clamps --max-pack-size below 1 MiB, so splitting a single-pack fixture
// requires at least ~2 MiB of packed data.
const MIN_FALLBACK_PACK_BYTES: u64 = 2 * 1024 * 1024;

const USAGE: &str = "\
Comparative pack compaction benchmark (gix PackRegistry vs. native git repack + MIDX)

USAGE:
    cargo bench -p josh-packflow [-- --help]

ENVIRONMENT:
    JOSH_PACKFLOW_BENCH_SOURCE=/path/to/repo   Source Git repository (default: Josh checkout)
    JOSH_PACKFLOW_BENCH_ITERATIONS=N           Repetitions per implementation (default: 3)";

#[derive(Debug, Clone)]
struct PackInfo {
    index_name: OsString,
    bytes: u64,
}

#[derive(Debug, Clone)]
struct Inventory {
    packs: Vec<PackInfo>,
    objects: BTreeSet<ObjectId>,
    total_bytes: u64,
    total_objects: u64,
}

#[derive(Debug)]
struct Fixture {
    source: PathBuf,
    common_dir: PathBuf,
    _base_dir: tempfile::TempDir,
    base_repo: PathBuf,
    max_pack_size: String,
    inventory: Inventory,
}

#[derive(Debug)]
struct RunResult {
    iteration: usize,
    elapsed: Duration,
    output_packs: usize,
    output_bytes: u64,
    output_objects: usize,
}

fn main() -> anyhow::Result<()> {
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--bench") => {}
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some(other) => bail!("unrecognized argument `{other}`\n\n{USAGE}"),
            None => bail!("non-UTF-8 argument\n\n{USAGE}"),
        }
    }

    let iterations = iterations_from_env()?;
    let fixture = Fixture::prepare()?;
    println!("{BENCH}: comparative end-to-end pack compaction (gix vs. native Git)");
    println!("  source:         {}", fixture.source.display());
    println!("  git common dir: {}", fixture.common_dir.display());
    println!(
        "  fixture:        {} packs, {} objects, {} bytes (git repack --max-pack-size={} + MIDX)",
        fixture.inventory.packs.len(),
        fixture.inventory.objects.len(),
        fixture.inventory.total_bytes,
        fixture.max_pack_size
    );
    println!("  iterations:     {iterations} per implementation (fresh fixture copy per run)");
    println!(
        "  note:           compares end-to-end compaction flows, not identical compression/delta algorithms\n"
    );

    let mut gix_runs = Vec::with_capacity(iterations);
    let mut native_runs = Vec::with_capacity(iterations);
    for iteration in 1..=iterations {
        let (temp_dir, repo_path) = fixture.copy_for_run()?;
        let elapsed = measure_gix(&repo_path, &fixture.inventory)
            .with_context(|| format!("gix iteration {iteration}"))?;
        let output = validate_output(&repo_path, &fixture.inventory)
            .with_context(|| format!("gix iteration {iteration} validation"))?;
        drop(temp_dir);
        gix_runs.push(RunResult {
            iteration,
            elapsed,
            output_packs: output.packs.len(),
            output_bytes: output.total_bytes,
            output_objects: output.objects.len(),
        });

        let (temp_dir, repo_path) = fixture.copy_for_run()?;
        let elapsed = measure_native(&repo_path)
            .with_context(|| format!("native Git iteration {iteration}"))?;
        let output = validate_output(&repo_path, &fixture.inventory)
            .with_context(|| format!("native Git iteration {iteration} validation"))?;
        drop(temp_dir);
        native_runs.push(RunResult {
            iteration,
            elapsed,
            output_packs: output.packs.len(),
            output_bytes: output.total_bytes,
            output_objects: output.objects.len(),
        });
    }

    print_runs("gix (josh-packflow)", &fixture.inventory, &gix_runs);
    print_runs("native-git", &fixture.inventory, &native_runs);
    print_summary(&gix_runs, &native_runs);
    println!(
        "correctness:    OK on all runs (object-ID sets, pack/index checksums, MIDX, git & gix readability)"
    );
    Ok(())
}

fn iterations_from_env() -> anyhow::Result<usize> {
    let Some(raw) = env::var_os(ENV_ITERATIONS) else {
        return Ok(DEFAULT_ITERATIONS);
    };
    let parsed = raw
        .to_str()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&count| count > 0)
        .ok_or_else(|| anyhow!("{ENV_ITERATIONS} must be a positive integer, got `{raw:?}`"))?;
    Ok(parsed)
}

fn default_source() -> anyhow::Result<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().ok_or_else(|| {
        anyhow!(
            "CARGO_MANIFEST_DIR `{}` has no parent workspace directory",
            manifest_dir.display()
        )
    })?;
    Ok(workspace_root.to_path_buf())
}

impl Fixture {
    fn prepare() -> anyhow::Result<Self> {
        let source = match env::var_os(ENV_SOURCE) {
            Some(path) => PathBuf::from(path),
            None => default_source()?,
        };
        let source = fs::canonicalize(&source).with_context(|| {
            format!(
                "resolving source repository `{}` (set {ENV_SOURCE}=/path/to/repo)",
                source.display()
            )
        })?;
        let common_dir_raw = run_git([
            OsStr::new("-C"),
            source.as_os_str(),
            OsStr::new("rev-parse"),
            OsStr::new("--path-format=absolute"),
            OsStr::new("--git-common-dir"),
        ])
        .with_context(|| {
            format!(
                "`{}` is not a Git repository (set {ENV_SOURCE}=/path/to/repo)",
                source.display()
            )
        })?;
        let common_dir = PathBuf::from(String::from_utf8(common_dir_raw)?.trim());

        let base_dir = tempfile::tempdir().context("creating temporary base directory")?;
        let base_repo = base_dir.path().join("base.git");
        run_git([
            OsStr::new("clone"),
            OsStr::new("--bare"),
            OsStr::new("--no-local"),
            OsStr::new("--quiet"),
            OsStr::new("--"),
            source.as_os_str(),
            base_repo.as_os_str(),
        ])
        .context("cloning source into temporary bare repository")?;

        let mut max_pack_size = FIXTURE_MAX_PACK_SIZE.to_owned();
        run_git(repack_fixture_args(&base_repo, &max_pack_size))
            .context("repacking fixture history into multiple packs")?;
        let mut inventory = scan_inventory(&base_repo.join("objects"))?;

        if inventory.packs.len() == 1
            && let Some(largest) = inventory.packs.first()
            && largest.bytes >= MIN_FALLBACK_PACK_BYTES
        {
            let halved = (largest.bytes / 2).max(1024 * 1024);
            max_pack_size = format!("{halved}");
            run_git(repack_fixture_args(&base_repo, &max_pack_size))
                .context("repacking small fixture history with a smaller --max-pack-size")?;
            inventory = scan_inventory(&base_repo.join("objects"))?;
        }

        ensure!(
            !inventory.objects.is_empty(),
            "source repository `{}` has no reachable objects; cannot build a multi-pack fixture",
            source.display()
        );
        ensure!(
            inventory.packs.len() >= 2,
            "source repository `{}` produced only {} pack(s) ({} objects, {} bytes) with --max-pack-size={FIXTURE_MAX_PACK_SIZE}; \
             cannot build a multi-pack fixture (Git's minimum --max-pack-size is 1 MiB), use a repository with more reachable history",
            source.display(),
            inventory.packs.len(),
            inventory.objects.len(),
            inventory.total_bytes
        );

        let reachable = reachable_objects(&base_repo)?;
        ensure!(
            reachable == inventory.objects,
            "fixture pack contents differ from reachable history of `{}`",
            source.display()
        );

        run_git([
            OsStr::new("--git-dir"),
            base_repo.as_os_str(),
            OsStr::new("multi-pack-index"),
            OsStr::new("write"),
            OsStr::new("--no-bitmap"),
        ])
        .context("writing initial fixture MIDX")?;

        Ok(Self {
            source,
            common_dir,
            _base_dir: base_dir,
            base_repo,
            max_pack_size,
            inventory,
        })
    }

    fn copy_for_run(&self) -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
        let temp_dir = tempfile::tempdir().context("creating per-run temporary directory")?;
        let repo_path = temp_dir.path().join("repo.git");
        copy_dir(&self.base_repo, &repo_path).context("copying prepared fixture")?;
        Ok((temp_dir, repo_path))
    }
}

fn repack_fixture_args(git_dir: &Path, max_pack_size: &str) -> Vec<OsString> {
    vec![
        OsString::from("--git-dir"),
        git_dir.as_os_str().to_owned(),
        OsString::from("repack"),
        OsString::from("-adn"),
        OsString::from("--no-write-bitmap-index"),
        OsString::from(format!("--max-pack-size={max_pack_size}")),
    ]
}

fn copy_dir(src: &Path, dst: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copying {}", entry.path().display()))?;
            let mut permissions = fs::metadata(&target)?.permissions();
            if permissions.readonly() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    permissions.set_mode(permissions.mode() | 0o200);
                }
                #[cfg(windows)]
                permissions.set_readonly(false);
                fs::set_permissions(&target, permissions)?;
            }
        }
    }
    Ok(())
}

fn measure_gix(repo_path: &Path, input: &Inventory) -> anyhow::Result<Duration> {
    let options = CompactionOptions {
        max_inputs: input.packs.len(),
        max_input_bytes: input.total_bytes,
        max_input_objects: input.total_objects,
        ..CompactionOptions::default()
    };
    let start = Instant::now();
    let registry = PackRegistry::new(repo_path.join("objects"))?;
    let outcome = registry.compact(options)?;
    let elapsed = start.elapsed();
    drop(registry);

    ensure!(
        outcome.inputs.len() == input.packs.len(),
        "gix compacted {} of {} input packs",
        outcome.inputs.len(),
        input.packs.len()
    );
    ensure!(
        outcome.output.is_some(),
        "gix compaction produced no replacement pack"
    );
    ensure!(
        outcome.reclaimed.len() == input.packs.len(),
        "gix reclaimed {} of {} retired packs",
        outcome.reclaimed.len(),
        input.packs.len()
    );
    Ok(elapsed)
}

fn measure_native(repo_path: &Path) -> anyhow::Result<Duration> {
    let start = Instant::now();
    run_git([
        OsStr::new("--git-dir"),
        repo_path.as_os_str(),
        OsStr::new("repack"),
        OsStr::new("-adn"),
        OsStr::new("--no-write-bitmap-index"),
    ])?;
    run_git([
        OsStr::new("--git-dir"),
        repo_path.as_os_str(),
        OsStr::new("multi-pack-index"),
        OsStr::new("write"),
        OsStr::new("--no-bitmap"),
    ])?;
    Ok(start.elapsed())
}

fn validate_output(repo_path: &Path, input: &Inventory) -> anyhow::Result<Inventory> {
    let objects_dir = repo_path.join("objects");
    let output = scan_inventory(&objects_dir)?;
    ensure!(!output.packs.is_empty(), "compaction left no output packs");
    ensure!(
        output.packs.len() < input.packs.len(),
        "compaction did not reduce pack count ({} -> {})",
        input.packs.len(),
        output.packs.len()
    );
    ensure!(
        output.objects == input.objects,
        "output object-ID set differs from input (missing: {}, extra: {})",
        input.objects.difference(&output.objects).count(),
        output.objects.difference(&input.objects).count()
    );
    validate_midx(&objects_dir, &output)?;
    validate_git_objects(repo_path, &input.objects)?;
    validate_gix_objects(repo_path, &input.objects)?;
    Ok(output)
}

fn scan_inventory(objects_dir: &Path) -> anyhow::Result<Inventory> {
    let pack_dir = objects_dir.join("pack");
    let mut packs = Vec::new();
    let mut objects = BTreeSet::new();
    let mut total_bytes = 0u64;
    let mut total_objects = 0u64;

    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Inventory {
                packs,
                objects,
                total_bytes,
                total_objects,
            });
        }
        Err(error) => return Err(error).context("reading pack directory"),
    };

    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(OsStr::to_str) != Some("idx") {
            continue;
        }
        let pack_path = path.with_extension("pack");
        let bundle = Bundle::at(&path, gix_hash::Kind::Sha1)
            .with_context(|| format!("opening pack bundle {}", path.display()))?;
        ensure!(
            bundle.index.num_objects() == bundle.pack.num_objects(),
            "pack/index object count mismatch for {}",
            path.display()
        );
        bundle
            .index
            .verify_checksum(
                &mut gix_features::progress::Discard,
                &AtomicBool::new(false),
            )
            .with_context(|| format!("verifying index checksum {}", path.display()))?;
        ensure!(
            bundle.index.pack_checksum() == bundle.pack.checksum(),
            "pack checksum mismatch between {} and {}",
            path.display(),
            pack_path.display()
        );
        verify_pack_checksum_on_disk(&pack_path, bundle.pack.checksum())?;

        let bytes = fs::metadata(&pack_path)
            .with_context(|| format!("reading metadata of {}", pack_path.display()))?
            .len();
        let count = u64::from(bundle.index.num_objects());
        for item in bundle.index.iter() {
            objects.insert(item.oid);
        }
        total_bytes += bytes;
        total_objects += count;
        packs.push(PackInfo {
            index_name: path
                .file_name()
                .ok_or_else(|| anyhow!("pack index has no file name"))?
                .to_owned(),
            bytes,
        });
    }
    packs.sort_by(|a, b| a.index_name.cmp(&b.index_name));
    Ok(Inventory {
        packs,
        objects,
        total_bytes,
        total_objects,
    })
}

fn verify_pack_checksum_on_disk(pack_path: &Path, expected: ObjectId) -> anyhow::Result<()> {
    let mut file = fs::File::open(pack_path)?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    ensure!(
        &magic[..4] == b"PACK" && magic[4..] == [0, 0, 0, 2],
        "unsupported pack header in {}",
        pack_path.display()
    );
    file.seek(SeekFrom::End(-20))?;
    let mut trailer = [0u8; 20];
    file.read_exact(&mut trailer)?;
    ensure!(
        trailer == expected.as_bytes(),
        "pack trailer checksum mismatch in {}",
        pack_path.display()
    );
    Ok(())
}

fn validate_midx(objects_dir: &Path, output: &Inventory) -> anyhow::Result<()> {
    let midx_path = objects_dir.join("pack/multi-pack-index");
    let bytes =
        fs::read(&midx_path).with_context(|| format!("reading MIDX {}", midx_path.display()))?;
    ensure!(
        bytes.len() > 20,
        "MIDX {} is empty or truncated",
        midx_path.display()
    );
    let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
    hasher.update(&bytes[..bytes.len() - 20]);
    let digest = hasher.try_finalize()?;
    ensure!(
        digest.as_bytes() == &bytes[bytes.len() - 20..],
        "MIDX checksum mismatch in {}",
        midx_path.display()
    );

    let midx = MultiIndexFile::at(&midx_path, None)?;
    ensure!(
        midx.num_objects() > 0 && u64::from(midx.num_objects()) == output.objects.len() as u64,
        "MIDX object count {} does not match {} unique output objects",
        midx.num_objects(),
        output.objects.len()
    );
    let listed: BTreeSet<_> = midx
        .index_names()
        .iter()
        .map(|name| {
            name.file_name()
                .map(OsStr::to_owned)
                .ok_or_else(|| anyhow!("MIDX entry `{}` has no file name", name.display()))
        })
        .collect::<anyhow::Result<_>>()?;
    let on_disk: BTreeSet<_> = output
        .packs
        .iter()
        .map(|pack| pack.index_name.clone())
        .collect();
    ensure!(
        listed == on_disk,
        "MIDX pack list differs from packs on disk (midx: {}, disk: {})",
        listed.len(),
        on_disk.len()
    );
    Ok(())
}

fn validate_git_objects(repo_path: &Path, expected: &BTreeSet<ObjectId>) -> anyhow::Result<()> {
    let actual = git_object_set(repo_path)?;
    ensure!(
        &actual == expected,
        "native Git sees a different object set after compaction (missing: {}, extra: {})",
        expected.difference(&actual).count(),
        actual.difference(expected).count()
    );
    Ok(())
}

fn validate_gix_objects(repo_path: &Path, expected: &BTreeSet<ObjectId>) -> anyhow::Result<()> {
    let repo = gix::open_opts(repo_path, gix::open::Options::isolated())?;
    let handle = repo.objects.store().to_handle();
    let mut buffer = Vec::new();
    for oid in expected {
        let object = gix_object::Find::try_find(&handle, oid, &mut buffer)
            .map_err(|error| anyhow!(error.to_string()))?
            .ok_or_else(|| anyhow!("gix cannot read object {oid} after compaction"))?;
        ensure!(
            gix_object::compute_hash(gix_hash::Kind::Sha1, object.kind, object.data)? == *oid,
            "gix read wrong contents for object {oid} after compaction"
        );
    }
    Ok(())
}

fn reachable_objects(git_dir: &Path) -> anyhow::Result<BTreeSet<ObjectId>> {
    let stdout = run_git([
        OsStr::new("--git-dir"),
        git_dir.as_os_str(),
        OsStr::new("rev-list"),
        OsStr::new("--objects"),
        OsStr::new("--all"),
    ])?;
    parse_oid_lines(&stdout, true)
}

fn git_object_set(repo_path: &Path) -> anyhow::Result<BTreeSet<ObjectId>> {
    let stdout = run_git([
        OsStr::new("--git-dir"),
        repo_path.as_os_str(),
        OsStr::new("cat-file"),
        OsStr::new("--batch-all-objects"),
        OsStr::new("--batch-check=%(objectname)"),
    ])?;
    parse_oid_lines(&stdout, false)
}

fn parse_oid_lines(stdout: &[u8], strip_path: bool) -> anyhow::Result<BTreeSet<ObjectId>> {
    let text = std::str::from_utf8(stdout).context("decoding git object list as UTF-8")?;
    let mut oids = BTreeSet::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let token = if strip_path {
            line.split_whitespace()
                .next()
                .ok_or_else(|| anyhow!("malformed git rev-list line `{line}`"))?
        } else {
            line.trim()
        };
        oids.insert(ObjectId::from_hex(token.as_bytes())?);
    }
    Ok(oids)
}

fn run_git<I, S>(args: I) -> anyhow::Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(&args)
        .stdin(std::process::Stdio::null());
    let Output {
        status,
        stdout,
        stderr,
    } = command
        .output()
        .with_context(|| format!("spawning git {}", display_args(&args)))?;
    ensure!(
        status.success(),
        "git {} failed with {status}:\n{}",
        display_args(&args),
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(stdout)
}

fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

fn print_runs(label: &str, input: &Inventory, runs: &[RunResult]) {
    println!("{label}:");
    println!(
        "  {:>3}  {:>12}  {:>8}  {:>9}  {:>12}  {:>12}  {:>8}",
        "run", "wall (ms)", "in packs", "out packs", "in bytes", "out bytes", "objects"
    );
    for run in runs {
        println!(
            "  {:>3}  {:>12.3}  {:>8}  {:>9}  {:>12}  {:>12}  {:>8}",
            run.iteration,
            run.elapsed.as_secs_f64() * 1e3,
            input.packs.len(),
            run.output_packs,
            input.total_bytes,
            run.output_bytes,
            run.output_objects
        );
    }
    println!();
}

fn print_summary(gix_runs: &[RunResult], native_runs: &[RunResult]) {
    let mean = |runs: &[RunResult]| {
        runs.iter().map(|run| run.elapsed).sum::<Duration>() / runs.len() as u32
    };
    let gix_mean = mean(gix_runs);
    let native_mean = mean(native_runs);
    let relative = native_mean.as_secs_f64() / gix_mean.as_secs_f64();
    println!("summary (mean wall time):");
    println!(
        "  gix:         {:.3} ms (min {:.3} ms, max {:.3} ms; 1.00x baseline)",
        gix_mean.as_secs_f64() * 1e3,
        min_ms(gix_runs),
        max_ms(gix_runs)
    );
    println!(
        "  native-git:  {:.3} ms (min {:.3} ms, max {:.3} ms; {relative:.2}x of gix)\n",
        native_mean.as_secs_f64() * 1e3,
        min_ms(native_runs),
        max_ms(native_runs)
    );
}

fn min_ms(runs: &[RunResult]) -> f64 {
    runs.iter()
        .map(|run| run.elapsed.as_secs_f64() * 1e3)
        .fold(f64::INFINITY, f64::min)
}

fn max_ms(runs: &[RunResult]) -> f64 {
    runs.iter()
        .map(|run| run.elapsed.as_secs_f64() * 1e3)
        .fold(0.0, f64::max)
}
