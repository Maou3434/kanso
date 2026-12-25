//! Persistent zero-idle-CPU worker pool for sub-millisecond parallel SoA queries.
//!
//! Parks worker threads on a `Condvar` (~0% idle CPU) so per-query parallel dispatch
//! incurs < 25 µs overhead without spawning OS threads on every keystroke.
//!
//! Panic & poison safety: worker closures are executed inside `catch_unwind`, mutex/condvar
//! operations never panic on poisoned locks, panics are surfaced via [`PoolError::WorkerPanicked`],
//! and [`Drop`] always wakes and joins all workers deterministically.

use crate::error::PoolError;
use std::cell::UnsafeCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

struct SyncSlot<T>(UnsafeCell<Option<T>>);
// SAFETY: Each worker writes exclusively to its own distinct `worker_idx` slot before
// decrementing `remaining` with `Release` ordering; the caller reads slots only after
// observing `remaining == 0` with `Acquire` ordering.
unsafe impl<T: Send> Sync for SyncSlot<T> {}

struct JobDispatch {
    generation: u64,
    total: usize,
    chunk_count: usize,
    ctx_ptr: *const (),
    out_ptr: *const (),
    run_fn: unsafe fn(*const (), usize, usize, usize, *const ()),
}

// SAFETY: `JobDispatch` pointers remain valid strictly until `remaining` reaches 0 inside `try_execute_chunks`.
unsafe impl Send for JobDispatch {}
// SAFETY: `ctx_ptr` points to a `Sync` closure and each worker writes only to its disjoint output slot.
unsafe impl Sync for JobDispatch {}

struct SharedState {
    shutdown: bool,
    generation: u64,
    job: Option<JobDispatch>,
}

struct PoolSync {
    state: Mutex<SharedState>,
    wake_cvar: Condvar,
    done_lock: Mutex<()>,
    done_cvar: Condvar,
    remaining: AtomicUsize,
    job_panics: AtomicUsize,
}

/// Reusable thread pool tuned for scanning contiguous SoA slabs across all logical cores.
pub struct SearchPool {
    worker_count: usize,
    exec_lock: Mutex<()>,
    sync: Arc<PoolSync>,
    handles: Vec<JoinHandle<()>>,
}

impl Default for SearchPool {
    fn default() -> Self {
        Self::new(kanso_win32::logical_cpu_count().clamp(1, 16))
    }
}

impl SearchPool {
    /// Creates a persistent pool of `worker_count` parked threads.
    #[must_use]
    pub fn new(worker_count: usize) -> Self {
        let count = worker_count.clamp(1, 32);
        let sync = Arc::new(PoolSync {
            state: Mutex::new(SharedState {
                shutdown: false,
                generation: 0,
                job: None,
            }),
            wake_cvar: Condvar::new(),
            done_lock: Mutex::new(()),
            done_cvar: Condvar::new(),
            remaining: AtomicUsize::new(0),
            job_panics: AtomicUsize::new(0),
        });

        let mut handles = Vec::with_capacity(count);
        for worker_idx in 0..count {
            let sync = Arc::clone(&sync);
            handles.push(thread::spawn(move || {
                let mut seen_gen = 0u64;
                loop {
                    let job_info = {
                        let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if guard.shutdown {
                                return;
                            }
                            if guard.generation != seen_gen {
                                if let Some(ref job) = guard.job {
                                    seen_gen = job.generation;
                                    break (
                                        worker_idx,
                                        job.chunk_count,
                                        job.total,
                                        job.ctx_ptr,
                                        job.out_ptr,
                                        job.run_fn,
                                    );
                                }
                            }
                            guard = sync
                                .wake_cvar
                                .wait(guard)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    let (idx, chunk_count, total, ctx_ptr, out_ptr, run_fn) = job_info;
                    if idx < chunk_count {
                        let chunk = total.div_ceil(chunk_count);
                        let start = idx.saturating_mul(chunk);
                        let end = start.saturating_add(chunk).min(total);
                        if start < end {
                            let res = catch_unwind(AssertUnwindSafe(|| {
                                // SAFETY: `try_execute_chunks` guarantees `ctx_ptr` and `out_ptr` outlive
                                // until `remaining` reaches 0, and `idx` is unique to this worker.
                                unsafe { run_fn(ctx_ptr, idx, start, end, out_ptr) };
                            }));
                            if res.is_err() {
                                sync.job_panics.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                    }

                    if sync.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                        let _d = sync.done_lock.lock().unwrap_or_else(|e| e.into_inner());
                        sync.done_cvar.notify_all();
                    }
                }
            }));
        }

        Self {
            worker_count: count,
            exec_lock: Mutex::new(()),
            sync,
            handles,
        }
    }

    #[inline]
    #[must_use]
    pub const fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// Splits `0..total` across worker threads (or runs inline below `min_parallel`), surfacing
    /// any worker panic as [`PoolError::WorkerPanicked`] without poisoning or hanging the pool.
    pub fn try_execute_chunks<T, F>(
        &self,
        total: usize,
        min_parallel: usize,
        f: F,
    ) -> Result<Vec<T>, PoolError>
    where
        T: Send,
        F: Fn(usize, usize) -> T + Sync,
    {
        if total == 0 {
            return Ok(Vec::new());
        }
        if total < min_parallel || self.worker_count <= 1 {
            return match catch_unwind(AssertUnwindSafe(|| f(0, total))) {
                Ok(v) => Ok(vec![v]),
                Err(_) => Err(PoolError::WorkerPanicked { count: 1 }),
            };
        }

        let _exec_guard = self.exec_lock.lock().unwrap_or_else(|e| e.into_inner());
        let chunk_count = self.worker_count.min(total.div_ceil(4096)).max(1);
        let slots: Vec<SyncSlot<T>> = (0..chunk_count)
            .map(|_| SyncSlot(UnsafeCell::new(None)))
            .collect();

        unsafe fn trampoline<T: Send, F: Fn(usize, usize) -> T + Sync>(
            ctx_ptr: *const (),
            worker_idx: usize,
            start: usize,
            end: usize,
            out_ptr: *const (),
        ) {
            // SAFETY: `ctx_ptr` points to `&F` and `out_ptr` points to `&[SyncSlot<T>]`.
            unsafe {
                let func = &*ctx_ptr.cast::<F>();
                let slots_ptr = out_ptr.cast::<SyncSlot<T>>();
                let slot = &*slots_ptr.add(worker_idx);
                let val = func(start, end);
                *slot.0.get() = Some(val);
            }
        }

        self.sync
            .remaining
            .store(self.worker_count, Ordering::Release);
        self.sync.job_panics.store(0, Ordering::Release);
        {
            let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.generation = guard.generation.wrapping_add(1);
            let generation = guard.generation;
            guard.job = Some(JobDispatch {
                generation,
                total,
                chunk_count,
                ctx_ptr: (&raw const f).cast(),
                out_ptr: slots.as_ptr().cast(),
                run_fn: trampoline::<T, F>,
            });
            self.sync.wake_cvar.notify_all();
        }

        {
            let mut dguard = self
                .sync
                .done_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while self.sync.remaining.load(Ordering::Acquire) > 0 {
                dguard = self
                    .sync
                    .done_cvar
                    .wait(dguard)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        {
            let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.job = None;
        }

        let panic_count = self.sync.job_panics.load(Ordering::Acquire);
        if panic_count > 0 {
            return Err(PoolError::WorkerPanicked { count: panic_count });
        }

        let mut results = Vec::with_capacity(chunk_count);
        for slot in slots {
            // SAFETY: All workers have completed (`remaining == 0`), giving exclusive access.
            if let Some(val) = unsafe { (*slot.0.get()).take() } {
                results.push(val);
            }
        }
        Ok(results)
    }

    /// Convenience wrapper over [`Self::try_execute_chunks`] returning an empty Vec on worker panic.
    pub fn execute_chunks<T, F>(&self, total: usize, min_parallel: usize, f: F) -> Vec<T>
    where
        T: Send,
        F: Fn(usize, usize) -> T + Sync,
    {
        self.try_execute_chunks(total, min_parallel, f)
            .unwrap_or_default()
    }
}

impl Drop for SearchPool {
    fn drop(&mut self) {
        {
            let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            self.sync.wake_cvar.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_executes_parallel_chunks_deterministically() {
        let pool = SearchPool::new(4);
        let data: Vec<u64> = (1..=50_000).collect();
        let partials = pool
            .try_execute_chunks(data.len(), 1_000, |start, end| {
                data[start..end].iter().sum::<u64>()
            })
            .expect("pool execution should succeed");
        let total: u64 = partials.into_iter().sum();
        assert_eq!(total, 50_000u64 * 50_001 / 2);
    }

    #[test]
    fn pool_propagates_worker_panic_and_shuts_down_cleanly_even_with_poisoned_state() {
        let pool = SearchPool::new(4);
        let shared = Arc::new(Mutex::new(0usize));

        // Inject a panic in one worker while holding a shared Mutex (poisoning `shared`)
        let res = pool.try_execute_chunks(40_000, 1_000, |start, _end| {
            if start == 0 {
                let mut g = shared.lock().unwrap();
                *g += 1;
                panic!("injected worker failure while holding shared state");
            }
            1usize
        });
        assert_eq!(res, Err(PoolError::WorkerPanicked { count: 1 }));
        assert!(shared.is_poisoned());

        // Pool remains completely healthy for subsequent jobs and drops without hanging!
        let ok = pool
            .try_execute_chunks(20_000, 1_000, |start, end| end - start)
            .expect("pool must recover after worker panic");
        assert_eq!(ok.into_iter().sum::<usize>(), 20_000);
        drop(pool);
    }
}
