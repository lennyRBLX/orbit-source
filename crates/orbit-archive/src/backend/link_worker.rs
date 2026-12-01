use std::{
    ffi::c_int,
    sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

struct State<Request, Status> {
    thread: Option<JoinHandle<()>>,
    stopping: bool,
    pending: Option<Request>,
    checking: bool,
    status: Status,
}

pub(super) struct Worker<Request, Status> {
    state: Mutex<State<Request, Status>>,
    changed: Condvar,
    cancel: AtomicBool,
}

pub(super) enum SubmitError {
    Unavailable,
    Busy,
}

impl<Request: Send + 'static, Status: Copy + Send + 'static> Worker<Request, Status> {
    pub(super) const fn new(status: Status) -> Self {
        Self {
            state: Mutex::new(State {
                thread: None,
                stopping: false,
                pending: None,
                checking: false,
                status,
            }),
            changed: Condvar::new(),
            cancel: AtomicBool::new(false),
        }
    }

    pub(super) fn start(&'static self, run: fn(Request, &AtomicBool) -> Status) -> c_int {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.stopping || state.thread.is_some() {
            return libc::EBUSY;
        }
        self.cancel.store(false, Ordering::SeqCst);
        let thread = thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || self.run(run));
        match thread {
            Ok(thread) => {
                state.thread = Some(thread);
                0
            }
            Err(error) => error.raw_os_error().unwrap_or(-1),
        }
    }

    pub(super) fn stop(&'static self) {
        let thread = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(thread) = state.thread.take() else {
                return;
            };
            state.stopping = true;
            self.cancel.store(true, Ordering::SeqCst);
            self.changed.notify_one();
            thread
        };
        let _ = thread.join();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.pending = None;
        state.checking = false;
        state.stopping = false;
    }

    pub(super) fn submit(
        &self,
        prepare: impl FnOnce() -> (Request, Status),
    ) -> Result<(), SubmitError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.thread.is_none() || state.stopping {
            return Err(SubmitError::Unavailable);
        }
        if state.checking {
            return Err(SubmitError::Busy);
        }
        let (request, status) = prepare();
        state.pending = Some(request);
        state.checking = true;
        state.status = status;
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn update(&self, update: impl FnOnce(&mut Status)) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        update(&mut state.status);
    }

    pub(super) fn status(&self) -> (Status, bool) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (state.status, state.checking)
    }

    fn run(&self, process: fn(Request, &AtomicBool) -> Status) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            state = self
                .changed
                .wait_while(state, |state| !state.stopping && state.pending.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            if state.stopping && state.pending.is_none() {
                return;
            }
            let request = state.pending.take().expect("woken worker has a request");
            drop(state);
            let status = process(request, &self.cancel);
            state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.status = status;
            state.checking = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct Exchange {
        running: mpsc::Sender<()>,
        proceed: Option<mpsc::Receiver<()>>,
    }

    fn run(exchange: Exchange, cancel: &AtomicBool) -> u8 {
        exchange.running.send(()).unwrap();
        if let Some(proceed) = exchange.proceed {
            proceed.recv().unwrap();
        }
        u8::from(!cancel.load(Ordering::SeqCst))
    }

    #[test]
    fn tracks_one_request_and_cancels_the_active_worker_when_stopping() {
        static WORKER: Worker<Exchange, u8> = Worker::new(0);
        assert!(matches!(
            WORKER.submit(|| unreachable!()),
            Err(SubmitError::Unavailable)
        ));
        assert_eq!(WORKER.start(run), 0);
        let (running, active) = mpsc::channel();
        let (proceed, wait) = mpsc::channel();
        assert!(
            WORKER
                .submit(|| (
                    Exchange {
                        running,
                        proceed: Some(wait)
                    },
                    2
                ))
                .is_ok()
        );
        active.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(WORKER.status(), (2, true));
        assert!(matches!(
            WORKER.submit(|| unreachable!()),
            Err(SubmitError::Busy)
        ));
        let stop = thread::spawn(|| WORKER.stop());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !WORKER.cancel.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        proceed.send(()).unwrap();
        stop.join().unwrap();
        assert_eq!(WORKER.status(), (0, false));
        assert_eq!(WORKER.start(run), 0);
        WORKER.stop();
    }
}
