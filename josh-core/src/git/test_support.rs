pub fn test_repo() -> (tempfile::TempDir, gix::Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = gix::init(dir.path()).unwrap();
    (dir, repo)
}

pub fn empty_tree(repo: &gix::Repository) -> gix_hash::ObjectId {
    gix_object::Write::write(
        &repo.objects,
        &gix_object::Tree {
            entries: Vec::new(),
        },
    )
    .unwrap()
}

pub fn tree_with_files(repo: &gix::Repository, files: &[(&str, &[u8])]) -> gix_hash::ObjectId {
    let mut builder = repo.edit_tree(empty_tree(repo)).unwrap();

    for &(path, content) in files {
        let blob = josh_gix_ext::write_blob(&repo.objects, content).unwrap();
        builder
            .upsert(path, gix::objs::tree::EntryKind::Blob, blob)
            .unwrap();
    }
    builder.write().unwrap().detach()
}

pub fn tree_with_file(repo: &gix::Repository, content: &[u8]) -> gix_hash::ObjectId {
    tree_with_files(repo, &[("file", content)])
}

pub fn commit(
    repo: &gix::Repository,
    tree: gix_hash::ObjectId,
    parents: &[gix_hash::ObjectId],
    message: &str,
) -> gix_hash::ObjectId {
    let signature = signature();
    josh_gix_ext::write_commit(
        &repo.objects,
        tree,
        parents,
        &signature,
        &signature,
        message,
    )
    .unwrap()
}

pub fn open_transaction(repo: &gix::Repository) -> crate::cache::Transaction {
    let cache = std::sync::Arc::new(crate::cache::CacheStack::new());
    crate::cache::TransactionContext::new(repo.path(), cache)
        .open()
        .unwrap()
}

fn signature() -> gix_actor::Signature {
    gix_actor::Signature {
        name: "t".into(),
        email: "t@example.com".into(),
        time: gix_actor::date::Time {
            seconds: 0,
            offset: 0,
        },
    }
}
