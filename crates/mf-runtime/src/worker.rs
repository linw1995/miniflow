use snafu::{ResultExt, Snafu};
use std::{
    any::Any,
    cell::Cell,
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Arc, Condvar, Mutex, Weak, mpsc},
    thread::{self, JoinHandle},
};

thread_local! {
    static CURRENT_WORKER: Cell<usize> = const { Cell::new(0) };
}

#[derive(Debug, Snafu)]
#[snafu(display("could not start workflow worker {worker}: {source}"))]
pub struct WorkerPoolError {
    pub worker: usize,
    pub source: io::Error,
}

/// Reusable bounded threads with one waiting queue slot per worker.
///
/// The synchronous handler owns result delivery and task panic handling. Dropping the pool closes
/// submissions and joins its threads. A runtime worker can execute queued nested jobs on its current
/// thread while waiting for children. Zero workers accept no jobs.
pub struct WorkerPool<Job> {
    state: Arc<WorkerState<Job>>,
    handler: Arc<WorkerHandler<Job>>,
    threads: Vec<JoinHandle<()>>,
}

type WorkerHandler<Job> = dyn Fn(Job) + Send + Sync + 'static;

struct WorkerQueue<Job> {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct WorkerState<Job> {
    queue: Mutex<WorkerQueue<Job>>,
    available: Condvar,
    space: Condvar,
    capacity: usize,
}

/// A cloneable submission handle that does not keep its worker pool alive.
pub struct WorkerHandle<Job> {
    state: Weak<WorkerState<Job>>,
    handler: Weak<WorkerHandler<Job>>,
    worker_count: usize,
}

impl<Job> Clone for WorkerHandle<Job> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            handler: self.handler.clone(),
            worker_count: self.worker_count,
        }
    }
}

impl<Job: Send + 'static> std::fmt::Debug for WorkerHandle<Job> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("worker_count", &self.worker_count)
            .field("active", &self.is_active())
            .finish()
    }
}

/// An owned synchronous task for a runtime worker.
pub struct WorkerJob(Box<dyn FnOnce() + Send + 'static>);

impl WorkerJob {
    pub fn new(run: impl FnOnce() + Send + 'static) -> Self {
        Self(Box::new(run))
    }

    pub fn run(self) {
        (self.0)();
    }
}

impl<Job: Send + 'static> WorkerPool<Job> {
    pub fn new(
        worker_count: usize,
        handler: impl Fn(Job) + Send + Sync + 'static,
    ) -> Result<Self, WorkerPoolError> {
        let state = Arc::new(WorkerState {
            queue: Mutex::new(WorkerQueue {
                jobs: VecDeque::new(),
                closed: false,
            }),
            available: Condvar::new(),
            space: Condvar::new(),
            capacity: worker_count,
        });
        let handler: Arc<WorkerHandler<Job>> = Arc::new(handler);
        let mut pool = Self {
            state,
            handler: Arc::clone(&handler),
            threads: Vec::new(),
        };
        for worker in 0..worker_count {
            let state = Arc::clone(&pool.state);
            let handler = Arc::clone(&handler);
            pool.threads.push(
                thread::Builder::new()
                    .name(format!("workflow-worker-{worker}"))
                    .spawn(move || {
                        let worker_id = Arc::as_ptr(&state) as usize;
                        let previous = CURRENT_WORKER.with(|current| current.replace(worker_id));
                        loop {
                            let job = {
                                let mut queue = state.queue.lock().unwrap();
                                while queue.jobs.is_empty() && !queue.closed {
                                    queue = state.available.wait(queue).unwrap();
                                }
                                let job = queue.jobs.pop_front();
                                if job.is_some() {
                                    state.space.notify_one();
                                }
                                job
                            };
                            let Some(job) = job else { break };
                            handler(job);
                        }
                        CURRENT_WORKER.with(|current| current.set(previous));
                    })
                    .context(WorkerPoolSnafu { worker })?,
            );
        }
        Ok(pool)
    }

    pub fn worker_count(&self) -> usize {
        self.threads.len()
    }

    pub fn try_submit(&self, job: Job) -> Result<(), mpsc::TrySendError<Job>> {
        self.handle().try_submit(job)
    }

    pub fn handle(&self) -> WorkerHandle<Job> {
        WorkerHandle {
            state: Arc::downgrade(&self.state),
            handler: Arc::downgrade(&self.handler),
            worker_count: self.worker_count(),
        }
    }
}

impl<Job> Drop for WorkerPool<Job> {
    fn drop(&mut self) {
        let mut queue = self.state.queue.lock().unwrap();
        queue.closed = true;
        drop(queue);
        self.state.available.notify_all();
        self.state.space.notify_all();
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

impl<Job: Send + 'static> WorkerHandle<Job> {
    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    pub fn try_submit(&self, job: Job) -> Result<(), mpsc::TrySendError<Job>> {
        if self.worker_count == 0 {
            return Err(mpsc::TrySendError::Disconnected(job));
        }
        let Some(state) = self.state.upgrade() else {
            return Err(mpsc::TrySendError::Disconnected(job));
        };
        let mut queue = state.queue.lock().unwrap();
        if queue.closed {
            return Err(mpsc::TrySendError::Disconnected(job));
        }
        if queue.jobs.len() >= state.capacity {
            return Err(mpsc::TrySendError::Full(job));
        }
        queue.jobs.push_back(job);
        state.available.notify_one();
        Ok(())
    }

    /// Waits for queue space, helping queued jobs when called by a worker in this pool.
    pub fn submit(&self, job: Job) -> Result<(), mpsc::TrySendError<Job>> {
        if self.worker_count == 0 {
            return Err(mpsc::TrySendError::Disconnected(job));
        }
        let Some(state) = self.state.upgrade() else {
            return Err(mpsc::TrySendError::Disconnected(job));
        };
        let mut job = Some(job);
        let mut queue = state.queue.lock().unwrap();
        loop {
            if queue.closed {
                return Err(mpsc::TrySendError::Disconnected(
                    job.take().expect("unsubmitted worker job"),
                ));
            }
            if queue.jobs.len() < state.capacity {
                queue
                    .jobs
                    .push_back(job.take().expect("unsubmitted worker job"));
                state.available.notify_one();
                return Ok(());
            }

            let helper_job = if self.is_current_worker() {
                queue.jobs.pop_front()
            } else {
                None
            };
            if let Some(helper_job) = helper_job {
                state.space.notify_one();
                drop(queue);
                self.execute(helper_job);
                queue = state.queue.lock().unwrap();
            } else {
                queue = state.space.wait(queue).unwrap();
            }
        }
    }

    pub fn is_current_worker(&self) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let worker_id = Arc::as_ptr(&state) as usize;
        CURRENT_WORKER.with(|current| current.get() == worker_id)
    }

    /// Executes one queued job on the current worker; callers outside this pool do no work.
    pub fn help_one(&self) -> bool {
        if !self.is_current_worker() {
            return false;
        }
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let job = {
            let mut queue = state.queue.lock().unwrap();
            let job = queue.jobs.pop_front();
            if job.is_some() {
                state.space.notify_one();
            }
            job
        };
        if let Some(job) = job {
            self.execute(job);
            true
        } else {
            false
        }
    }

    fn execute(&self, job: Job) {
        if let Some(handler) = self.handler.upgrade() {
            handler(job);
        }
    }

    pub fn is_active(&self) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        !state.queue.lock().unwrap().closed
    }
}

impl WorkerHandle<WorkerJob> {
    /// Runs tasks in the pool and returns results in submission order.
    ///
    /// All tasks finish before a panic is resumed. An inactive pool runs tasks on the caller.
    pub fn run_parallel<T, F>(&self, tasks: Vec<F>) -> Vec<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let count = tasks.len();
        if count == 0 {
            return Vec::new();
        }
        let (sender, receiver) = mpsc::channel();
        let parent_context = opentelemetry::Context::current();
        for (index, task) in tasks.into_iter().enumerate() {
            let sender = sender.clone();
            let parent_context = parent_context.clone();
            let job = WorkerJob::new(move || {
                let _guard = parent_context.attach();
                let result = catch_unwind(AssertUnwindSafe(task));
                let _ = sender.send((index, result));
            });
            match self.submit(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Disconnected(job)) => job.run(),
                Err(mpsc::TrySendError::Full(_)) => unreachable!("blocking submit returned full"),
            }
        }
        drop(sender);

        let mut results: Vec<Option<Result<T, Box<dyn Any + Send>>>> =
            std::iter::repeat_with(|| None).take(count).collect();
        let mut completed = 0;
        while completed < count {
            if self.help_one() {
                continue;
            }
            let (index, result) = receiver
                .recv()
                .expect("every submitted worker task reports completion");
            results[index] = Some(result);
            completed += 1;
        }

        results
            .into_iter()
            .map(
                |result| match result.expect("every worker task completes") {
                    Ok(value) => value,
                    Err(payload) => resume_unwind(payload),
                },
            )
            .collect()
    }

    /// Runs cooperative pull-loop workers across the calling thread and any immediately
    /// available pool workers without blocking on a saturated pool.
    ///
    /// At most `worker_count` concurrent executions run (1 on the caller plus up to
    /// `worker_count - 1` accepted pool workers). Because every submitted closure drains the
    /// same shared queue, rejecting excess helpers when the pool is full preserves progress
    /// and prevents nested-pool starvation deadlocks.
    pub fn run_cooperative<F>(&self, worker_count: usize, make_worker: impl Fn() -> F)
    where
        F: FnOnce() + Send + 'static,
    {
        if worker_count == 0 {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let parent_context = opentelemetry::Context::current();
        let mut slots = Vec::with_capacity(worker_count.saturating_sub(1));
        for _ in 1..worker_count {
            let slot = Arc::new(Mutex::new(Some(make_worker())));
            let worker_slot = Arc::clone(&slot);
            let sender = sender.clone();
            let parent_context = parent_context.clone();
            let job = WorkerJob::new(move || {
                let Some(task) = worker_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                else {
                    return;
                };
                let _guard = parent_context.attach();
                let result = catch_unwind(AssertUnwindSafe(task));
                let _ = sender.send(result);
            });
            if self.try_submit(job).is_ok() {
                slots.push(slot);
            } else {
                break;
            }
        }
        drop(sender);

        let caller_task = make_worker();
        let mut first_panic = catch_unwind(AssertUnwindSafe(caller_task)).err();

        let mut running = 0usize;
        for slot in slots {
            let unclaimed = slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if unclaimed.is_some() {
                drop(unclaimed);
            } else {
                running += 1;
            }
        }

        let mut completed = 0usize;
        while completed < running {
            if self.help_one() {
                continue;
            }
            let result = receiver
                .recv()
                .expect("every running cooperative worker reports completion");
            if first_panic.is_none()
                && let Err(payload) = result
            {
                first_panic = Some(payload);
            }
            completed += 1;
        }

        if let Some(payload) = first_panic {
            resume_unwind(payload);
        }
    }
}

pub type RuntimeWorkerHandle = WorkerHandle<WorkerJob>;

/// Owned by the outer execution; contexts only retain weak references so queued
/// jobs cannot keep the pool alive or join their own worker during shutdown.
pub struct ExecutionWorkers {
    pool: Mutex<Option<WorkerPool<WorkerJob>>>,
    limit: usize,
}

impl ExecutionWorkers {
    pub fn new(limit: usize) -> Self {
        Self {
            pool: Mutex::new(None),
            limit,
        }
    }

    pub fn handle(&self) -> Option<RuntimeWorkerHandle> {
        self.pool.lock().unwrap().as_ref().map(WorkerPool::handle)
    }

    pub fn initialize(&self) -> Result<RuntimeWorkerHandle, WorkerPoolError> {
        let mut pool = self.pool.lock().unwrap();
        if pool.is_none() {
            *pool = Some(WorkerPool::new(self.limit, WorkerJob::run)?);
        }
        Ok(pool.as_ref().unwrap().handle())
    }
}

impl std::fmt::Debug for ExecutionWorkers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionWorkers")
            .field("limit", &self.limit)
            .field("handle", &self.handle())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashSet,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[test]
    fn concurrent_initialization_shares_one_execution_pool() {
        let workers = ExecutionWorkers::new(4);
        assert!(workers.handle().is_none());
        let starts = std::sync::Barrier::new(4);
        let handles = thread::scope(|scope| {
            let starts = &starts;
            let workers = &workers;
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(move || {
                        starts.wait();
                        workers.initialize().unwrap()
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(
            handles
                .iter()
                .all(|handle| handle.state.ptr_eq(&handles[0].state))
        );
        drop(workers);
        assert!(handles.iter().all(|handle| !handle.is_active()));
    }

    #[test]
    fn reuses_bounded_workers_and_drains_accepted_jobs_on_drop() {
        let (started, received) = mpsc::channel();
        let (unlock, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let completed = Arc::new(AtomicUsize::new(0));
        let finished = Arc::clone(&completed);
        let pool = WorkerPool::new(2, move |job| {
            started.send((job, thread::current().id())).unwrap();
            let _ = blocked.lock().unwrap().recv();
            finished.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        // Unblock handlers before dropping the pool if an assertion fails.
        let release_workers = unlock;
        assert_eq!(pool.worker_count(), 2);
        pool.try_submit(1).unwrap();
        pool.try_submit(2).unwrap();
        let mut calls = vec![
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        pool.try_submit(3).unwrap();
        pool.try_submit(4).unwrap();
        assert!(matches!(
            pool.try_submit(5),
            Err(mpsc::TrySendError::Full(5))
        ));
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        drop(release_workers);
        drop(pool);
        assert_eq!(completed.load(Ordering::SeqCst), 4);
        calls.extend(received);
        let workers: HashSet<_> = calls.iter().map(|(_, worker)| *worker).collect();
        let mut jobs: Vec<_> = calls.into_iter().map(|(job, _)| job).collect();
        jobs.sort_unstable();
        assert_eq!(workers.len(), 2);
        assert_eq!(jobs, [1, 2, 3, 4]);
    }

    #[test]
    fn zero_workers_return_the_unsubmitted_job() {
        let pool = WorkerPool::new(0, |_: usize| unreachable!()).unwrap();
        assert_eq!(pool.worker_count(), 0);
        assert!(matches!(
            pool.try_submit(7),
            Err(mpsc::TrySendError::Disconnected(7))
        ));
    }

    #[test]
    fn a_waiting_worker_helps_nested_work_on_its_existing_thread() {
        let pool = WorkerPool::new(2, WorkerJob::run).unwrap();
        let (blocker_started, started) = mpsc::channel();
        let (release_blocker, blocker_released) = mpsc::channel();
        pool.try_submit(WorkerJob::new(move || {
            blocker_started.send(()).unwrap();
            let _ = blocker_released.recv();
        }))
        .unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();

        let (child_ran, child_thread) = mpsc::channel();
        let (completed, completion) = mpsc::channel();
        let handle = pool.handle();
        pool.try_submit(WorkerJob::new(move || {
            let parent_thread = thread::current().id();
            let result = handle.run_parallel(vec![move || {
                child_ran.send(thread::current().id()).unwrap();
                42
            }]);
            completed.send((parent_thread, result)).unwrap();
        }))
        .unwrap();

        let child_thread = match child_thread.recv_timeout(Duration::from_millis(250)) {
            Ok(thread) => thread,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                release_blocker.send(()).unwrap();
                child_thread.recv_timeout(Duration::from_secs(2)).unwrap()
            }
            Err(error) => panic!("nested job did not run: {error}"),
        };
        let _ = release_blocker.send(());
        let (parent_thread, result) = completion.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(child_thread, parent_thread);
        assert_eq!(result, [42]);
        assert_eq!(pool.worker_count(), 2);
    }

    #[test]
    fn parallel_jobs_drain_before_resuming_a_panic() {
        let pool = WorkerPool::new(2, WorkerJob::run).unwrap();
        let completed = Arc::new(AtomicUsize::new(0));
        let finished = Arc::clone(&completed);
        let jobs: Vec<Box<dyn FnOnce() + Send>> = vec![
            Box::new(|| panic!("worker task panicked")),
            Box::new(move || {
                thread::sleep(Duration::from_millis(10));
                finished.fetch_add(1, Ordering::SeqCst);
            }),
        ];
        let result = catch_unwind(AssertUnwindSafe(|| pool.handle().run_parallel(jobs)));

        assert!(result.is_err());
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cooperative_workers_handle_empty_saturated_nested_and_panicking_runs() {
        let pool = WorkerPool::new(2, WorkerJob::run).unwrap();
        let handle = pool.handle();

        // Zero workers is a no-op without invoking the factory.
        handle.run_cooperative(0, || -> fn() {
            panic!("zero cooperative workers must not invoke factory")
        });

        // Saturated pool reclaims unclaimed helpers immediately on the caller without blocking.
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        for _ in 0..2 {
            let started_tx = started_tx.clone();
            let release_rx = Arc::clone(&release_rx);
            pool.try_submit(WorkerJob::new(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv();
            }))
            .unwrap();
        }
        for _ in 0..2 {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let ran = Arc::new(AtomicUsize::new(0));
        handle.run_cooperative(4, {
            let ran = Arc::clone(&ran);
            move || {
                let ran = Arc::clone(&ran);
                move || {
                    ran.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        for _ in 0..2 {
            release_tx.send(()).unwrap();
        }
        // Let the blocked workers drain the reclaimed no-op wrappers.
        thread::sleep(Duration::from_millis(20));

        // Helper panic propagates cleanly after the helper has started and finished.
        let worker_done = Arc::new(AtomicUsize::new(0));
        let next_id = Arc::new(AtomicUsize::new(0));
        let (helper_started_tx, helper_started_rx) = mpsc::channel();
        let helper_started_rx = Arc::new(Mutex::new(helper_started_rx));
        let panic_res = catch_unwind(AssertUnwindSafe(|| {
            handle.run_cooperative(2, {
                let worker_done = Arc::clone(&worker_done);
                let next_id = Arc::clone(&next_id);
                let helper_started_tx = helper_started_tx.clone();
                let helper_started_rx = Arc::clone(&helper_started_rx);
                move || {
                    let id = next_id.fetch_add(1, Ordering::SeqCst);
                    let worker_done = Arc::clone(&worker_done);
                    let helper_started_tx = helper_started_tx.clone();
                    let helper_started_rx = Arc::clone(&helper_started_rx);
                    move || {
                        if id == 0 {
                            helper_started_tx.send(()).unwrap();
                            worker_done.fetch_add(1, Ordering::SeqCst);
                            panic!("helper worker panicked");
                        } else {
                            let _ = helper_started_rx
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(2));
                        }
                    }
                }
            });
        }));
        assert!(panic_res.is_err());
        assert_eq!(worker_done.load(Ordering::SeqCst), 1);

        // Calling run_cooperative from inside a pool worker exercises help_one cleanly.
        let (done_tx, done_rx) = mpsc::channel();
        let nested_handle = handle.clone();
        pool.try_submit(WorkerJob::new(move || {
            let count = Arc::new(AtomicUsize::new(0));
            nested_handle.run_cooperative(2, {
                let count = Arc::clone(&count);
                move || {
                    let count = Arc::clone(&count);
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            done_tx.send(count.load(Ordering::SeqCst)).unwrap();
        }))
        .unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap() >= 1);
    }
}
