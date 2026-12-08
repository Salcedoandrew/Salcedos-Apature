//! Writes marks (rating, colour class, tag), IPTC fields (captions, pads,
//! pastes) and sidecar edits (crops, turns) to disk on a background thread,
//! so a slow drive or a large JPEG never stalls the window. Jobs run one at
//! a time in the order given, so two writes to the same sidecar can never
//! interleave and lose each other's fields. Anything that reads a sidecar
//! from disk first calls [`MarkWriter::wait_idle`] so it never reads stale
//! data. When several jobs pile up for the same photo only the newest is
//! written, except edits, where a crop and a turn touch different fields
//! and both must land; IPTC payloads are partial, so older ones are merged
//! into the surviving job field by field instead of being dropped, and
//! every folded job still reports its own result.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use apature_core::{ColorClassScheme, Marks, PhotoItem};
use apature_metadata::edits;
use apature_metadata::items::{self, JpegMarks};
use apature_metadata::Iptc;

pub struct Job {
    pub seq: u64,
    pub item: PhotoItem,
    pub work: Work,
}

/// One sidecar write. All three kinds are read-modify-write on the sidecar
/// (or the JPEG), so running them one at a time in queue order is what
/// keeps a rating from clobbering a caption.
pub enum Work {
    /// Rating, colour class, tag.
    Marks {
        marks: Marks,
        /// Boxed: the scheme is 216 bytes (eight names), and the other
        /// variants are a few bytes; an unboxed scheme trips
        /// clippy::large_enum_variant and bloats every queued job.
        scheme: Box<ColorClassScheme>,
        policy: JpegMarks,
    },
    /// Caption fields, stationery pad, pasted metadata.
    /// Boxed: an Iptc is ~500 bytes of optional fields, and the other
    /// variants are a few bytes; unboxed it trips
    /// clippy::large_enum_variant and bloats every queued job.
    Iptc { iptc: Box<Iptc>, policy: JpegMarks },
    /// Crop or turn; read-modify-write on the photo's sidecar.
    Edits { change: edits::Change },
}

/// The kind of write, for coalescing and for the failure label in [`Done`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Marks,
    Iptc,
    Edits,
}

impl Work {
    fn kind(&self) -> Kind {
        match self {
            Work::Marks { .. } => Kind::Marks,
            Work::Iptc { .. } => Kind::Iptc,
            Work::Edits { .. } => Kind::Edits,
        }
    }

    /// Short label for the failure message when this write fails.
    fn label(&self) -> &'static str {
        match self {
            Work::Marks { .. } => "marks",
            Work::Iptc { .. } => "metadata",
            Work::Edits { .. } => "edits",
        }
    }
}

pub struct Done {
    pub seq: u64,
    /// The photo's primary path, to find it again (the tab may have changed).
    pub path: PathBuf,
    /// What kind of write this was, for the failure message.
    pub label: &'static str,
    /// Files written, or what went wrong.
    pub result: Result<usize, String>,
}

pub struct MarkWriter {
    tx: Option<Sender<Job>>,
    rx: Receiver<Done>,
    /// Kept here as well as on the thread so a write done inline after the
    /// thread died can still report its result.
    done_tx: Sender<Done>,
    pending: Arc<(Mutex<usize>, Condvar)>,
    handle: Option<JoinHandle<()>>,
    next_seq: u64,
}

/// What a caught panic said, for the log and the failed result.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Run one write, turning a panic into a failed result for that photo. A
/// crafted file or a writer bug must not kill the only writer thread and
/// strand every queued job behind it.
fn run_guarded(job: &Job) -> Result<usize, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job))) {
        Ok(result) => result,
        Err(payload) => {
            let msg = panic_text(&*payload);
            log::error!("writing {} panicked: {msg}", job.item.display_name());
            Err(format!("{} write panicked: {msg}", job.work.label()))
        }
    }
}

/// Everything one batch from the channel owes: run each surviving job, send
/// a [`Done`] for every seq folded into it, and decrement the pending count
/// by the batch size no matter how the jobs went. The decrement is outside
/// the grouping loop so waiters are still woken if grouping itself panics.
fn process_batch<F>(
    batch: Vec<Job>,
    pending: &(Mutex<usize>, Condvar),
    done_tx: &Sender<Done>,
    run_job: F,
) where
    F: Fn(&Job) -> Result<usize, String>,
{
    let n = batch.len();
    let grouped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for coalesced in latest_per_photo(batch) {
            let job = coalesced.job;
            let path = job.item.path().to_path_buf();
            let label = job.work.label();
            let result =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(&job))) {
                    Ok(result) => result,
                    Err(payload) => {
                        let msg = panic_text(&*payload);
                        log::error!("writing {} panicked: {msg}", path.display());
                        Err(format!("{label} write panicked: {msg}"))
                    }
                };
            // Every seq folded into this job reports in with its result: its
            // fields landed (or failed) with the surviving write, so
            // bulk-write completion accounting resolves instead of hanging.
            let mut seqs = coalesced.merged;
            seqs.push(job.seq);
            for seq in seqs {
                let _ = done_tx.send(Done {
                    seq,
                    path: path.clone(),
                    label,
                    result: result.clone(),
                });
            }
        }
    }));
    if grouped.is_err() {
        log::error!("the mark writer lost a batch while grouping jobs");
    }
    let (m, cv) = pending;
    let mut left = m.lock().unwrap_or_else(|e| e.into_inner());
    *left = left.saturating_sub(n);
    cv.notify_all();
}

/// Do one queued write. Runs on the writer thread (and inline, as a
/// fallback, if that thread is gone).
fn run(job: &Job) -> Result<usize, String> {
    match &job.work {
        Work::Marks {
            marks,
            scheme,
            policy,
        } => items::write(&job.item, marks, scheme, *policy)
            .map(|w| w.len())
            .map_err(|e| e.to_string()),
        Work::Iptc { iptc, policy } => items::write_iptc(&job.item, iptc, *policy)
            .map(|w| w.len())
            .map_err(|e| e.to_string()),
        Work::Edits { change } => edits::write(&job.item.sidecar_path(), change)
            .map(|_| 1)
            .map_err(|e| e.to_string()),
    }
}

impl Default for MarkWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkWriter {
    pub fn new() -> Self {
        let (tx, jobs) = mpsc::channel::<Job>();
        let (done_tx, rx) = mpsc::channel::<Done>();
        let thread_done = done_tx.clone();
        let pending = Arc::new((Mutex::new(0usize), Condvar::new()));
        let p = pending.clone();
        let handle = std::thread::Builder::new()
            .name("apature-marks".into())
            .spawn(move || {
                while let Ok(first) = jobs.recv() {
                    let mut batch = vec![first];
                    batch.extend(jobs.try_iter());
                    process_batch(batch, &p, &thread_done, run_guarded);
                }
            })
            .map_err(|e| log::error!("could not start the mark writer: {e}"))
            .ok();
        MarkWriter {
            tx: Some(tx),
            rx,
            done_tx,
            pending,
            handle,
            next_seq: 0,
        }
    }

    /// Queue a marks write; returns its sequence number. Never blocks.
    pub fn submit(
        &mut self,
        item: PhotoItem,
        marks: Marks,
        scheme: ColorClassScheme,
        policy: JpegMarks,
    ) -> u64 {
        let seq = self.next_seq();
        self.enqueue(Job {
            seq,
            item,
            work: Work::Marks {
                marks,
                scheme: Box::new(scheme),
                policy,
            },
        })
    }

    /// Queue an IPTC write (caption, pad, paste); returns its sequence
    /// number. Never blocks.
    pub fn submit_iptc(&mut self, item: PhotoItem, iptc: Iptc, policy: JpegMarks) -> u64 {
        let seq = self.next_seq();
        self.enqueue(Job {
            seq,
            item,
            work: Work::Iptc {
                iptc: Box::new(iptc),
                policy,
            },
        })
    }

    /// Queue a sidecar edit (crop, turn); returns its sequence number.
    /// Never blocks.
    pub fn submit_edits(&mut self, item: PhotoItem, change: edits::Change) -> u64 {
        let seq = self.next_seq();
        self.enqueue(Job {
            seq,
            item,
            work: Work::Edits { change },
        })
    }

    fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn enqueue(&mut self, job: Job) -> u64 {
        let seq = job.seq;
        {
            let (m, _) = &*self.pending;
            *m.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        }
        if let Some(tx) = &self.tx {
            if let Err(mpsc::SendError(job)) = tx.send(job) {
                // The thread is gone (it panicked): write here rather than lose the work.
                let (m, _) = &*self.pending;
                let mut left = m.lock().unwrap_or_else(|e| e.into_inner());
                *left = left.saturating_sub(1);
                log::error!(
                    "mark writer thread gone; writing {} inline",
                    job.item.display_name()
                );
                let path = job.item.path().to_path_buf();
                let label = job.work.label();
                let result = run_guarded(&job);
                // Report the inline write like any other: callers waiting on
                // this seq (bulk writes, flush-on-close) must resolve, not
                // hang because the fallback was silent.
                let _ = self.done_tx.send(Done {
                    seq: job.seq,
                    path,
                    label,
                    result,
                });
            }
        }
        seq
    }

    /// Results finished since the last call.
    pub fn poll(&self) -> Vec<Done> {
        self.rx.try_iter().collect()
    }

    /// Writes queued or running.
    pub fn pending(&self) -> usize {
        *self.pending.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Block until every queued write is on disk (or `timeout` passes).
    /// Returns whether the queue drained.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.pending;
        let left = m.lock().unwrap_or_else(|e| e.into_inner());
        let (left, _) = cv
            .wait_timeout_while(left, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        *left == 0
    }
}

impl Drop for MarkWriter {
    /// Finish every queued write before the app goes away.
    fn drop(&mut self) {
        self.tx = None;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// One job that survived coalescing, plus the sequence numbers of the older
/// jobs folded into it. Each folded seq gets its own [`Done`] with the
/// surviving job's result, so bulk writes waiting on those seqs resolve.
struct Coalesced {
    job: Job,
    merged: Vec<u64>,
    /// Position of the surviving (newest) job in the batch, so the output
    /// keeps queue order.
    pos: usize,
}

/// Fold `older`'s IPTC fields into `newer`: a field set (`Some`) on the
/// newer job wins, `None` keeps the older value. `None` means "leave
/// untouched" when writing, so this is how a paste and a caption for the
/// same photo both land instead of the earlier one silently vanishing.
fn merge_iptc(newer: &mut Iptc, older: &Iptc) {
    macro_rules! field {
        ($f:ident) => {
            if newer.$f.is_none() {
                newer.$f = older.$f.clone();
            }
        };
    }
    field!(title);
    field!(headline);
    field!(description);
    field!(keywords);
    field!(creator);
    field!(creator_title);
    field!(credit);
    field!(source);
    field!(copyright);
    field!(caption_writer);
    field!(city);
    field!(state);
    field!(country);
    field!(country_code);
    field!(sublocation);
    field!(date_created);
    field!(instructions);
    field!(transmission_reference);
    field!(usage_terms);
    field!(gps_latitude);
    field!(gps_longitude);
}

/// Keep only the newest job for each photo and kind, in the order those
/// were queued. Marks and IPTC for the same photo are different kinds and
/// both land; edits are never dropped, because a crop and a turn touch
/// different fields and the earlier one must not vanish.
///
/// IPTC payloads are partial (a paste carries headline/keywords, a caption
/// carries the description), so the newest does not supersede the oldest:
/// older payloads are merged into the surviving job field by field, newer
/// `Some` winning. Marks payloads are complete, so newest-wins stands for
/// them.
fn latest_per_photo(batch: Vec<Job>) -> Vec<Coalesced> {
    let mut groups: HashMap<(PathBuf, Kind), usize> = HashMap::new();
    let mut out: Vec<Coalesced> = Vec::new();
    for (pos, job) in batch.into_iter().enumerate() {
        if job.work.kind() == Kind::Edits {
            out.push(Coalesced {
                job,
                merged: Vec::new(),
                pos,
            });
            continue;
        }
        let key = (job.item.path().to_path_buf(), job.work.kind());
        match groups.get(&key) {
            None => {
                groups.insert(key, out.len());
                out.push(Coalesced {
                    job,
                    merged: Vec::new(),
                    pos,
                });
            }
            Some(&i) => {
                let slot = &mut out[i];
                let old = std::mem::replace(&mut slot.job, job);
                if let (Work::Iptc { iptc: newer, .. }, Work::Iptc { iptc: older, .. }) =
                    (&mut slot.job.work, &old.work)
                {
                    merge_iptc(newer, older);
                }
                slot.merged.push(old.seq);
                slot.pos = pos;
            }
        }
    }
    out.sort_by_key(|c| c.pos);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use apature_core::Rating;

    fn folder(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("apature-markw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn items_in(d: &std::path::Path, names: &[&str]) -> Vec<PhotoItem> {
        for n in names {
            std::fs::write(d.join(n), b"not really a raw").unwrap();
        }
        apature_core::folder::scan(d, &Default::default())
            .unwrap()
            .items
    }

    fn stars(m: u8) -> Marks {
        Marks {
            rating: Rating(m as i8),
            ..Default::default()
        }
    }

    fn read_rating(it: &PhotoItem) -> i8 {
        items::read(it)
            .effective(it, &ColorClassScheme::default())
            .rating
            .0
    }

    #[test]
    fn writes_land_off_thread_and_wait_idle_flushes() {
        let d = folder("flush");
        let its = items_in(&d, &["A.RAF", "B.RAF"]);
        let mut w = MarkWriter::new();
        let s = ColorClassScheme::default();
        for it in &its {
            w.submit(it.clone(), stars(5), s.clone(), JpegMarks::Sidecar);
        }
        assert!(w.wait_idle(Duration::from_secs(10)));
        assert_eq!(w.pending(), 0);
        for it in &its {
            assert_eq!(read_rating(it), 5, "{}", it.display_name());
        }
        let done = w.poll();
        assert!(!done.is_empty());
        assert!(done.iter().all(|d| d.result == Ok(1)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_newest_mark_wins_when_writes_pile_up() {
        let d = folder("order");
        let it = items_in(&d, &["C.RAF"]).remove(0);
        let mut w = MarkWriter::new();
        let s = ColorClassScheme::default();
        for r in [1, 2, 3, 4, 5, 0, 5] {
            w.submit(it.clone(), stars(r), s.clone(), JpegMarks::Sidecar);
        }
        assert!(w.wait_idle(Duration::from_secs(10)));
        assert_eq!(read_rating(&it), 5);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dropping_the_writer_finishes_queued_writes() {
        let d = folder("drop");
        let it = items_in(&d, &["D.RAF"]).remove(0);
        {
            let mut w = MarkWriter::new();
            w.submit(
                it.clone(),
                stars(3),
                ColorClassScheme::default(),
                JpegMarks::Sidecar,
            );
        }
        assert_eq!(read_rating(&it), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn coalescing_keeps_one_job_per_photo_and_kind_in_queue_order() {
        let d = folder("coalesce");
        let its = items_in(&d, &["E.RAF", "F.RAF"]);
        let job = |seq, i: usize| Job {
            seq,
            item: its[i].clone(),
            work: Work::Marks {
                marks: stars(1),
                scheme: Box::new(ColorClassScheme::default()),
                policy: JpegMarks::Sidecar,
            },
        };
        let kept: Vec<u64> = latest_per_photo(vec![job(1, 0), job(2, 1), job(3, 0)])
            .iter()
            .map(|c| c.job.seq)
            .collect();
        assert_eq!(kept, vec![2, 3]);
        // The dropped marks job still reports: its seq is folded into the
        // survivor so bulk-write accounting resolves.
        let folded: Vec<u64> = latest_per_photo(vec![job(1, 0), job(3, 0)])
            .into_iter()
            .flat_map(|c| c.merged)
            .collect();
        assert_eq!(folded, vec![1]);
        // A marks job and an IPTC job for the same photo are different
        // kinds: both land, in queue order.
        let iptc = |seq, i: usize| Job {
            seq,
            item: its[i].clone(),
            work: Work::Iptc {
                iptc: Box::new(Iptc {
                    headline: Some("hi".into()),
                    ..Default::default()
                }),
                policy: JpegMarks::Sidecar,
            },
        };
        let kept: Vec<u64> = latest_per_photo(vec![job(1, 0), iptc(2, 0), job(3, 0)])
            .iter()
            .map(|c| c.job.seq)
            .collect();
        assert_eq!(kept, vec![2, 3]);
        // Edits are never coalesced: a crop and a turn touch different
        // fields, and the earlier one must not vanish.
        let edit = |seq, i: usize, change: edits::Change| Job {
            seq,
            item: its[i].clone(),
            work: Work::Edits { change },
        };
        let kept: Vec<u64> = latest_per_photo(vec![
            edit(
                1,
                0,
                edits::Change {
                    crop: Some(Some(edits::Crop {
                        top: 0.1,
                        left: 0.2,
                        bottom: 0.9,
                        right: 0.8,
                    })),
                    ..Default::default()
                },
            ),
            edit(
                2,
                0,
                edits::Change {
                    orientation: Some(Some(6)),
                    ..Default::default()
                },
            ),
        ])
        .iter()
        .map(|c| c.job.seq)
        .collect();
        assert_eq!(kept, vec![1, 2]);
        // IPTC payloads are partial: the surviving job carries the merged
        // fields, newer `Some` winning, instead of the older job's fields
        // vanishing.
        let paste = |seq| Job {
            seq,
            item: its[0].clone(),
            work: Work::Iptc {
                iptc: Box::new(Iptc {
                    headline: Some("paste headline".into()),
                    keywords: Some(vec!["pasted".into()]),
                    ..Default::default()
                }),
                policy: JpegMarks::Sidecar,
            },
        };
        let caption = |seq| Job {
            seq,
            item: its[0].clone(),
            work: Work::Iptc {
                iptc: Box::new(Iptc {
                    description: Some("caption text".into()),
                    headline: Some("caption headline".into()),
                    ..Default::default()
                }),
                policy: JpegMarks::Sidecar,
            },
        };
        let merged = latest_per_photo(vec![paste(1), caption(2)]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].job.seq, 2);
        assert_eq!(merged[0].merged, vec![1]);
        let Work::Iptc { iptc, .. } = &merged[0].job.work else {
            panic!("expected the surviving IPTC job");
        };
        assert_eq!(iptc.description.as_deref(), Some("caption text"));
        assert_eq!(iptc.headline.as_deref(), Some("caption headline"));
        assert_eq!(
            iptc.keywords,
            Some(vec!["pasted".to_string()]),
            "older paste-only field survives"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn iptc_job_lands_without_clobbering_marks() {
        let d = folder("iptc-marks");
        let it = items_in(&d, &["G.RAF"]).remove(0);
        let mut w = MarkWriter::new();
        let s = ColorClassScheme::default();
        w.submit(it.clone(), stars(4), s, JpegMarks::Sidecar);
        w.submit_iptc(
            it.clone(),
            Iptc {
                headline: Some("Hello".into()),
                ..Default::default()
            },
            JpegMarks::Sidecar,
        );
        assert!(w.wait_idle(Duration::from_secs(10)));
        assert_eq!(read_rating(&it), 4);
        assert_eq!(items::read_iptc(&it).headline.as_deref(), Some("Hello"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn iptc_coalescing_keeps_the_newest() {
        let d = folder("iptc-order");
        let it = items_in(&d, &["H.RAF"]).remove(0);
        let mut w = MarkWriter::new();
        for h in ["First", "Second"] {
            w.submit_iptc(
                it.clone(),
                Iptc {
                    headline: Some(h.into()),
                    ..Default::default()
                },
                JpegMarks::Sidecar,
            );
        }
        assert!(w.wait_idle(Duration::from_secs(10)));
        assert_eq!(items::read_iptc(&it).headline.as_deref(), Some("Second"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn edits_jobs_all_land_in_order() {
        let d = folder("edits-order");
        let it = items_in(&d, &["I.RAF"]).remove(0);
        let mut w = MarkWriter::new();
        w.submit_edits(
            it.clone(),
            edits::Change {
                crop: Some(Some(edits::Crop {
                    top: 0.1,
                    left: 0.2,
                    bottom: 0.9,
                    right: 0.8,
                })),
                ..Default::default()
            },
        );
        w.submit_edits(
            it.clone(),
            edits::Change {
                orientation: Some(Some(6)),
                ..Default::default()
            },
        );
        assert!(w.wait_idle(Duration::from_secs(10)));
        let e = edits::read(&it.sidecar_path()).unwrap();
        assert_eq!(e.orientation, Some(6));
        let c = e.crop.expect("crop landed");
        assert!((c.top - 0.1).abs() < 0.001 && (c.left - 0.2).abs() < 0.001);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_panicking_write_reports_every_job_and_clears_pending() {
        // A panic in one write must not skip the jobs behind it, must not
        // leave their callers waiting for a Done that never comes, and must
        // not leave the pending count above zero (which stalls flush).
        let d = folder("panic");
        let its = items_in(&d, &["J.RAF", "K.RAF"]);
        let job = |seq, i: usize| Job {
            seq,
            item: its[i].clone(),
            work: Work::Marks {
                marks: stars(1),
                scheme: Box::new(ColorClassScheme::default()),
                policy: JpegMarks::Sidecar,
            },
        };
        let (done_tx, done_rx) = mpsc::channel::<Done>();
        let pending = (Mutex::new(2usize), Condvar::new());
        process_batch(vec![job(1, 0), job(2, 1)], &pending, &done_tx, |j| {
            if j.seq == 1 {
                panic!("boom")
            } else {
                Ok(1)
            }
        });
        assert_eq!(*pending.0.lock().unwrap(), 0, "pending must drain");
        let done: Vec<Done> = done_rx.try_iter().collect();
        assert_eq!(done.len(), 2, "both seqs must report");
        let first = done.iter().find(|d| d.seq == 1).unwrap();
        assert!(
            first.result.as_ref().unwrap_err().contains("boom"),
            "the panic is reported as that photo's failure"
        );
        let second = done.iter().find(|d| d.seq == 2).unwrap();
        assert_eq!(second.result, Ok(1), "the job after the panic still ran");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_write_done_inline_after_the_thread_died_still_reports_done() {
        let d = folder("inline");
        let it = items_in(&d, &["L.RAF"]).remove(0);
        // A writer whose job channel already lost its receiver: every send
        // fails, so submit takes the inline path.
        let (tx, jobs) = mpsc::channel::<Job>();
        drop(jobs);
        let (done_tx, rx) = mpsc::channel::<Done>();
        let mut w = MarkWriter {
            tx: Some(tx),
            rx,
            done_tx,
            pending: Arc::new((Mutex::new(0), Condvar::new())),
            handle: None,
            next_seq: 0,
        };
        let seq = w.submit(
            it.clone(),
            stars(2),
            ColorClassScheme::default(),
            JpegMarks::Sidecar,
        );
        assert!(
            w.wait_idle(Duration::from_secs(2)),
            "the inline fallback must not stall flush"
        );
        assert_eq!(w.pending(), 0);
        let done = w.poll();
        assert_eq!(done.len(), 1, "the fallback must report its result");
        assert_eq!(done[0].seq, seq);
        assert_eq!(done[0].result, Ok(1));
        assert_eq!(read_rating(&it), 2, "the inline write landed");
        let _ = std::fs::remove_dir_all(&d);
    }
}
