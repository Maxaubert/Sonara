//! The synthesis thread: runs engine calls in order, off the control path.
//! The worker queues jobs, moves the one a play waits for to the front, and
//! drops the jobs of an item that ended (cancelling it if in flight).
use sonara_core::reader::ItemId;
use sonara_engine::{Engine, EngineId, PcmChunk};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// One chunk to synthesize, with the settings it was requested under.
pub(crate) struct Job {
    pub item: ItemId,
    pub chunk: usize,
    pub text: String,
    pub voice: String,
    pub rate: u32,
    pub engine: Arc<dyn Engine>,
}

enum Task {
    /// Prepare an engine; a failure is only logged.
    Warm(Arc<dyn Engine>),
    Chunk(Job),
}

/// What the thread hands back.
pub(crate) enum Done {
    /// One piece of a chunk a streaming engine is still making (#235):
    /// the reader may play it before the chunk is done.
    Part {
        item: ItemId,
        chunk: usize,
        pcm: PcmChunk,
    },
    /// A streamed chunk failed after its first audio: its `Chunk` follows
    /// with the audio that came.
    Cut {
        item: ItemId,
        chunk: usize,
        error: sonara_engine::Error,
    },
    Chunk {
        item: ItemId,
        chunk: usize,
        /// The engine that made it.
        engine: EngineId,
        result: Result<Vec<PcmChunk>, sonara_engine::Error>,
    },
    WarmFailed {
        engine: EngineId,
        /// The log line.
        message: String,
        /// The engine's error alone (`engine_status.message`).
        error: String,
    },
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    /// The task running and its engine, for cancel: the chunk's item, or
    /// `None` for a warm-up (cancelled only on shutdown).
    in_flight: Option<(Option<ItemId>, Arc<dyn Engine>)>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) struct Synth {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Synth {
    /// Start the thread; `done` is called on it for every finished task.
    pub fn start(done: impl Fn(Done) + Send + 'static) -> std::io::Result<Synth> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
        });
        let s = shared.clone();
        let thread = thread::Builder::new()
            .name("sonara-synth".into())
            .spawn(move || run(&s, done))?;
        Ok(Synth {
            shared,
            thread: Some(thread),
        })
    }

    pub fn warm(&self, engine: Arc<dyn Engine>) {
        self.push(Task::Warm(engine));
    }

    pub fn push_job(&self, job: Job) {
        self.push(Task::Chunk(job));
    }

    fn push(&self, task: Task) {
        self.shared.lock().tasks.push_back(task);
        self.shared.wake.notify_one();
    }

    /// Move the queued job for this chunk to the front: a play waits for it.
    pub fn promote(&self, item: ItemId, chunk: usize) {
        let mut q = self.shared.lock();
        let at = q
            .tasks
            .iter()
            .position(|t| matches!(t, Task::Chunk(j) if j.item == item && j.chunk == chunk));
        if let Some(task) = at.and_then(|i| q.tasks.remove(i)) {
            q.tasks.push_front(task);
        }
    }

    /// The job of `from` now makes `item`'s chunk `chunk`.
    pub fn readdress(&self, from: ItemId, item: ItemId, chunk: usize) {
        let mut q = self.shared.lock();
        for t in q.tasks.iter_mut() {
            if let Task::Chunk(j) = t {
                if j.item == from {
                    (j.item, j.chunk) = (item, chunk);
                }
            }
        }
        if let Some((busy, _)) = &mut q.in_flight {
            if *busy == Some(from) {
                *busy = Some(item);
            }
        }
    }

    /// The item ended: forget its queued jobs and cancel it if in flight.
    pub fn drop_item(&self, item: ItemId) {
        let mut q = self.shared.lock();
        q.tasks
            .retain(|t| !matches!(t, Task::Chunk(j) if j.item == item));
        if let Some((busy, engine)) = &q.in_flight {
            if *busy == Some(item) {
                engine.cancel();
            }
        }
    }

    /// Cancel everything and join the thread. The engine contract makes a
    /// cancelled synthesis end promptly.
    pub fn shutdown(&mut self) {
        {
            let mut q = self.shared.lock();
            q.closed = true;
            q.tasks.clear();
            if let Some((_, engine)) = &q.in_flight {
                engine.cancel();
            }
        }
        self.shared.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Synth {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(shared: &Shared, done: impl Fn(Done)) {
    loop {
        let task = {
            let mut q = shared.lock();
            loop {
                if q.closed {
                    return;
                }
                if let Some(task) = q.tasks.pop_front() {
                    q.in_flight = Some(match &task {
                        Task::Warm(engine) => (None, engine.clone()),
                        Task::Chunk(job) => {
                            // Under the lock `drop_item` takes: its cancel
                            // ends this chunk even before `synthesize` runs.
                            job.engine.begin();
                            (Some(job.item), job.engine.clone())
                        }
                    });
                    break task;
                }
                q = shared.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        match task {
            Task::Warm(engine) => {
                let result =
                    catch_unwind(AssertUnwindSafe(|| engine.warm())).unwrap_or_else(|_| {
                        Err(sonara_engine::Error::Engine(
                            "the engine panicked while warming up".into(),
                        ))
                    });
                shared.lock().in_flight = None;
                if let Err(e) = result {
                    done(Done::WarmFailed {
                        engine: engine.id(),
                        message: format!("engine '{}' is not ready: {e}", engine.id()),
                        error: e.to_string(),
                    });
                }
            }
            Task::Chunk(job) => {
                let streams = job.engine.streams();
                // A panic in the engine (a G2P bug, say) fails this chunk
                // only: the thread lives on and the reader hears the chunk
                // ended, instead of waiting for it forever in silence.
                let result = catch_unwind(AssertUnwindSafe(|| synthesize(&job, streams, &done)))
                    .unwrap_or_else(|_| {
                        Err(sonara_engine::Error::Engine(
                            "the engine panicked while synthesizing".into(),
                        ))
                    });
                shared.lock().in_flight = None;
                done(Done::Chunk {
                    item: job.item,
                    chunk: job.chunk,
                    engine: job.engine.id(),
                    result,
                });
            }
        }
    }
}

fn synthesize(
    job: &Job,
    streams: bool,
    done: &impl Fn(Done),
) -> Result<Vec<PcmChunk>, sonara_engine::Error> {
    job.engine
        .synthesize(&job.text, &job.voice, job.rate)
        .and_then(|stream| {
            if !streams {
                return stream.collect::<Result<Vec<_>, _>>();
            }
            // Each piece goes out as it comes (#235); the whole
            // chunk follows. A failure after audio came keeps
            // that audio (a cancel does not: its item ended).
            let mut all = Vec::new();
            for piece in stream {
                match piece {
                    Ok(pcm) => {
                        done(Done::Part {
                            item: job.item,
                            chunk: job.chunk,
                            pcm: pcm.clone(),
                        });
                        all.push(pcm);
                    }
                    Err(e) if all.is_empty() || matches!(e, sonara_engine::Error::Cancelled) => {
                        return Err(e)
                    }
                    Err(error) => {
                        done(Done::Cut {
                            item: job.item,
                            chunk: job.chunk,
                            error,
                        });
                        break;
                    }
                }
            }
            Ok(all)
        })
}
