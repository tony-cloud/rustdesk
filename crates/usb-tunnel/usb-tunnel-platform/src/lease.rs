use std::{
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex},
    thread,
};
use tokio::sync::watch;

type Completion = Option<Arc<io::Result<()>>>;

struct Restore {
    action: Option<Box<dyn FnOnce() -> io::Result<()> + Send>>,
    completion: watch::Sender<Completion>,
}

impl Restore {
    fn run(&mut self) {
        let Some(action) = self.action.take() else {
            return;
        };
        let result = catch_unwind(AssertUnwindSafe(action))
            .unwrap_or_else(|_| Err(io::Error::other("USB driver restoration panicked")));
        if let Err(error) = &result {
            log::trace!("USB driver restoration failed: {error}");
        }
        self.completion.send_replace(Some(Arc::new(result)));
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        // If the OS cannot create a cleanup thread, spawn drops its closure
        // here. Restore synchronously as a last resort.
        self.run();
    }
}

/// A physical binding or virtual port. Cleanup outlives the stream, any
/// cancelled waiter and the caller's Tokio runtime.
#[must_use = "dropping the lease starts driver restoration"]
pub struct Lease {
    pending: Mutex<Option<Restore>>,
    result: watch::Receiver<Completion>,
}

impl Lease {
    pub fn new(release: impl FnOnce() -> io::Result<()> + Send + 'static) -> Self {
        let (completion, result) = watch::channel(None);
        Self {
            pending: Mutex::new(Some(Restore {
                action: Some(Box::new(release)),
                completion,
            })),
            result,
        }
    }

    fn start(&self) {
        let pending = self.pending.lock().unwrap().take();
        if let Some(mut restore) = pending {
            if let Err(error) = thread::Builder::new()
                .name("usb-restore".into())
                .spawn(move || restore.run())
            {
                log::trace!("USB restoration ran inline because thread creation failed: {error}");
            }
        }
    }

    /// Every waiter observes the same terminal result. Cancelling a waiter
    /// does not interrupt an unbind or allow a second detach of a reused port.
    pub async fn release(&self) -> io::Result<()> {
        self.start();
        let mut result = self.result.clone();
        loop {
            if let Some(status) = result.borrow_and_update().as_deref() {
                return status
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| io::Error::new(error.kind(), error.to_string()));
            }
            result.changed().await.map_err(io::Error::other)?;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    use tokio::{sync::oneshot, time::timeout};

    #[tokio::test]
    async fn cancelling_a_waiter_preserves_the_restoration_error() {
        let (started, running) = oneshot::channel();
        let (resume, wait) = mpsc::channel();
        let lease = Arc::new(Lease::new(move || {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "reprobe"))
        }));
        let first = lease.clone();
        let waiter = tokio::spawn(async move { first.release().await });
        timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();
        for _ in 0..2 {
            let error = lease.release().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), "reprobe");
        }
    }

    #[tokio::test]
    async fn late_capture_after_cancellation_drops_its_binding() {
        let (started, running) = oneshot::channel();
        let (resume, wait) = mpsc::channel();
        let (done, restored) = oneshot::channel();
        let capture = tokio::spawn(crate::blocking(move || {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            Ok(Lease::new(move || {
                done.send(()).unwrap();
                Ok(())
            }))
        }));
        timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        capture.abort();
        assert!(matches!(capture.await, Err(error) if error.is_cancelled()));
        resume.send(()).unwrap();
        timeout(Duration::from_secs(2), restored)
            .await
            .unwrap()
            .unwrap();
    }
}
