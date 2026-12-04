use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

const WORKER_STACK_SIZE: usize = 64 * 1024;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

struct Shared {
    state: Mutex<PoolState>,
    cvar: Condvar,
    max_queue: usize,
    pending: AtomicUsize,
}

pub struct ThreadPool {
    workers: Vec<thread::JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl ThreadPool {
    pub fn new(size: usize, max_queue: usize) -> Self {
        assert!(size > 0, "pool size must be > 0");
        assert!(max_queue > 0, "max_queue must be > 0");

        let shared = Arc::new(Shared {
            state: Mutex::new(PoolState {
                jobs: VecDeque::with_capacity(max_queue.min(256)),
                shutdown: false,
            }),
            cvar: Condvar::new(),
            max_queue,
            pending: AtomicUsize::new(0),
        });

        let mut workers = Vec::with_capacity(size);
        for _ in 0..size {
            let shared_clone = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .stack_size(WORKER_STACK_SIZE)
                .spawn(move || worker_loop(shared_clone))
                .unwrap_or_else(|_| {
                    let s = Arc::clone(&shared);
                    thread::spawn(move || worker_loop(s))
                });
            workers.push(handle);
        }

        Self { workers, shared }
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        self.shared.pending.load(Ordering::Relaxed) > 0
    }

    pub fn try_execute<F>(&self, f: F) -> Result<(), F>
    where
        F: FnOnce() + Send + 'static,
    {
        self.try_execute_with(f, |job| job())
    }

    pub fn try_execute_with<T, F>(&self, item: T, f: F) -> Result<(), T>
    where
        T: Send + 'static,
        F: FnOnce(T) + Send + 'static,
    {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown || state.jobs.len() >= self.shared.max_queue {
            return Err(item);
        }
        state.jobs.push_back(Box::new(move || f(item)));
        self.shared.pending.store(state.jobs.len(), Ordering::Relaxed);
        self.shared.cvar.notify_one();
        Ok(())
    }
}

fn worker_loop(shared: Arc<Shared>) {
    loop {
        let job = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.jobs.is_empty() && !state.shutdown {
                state = shared.cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.shutdown && state.jobs.is_empty() {
                return;
            }
            let job = state.jobs.pop_front();
            shared.pending.store(state.jobs.len(), Ordering::Relaxed);
            job
        };

        if let Some(job) = job {
            job();
        }
    }
}

impl Drop for ThreadPool {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            self.shared.cvar.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn executes_jobs_and_shuts_down_cleanly() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            let pool = ThreadPool::new(2, 16);
            for _ in 0..8 {
                let c = Arc::clone(&counter);
                assert!(pool.try_execute(move || {
                    c.fetch_add(1, Ordering::Relaxed);
                }).is_ok());
            }
        }
        assert_eq!(counter.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn rejects_when_queue_is_full() {
        let pool = ThreadPool::new(1, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        assert!(pool.try_execute(move || {
            let _ = tx.send(());
            let _ = done_rx.recv();
        }).is_ok());
        let _ = rx.recv();

        assert!(pool.try_execute(|| {}).is_ok());
        assert!(pool.has_pending());
        assert!(pool.try_execute(|| {}).is_err());

        let _ = done_tx.send(());
    }
}
