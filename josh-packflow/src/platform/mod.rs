#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::{persist_temp_file, sync_directory};
#[cfg(windows)]
pub(crate) use windows::{persist_temp_file, sync_directory};
