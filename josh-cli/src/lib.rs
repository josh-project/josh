pub mod checkout;
pub mod commands;
pub mod completion;
pub mod config;
pub mod content_diff;
pub mod context;
pub mod forge;
pub mod porcelain;
pub mod remote_ops;
pub mod store;

/// Default cap (128 MiB) on a transaction's in-memory object buffer; exceeding it flushes a
/// packfile.
pub const MAX_MEM_PACK_SIZE: usize = 128 * 1024 * 1024;
