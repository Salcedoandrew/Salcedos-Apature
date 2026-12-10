//! Background decode pool with viewport-driven priorities.
//!
//! The UI re-requests every visible item each frame with a priority equal to
//! its distance from the viewport; a request for an item already queued just
//! updates its priority, so scrolling re-orders the queue instead of growing
//! it. Workers always pop the lowest priority value first.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{unbounded, Receiver, Sender};

use apature_metadata::ExifSummary;
use apature_preview::{Rgb, Source, SourceError, ThumbCache};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobKind {
    Thumb,
    Preview,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub idx: usize,
    pub kind: JobKind,
    pub path: PathBuf,
    /// From the scan: `None` when the file could not be stat'ed.
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub long_side: u32,
    /// The file's EXIF orientation from the folder scan, when known. A
    /// cached thumbnail then needs nothing from the original file.
    pub orientation: Option<u32>,
    /// Generation of the folder this job belongs to; stale results are dropped.
    pub generation: u64,
}

pub struct Done {
    pub idx: usize,
    pub kind: JobKind,
    pub generation: u64,
    /// The file that was decoded. A result belongs to the photo at `idx`
    /// only while that slot still holds this path (see [`Done::belongs_to`]).
    pub path: PathBuf,
    pub result: Result<Rgb, String>,
    /// The failure was opening/reading the file (`SourceError::Io`), not
    /// decoding its pixels: the volume is the suspect, not the photo. The
    /// app aggregates these into one status instead of one per file.
    pub io_error: bool,
    pub exif: Option<ExifSummary>,
    pub millis: f32,
    pub cache_hit: bool,
    /// Preview only: the decode is the file's full resolution (nothing larger exists).
    pub full: bool,
    /// Width × height of the largest image this file can show (its biggest
    /// embedded preview, or the JPEG itself), turned upright like `result`.
    /// Known from a thumbnail too, so the preview can draw a small image at
    /// the size the full one will have.
    pub native: Option<[u32; 2]>,
}

impl Done {
    /// Is this result for the photo now at `idx` in the folder of
    /// `generation`? A late result (another folder or tab, or a slot that
    /// now holds a different file) is dropped: it must never replace the
    /// image on screen, and never move the focus.
    pub fn belongs_to(&self, generation: u64, item_path: Option<&std::path::Path>) -> bool {
        self.generation == generation && item_path == Some(self.path.as_path())
    }
}

type Key = (usize, JobKind);

/// Priority at which warm-up work starts. Anything below is a visible row or a
/// preview and always outranks it.
pub const WARM_PRIO_BASE: u32 = 10_000;

#[derive(Default)]
struct Queue {
    /// (priority, kind, index): at equal priority a preview goes first.
    order: BTreeSet<(u32, u8, usize)>,
    prio: HashMap<Key, u32>,
    jobs: HashMap<Key, Job>,
    inflight: HashSet<Key>,
    /// Warm jobs being decoded right now, so they can be capped.
    warm_running: usize,
    /// Visible-row and preview jobs being decoded right now: warm-up waits
    /// until the screen the user is looking at has finished.
    visible_running: usize,
}

fn kind_u8(k: JobKind) -> u8 {
    match k {
        JobKind::Preview => 0,
        JobKind::Thumb => 1,
    }
}

struct Shared {
    q: Mutex<Queue>,
    /// How many threads warm-up may occupy at once.
    warm_cap: usize,
    cv: Condvar,
    cache: Option<ThumbCache>,
    io: IoSlots,
    ctx: egui::Context,
    tx: Sender<Done>,
}

/// At most this many jobs read original files at once (fix 3): reads off
/// a USB drive queue behind each other, and the visible screen should not
/// wait behind warm-up.
const MAX_ORIGINAL_READS: usize = 4;

struct IoSlots {
    busy: Mutex<usize>,
    cv: Condvar,
}

struct IoSlot<'a>(&'a IoSlots);

impl IoSlots {
    /// A read slot; warm-up may not take the last one.
    fn acquire(&self, warm: bool) -> IoSlot<'_> {
        let max = if warm {
            MAX_ORIGINAL_READS - 1
        } else {
            MAX_ORIGINAL_READS
        };
        let mut b = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *b >= max {
            b = self.cv.wait(b).unwrap_or_else(|e| e.into_inner());
        }
        *b += 1;
        IoSlot(self)
    }
}

impl Drop for IoSlot<'_> {
    fn drop(&mut self) {
        let mut b = self.0.busy.lock().unwrap_or_else(|e| e.into_inner());
        *b = b.saturating_sub(1);
        self.0.cv.notify_all();
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    rx: Receiver<Done>,
}

impl Pool {
    pub fn new(ctx: egui::Context, cache: Option<ThumbCache>, threads: usize) -> Self {
        let (tx, rx) = unbounded();
        let shared = Arc::new(Shared {
            q: Mutex::new(Queue::default()),
            // One thread always stays free for a visible row or a preview.
            warm_cap: threads.saturating_sub(1).max(1),
            cv: Condvar::new(),
            cache,
            io: IoSlots {
                busy: Mutex::new(0),
                cv: Condvar::new(),
            },
            ctx,
            tx,
        });
        for i in 0..threads.max(1) {
            let s = shared.clone();
            // A worker that dies outside a job (a panic in the queue code,
            // not in a decode) restarts instead of shrinking the pool.
            // worker_loop never returns on its own, so Ok here means it
            // somehow exited and the thread can end; Err means it panicked
            // and a fresh worker takes its place. The pause keeps a worker
            // that panics on entry from restarting in a hot loop.
            let started = std::thread::Builder::new()
                .name(format!("decode-{i}"))
                .spawn(move || loop {
                    let s2 = s.clone();
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        worker_loop(s2)
                    }))
                    .is_ok()
                    {
                        break;
                    }
                    log::error!("decode worker died; restarting it");
                    std::thread::sleep(Duration::from_millis(100));
                });
            if let Err(e) = started {
                log::error!("could not start the worker: {e}");
            }
        }
        Pool { shared, rx }
    }

    pub fn request(&self, job: Job, prio: u32) {
        let key = (job.idx, job.kind);
        let mut q = lock_queue(&self.shared);
        if q.inflight.contains(&key) {
            return;
        }
        if let Some(old) = q.prio.get(&key).copied() {
            if old == prio {
                return;
            }
            q.order.remove(&(old, kind_u8(job.kind), job.idx));
        }
        q.order.insert((prio, kind_u8(job.kind), job.idx));
        q.prio.insert(key, prio);
        q.jobs.insert(key, job);
        drop(q);
        self.shared.cv.notify_one();
    }

    /// Drop queued preview decodes for photos not in `keep` (the user has
    /// flipped past them). Decodes already running finish and are cached.
    pub fn retain_previews(&self, keep: &[usize]) {
        let mut q = lock_queue(&self.shared);
        let stale: Vec<Key> = q
            .jobs
            .keys()
            .filter(|(i, k)| *k == JobKind::Preview && !keep.contains(i))
            .copied()
            .collect();
        for key in stale {
            if let Some(p) = q.prio.remove(&key) {
                q.order.remove(&(p, kind_u8(key.1), key.0));
            }
            q.jobs.remove(&key);
        }
    }

    pub fn clear_pending(&self) {
        let mut q = lock_queue(&self.shared);
        q.order.clear();
        q.prio.clear();
        q.jobs.clear();
    }

    pub fn pending(&self) -> usize {
        let q = lock_queue(&self.shared);
        q.order.len() + q.inflight.len()
    }

    /// Is a job for this slot already waiting or in flight? Warm-up asks so it
    /// does not count an item it queued on an earlier frame as new work, and so
    /// one whose queued job was dropped is picked up again.
    pub fn queued(&self, idx: usize, kind: JobKind) -> bool {
        let q = lock_queue(&self.shared);
        q.prio.contains_key(&(idx, kind)) || q.inflight.contains(&(idx, kind))
    }

    pub fn try_recv(&self) -> Option<Done> {
        self.rx.try_recv().ok()
    }
}

/// The queue lock, recovered if a worker panicked while holding it: one bad
/// frame must not poison every later frame into a panic of its own.
fn lock_queue(s: &Shared) -> std::sync::MutexGuard<'_, Queue> {
    s.q.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a caught panic said, for the log and the failed result.
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn worker_loop(s: Arc<Shared>) {
    loop {
        let (job, warm) = {
            let mut q = lock_queue(&s);
            loop {
                if let Some(&(prio, k, idx)) = q.order.iter().next() {
                    // Warm-up work may not take the last thread. A thumbnail
                    // or preview that scrolls into view while a folder warms
                    // would otherwise wait for a whole decode to finish.
                    if prio >= WARM_PRIO_BASE
                        && (q.warm_running >= s.warm_cap || q.visible_running > 0)
                    {
                        let (guard, _) =
                            s.cv.wait_timeout(q, Duration::from_millis(100))
                                .unwrap_or_else(|e| e.into_inner());
                        q = guard;
                        continue;
                    }
                    q.order.remove(&(prio, k, idx));
                    let kind = if k == 0 {
                        JobKind::Preview
                    } else {
                        JobKind::Thumb
                    };
                    let key = (idx, kind);
                    q.prio.remove(&key);
                    if let Some(job) = q.jobs.remove(&key) {
                        q.inflight.insert(key);
                        if prio >= WARM_PRIO_BASE {
                            q.warm_running += 1;
                        } else {
                            q.visible_running += 1;
                        }
                        break (job, prio >= WARM_PRIO_BASE);
                    }
                } else {
                    q = s.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        // A decode that panics (a crafted file, an index the header lied
        // about) must not take the photo and the worker with it: the panic
        // becomes a failed result for that photo, the queue is cleaned up
        // below exactly as for a normal result, and the worker carries on
        // with the next job.
        let done =
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&s, &job, warm))) {
                Ok(done) => done,
                Err(payload) => {
                    let msg = panic_message(&payload);
                    log::error!("decode panicked for {}: {msg}", job.path.display());
                    Done {
                        idx: job.idx,
                        kind: job.kind,
                        generation: job.generation,
                        path: job.path.clone(),
                        result: Err(format!("decode panicked: {msg}")),
                        io_error: false,
                        exif: None,
                        millis: 0.0,
                        cache_hit: false,
                        full: false,
                        native: None,
                    }
                }
            };
        {
            let mut q = lock_queue(&s);
            q.inflight.remove(&(job.idx, job.kind));
            if warm {
                q.warm_running = q.warm_running.saturating_sub(1);
            } else {
                q.visible_running = q.visible_running.saturating_sub(1);
            }
        }
        s.cv.notify_all();
        if s.tx.send(done).is_err() {
            return;
        }
        s.ctx.request_repaint();
    }
}

/// Pixels arrive turned by the file's own orientation (that is what the
/// thumbnail cache holds). A rotation in the sidecar (`tiff:Orientation`)
/// replaces it: undo the file's turn, apply the sidecar's.
fn sidecar_orientation(path: &std::path::Path, file_o: u32, rgb: Rgb) -> Rgb {
    use apature_metadata::edits;
    let sidecar = ["xmp", "XMP"]
        .iter()
        .map(|e| path.with_extension(e))
        .find(|p| p.is_file());
    let Some(o) = sidecar
        .and_then(|p| edits::read(&p).ok())
        .and_then(|e| e.orientation)
        .map(u32::from)
    else {
        return rgb;
    };
    if o == file_o {
        return rgb;
    }
    apature_preview::rotate(apature_preview::rotate(rgb, edits::inverse(file_o)), o)
}

fn run(s: &Shared, job: &Job, warm: bool) -> Done {
    let t0 = Instant::now();
    let mut cache_hit = false;
    let key = ThumbCache::key(&job.path, job.size, job.modified, job.long_side);

    let mut native: Option<[u32; 2]> = None;
    let mut file_o = job.orientation.unwrap_or(1);
    let result: Result<(Rgb, Option<ExifSummary>, bool), SourceError> = (|| {
        // Warm hit first: the cache holds the turned pixels and the
        // original's size, so with the orientation known from the folder
        // scan the original file is never opened.
        if job.kind == JobKind::Thumb {
            if let Some(c) = &s.cache {
                if let Some(rgb) = c.get(&key) {
                    cache_hit = true;
                    native = c.get_native(&key);
                    let exif = match job.orientation {
                        Some(_) => None,
                        None => {
                            let _slot = s.io.acquire(warm);
                            apature_metadata::exif::read(&job.path).ok()
                        }
                    };
                    if let Some(e) = &exif {
                        file_o = e.orientation;
                    }
                    return Ok((rgb, exif, false));
                }
            }
        }
        // Decode at twice the thumb size then box-filter down.
        let target = match job.kind {
            JobKind::Thumb => job.long_side * 2,
            JobKind::Preview => job.long_side,
        };
        let (src, exif) = {
            // Original-file reads are capped; decoding below is not.
            let _slot = s.io.acquire(warm);
            let src = Source::open_for(&job.path, target)?;
            let exif = match job.orientation {
                Some(_) => None,
                None if src.is_ranged() => apature_metadata::exif::read(&job.path).ok(),
                None => apature_metadata::exif::from_bytes(src.data()),
            };
            (src, exif)
        };
        native = src.largest().map(|c| [c.width, c.height]);
        if let Some(e) = &exif {
            file_o = e.orientation;
        }
        let orientation = file_o;

        let rgb = src.decode_for(target)?;
        // The decoder stops at the nearest DCT scale at or above the target;
        // when it could not reach the target, this is everything the file has.
        // Full when nothing larger exists: the decode stopped short of the
        // target, or it already is the file's biggest preview at 1:1. A
        // quick (PRVW-size) preview is never full, so the real one follows.
        let full = job.kind == JobKind::Preview
            && (rgb.long_side() < job.long_side
                || native.is_none_or(|[w, h]| w.max(h) <= rgb.long_side()));
        let rgb = apature_preview::rotate(rgb, orientation);
        let rgb = match job.kind {
            JobKind::Thumb => apature_preview::thumbnail(&rgb, job.long_side),
            // Never hand the GPU much more than was asked for (texture
            // limits), but a decode within 1.5x of the target is kept as is:
            // the box filter cost ~270 ms on a 3480 px CR3 preview, more than
            // the decode, and the GPU scales it on screen for free.
            JobKind::Preview if needs_downscale(rgb.long_side(), job.long_side) => {
                apature_preview::thumbnail(&rgb, job.long_side)
            }
            JobKind::Preview => rgb,
        };
        if job.kind == JobKind::Thumb {
            if let Some(c) = &s.cache {
                if let Err(e) = c.put(&key, &rgb) {
                    log::warn!("thumb cache write failed: {e}");
                }
                if let Some(n) = native {
                    c.put_native(&key, n);
                }
            }
        }
        Ok((rgb, exif, full))
    })();

    let (result, exif, full, io_error) = match result {
        Ok((rgb, exif, full)) => {
            let rgb = sidecar_orientation(&job.path, file_o, rgb);
            native = native.map(|n| upright(n, [rgb.width, rgb.height]));
            (Ok(rgb), exif, full, false)
        }
        Err(e) => {
            let io_error = matches!(e, SourceError::Io { .. });
            (Err(e.to_string()), None, false, io_error)
        }
    };
    Done {
        idx: job.idx,
        kind: job.kind,
        generation: job.generation,
        path: job.path.clone(),
        result,
        io_error,
        exif,
        millis: t0.elapsed().as_secs_f32() * 1000.0,
        cache_hit,
        full,
        native,
    }
}

/// A preview decode is shrunk on the CPU only when it is over 1.5x the
/// requested size or over 8192 px (under every Apple GPU's 16384 limit).
fn needs_downscale(got: u32, want: u32) -> bool {
    got > want && (got > want.saturating_mul(3) / 2 || got > 8192)
}

/// Turn the stored size `native` to match the decoded (already upright)
/// image `shown`: swap width and height when one is landscape and the
/// other portrait.
fn upright(native: [u32; 2], shown: [u32; 2]) -> [u32; 2] {
    let [w, h] = native;
    let [sw, sh] = shown;
    if w != h && sw != sh && (w > h) != (sw > sh) {
        [h, w]
    } else {
        native
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(idx: usize, generation: u64, path: &str) -> Done {
        Done {
            idx,
            kind: JobKind::Preview,
            generation,
            path: PathBuf::from(path),
            result: Err("x".into()),
            io_error: false,
            exif: None,
            millis: 0.0,
            cache_hit: false,
            full: true,
            native: None,
        }
    }

    fn shared_with(cache: Option<ThumbCache>) -> Shared {
        let (tx, _rx) = unbounded();
        Shared {
            q: Mutex::new(Queue::default()),
            warm_cap: 1,
            cv: Condvar::new(),
            cache,
            io: IoSlots {
                busy: Mutex::new(0),
                cv: Condvar::new(),
            },
            ctx: egui::Context::default(),
            tx,
        }
    }

    /// Reopening a folder: a cached thumbnail with the orientation known
    /// from the scan never touches the original (here it does not exist).
    #[test]
    fn warm_thumb_hit_does_not_read_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ThumbCache::new(dir.path().join("thumbs")).unwrap();
        let mut j = job(3, JobKind::Thumb);
        j.path = dir.path().join("gone.CR3");
        j.orientation = Some(6);
        let key = ThumbCache::key(&j.path, j.size, j.modified, j.long_side);
        let rgb = Rgb {
            width: 2,
            height: 3,
            data: vec![128; 18],
        };
        cache.put(&key, &rgb).unwrap();
        cache.put_native(&key, [4000, 6000]);
        let s = shared_with(Some(cache));
        let d = run(&s, &j, true);
        assert!(d.cache_hit);
        assert!(d.result.is_ok(), "{:?}", d.result.err());
        assert_eq!(d.native, Some([4000, 6000]));
        assert!(!j.path.exists());
    }

    /// Warm-up may take at most all-but-one original-read slot.
    #[test]
    fn warm_reads_leave_a_slot_for_the_screen() {
        let io = IoSlots {
            busy: Mutex::new(0),
            cv: Condvar::new(),
        };
        let held: Vec<_> = (0..MAX_ORIGINAL_READS - 1)
            .map(|_| io.acquire(true))
            .collect();
        assert_eq!(*io.busy.lock().unwrap(), MAX_ORIGINAL_READS - 1);
        let visible = io.acquire(false); // would block forever if warm took it
        assert_eq!(*io.busy.lock().unwrap(), MAX_ORIGINAL_READS);
        drop(visible);
        drop(held);
        assert_eq!(*io.busy.lock().unwrap(), 0);
    }

    #[test]
    fn previews_skip_the_cpu_downscale_when_close_to_target() {
        assert!(!needs_downscale(3480, 3024));
        assert!(!needs_downscale(3000, 3024));
        assert!(needs_downscale(6960, 3024));
        assert!(needs_downscale(9000, 8500));
    }

    #[test]
    fn native_size_follows_the_turned_image() {
        // A portrait frame (EXIF 6/8): the stored preview is 6000×4000, the
        // decoded thumbnail is upright 213×320.
        assert_eq!(upright([6000, 4000], [213, 320]), [4000, 6000]);
        assert_eq!(upright([6000, 4000], [320, 213]), [6000, 4000]);
        assert_eq!(upright([4000, 4000], [320, 320]), [4000, 4000]);
    }

    fn job(idx: usize, kind: JobKind) -> Job {
        Job {
            idx,
            kind,
            path: PathBuf::from(format!("/x/{idx}.jpg")),
            size: Some(0),
            modified: None,
            long_side: 100,
            orientation: None,
            generation: 0,
        }
    }

    #[test]
    fn current_preview_beats_thumbs_and_stale_previews_drop() {
        // No workers: inspect the queue only.
        let (tx, rx) = unbounded();
        let pool = Pool {
            shared: Arc::new(Shared {
                q: Mutex::new(Queue::default()),
                warm_cap: 1,
                cv: Condvar::new(),
                cache: None,
                io: IoSlots {
                    busy: Mutex::new(0),
                    cv: Condvar::new(),
                },
                ctx: egui::Context::default(),
                tx,
            }),
            rx,
        };
        pool.request(job(1, JobKind::Thumb), 0);
        pool.request(job(40, JobKind::Preview), 0); // flipped past
        pool.request(job(41, JobKind::Preview), 0); // current
        pool.request(job(42, JobKind::Preview), 1); // next
        pool.retain_previews(&[41, 42]);
        let q = pool.shared.q.lock().unwrap();
        let order: Vec<(u32, u8, usize)> = q.order.iter().copied().collect();
        assert_eq!(order, vec![(0, 0, 41), (0, 1, 1), (1, 0, 42)]);
        assert!(!q.jobs.contains_key(&(40, JobKind::Preview)));
    }

    #[test]
    fn stale_preview_result_is_ignored() {
        let d = done(69, 7, "/shoot/DSCF7641.RAF");
        // Same folder, same slot, same file: applied.
        assert!(d.belongs_to(7, Some(std::path::Path::new("/shoot/DSCF7641.RAF"))));
        // The slot now holds another file (rescan, reorder): dropped.
        assert!(!d.belongs_to(7, Some(std::path::Path::new("/shoot/DSCF7640.RAF"))));
        // Another folder or tab (new generation): dropped.
        assert!(!d.belongs_to(8, Some(std::path::Path::new("/shoot/DSCF7641.RAF"))));
        // The slot no longer exists: dropped.
        assert!(!d.belongs_to(7, None));
    }

    #[test]
    fn panic_message_reads_every_payload_kind() {
        // Finding #6: a caught decode panic is reported, not swallowed.
        let from_str: Box<dyn std::any::Any + Send> = Box::new("index out of bounds");
        assert_eq!(panic_message(&from_str), "index out of bounds");
        let from_string: Box<dyn std::any::Any + Send> = Box::new("explicit panic".to_string());
        assert_eq!(panic_message(&from_string), "explicit panic");
        let unknown: Box<dyn std::any::Any + Send> = Box::new(42u32);
        assert_eq!(panic_message(&unknown), "unknown panic");
    }
}

/// Headless loupe-navigation timing on real files, mirroring what the
/// preview view requests each frame (current at 0, `prefetch_plan` at 1..,
/// `retain_previews`). `APATURE_CR3_DIR=... APATURE_NAV_HZ=4 cargo test
/// --release -p apature nav_sim -- --ignored --nocapture`. Read-only.
#[cfg(test)]
mod nav_sim {
    use super::*;
    use std::collections::HashMap;

    fn env<T: std::str::FromStr>(k: &str, d: T) -> T {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    }

    #[test]
    #[ignore]
    fn nav_sim() {
        let dir = std::env::var("APATURE_CR3_DIR").expect("APATURE_CR3_DIR");
        let hz: f64 = env("APATURE_NAV_HZ", 4.0);
        let steps: usize = env("APATURE_NAV_STEPS", 60);
        let skip: usize = env("APATURE_SKIP", 0);
        let fit: u32 = env("APATURE_FIT_PX", 3024);
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cr3")))
            .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with("._"))
            .collect();
        files.sort();
        let files: Vec<PathBuf> = files.into_iter().skip(skip).take(steps + 8).collect();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .saturating_sub(1)
            .clamp(2, 12);
        let pool = Pool::new(egui::Context::default(), None, threads);
        let quick: bool = env("APATURE_QUICK", 0u8) == 1;
        let job = |idx: usize, long_side: u32| Job {
            idx,
            kind: JobKind::Preview,
            path: files[idx].clone(),
            size: None,
            modified: None,
            long_side,
            orientation: Some(1),
            generation: 0,
        };
        // idx -> long side shown (the "previews" map), and quick (sharp-enough) arrivals.
        let mut have: HashMap<usize, (u32, bool)> = HashMap::new();
        let mut lat: Vec<f64> = Vec::new();
        let mut first_any: Vec<f64> = Vec::new();
        let period = Duration::from_secs_f64(1.0 / hz);
        let t_start = Instant::now();
        for pos in 0..steps {
            let t_nav = Instant::now();
            let wanted: Vec<usize> = std::iter::once(pos)
                .chain(crate::app::prefetch_plan(pos, files.len(), 1))
                .collect();
            let mut shown_full: Option<f64> = None;
            let mut shown_any: Option<f64> = None; // first sharp (>=1600 px) image
            let deadline = t_nav + period;
            loop {
                // One "frame": request what the view wants, then drain.
                // The app's request_preview rule, plus the quick first ask.
                for (i, &idx) in wanted.iter().enumerate() {
                    let h = have.get(&idx).copied();
                    let skip = h.is_some_and(|(l, full)| {
                        full || l >= fit || (l >= 1600 && fit <= l * 5 / 4)
                    });
                    if !skip {
                        let ls = if quick && i == 0 && h.is_none() {
                            1620
                        } else {
                            fit
                        };
                        pool.request(job(idx, ls), i as u32);
                    }
                }
                pool.retain_previews(&wanted);
                while let Some(d) = pool.try_recv() {
                    if let Ok(rgb) = &d.result {
                        let long = rgb.width.max(rgb.height);
                        let e = have.entry(d.idx).or_insert((0, false));
                        if long >= e.0 {
                            *e = (long, d.full);
                        }
                    }
                }
                let el = t_nav.elapsed().as_secs_f64() * 1000.0;
                if shown_any.is_none() && have.get(&pos).is_some_and(|(l, _)| *l >= 1600) {
                    shown_any = Some(el);
                }
                if shown_full.is_none() && have.get(&pos).is_some_and(|(l, f)| *f || *l >= fit) {
                    shown_full = Some(el);
                }
                if Instant::now() >= deadline && shown_full.is_some() {
                    break;
                }
                if el > 3000.0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(8)); // ~120 fps frames
            }
            lat.push(shown_full.unwrap_or(3000.0));
            first_any.push(shown_any.unwrap_or(3000.0));
            have.retain(|k, _| *k + 8 > pos);
        }
        let stats = |v: &[f64]| {
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let at = |q: f64| s[((s.len() - 1) as f64 * q) as usize];
            format!(
                "p50 {:.0} ms, p90 {:.0} ms, max {:.0} ms",
                at(0.5),
                at(0.9),
                at(1.0)
            )
        };
        eprintln!(
            "quick={quick} nav {hz}/s fit {fit}px threads {threads}: first open sharp {:.0} ms / full {:.0} ms; full preview after nav: {}; any preview: {}; zero-wait {}/{}; total {:.1}s",
            first_any[0],
            lat[0],
            stats(&lat[1..]),
            stats(&first_any[1..]),
            lat[1..].iter().filter(|&&l| l < 20.0).count(),
            lat.len() - 1,
            t_start.elapsed().as_secs_f64()
        );
    }
}
