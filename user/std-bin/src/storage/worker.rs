//! One scan thread, one replaceable request: refresh cannot pile up work.
use super::scan::{self, Limits, Snapshot};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

type Done = Box<dyn FnOnce(u64, Result<Snapshot, String>) + Send>;
struct Request {
    generation: u64,
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    done: Done,
}
#[derive(Default)]
struct Shared {
    generation: u64,
    pending: Option<Request>,
    cancel: Option<Arc<AtomicBool>>,
    closed: bool,
}
pub struct Worker {
    shared: Arc<(Mutex<Shared>, Condvar)>,
}
impl Worker {
    pub fn new() -> std::io::Result<Self> {
        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let state = shared.clone();
        thread::Builder::new()
            .name("storage-scan".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let (lock, wake) = &*state;
                loop {
                    let request = {
                        let mut state = lock.lock().unwrap();
                        while state.pending.is_none() && !state.closed {
                            state = wake.wait(state).unwrap();
                        }
                        if state.closed {
                            return;
                        }
                        state.pending.take().unwrap()
                    };
                    let result = scan::scan(&request.path, &request.cancel, Limits::default());
                    let wanted = {
                        let state = lock.lock().unwrap();
                        !state.closed && state.generation == request.generation
                    };
                    if wanted {
                        (request.done)(request.generation, result);
                    }
                }
            })?;
        Ok(Self { shared })
    }
    /// Returns the generation of the scan. `done` receives it with the result
    /// on the scan thread, unless the request is replaced or the worker shut down.
    pub fn start(
        &self,
        path: PathBuf,
        done: impl FnOnce(u64, Result<Snapshot, String>) + Send + 'static,
    ) -> u64 {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if let Some(cancel) = &state.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        state.cancel = Some(cancel.clone());
        state.pending = Some(Request {
            generation,
            path,
            cancel,
            done: Box::new(done),
        });
        wake.notify_one();
        generation
    }
    pub fn cancel(&self) {
        if let Some(cancel) = &self.shared.0.lock().unwrap().cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    pub fn shutdown(&self) {
        let mut state = self.shared.0.lock().unwrap();
        state.closed = true;
        state.pending = None;
        if let Some(cancel) = &state.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.shared.1.notify_one();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    const MISSING: &str = "/scarlet-storage-test-path-does-not-exist";
    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn repeated_requests_publish_only_the_latest_generation() {
        let worker = Worker::new().unwrap();
        // Holds up the scan thread, so that every later request has to wait.
        let (entered, running) = mpsc::channel();
        let (resume, blocked) = mpsc::channel::<()>();
        worker.start(PathBuf::from(MISSING), move |_, _| {
            entered.send(()).unwrap();
            let _ = blocked.recv();
        });
        running.recv_timeout(TIMEOUT).unwrap();

        let (results, received) = mpsc::channel();
        let start = |path: PathBuf| {
            let results = results.clone();
            worker.start(path, move |generation, result| {
                results.send((generation, result.is_err())).unwrap();
            })
        };
        for _ in 0..20 {
            start(std::env::temp_dir());
        }
        worker.cancel();
        let last = start(PathBuf::from(MISSING));
        drop(results);
        resume.send(()).unwrap();
        assert_eq!(received.recv_timeout(TIMEOUT), Ok((last, true)));
        assert_eq!(
            received.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
