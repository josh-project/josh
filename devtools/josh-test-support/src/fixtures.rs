pub fn test_repo() -> (tempfile::TempDir, gix::Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = gix::init(dir.path()).unwrap();
    (dir, repo)
}

pub fn empty_tree(repo: &gix::Repository) -> gix::ObjectId {
    gix::objs::Write::write(
        &repo.objects,
        &gix::objs::Tree {
            entries: Vec::new(),
        },
    )
    .unwrap()
}

pub fn tree_with_files(repo: &gix::Repository, files: &[(&str, &[u8])]) -> gix::ObjectId {
    let mut builder = repo.edit_tree(empty_tree(repo)).unwrap();

    for &(path, content) in files {
        let blob = josh_gix_ext::write_blob(&repo.objects, content).unwrap();
        builder
            .upsert(path, gix::objs::tree::EntryKind::Blob, blob)
            .unwrap();
    }
    builder.write().unwrap().detach()
}

pub fn tree_with_file(repo: &gix::Repository, content: &[u8]) -> gix::ObjectId {
    tree_with_files(repo, &[("file", content)])
}

pub fn commit(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    parents: &[gix::ObjectId],
    message: &str,
) -> gix::ObjectId {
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

fn signature() -> gix::actor::Signature {
    gix::actor::Signature {
        name: "t".into(),
        email: "t@example.com".into(),
        time: gix::actor::date::Time {
            seconds: 0,
            offset: 0,
        },
    }
}
