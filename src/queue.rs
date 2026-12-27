//! Global single-writer operation queue for installs and downloads.
//!
//! PackageKit runs one transaction at a time for the same reason: concurrent
//! installers fight over the same registry keys, DLLs and install directories.
//! AllStore lets downloads run in parallel (bounded by `CONCURRENCY`), but
//! every installer launch passes through [`with_writer`] and is recorded in a
//! persisted queue so a restart can see what was still outstanding.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub id: u64,
    pub name: String,
    pub kind: String,
}

#[derive(Default)]
struct QueueState {
    next_id: u64,
    pending: Vec<Operation>,
    active: Option<Operation>,
    cancels: HashMap<u64, Arc<AtomicBool>>,
}

/// The single global writer gate around installer launches.
static WRITER: Mutex<()> = Mutex::new(());
static STATE: OnceLock<Mutex<QueueState>> = OnceLock::new();

fn state() -> &'static Mutex<QueueState> {
    STATE.get_or_init(|| Mutex::new(QueueState::default()))
}

/// Run `f` while holding the global install writer slot.
pub fn with_writer<T>(f: impl FnOnce() -> T) -> T {
    let _gate = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Queue an operation and return its id plus a cancellation flag.
pub fn enqueue(name: &str, kind: &str) -> (u64, Arc<AtomicBool>) {
    let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
    q.next_id += 1;
    let id = q.next_id;
    let flag = Arc::new(AtomicBool::new(false));
    q.pending.push(Operation {
        id,
        name: name.to_string(),
        kind: kind.to_string(),
    });
    q.cancels.insert(id, Arc::clone(&flag));
    persist_locked(&q);
    (id, flag)
}

/// Cancel a queued operation: it never starts and leaves the pending list.
/// Returns false when the id is unknown.
pub fn cancel(id: u64) -> bool {
    let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
    let known = q.cancels.contains_key(&id);
    if let Some(flag) = q.cancels.get(&id) {
        flag.store(true, Ordering::Relaxed);
    }
    q.pending.retain(|op| op.id != id);
    persist_locked(&q);
    known
}

/// Is an identical operation already waiting in the queue?
pub fn pending_contains(name: &str, kind: &str) -> bool {
    state()
        .lock()
        .map(|q| {
            q.pending.iter().any(|op| {
                op.name == name
                    && op.kind == kind
                    && !q
                        .cancels
                        .get(&op.id)
                        .is_some_and(|f| f.load(Ordering::Relaxed))
            })
        })
        .unwrap_or(false)
}

/// The next operation that would start, without claiming it.
pub fn next_pending() -> Option<Operation> {
    let q = state().lock().ok()?;
    q.pending
        .iter()
        .find(|op| {
            !q.cancels
                .get(&op.id)
                .is_some_and(|f| f.load(Ordering::Relaxed))
        })
        .cloned()
}

/// Drop every waiting operation (used when stale rows from a crashed session
/// would otherwise sit in front of a freshly requested install).
pub fn clear_pending() {
    let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
    if q.pending.is_empty() {
        return;
    }
    let ids: Vec<u64> = q.pending.drain(..).map(|op| op.id).collect();
    for id in ids {
        q.cancels.remove(&id);
    }
    persist_locked(&q);
}

/// Start the next queued operation if the writer slot is free.
pub fn take_next() -> Option<Operation> {
    let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
    if q.active.is_some() {
        return None;
    }
    let op = loop {
        let op = q.pending.first()?.clone();
        q.pending.remove(0);
        if !q
            .cancels
            .get(&op.id)
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            break op;
        }
        q.cancels.remove(&op.id);
    };
    q.active = Some(op.clone());
    persist_locked(&q);
    Some(op)
}

/// Finish the active operation and persist. The queue lock is released before
/// the history row is written so the queue lock never nests around a database
/// write lock.
pub fn finish_active(result: &str, detail: Option<&str>) -> Option<Operation> {
    let op = {
        let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
        let op = q.active.take()?;
        q.cancels.remove(&op.id);
        op
    };
    crate::db::history_add(&op.kind, &op.name, None, result, detail);
    {
        let q = state().lock().unwrap_or_else(|e| e.into_inner());
        persist_locked(&q);
    }
    Some(op)
}

pub fn pending_count() -> usize {
    state().lock().map(|q| q.pending.len()).unwrap_or(0)
}

pub fn active_name() -> Option<String> {
    state()
        .lock()
        .ok()
        .and_then(|q| q.active.as_ref().map(|o| o.name.clone()))
}

/// Persist outstanding operations so a restart can show what was pending.
fn persist_locked(q: &QueueState) {
    let mut rows: Vec<String> = Vec::new();
    if let Some(op) = &q.active {
        rows.push(format!("active:{}:{}:{}", op.id, op.kind, op.name));
    }
    for op in &q.pending {
        rows.push(format!("pending:{}:{}:{}", op.id, op.kind, op.name));
    }
    crate::db::queue_replace(&rows);
}

/// Restore outstanding operations from `state.db.download_queue` on startup.
/// The active entry from a crashed process becomes pending again (the file's
/// `.part` bytes remain on disk and resume from there).
pub fn restore() -> usize {
    let rows = crate::db::queue_load();
    let mut q = state().lock().unwrap_or_else(|e| e.into_inner());
    q.pending.clear();
    q.active = None;
    q.cancels.clear();
    let mut restored = 0usize;
    for row in rows {
        let Some(rest) = row
            .strip_prefix("pending:")
            .or_else(|| row.strip_prefix("active:"))
        else {
            continue;
        };
        let mut parts = rest.splitn(3, ':');
        let (Some(id), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(id) = id.parse::<u64>() else { continue };
        q.next_id = q.next_id.max(id);
        q.pending.push(Operation {
            id,
            name: name.to_string(),
            kind: kind.to_string(),
        });
        restored += 1;
    }
    persist_locked(&q);
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_writer_serializes_installs() {
        let gate = Arc::new(AtomicBool::new(false));
        let overlap = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            for _ in 0..4 {
                let gate = &gate;
                let overlap = &overlap;
                s.spawn(move || {
                    with_writer(|| {
                        if gate.swap(true, Ordering::SeqCst) {
                            overlap.store(true, Ordering::SeqCst);
                        }
                        std::thread::yield_now();
                        gate.store(false, Ordering::SeqCst);
                    });
                });
            }
        });
        assert!(!overlap.load(Ordering::SeqCst), "安装 writer 必须互斥");
    }

    #[test]
    fn queue_cancel_and_take_next_respects_single_transaction() {
        clear_pending();
        let (a, _) = enqueue("A", "install");
        let (b, flag) = enqueue("B", "install");
        assert_eq!(pending_count(), 2);
        assert!(pending_contains("A", "install"));
        assert!(!pending_contains("C", "install"));
        assert_eq!(next_pending().map(|o| o.id), Some(a));
        assert!(cancel(b));
        assert!(flag.load(Ordering::Relaxed));
        assert!(!cancel(999_999));
        assert_eq!(next_pending().map(|o| o.id), Some(a));
        let first = take_next().expect("队首可取");
        assert_eq!(first.id, a);
        assert_eq!(first.name, "A");
        assert!(take_next().is_none(), "已有活跃事务时不能再取");
        assert!(cancel(a), "活跃事务仍可被取消标记");
        finish_active("ok", None);
        // Stale rows from a crashed session can be dropped wholesale.
        enqueue("C", "install");
        enqueue("D", "install");
        clear_pending();
        assert_eq!(pending_count(), 0);
        assert!(!pending_contains("C", "install"));
    }
}
