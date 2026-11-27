mod patch;
mod repository;

#[cfg(test)]
mod test_support;

pub use patch::{FileStat, PatchLine, file_patch, file_stats};
pub use repository::{
    GitCommand, HeadRef, NoteReader, RepositoryPaths, checkout_commit, discover_repository_paths,
    has_tracked_changes, josh_actor_signature, normalize_repo_path, read_parent_ids, read_tree_id,
    resolve_fetch_head, resolve_snapshot_input, user_signature,
};

pub(crate) use repository::map_discovery_error;
