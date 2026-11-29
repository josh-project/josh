//! Background packfile writer for [`MemOdb`](crate::mem_odb::MemOdb).
//!
//! Writing a packfile (zlib-compressing every buffered object and indexing the result) is the
//! expensive tail of a flush. Running it inline would block the filter hot path — the mid-run
//! overflow flush most of all, which fires repeatedly during a large rewrite. So all packing is
//! funnelled to one process-global worker thread:
//!
//! * [`enqueue_chunk`] hands the worker a store to pack and returns immediately. It is best-effort
//!   (fire-and-forget), used from the write path when a store overflows its size limit.
//! * [`drain`] hands the worker a store and blocks until its snapshot is packed, visible through
//!   the attached disk stores, and evicted. Used at boundaries where objects must be durable
//!   before the caller proceeds: an external `git`, and the end of a transaction that published a
//!   ref.
//!
//! A single worker processes jobs FIFO, so a store's queued overflow chunks always complete before
//! its drain — and no two packs are ever written from the same store concurrently. A job carries
//! the store's `Arc`; the worker snapshots the buffered objects and packs them with gix-pack
//! straight into the store's object directory (see [`crate::pack`]) — no repository handle
//! involved.
//!
//! The worker never sleeps on pack admission. A drain that reaches the hard limit retries with its
//! reservation wait on the calling thread, and an overflow chunk is retried when reclamation or a
//! released reservation notifies its store. One overlay's closed gate therefore cannot head-of-line
//! block durable flushes for every other overlay.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};

use crate::mem_odb::MemOdb;

/// A unit of packing work for the background worker. Each carries the store's `Arc`; the worker
/// snapshots and packs its buffered objects.
enum Job {
    /// Pack the store's currently-buffered objects and evict them. Best-effort; no acknowledgement.
    Chunk { store: Arc<MemOdb> },
    /// Pack and evict, then acknowledge, so a boundary caller can block until the objects are on
    /// disk.
    Drain {
        store: Arc<MemOdb>,
        reservation: Option<crate::packflow::PackReservation>,
        ack: SyncSender<Result<(), DrainError>>,
    },
}

enum DrainError {
    AdmissionBlocked,
    Failed(String),
}

struct Flusher {
    sender: Sender<Job>,
}

/// The process-global worker, spawned on first use.
static FLUSHER: LazyLock<Flusher> = LazyLock::new(Flusher::spawn);

impl Flusher {
    fn spawn() -> Flusher {
        let (sender, receiver) = channel::<Job>();
        std::thread::Builder::new()
            .name("josh-mem-odb-flusher".to_string())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    match job {
                        Job::Chunk { store } => {
                            let (packed, admission_blocked) = match store.pack_to_disk_nonblocking()
                            {
                                Ok(_) => (true, false),
                                Err(error)
                                    if error.is::<crate::packflow::PackAdmissionBlocked>() =>
                                {
                                    (false, true)
                                }
                                Err(e) => {
                                    log::error!("background chunk flush failed: {e}");
                                    (false, false)
                                }
                            };
                            store.finish_chunk(packed, admission_blocked);
                        }
                        Job::Drain {
                            store,
                            reservation,
                            ack,
                        } => {
                            let result = match reservation {
                                Some(reservation) => store.pack_to_disk_reserved(reservation),
                                None => store.pack_to_disk_nonblocking(),
                            };
                            let result = result.map(|_| ()).map_err(|error| {
                                if error.is::<crate::packflow::PackAdmissionBlocked>() {
                                    DrainError::AdmissionBlocked
                                } else {
                                    DrainError::Failed(format!("{error:#}"))
                                }
                            });
                            let _ = ack.send(result);
                        }
                    }
                }
            })
            .expect("failed to spawn josh-mem-odb-flusher thread");
        Flusher { sender }
    }
}

/// Enqueue a best-effort background pack of `store`. Returns immediately; if the worker is gone the
/// request is dropped (the next overflow, or the drain at drop, retries).
pub(crate) fn enqueue_chunk(store: Arc<MemOdb>) {
    let _ = FLUSHER.sender.send(Job::Chunk { store });
}

/// Pack `store` to disk and block until it is done, so the objects are durable before the caller
/// proceeds. Any queued chunks for the same store complete first (FIFO on the single worker).
pub(crate) fn drain(store: Arc<MemOdb>) -> anyhow::Result<()> {
    let mut reservation = None;
    loop {
        let (ack_tx, ack_rx) = sync_channel::<Result<(), DrainError>>(1);
        if FLUSHER
            .sender
            .send(Job::Drain {
                store: store.clone(),
                reservation,
                ack: ack_tx,
            })
            .is_err()
        {
            return Err(anyhow::anyhow!("mem-odb flusher channel disconnected"));
        }
        match ack_rx.recv() {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(DrainError::AdmissionBlocked)) => {
                reservation = Some(store.reserve_pack()?);
            }
            Ok(Err(DrainError::Failed(msg))) => return Err(anyhow::anyhow!(msg)),
            Err(_) => return Err(anyhow::anyhow!("mem-odb flusher ack channel disconnected")),
        }
    }
}
