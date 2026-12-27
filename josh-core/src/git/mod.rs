mod repository;

#[cfg(test)]
mod test_support;

pub use repository::{
    EntryChange, GitCommand, HeadRef, RepositoryPaths, changed_entries, checked_out_refs,
    checkout_commit, discover_repository_paths, has_tracked_changes, josh_actor_signature,
    normalize_repo_path, note_message, read_parent_ids, read_tree_id, resolve_fetch_head,
    resolve_snapshot_input, user_signature,
};

pub(crate) use repository::map_discovery_error;
