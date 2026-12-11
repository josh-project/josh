pub fn open_transaction(repo: &gix::Repository) -> crate::cache::Transaction {
    let cache = std::sync::Arc::new(crate::cache::CacheStack::new());
    crate::cache::TransactionContext::new(repo.path(), cache)
        .open()
        .unwrap()
}
