//! Bounded reusable worker thread pool with lazy spawning, optional idle timeout,
//! backpressure reservations (`PoolPermit`), panic isolation, and deadlock-free `Drop`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

type Task = Box<dyn FnOnce() + Send + 'static>;

/// Errors returned by [`WorkerPool`] admission and submission operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    /// The pool's combined worker + queue capacity is full.
    Full { name: String, capacity: usize },
    /// The pool has already begun shutting down.
    Shutdown { name: String },
    /// Spawning a required OS worker thread failed.
    SpawnFailed { name: String, error: String },
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full { name, capacity } => {
                write!(f, "worker pool {name:?} is full (capacity {capacity})")
            }
            Self::Shutdown { name } => write!(f, "worker pool {name:?} is shutting down"),
            Self::SpawnFailed { name, error } => {
                write!(f, "worker pool {name:?} failed to spawn worker: {error}")
            }
        }
    }
}

impl std::error::Error for PoolError {}

struct PoolState {
    queue: VecDeque<Task>,
    workers: usize,
    idle: usize,
    in_flight: usize,
    shutdown: bool,
    handles: Vec<JoinHandle<()>>,
    finished: Vec<ThreadId>,
    next_worker_id: u64,
}

struct PoolInner {
    name: String,
    max_workers: usize,
    queue_capacity: usize,
    idle_timeout: Option<Duration>,
    state: Mutex<PoolState>,
    wake: Condvar,
}

/// A reservation of one in-flight unit in a [`WorkerPool`].
///
/// If dropped without being passed to [`WorkerPool::submit_with_permit`], the
/// reservation is automatically released.
pub struct PoolPermit {
    inner: Arc<PoolInner>,
    consumed: bool,
}

impl Drop for PoolPermit {
    fn drop(&mut self) {
        if !self.consumed {
            let mut st = self.inner.state.lock();
            st.in_flight = st.in_flight.saturating_sub(1);
        }
    }
}

/// Bounded, lazily spawned worker thread pool.
///
/// Total in-flight capacity is `max_workers + queue_capacity`. Setting
/// `queue_capacity == 0` enforces strict direct-dispatch concurrency so
/// blocking operations never queue behind other blocking operations.
pub struct WorkerPool {
    inner: Arc<PoolInner>,
}

impl WorkerPool {
    /// Creates a pool with the default 30-second worker idle timeout.
    pub fn new(name: impl Into<String>, max_workers: usize, queue_capacity: usize) -> Self {
        Self::with_idle_timeout(
            name,
            max_workers,
            queue_capacity,
            Some(DEFAULT_IDLE_TIMEOUT),
        )
    }

    /// Creates a pool with an explicit optional idle timeout for burst workers.
    pub fn with_idle_timeout(
        name: impl Into<String>,
        max_workers: usize,
        queue_capacity: usize,
        idle_timeout: Option<Duration>,
    ) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                name: name.into(),
                max_workers: max_workers.max(1),
                queue_capacity,
                idle_timeout,
                state: Mutex::new(PoolState {
                    queue: VecDeque::new(),
                    workers: 0,
                    idle: 0,
                    in_flight: 0,
                    shutdown: false,
                    handles: Vec::new(),
                    finished: Vec::new(),
                    next_worker_id: 0,
                }),
                wake: Condvar::new(),
            }),
        }
    }

    /// Returns the total in-flight capacity (`max_workers + queue_capacity`).
    pub fn capacity(&self) -> usize {
        self.inner
            .max_workers
            .saturating_add(self.inner.queue_capacity)
    }

    /// Atomically reserves one unit of capacity in the pool.
    pub fn try_reserve(&self) -> Result<PoolPermit, PoolError> {
        let mut st = self.inner.state.lock();
        if st.shutdown {
            return Err(PoolError::Shutdown {
                name: self.inner.name.clone(),
            });
        }
        let capacity = self.capacity();
        if st.in_flight >= capacity {
            return Err(PoolError::Full {
                name: self.inner.name.clone(),
                capacity,
            });
        }
        st.in_flight += 1;
        Ok(PoolPermit {
            inner: Arc::clone(&self.inner),
            consumed: false,
        })
    }

    /// Submits `task` to the pool without blocking if the pool is full.
    pub fn try_submit<F>(&self, task: F) -> Result<(), PoolError>
    where
        F: FnOnce() + Send + 'static,
    {
        let permit = self.try_reserve()?;
        self.submit_with_permit(permit, task)
    }

    /// Submits `task` using an existing [`PoolPermit`].
    pub fn submit_with_permit<F>(&self, mut permit: PoolPermit, task: F) -> Result<(), PoolError>
    where
        F: FnOnce() + Send + 'static,
    {
        assert!(
            Arc::ptr_eq(&permit.inner, &self.inner),
            "PoolPermit submitted to a different WorkerPool"
        );
        let mut reap = Vec::new();
        let result = {
            let mut st = self.inner.state.lock();
            permit.consumed = true;
            Self::take_finished_locked(&mut st, &mut reap);
            if st.shutdown {
                st.in_flight = st.in_flight.saturating_sub(1);
                Err(PoolError::Shutdown {
                    name: self.inner.name.clone(),
                })
            } else {
                st.queue.push_back(Box::new(task));
                let mut spawn_err = None;
                if st.workers < self.inner.max_workers && st.queue.len() > st.idle {
                    let worker_id = st.next_worker_id;
                    st.next_worker_id = st.next_worker_id.wrapping_add(1);
                    let thread_name = format!("{}-{worker_id}", self.inner.name);
                    let worker_inner = Arc::clone(&self.inner);
                    match thread::Builder::new()
                        .name(thread_name)
                        .spawn(move || worker_loop(worker_inner))
                    {
                        Ok(handle) => {
                            st.workers += 1;
                            st.handles.push(handle);
                        }
                        Err(e) => {
                            if st.workers == 0 || self.inner.queue_capacity == 0 {
                                let _ = st.queue.pop_back();
                                st.in_flight = st.in_flight.saturating_sub(1);
                                spawn_err = Some(PoolError::SpawnFailed {
                                    name: self.inner.name.clone(),
                                    error: e.to_string(),
                                });
                            } else {
                                log::warn!(
                                    "worker pool {:?}: failed to spawn extra worker: {e}",
                                    self.inner.name
                                );
                            }
                        }
                    }
                }
                self.inner.wake.notify_one();
                match spawn_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        };
        let current = thread::current().id();
        for handle in reap {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
        result
    }

    /// Signals all workers to drain remaining queued tasks and exit (idempotent).
    pub fn shutdown(&self) {
        let mut st = self.inner.state.lock();
        if !st.shutdown {
            st.shutdown = true;
            self.inner.wake.notify_all();
        }
    }

    fn take_finished_locked(st: &mut PoolState, out: &mut Vec<JoinHandle<()>>) {
        for tid in st.finished.drain(..) {
            if let Some(pos) = st.handles.iter().position(|h| h.thread().id() == tid) {
                out.push(st.handles.swap_remove(pos));
            }
        }
    }

    #[cfg(test)]
    fn metrics(&self) -> (usize, usize, usize, usize) {
        let st = self.inner.state.lock();
        (
            st.workers,
            st.handles.len(),
            st.finished.len(),
            st.in_flight,
        )
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let handles = {
            let mut st = self.inner.state.lock();
            st.shutdown = true;
            st.finished.clear();
            self.inner.wake.notify_all();
            std::mem::take(&mut st.handles)
        };
        let current = thread::current().id();
        for handle in handles {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
    }
}

fn worker_loop(inner: Arc<PoolInner>) {
    struct WorkerGuard {
        inner: Arc<PoolInner>,
        accounted: bool,
    }
    impl WorkerGuard {
        fn finish_locked(&mut self, st: &mut PoolState) {
            Self::mark_finished(&mut self.accounted, st);
        }

        fn mark_finished(accounted: &mut bool, st: &mut PoolState) {
            if !*accounted {
                *accounted = true;
                st.workers = st.workers.saturating_sub(1);
                st.finished.push(thread::current().id());
            }
        }
    }
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            if !self.accounted {
                let mut st = self.inner.state.lock();
                Self::mark_finished(&mut self.accounted, &mut st);
            }
        }
    }

    struct TaskGuard<'a> {
        inner: &'a Arc<PoolInner>,
        armed: bool,
    }
    impl Drop for TaskGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                let mut st = self.inner.state.lock();
                st.in_flight = st.in_flight.saturating_sub(1);
            }
        }
    }

    let mut worker_guard = WorkerGuard {
        inner: Arc::clone(&inner),
        accounted: false,
    };
    let mut task_done = false;
    loop {
        let mut st = inner.state.lock();
        if task_done {
            st.in_flight = st.in_flight.saturating_sub(1);
            task_done = false;
        }
        if let Some(task) = st.queue.pop_front() {
            drop(st);
            let mut tg = TaskGuard {
                inner: &inner,
                armed: true,
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            tg.armed = false;
            task_done = true;
            continue;
        }
        if st.shutdown {
            worker_guard.finish_locked(&mut st);
            break;
        }
        st.idle += 1;
        let timed_out = match inner.idle_timeout {
            Some(timeout) => {
                let deadline = Instant::now().checked_add(timeout);
                let mut timed_out = false;
                while st.queue.is_empty() && !st.shutdown {
                    match deadline {
                        Some(dl) => {
                            if inner.wake.wait_until(&mut st, dl).timed_out() {
                                if st.queue.is_empty() && !st.shutdown {
                                    timed_out = true;
                                }
                                break;
                            }
                        }
                        None => inner.wake.wait(&mut st),
                    }
                }
                timed_out
            }
            None => {
                while st.queue.is_empty() && !st.shutdown {
                    inner.wake.wait(&mut st);
                }
                false
            }
        };
        st.idle = st.idle.saturating_sub(1);
        if timed_out && st.queue.is_empty() && !st.shutdown {
            worker_guard.finish_locked(&mut st);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn lazy_spawn_and_bounded_concurrency() {
        let pool = WorkerPool::new("bounded", 3, 16);
        assert_eq!(pool.metrics().0, 0, "no workers until work arrives");

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = crossbeam_channel::bounded(16);

        for _ in 0..16 {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let done = Arc::clone(&done);
            let tx = tx.clone();
            pool.try_submit(move || {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(15));
                active.fetch_sub(1, Ordering::SeqCst);
                done.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(());
            })
            .unwrap();
        }
        drop(tx);
        for _ in 0..16 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert_eq!(done.load(Ordering::SeqCst), 16);
        assert!(peak.load(Ordering::SeqCst) <= 3);
        assert!(pool.metrics().0 <= 3);
    }

    #[test]
    fn backpressure_full_for_queued_and_direct_dispatch_pools() {
        // Direct-dispatch pool (queue_capacity == 0) never queues behind running tasks.
        let direct = WorkerPool::new("direct", 2, 0);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let (started_tx, started_rx) = crossbeam_channel::bounded(2);
        for _ in 0..2 {
            let gate_rx = gate_rx.clone();
            let started_tx = started_tx.clone();
            direct
                .try_submit(move || {
                    let _ = started_tx.send(());
                    let _ = gate_rx.recv();
                })
                .unwrap();
        }
        for _ in 0..2 {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert_eq!(
            direct.try_submit(|| {}),
            Err(PoolError::Full {
                name: "direct".into(),
                capacity: 2,
            })
        );
        drop(gate_tx);
        drop(direct);

        // Queued pool caps at max_workers + queue_capacity.
        let queued = WorkerPool::new("queued", 1, 2);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        queued
            .try_submit(move || {
                let _ = started_tx.send(());
                let _ = gate_rx.recv();
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        queued.try_submit(|| {}).unwrap();
        queued.try_submit(|| {}).unwrap();
        assert_eq!(
            queued.try_submit(|| {}),
            Err(PoolError::Full {
                name: "queued".into(),
                capacity: 3,
            })
        );
        drop(gate_tx);
    }

    #[test]
    fn permit_drop_and_panic_release_capacity() {
        let pool = WorkerPool::new("permit", 1, 0);
        let p1 = pool.try_reserve().unwrap();
        assert!(matches!(pool.try_reserve(), Err(PoolError::Full { .. })));
        drop(p1);

        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _p = pool.try_reserve().unwrap();
            panic!("caller panicked before submitting");
        }));
        assert!(panic_res.is_err());

        let p2 = pool.try_reserve().unwrap();
        let (tx, rx) = crossbeam_channel::bounded(1);
        pool.submit_with_permit(p2, move || {
            let _ = tx.send(42);
        })
        .unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 42);
    }

    #[test]
    fn panicking_task_does_not_kill_worker_or_leak_capacity() {
        let pool = WorkerPool::new("panic-iso", 1, 0);
        pool.try_submit(|| panic!("boom")).unwrap();
        // Wait for capacity to become available again and run a follow-up task.
        let deadline = Instant::now() + Duration::from_secs(2);
        let (tx, rx) = crossbeam_channel::bounded(1);
        loop {
            match pool.try_reserve() {
                Ok(permit) => {
                    pool.submit_with_permit(permit, move || {
                        let _ = tx.send(true);
                    })
                    .unwrap();
                    break;
                }
                Err(PoolError::Full { .. }) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("unexpected reserve error: {e}"),
            }
        }
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[test]
    fn idle_timeout_scales_down_and_reaps_handles() {
        let pool = WorkerPool::with_idle_timeout("idle", 2, 2, Some(Duration::from_millis(30)));
        let (tx, rx) = crossbeam_channel::bounded(2);
        for _ in 0..2 {
            let tx = tx.clone();
            pool.try_submit(move || {
                thread::sleep(Duration::from_millis(15));
                let _ = tx.send(());
            })
            .unwrap();
        }
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.metrics().0 != 0 {
            assert!(Instant::now() < deadline, "workers did not scale down");
            thread::sleep(Duration::from_millis(10));
        }
        // Exited handles are waiting in finished until the next submit reaps them.
        assert!(pool.metrics().2 >= 1);
        let (tx2, rx2) = crossbeam_channel::bounded(1);
        pool.try_submit(move || {
            let _ = tx2.send(());
        })
        .unwrap();
        rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        let (_, handles_len, finished_len, _) = pool.metrics();
        assert_eq!(finished_len, 0);
        assert_eq!(handles_len, 1);
    }

    #[test]
    fn drop_drains_remaining_queued_tasks() {
        let pool = WorkerPool::new("drain", 1, 8);
        let count = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        {
            let count = Arc::clone(&count);
            pool.try_submit(move || {
                let _ = started_tx.send(());
                let _ = gate_rx.recv();
                count.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        }
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..5 {
            let count = Arc::clone(&count);
            pool.try_submit(move || {
                count.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        }
        drop(gate_tx);
        drop(pool);
        assert_eq!(count.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn dropping_arc_pool_inside_worker_task_does_not_deadlock() {
        let pool = Arc::new(WorkerPool::new("self-drop", 2, 4));
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let (worker2_tx, worker2_rx) = crossbeam_channel::bounded(1);
        let done_count = Arc::new(AtomicUsize::new(0));

        // Occupy a second worker so Drop joins another worker while skipping self-join.
        let dc2 = Arc::clone(&done_count);
        pool.try_submit(move || {
            let _ = worker2_tx.send(());
            thread::sleep(Duration::from_millis(25));
            dc2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        worker2_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let p_in_task = Arc::clone(&pool);
        let dc1 = Arc::clone(&done_count);
        pool.try_submit(move || {
            drop(p_in_task);
            dc1.fetch_add(1, Ordering::SeqCst);
            let _ = done_tx.send(());
        })
        .unwrap();

        drop(pool);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn shutdown_rejects_new_tasks_and_is_idempotent() {
        let pool = WorkerPool::new("shutdown", 1, 2);
        let ran = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let r = Arc::clone(&ran);
        pool.try_submit(move || {
            r.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        pool.shutdown();
        pool.shutdown();
        assert_eq!(
            pool.try_submit(|| {}),
            Err(PoolError::Shutdown {
                name: "shutdown".into(),
            })
        );
        let permit = pool.try_reserve();
        assert_eq!(
            permit.err(),
            Some(PoolError::Shutdown {
                name: "shutdown".into(),
            })
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}
