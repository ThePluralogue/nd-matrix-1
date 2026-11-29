//! Persistent render workers and the per-block hand-over (`RenderPool`).
//!
//! The pool is built once (threads and scratch allocated there, never per block). Per block the
//! caller publishes a [`Job`] and bumps a generation counter; the workers, which spin a short
//! while after a block and then park, wake and claim task indices from an atomic counter, as does
//! the caller itself. A worker that is asleep or late simply claims nothing: the caller renders
//! those tasks, so the block always completes and a late worker can at worst stretch the tail of
//! the one task it holds. The caller returns once every task reported done.
//!
//! No lock anywhere; the caller never blocks on a system call (`unpark` is an atomic swap unless
//! the target is parked, then one wake call per worker).

use super::job::{Job, Scratch, TASKS};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a worker spins for the next block before it parks. ASSUMED: 200 us covers the
/// jitter between consecutive callbacks of one device buffer without holding a core between
/// blocks; measured only as "no late blocks" in `ns4 bench --gui --threads`. A parked worker
/// costs the caller one wake call and the worker's wake latency on the next block.
const SPIN_BEFORE_PARK: Duration = Duration::from_micros(200);

/// What the caller and the workers share.
struct Shared {
    /// Block number; a change wakes the workers.
    generation: AtomicU64,
    /// Next task index to claim; `TASKS` or more means the block is fully handed out.
    claim: AtomicUsize,
    /// Tasks finished in the current block.
    done: AtomicUsize,
    stop: AtomicBool,
    /// The current block's job. Written by [`RenderPool::run`] while no task of the previous block
    /// is unfinished and the claim counter is exhausted, before the `Release` store that resets the
    /// counter; read by a thread only after it claimed an index below `TASKS` (`AcqRel`), which
    /// orders the read after that write.
    job: UnsafeCell<Job>,
    blocks: AtomicU64,
    main_tasks: AtomicU64,
    worker_tasks: AtomicU64,
}

// SAFETY: `job` is the only non-atomic field and its accesses are ordered through `claim` as the
// field doc says; everything else is atomic.
unsafe impl Sync for Shared {}

/// Counters of the blocks rendered so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub blocks: u64,
    /// Tasks the calling thread rendered itself.
    pub main_tasks: u64,
    /// Tasks the workers rendered.
    pub worker_tasks: u64,
}

/// The worker threads and the scratch of the block-parallel render (see the module docs).
pub struct RenderPool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    scratch: Box<Scratch>,
}

impl RenderPool {
    /// A pool with `workers` threads (`0`: every block renders on the calling thread, through the
    /// same path).
    pub fn new(workers: usize) -> Self {
        Self::with_start_hook(workers, None)
    }

    /// [`Self::new`] whose workers each call `on_start` once before their first block (the
    /// desktop app raises their scheduling class with it). A thread that fails to spawn is left
    /// out; [`Self::workers`] tells how many run.
    pub fn with_start_hook(workers: usize, on_start: Option<fn()>) -> Self {
        let shared = Arc::new(Shared {
            generation: AtomicU64::new(0),
            claim: AtomicUsize::new(TASKS),
            done: AtomicUsize::new(TASKS),
            stop: AtomicBool::new(false),
            job: UnsafeCell::new(Job::idle()),
            blocks: AtomicU64::new(0),
            main_tasks: AtomicU64::new(0),
            worker_tasks: AtomicU64::new(0),
        });
        let workers = (0..workers)
            .filter_map(|i| {
                let shared = Arc::clone(&shared);
                thread::Builder::new()
                    .name(format!("ns4-render-{i}"))
                    .spawn(move || worker(&shared, on_start))
                    .ok()
            })
            .collect();
        Self {
            shared,
            workers,
            scratch: Box::new(Scratch::new()),
        }
    }

    /// Worker threads running.
    pub fn workers(&self) -> usize {
        self.workers.len()
    }

    pub fn stats(&self) -> PoolStats {
        let s = &self.shared;
        PoolStats {
            blocks: s.blocks.load(Ordering::Relaxed),
            main_tasks: s.main_tasks.load(Ordering::Relaxed),
            worker_tasks: s.worker_tasks.load(Ordering::Relaxed),
        }
    }

    pub(super) fn scratch(&self) -> &Scratch {
        &self.scratch
    }

    pub(super) fn scratch_mut(&mut self) -> &mut Scratch {
        &mut self.scratch
    }

    /// Renders `job` (built on the caller's engine and this pool's scratch) with the workers and
    /// this thread, returning when every task is done.
    pub(super) fn run(&mut self, job: Job) {
        if job.frames == 0 {
            return;
        }
        let s = &*self.shared;
        // SAFETY: the previous `run` returned only after `done == TASKS`, and the claim counter
        // has been exhausted since, so no thread reads `job` now: a thread reads it only after a
        // claim below `TASKS`, which the `Release` store below publishes together with this write.
        unsafe { *s.job.get() = job };
        s.done.store(0, Ordering::Relaxed);
        s.claim.store(0, Ordering::Release);
        s.generation.fetch_add(1, Ordering::Release);
        s.blocks.fetch_add(1, Ordering::Relaxed);
        for w in &self.workers {
            w.thread().unpark();
        }
        // This thread takes tasks too: with every worker asleep it renders the whole block.
        while let Some(idx) = claim(s) {
            // SAFETY: `job` points into the caller's engine and this pool's scratch, both borrowed
            // for this call; `idx` was claimed once.
            unsafe { job.run(idx) };
            s.done.fetch_add(1, Ordering::Release);
            s.main_tasks.fetch_add(1, Ordering::Relaxed);
        }
        while s.done.load(Ordering::Acquire) < TASKS {
            std::hint::spin_loop();
        }
    }
}

impl Drop for RenderPool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for w in &self.workers {
            w.thread().unpark();
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

/// The next unclaimed task of the current block, if any.
fn claim(s: &Shared) -> Option<usize> {
    let idx = s.claim.fetch_add(1, Ordering::AcqRel);
    (idx < TASKS).then_some(idx)
}

/// Body of a worker thread: wait for a new block, claim and run its tasks, repeat until `stop`.
fn worker(s: &Shared, on_start: Option<fn()>) {
    if let Some(f) = on_start {
        f();
    }
    let mut seen = s.generation.load(Ordering::Acquire);
    loop {
        let mut since = Instant::now();
        loop {
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            let g = s.generation.load(Ordering::Acquire);
            if g != seen {
                seen = g;
                break;
            }
            if since.elapsed() < SPIN_BEFORE_PARK {
                std::hint::spin_loop();
            } else {
                // A wake that came before this call left a token, so no block is missed.
                thread::park();
                since = Instant::now();
            }
        }
        while let Some(idx) = claim(s) {
            // SAFETY: a claimed index belongs to the block whose job `run` wrote before it reset
            // the counter (`Release` there, `AcqRel` in `claim`), and `run` keeps the engine and
            // scratch that job points to borrowed until `done` reaches `TASKS`, which waits for
            // this task.
            let job = unsafe { *s.job.get() };
            unsafe { job.run(idx) };
            s.done.fetch_add(1, Ordering::Release);
            s.worker_tasks.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Stage4Engine;

    fn job(e: &mut Stage4Engine, pool: &mut RenderPool, frames: usize) -> Job {
        let ctrl = e.frame_controllers();
        Job::new(e, pool.scratch_mut(), frames, ctrl)
    }

    #[test]
    fn a_pool_without_workers_runs_every_task_on_the_caller() {
        let mut e = Stage4Engine::new(48_000.0);
        let mut pool = RenderPool::new(0);
        assert_eq!(pool.workers(), 0);
        for _ in 0..5 {
            let j = job(&mut e, &mut pool, 32);
            pool.run(j);
        }
        assert_eq!(
            pool.stats(),
            PoolStats {
                blocks: 5,
                main_tasks: 5 * TASKS as u64,
                worker_tasks: 0,
            }
        );
    }

    #[test]
    fn workers_and_the_caller_complete_every_task_and_the_pool_stops_on_drop() {
        let mut e = Stage4Engine::new(48_000.0);
        e.handle_midi(crate::midi::MidiEvent::NoteOn {
            channel: 0,
            note: 60,
            velocity: 100,
        });
        let mut pool = RenderPool::new(3);
        assert_eq!(pool.workers(), 3);
        for _ in 0..200 {
            let j = job(&mut e, &mut pool, 128);
            pool.run(j);
        }
        let s = pool.stats();
        assert_eq!(s.blocks, 200);
        assert_eq!(s.main_tasks + s.worker_tasks, 200 * TASKS as u64);
        assert!(s.worker_tasks > 0, "{s:?}: the workers took part");
        let started = Instant::now();
        drop(pool);
        assert!(started.elapsed() < Duration::from_secs(5), "workers joined");
    }

    #[test]
    fn an_empty_job_is_not_a_block() {
        let mut pool = RenderPool::new(1);
        pool.run(Job::idle());
        assert_eq!(pool.stats(), PoolStats::default());
    }
}
