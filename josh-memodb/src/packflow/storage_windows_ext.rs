use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;

const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

pub(super) fn sync_directory(path: &Path) {
    let result = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .and_then(|directory| directory.sync_all());

    if let Err(error) = result {
        log::warn!(
            "best-effort directory sync failed for {}: {error}",
            path.display()
        );
    }
}

// Windows refuses to replace a memory-mapped file, and readers keep MIDX mappings across
// replacements. Renaming the old MIDX aside keeps those mappings valid and leaves the final
// path absent, so the replacement installs without renaming over a mapped file.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn persist_midx(file: tempfile::NamedTempFile, path: &Path) -> anyhow::Result<()> {
    let aside = aside_path(path);
    let moved_aside = match std::fs::rename(path, &aside) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("moving previous MIDX {} aside", path.display()));
        }
    };
    if let Err(error) = file.persist(path) {
        if moved_aside {
            restore_aside(&aside, path);
        }
        return Err(error.error).with_context(|| format!("persisting MIDX {}", path.display()));
    }
    if moved_aside {
        remove_aside(&aside);
    }
    Ok(())
}

fn aside_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = format!(
        ".aside-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(unique);
    path.with_file_name(name)
}

fn restore_aside(aside: &Path, path: &Path) {
    if let Err(error) = std::fs::rename(aside, path) {
        log::warn!(
            "restoring MIDX {} from {} after a failed replacement failed: {error}",
            path.display(),
            aside.display()
        );
    }
}

fn remove_aside(aside: &Path) {
    if let Err(error) = std::fs::remove_file(aside) {
        log::warn!(
            "best-effort removal of replaced MIDX {} failed: {error}",
            aside.display()
        );
    }
}
