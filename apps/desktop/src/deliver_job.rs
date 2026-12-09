//! Delivery runs on a worker thread; the UI polls `Msg`s each frame.

use std::path::PathBuf;
use std::time::Instant;

use crossbeam_channel::{unbounded, Receiver, Sender};

use apature_deliver::{send_cancellable, test_connection, CancelToken, Event, Report, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Sending,
    Sent,
    Failed,
    Cancelled,
}

pub enum Msg {
    Event(Event),
    Done(Result<Report, String>),
    /// A Settings connection test finished (it runs off the UI thread).
    TestDone {
        name: String,
        result: Result<(), String>,
    },
}

pub struct Running {
    pub target: String,
    pub files: Vec<PathBuf>,
    pub statuses: Vec<Status>,
    pub errors: Vec<Option<String>>,
    pub bytes: u64,
    pub started: Instant,
    pub done: Option<Result<Report, String>>,
    /// Set by the Cancel button; the send stops at the next boundary.
    pub cancel: CancelToken,
    /// The user asked to cancel (UI shows "Cancelling…" until Done).
    pub cancelling: bool,
}

impl Running {
    pub fn cancel(&mut self) {
        self.cancelling = true;
        self.cancel.cancel();
    }
}

pub struct DeliverJobs {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
}

impl DeliverJobs {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = unbounded();
        DeliverJobs { tx, rx, ctx }
    }

    pub fn try_recv(&self) -> Option<Msg> {
        self.rx.try_recv().ok()
    }

    pub fn start(&self, target: Target, secret: String, files: Vec<PathBuf>) -> Running {
        let n = files.len();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let t2 = target.clone();
        let f2 = files.clone();
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let started = std::thread::Builder::new()
            .name("deliver".into())
            .spawn(move || {
                let result = send_cancellable(&t2, &secret, &f2, &token, |e| {
                    let _ = tx.send(Msg::Event(e));
                    ctx.request_repaint();
                })
                .map_err(|e| e.to_string());
                let _ = tx.send(Msg::Done(result));
                ctx.request_repaint();
            });
        if let Err(e) = started {
            log::error!("could not start the deliver thread: {e}");
        }
        Running {
            target: target.name,
            files,
            statuses: vec![Status::Waiting; n],
            errors: vec![None; n],
            bytes: 0,
            started: Instant::now(),
            done: None,
            cancel,
            cancelling: false,
        }
    }

    /// Run a connection test on a worker thread; the result arrives as
    /// [`Msg::TestDone`]. The caller tracks which test is pending and
    /// ignores further clicks until it lands. Returns immediately.
    pub fn test(&self, target: Target, secret: String) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let name = target.name.clone();
        let fallback_name = name.clone();
        let started = std::thread::Builder::new()
            .name("deliver-test".into())
            .spawn(move || {
                let result = test_connection(&target, &secret).map_err(|e| e.to_string());
                let _ = tx.send(Msg::TestDone { name, result });
                ctx.request_repaint();
            });
        if let Err(e) = started {
            log::error!("could not start the deliver test thread: {e}");
            let _ = self.tx.send(Msg::TestDone {
                name: fallback_name,
                result: Err(format!("could not start test: {e}")),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn folder_target(dir: &PathBuf) -> Target {
        Target {
            name: "Desk".into(),
            kind: apature_deliver::Kind::Folder,
            host: String::new(),
            port: 0,
            user: String::new(),
            dir: dir.to_string_lossy().into_owned(),
            key_file: None,
        }
    }

    /// The connection test runs on a worker: `test()` returns at once and
    /// the result arrives as a Msg (audit P1-7: it used to block the UI
    /// thread for the whole connect).
    #[test]
    fn connection_test_returns_immediately_and_reports_by_msg() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = DeliverJobs::new(egui::Context::default());
        jobs.test(folder_target(&dir.path().to_path_buf()), String::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(msg) = jobs.try_recv() {
                match msg {
                    Msg::TestDone { name, result } => {
                        assert_eq!(name, "Desk");
                        assert!(result.is_ok(), "{result:?}");
                        break;
                    }
                    _ => panic!("unexpected msg before TestDone"),
                }
            }
            assert!(Instant::now() < deadline, "TestDone never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Running::cancel flips the token the send loop watches.
    #[test]
    fn running_cancel_sets_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("A.JPG");
        std::fs::write(&f, vec![7u8; 50_000_000]).unwrap();
        let jobs = DeliverJobs::new(egui::Context::default());
        let mut r = jobs.start(
            folder_target(&dir.path().join("desk")),
            String::new(),
            vec![f],
        );
        r.cancel();
        assert!(r.cancelling);
        assert!(r.cancel.is_cancelled());
    }
}
