//! Execute a plan sequentially with progress events and cancellation.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::copy::{copy_verified, sha256_file, CopyReport, SyncQuality};
use crate::ledger::Ledger;
use crate::plan::Plan;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Started {
        index: usize,
        source: PathBuf,
    },
    /// One destination verified.
    Verified {
        index: usize,
        destination: PathBuf,
    },
    Failed {
        index: usize,
        destination: PathBuf,
        error: String,
    },
    Finished,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOutcome {
    pub source: PathBuf,
    pub verified: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    /// Copies that landed but not as durably as asked: the destination's
    /// filesystem refused the full flush and the copy fell back to
    /// `fsync(2)`. The bytes are verified; only the guarantee is weaker.
    pub warnings: Vec<String>,
}

/// A copy that reached its destination but could not be forced all the way
/// to the media, worded for the run report.
fn sync_warning(destination: &std::path::Path) -> String {
    format!(
        "{}: copied and verified, but the filesystem refused a full flush; \
         the copy was fsynced only and may not have reached the media",
        destination.display()
    )
}

impl FileOutcome {
    pub fn fully_verified(&self, wanted: usize) -> bool {
        self.failed.is_empty() && self.verified.len() == wanted
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub outcomes: Vec<FileOutcome>,
    pub bytes_copied: u64,
    pub elapsed_secs: f64,
    pub cancelled: bool,
    /// Saving the ledger at the end failed; the copies themselves are fine,
    /// but "only new" will offer these files again next time.
    pub ledger_error: Option<String>,
    /// Warnings carried from the source scan (e.g. an unreadable subfolder);
    /// non-empty blocks [`Report::all_verified`].
    pub scan_warnings: Vec<String>,
    /// Every per-file warning, flattened (durability of each copy).
    pub warnings: Vec<String>,
}

/// End state of an ingest run; see [`Report::outcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every planned file verified at every destination.
    Verified,
    /// Verified, plus validated already-ingested files skipped.
    CompletedWithSkips,
    /// Content verified, but a destination refused the full flush.
    DurabilityWarning,
    /// Content verified, but saving the ingest history failed.
    HistoryNotSaved,
    /// Something required was not copied or not accounted for.
    Incomplete,
    Cancelled,
    /// At least one planned copy failed.
    Failed,
}

impl Report {
    pub fn files_ok(&self) -> usize {
        self.outcomes.iter().filter(|o| o.failed.is_empty()).count()
    }
    pub fn files_failed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| !o.failed.is_empty())
            .count()
    }
    /// The honest end state of the run against its plan (brief item 6):
    /// planned-copy success is separated from source completeness,
    /// weaker-flush durability, and history-save failure.
    pub fn outcome(&self, plan: &Plan) -> Outcome {
        if self.cancelled {
            return Outcome::Cancelled;
        }
        if self.files_failed() > 0 {
            return Outcome::Failed;
        }
        if self.outcomes.len() != plan.entries.len()
            || !plan.warnings.is_empty()
            || !self.scan_warnings.is_empty()
            || plan.skipped.iter().any(|s| s.kind.blocks_success())
            || (plan.entries.is_empty() && plan.skipped.is_empty())
        {
            // Unreadable required files, an incomplete scan, a run that
            // did not cover the plan, or nothing accounted for at all.
            return Outcome::Incomplete;
        }
        if !self.warnings.is_empty() {
            return Outcome::DurabilityWarning;
        }
        if self.ledger_error.is_some() {
            return Outcome::HistoryNotSaved;
        }
        if !plan.skipped.is_empty() {
            // Only validated already-ingested skips reach here.
            return Outcome::CompletedWithSkips;
        }
        Outcome::Verified
    }

    /// Every required file's content is verified at every destination
    /// (or was already ingested and digest-confirmed), whatever the
    /// durability or history-save state. This is the gate for acting on
    /// the copies themselves, e.g. applying an IPTC pad.
    pub fn content_verified(&self, plan: &Plan) -> bool {
        matches!(
            self.outcome(plan),
            Outcome::Verified
                | Outcome::CompletedWithSkips
                | Outcome::DurabilityWarning
                | Outcome::HistoryNotSaved
        )
    }

    /// Unconditional success, safe to eject the card on: content
    /// verified, full flushes, history saved. Validated already-ingested
    /// skips are accounted for and do not block it.
    pub fn all_verified(&self, plan: &Plan) -> bool {
        matches!(
            self.outcome(plan),
            Outcome::Verified | Outcome::CompletedWithSkips
        )
    }
}

/// Copy every entry: primary first (from the source), then the secondary
/// from the fresh primary copy (local disk, faster than the card). Each copy
/// is independently verified. The ledger is updated only for files whose
/// every destination verified, and saved at the end.
pub fn run(
    plan: &Plan,
    ledger: &mut Ledger,
    cancel: &AtomicBool,
    mut on_event: impl FnMut(Event),
) -> Report {
    let t0 = Instant::now();
    let mut report = Report {
        scan_warnings: plan.warnings.clone(),
        ..Default::default()
    };
    let mut verified_per_item: BTreeMap<usize, usize> = BTreeMap::new();
    // Full verified digest per entry, recorded in the ledger only when
    // the whole photo completes (brief item 2).
    let mut entry_digests: Vec<Option<String>> = vec![None; plan.entries.len()];
    for (index, e) in plan.entries.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        on_event(Event::Started {
            index,
            source: e.source.clone(),
        });
        let mut outcome = FileOutcome {
            source: e.source.clone(),
            verified: Vec::new(),
            failed: Vec::new(),
            warnings: Vec::new(),
        };
        let note_sync =
            |outcome: &mut FileOutcome, report: &mut Report, r: &CopyReport, dst: &PathBuf| {
                if r.sync != SyncQuality::Full {
                    let w = sync_warning(dst);
                    outcome.warnings.push(w.clone());
                    report.warnings.push(w);
                }
            };
        let wanted = 1 + e.secondary.is_some() as usize;
        // Primary: copy it, or reuse the identical copy an interrupted
        // ingest already made. Reuse is re-verified here, not trusted
        // from the plan: full SHA-256 of source and destination must
        // still agree, and a mismatch is left exactly as found.
        let primary_digest: Option<String> = if e.primary_resume {
            match (sha256_file(&e.source), sha256_file(&e.primary)) {
                (Ok(src), Ok(dst)) if src == dst => {
                    outcome.verified.push(e.primary.clone());
                    on_event(Event::Verified {
                        index,
                        destination: e.primary.clone(),
                    });
                    Some(src)
                }
                _ => {
                    let err = format!(
                        "existing primary {} no longer matches the source; left untouched",
                        e.primary.display()
                    );
                    outcome.failed.push((e.primary.clone(), err.clone()));
                    on_event(Event::Failed {
                        index,
                        destination: e.primary.clone(),
                        error: err,
                    });
                    None
                }
            }
        } else {
            match copy_verified(&e.source, &e.primary) {
                Ok(r) => {
                    report.bytes_copied += r.bytes;
                    note_sync(&mut outcome, &mut report, &r, &e.primary);
                    outcome.verified.push(e.primary.clone());
                    on_event(Event::Verified {
                        index,
                        destination: e.primary.clone(),
                    });
                    Some(r.sha256)
                }
                Err(err) => {
                    outcome.failed.push((e.primary.clone(), err.to_string()));
                    on_event(Event::Failed {
                        index,
                        destination: e.primary.clone(),
                        error: err.to_string(),
                    });
                    None
                }
            }
        };
        if let (Some(digest), Some(sec)) = (&primary_digest, &e.secondary) {
            if e.secondary_resume {
                // Same verified reuse at the backup destination.
                if sha256_file(sec).map(|h| &h == digest).unwrap_or(false) {
                    outcome.verified.push(sec.clone());
                    on_event(Event::Verified {
                        index,
                        destination: sec.clone(),
                    });
                } else {
                    let err = format!(
                        "existing backup {} no longer matches the source; left untouched",
                        sec.display()
                    );
                    outcome.failed.push((sec.clone(), err.clone()));
                    on_event(Event::Failed {
                        index,
                        destination: sec.clone(),
                        error: err,
                    });
                }
            } else {
                // The backup must hold the bytes verified against the
                // source, not whatever the primary holds now: re-hash
                // the primary and require the first digest before
                // publishing anything at the secondary.
                let primary_still_verified = sha256_file(&e.primary)
                    .map(|h| &h == digest)
                    .unwrap_or(false);
                if !primary_still_verified {
                    let err = format!(
                        "primary copy {} changed after verification; backup not made",
                        e.primary.display()
                    );
                    outcome.failed.push((sec.clone(), err.clone()));
                    on_event(Event::Failed {
                        index,
                        destination: sec.clone(),
                        error: err,
                    });
                } else {
                    match copy_verified(&e.primary, sec) {
                        Ok(r2) if &r2.sha256 != digest => {
                            // Changed during the backup copy itself: the
                            // secondary does not hold the verified bytes,
                            // so this is a failure, never a success.
                            let err = format!(
                                "backup {} does not match the verified primary digest",
                                sec.display()
                            );
                            outcome.failed.push((sec.clone(), err.clone()));
                            on_event(Event::Failed {
                                index,
                                destination: sec.clone(),
                                error: err,
                            });
                        }
                        Ok(r2) => {
                            report.bytes_copied += r2.bytes;
                            note_sync(&mut outcome, &mut report, &r2, sec);
                            outcome.verified.push(sec.clone());
                            on_event(Event::Verified {
                                index,
                                destination: sec.clone(),
                            });
                        }
                        Err(err) => {
                            outcome.failed.push((sec.clone(), err.to_string()));
                            on_event(Event::Failed {
                                index,
                                destination: sec.clone(),
                                error: err.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if outcome.fully_verified(wanted) {
            *verified_per_item.entry(e.item).or_default() += 1;
            entry_digests[index] = primary_digest;
        }
        report.outcomes.push(outcome);
    }
    // A photo counts as ingested only when every file of it (variants and
    // companions) reached every destination; otherwise "only new" offers the
    // whole photo again next time, so a failed memo is retried.
    let mut planned_per_item: BTreeMap<usize, usize> = BTreeMap::new();
    for e in &plan.entries {
        *planned_per_item.entry(e.item).or_default() += 1;
    }
    for (index, e) in plan.entries.iter().enumerate() {
        if verified_per_item.get(&e.item) == planned_per_item.get(&e.item) {
            if let (Some(fp), Some(digest)) = (&e.fingerprint, &entry_digests[index]) {
                ledger.record(fp, digest);
            }
        }
    }
    if let Err(e) = ledger.save() {
        report.ledger_error = Some(e.to_string());
    }
    report.elapsed_secs = t0.elapsed().as_secs_f64();
    on_event(Event::Finished);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{build_plan, Options};
    use std::fs;
    use std::path::Path;

    #[test]
    fn copies_to_both_destinations_verifies_and_records() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        for n in ["A.NEF", "A.JPG", "B.NEF"] {
            fs::write(src.join(n), n.repeat(1000)).unwrap();
        }
        let lp = t.path().join("ledger.json");
        let mut ledger = Ledger::load(&lp);
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            secondary: Some(t.path().join("S")),
            folder_template: "{filename}".into(),
            only_new: true,
            ..Default::default()
        };
        let plan = build_plan(&opts, &ledger).unwrap();
        assert_eq!(plan.entries.len(), 3);
        let mut events = Vec::new();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |e| {
            events.push(e)
        });
        assert!(report.all_verified(&plan), "{report:?}");
        assert_eq!(report.files_ok(), 3);
        assert_eq!(report.bytes_copied, 2 * (5000 + 5000 + 5000));
        assert!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Verified { .. }))
                .count()
                == 6
        );
        assert!(matches!(events.last(), Some(Event::Finished)));
        assert!(Path::new(&t.path().join("S/A/A.JPG")).is_file());
        // Sources untouched, ledger persisted, second plan has nothing to do.
        assert_eq!(fs::read_dir(&src).unwrap().count(), 3);
        let ledger2 = Ledger::load(&lp);
        assert_eq!(ledger2.len(), 3);
        let again = build_plan(&opts, &ledger2).unwrap();
        assert!(again.entries.is_empty());
        assert_eq!(again.skipped.len(), 3);
    }

    #[test]
    fn a_primary_changed_before_backup_blocks_backup_and_ledger() {
        // Brief item 3: source->primary verifies, then the primary changes
        // before primary->backup. The backup must not succeed with the
        // changed bytes, and the photo must not enter the ledger.
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.JPG"), b"original photo").unwrap();
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            secondary: Some(t.path().join("S")),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let mut ledger = Ledger::in_memory();
        let plan = build_plan(&opts, &ledger).unwrap();
        let primary = plan.entries[0].primary.clone();
        let secondary = plan.entries[0].secondary.clone().unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |e| {
            if matches!(&e, Event::Verified { destination, .. } if *destination == primary) {
                fs::write(&primary, b"tampered photo").unwrap();
            }
        });
        assert_eq!(report.files_failed(), 1, "{report:?}");
        assert!(!report.all_verified(&plan));
        assert!(
            ledger.is_empty(),
            "no ledger completion on a changed primary"
        );
        assert!(
            !secondary.exists(),
            "the changed bytes must not be published as the backup"
        );
    }

    #[test]
    fn a_ledger_that_cannot_be_saved_is_in_the_report() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.JPG"), "a").unwrap();
        // The ledger's folder is a file, so saving must fail.
        fs::write(t.path().join("blocked"), "").unwrap();
        let mut ledger = Ledger::load(&t.path().join("blocked/ledger.json"));
        let opts = Options {
            source: src,
            primary: t.path().join("P"),
            folder_template: "{filename}".into(),
            ..Default::default()
        };
        let plan = build_plan(&opts, &ledger).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_ok(), 1, "the copy itself succeeded");
        assert!(report.ledger_error.is_some(), "{report:?}");
    }

    #[test]
    fn a_failed_ledger_save_is_reported_not_swallowed() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.JPG"), b"photo").unwrap();
        // The ledger path sits under a regular file, so saving it must fail.
        let blocker = t.path().join("blocker");
        fs::write(&blocker, b"not a folder").unwrap();
        let mut ledger = Ledger::load(&blocker.join("ledger.json"));
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let plan = build_plan(&opts, &ledger).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.content_verified(&plan), "the copy itself succeeded");
        assert!(
            !report.all_verified(&plan),
            "but a failed history save is not unconditional success"
        );
        assert_eq!(report.outcome(&plan), Outcome::HistoryNotSaved);
        assert!(
            report.ledger_error.is_some(),
            "the save failure is in the report: {report:?}"
        );
    }

    #[test]
    fn a_failed_memo_keeps_its_photo_out_of_the_ledger_so_it_is_retried() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("DSC_0001.JPG"), b"photo").unwrap();
        fs::write(src.join("DSC_0001.WAV"), b"memo").unwrap();
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let mut ledger = Ledger::in_memory();
        let plan = build_plan(&opts, &ledger).unwrap();
        assert_eq!(plan.entries.len(), 2);
        // The memo's destination is taken by a directory: its copy fails.
        let memo_dest = plan.entries[1].primary.clone();
        fs::create_dir_all(&memo_dest).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_failed(), 1);
        assert!(
            ledger.is_empty(),
            "the photo is not done while its memo failed"
        );
        // Next "only new" plan offers the photo and its memo again.
        fs::remove_dir(&memo_dest).unwrap();
        // The good photo copy is not deleted: verified resume reuses it.
        let again = build_plan(&opts, &ledger).unwrap();
        assert!(again.can_run(), "collisions: {:?}", again.collisions);
        assert_eq!(again.entries.len(), 2);
        let report = run(&again, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&again));
        assert_eq!(ledger.len(), 1, "photo recorded once everything verified");
        assert!(build_plan(&opts, &ledger).unwrap().entries.is_empty());
    }

    #[test]
    fn retry_after_failed_memo_resumes_without_deleting_the_photo() {
        // Brief item 1: the memo fails, the photo copy is good. Fixing only
        // the memo obstruction and retrying must reuse the verified photo
        // copy — no manual deletion, no rewrite, no duplicate.
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("DSC_0001.JPG"), b"photo").unwrap();
        fs::write(src.join("DSC_0001.WAV"), b"memo").unwrap();
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let mut ledger = Ledger::in_memory();
        let plan = build_plan(&opts, &ledger).unwrap();
        let memo_dest = plan.entries[1].primary.clone();
        fs::create_dir_all(&memo_dest).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_failed(), 1);
        assert!(ledger.is_empty());
        let photo_dest = plan.entries[0].primary.clone();
        assert_eq!(fs::read(&photo_dest).unwrap(), b"photo");

        // Fix only the obstruction; the good photo copy stays put.
        fs::remove_dir(&memo_dest).unwrap();
        let again = build_plan(&opts, &ledger).unwrap();
        assert!(again.can_run(), "collisions: {:?}", again.collisions);
        assert_eq!(again.entries.len(), 2);
        let report = run(&again, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&again), "{report:?}");
        assert_eq!(
            report.bytes_copied, 4,
            "only the memo is copied on retry; the photo is reused"
        );
        assert_eq!(fs::read(&photo_dest).unwrap(), b"photo");
        assert_eq!(fs::read(&memo_dest).unwrap(), b"memo");
        assert_eq!(ledger.len(), 1);
        // Third run: nothing left to do under "only new", and even a
        // copy-everything run copies no bytes.
        assert!(build_plan(&opts, &ledger).unwrap().entries.is_empty());
        let all = build_plan(
            &Options {
                only_new: false,
                ..opts.clone()
            },
            &ledger,
        )
        .unwrap();
        let report = run(&all, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&all), "{report:?}");
        assert_eq!(report.bytes_copied, 0, "third run copies nothing");
    }

    #[test]
    fn retry_after_unavailable_backup_copies_only_the_backup() {
        // Brief item 1, second shape: primary succeeds, backup unavailable.
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("DSC_0001.JPG"), b"photo-bytes").unwrap();
        let bad = t.path().join("S");
        fs::write(&bad, b"not a dir").unwrap();
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            secondary: Some(bad.clone()),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let mut ledger = Ledger::in_memory();
        let plan = build_plan(&opts, &ledger).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_failed(), 1);
        assert!(ledger.is_empty(), "no completion while the backup failed");
        assert_eq!(
            fs::read(t.path().join("P/DSC_0001.JPG")).unwrap(),
            b"photo-bytes"
        );

        fs::remove_file(&bad).unwrap();
        let again = build_plan(&opts, &ledger).unwrap();
        assert!(again.can_run(), "collisions: {:?}", again.collisions);
        let report = run(&again, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&again), "{report:?}");
        assert_eq!(
            report.bytes_copied,
            b"photo-bytes".len() as u64,
            "only the backup copy is made on retry"
        );
        assert_eq!(
            fs::read(t.path().join("S/DSC_0001.JPG")).unwrap(),
            b"photo-bytes"
        );
        assert_eq!(ledger.len(), 1);
    }

    #[test]
    fn an_existing_destination_with_different_bytes_is_never_reused_or_touched() {
        // Verified resume reuses only identical content. A different file
        // at the destination is still a collision and stays untouched.
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("DSC_0001.JPG"), b"photo").unwrap();
        let dest = t.path().join("P");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DSC_0001.JPG"), b"someone else").unwrap();
        let opts = Options {
            source: src,
            primary: dest.clone(),
            folder_template: String::new(),
            only_new: false,
            ..Default::default()
        };
        let plan = build_plan(&opts, &Ledger::in_memory()).unwrap();
        assert!(!plan.can_run());
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(
            fs::read(dest.join("DSC_0001.JPG")).unwrap(),
            b"someone else"
        );
    }

    #[test]
    fn same_sampled_ends_but_different_middle_is_not_a_duplicate() {
        // Brief item 2: the fast fingerprint samples the first and last
        // 64 KiB. A file differing only in the unsampled middle shares
        // that fingerprint and must not be skipped as already ingested;
        // a true duplicate still is.
        let t = tempfile::tempdir().unwrap();
        let mut bytes = vec![7u8; 200 * 1024];
        let src1 = t.path().join("CARD1");
        fs::create_dir_all(&src1).unwrap();
        fs::write(src1.join("DSC_0001.JPG"), &bytes).unwrap();
        let opts1 = Options {
            source: src1.clone(),
            primary: t.path().join("P1"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let mut ledger = Ledger::in_memory();
        let plan = build_plan(&opts1, &ledger).unwrap();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&plan), "{report:?}");

        // Same name, length and sampled ends; different middle.
        bytes[100_000] = 9;
        let src2 = t.path().join("CARD2");
        fs::create_dir_all(&src2).unwrap();
        fs::write(src2.join("DSC_0001.JPG"), &bytes).unwrap();
        assert_eq!(
            crate::ledger::fingerprint(&src1.join("DSC_0001.JPG")).unwrap(),
            crate::ledger::fingerprint(&src2.join("DSC_0001.JPG")).unwrap(),
            "the sampled fingerprint really does collide"
        );
        let opts2 = Options {
            source: src2.clone(),
            primary: t.path().join("P2"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let plan2 = build_plan(&opts2, &ledger).unwrap();
        assert_eq!(
            plan2.entries.len(),
            1,
            "different middle bytes must be planned, not skipped: {:?}",
            plan2.skipped
        );
        let report = run(&plan2, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&plan2), "{report:?}");
        assert_eq!(fs::read(t.path().join("P2/DSC_0001.JPG")).unwrap(), bytes);

        // A true duplicate of the first file is still skippable, even
        // though a different file with the same fingerprint was recorded
        // in between.
        let src3 = t.path().join("CARD3");
        fs::create_dir_all(&src3).unwrap();
        fs::copy(src1.join("DSC_0001.JPG"), src3.join("DSC_0001.JPG")).unwrap();
        let opts3 = Options {
            source: src3,
            primary: t.path().join("P3"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let plan3 = build_plan(&opts3, &ledger).unwrap();
        assert!(plan3.entries.is_empty(), "true duplicate skipped");
        assert_eq!(plan3.skipped.len(), 1);
        assert_eq!(plan3.skipped[0].reason, "already ingested");
    }

    #[test]
    fn a_legacy_ledger_entry_without_a_full_digest_never_skips() {
        // Brief item 2: history written before full digests were stored
        // is a candidate hint only, never proof. The file is offered
        // again; after that verified copy it is recorded with its full
        // digest and only then skipped.
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("DSC_0001.JPG"), b"photo").unwrap();
        let mut ledger = Ledger::in_memory();
        ledger.insert(crate::ledger::fingerprint(&src.join("DSC_0001.JPG")).unwrap());
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            folder_template: String::new(),
            only_new: true,
            ..Default::default()
        };
        let plan = build_plan(&opts, &ledger).unwrap();
        assert_eq!(
            plan.entries.len(),
            1,
            "legacy sample-only history must not skip: {:?}",
            plan.skipped
        );
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert!(report.all_verified(&plan), "{report:?}");
        let again = build_plan(&opts, &ledger).unwrap();
        assert!(again.entries.is_empty(), "now recorded with full digest");
        assert_eq!(again.skipped.len(), 1);
    }

    #[test]
    fn a_failing_destination_is_reported_and_the_rest_continue() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.NEF"), b"aaaa").unwrap();
        fs::write(src.join("B.NEF"), b"bbbb").unwrap();
        // Secondary destination is a *file*, so every copy there fails.
        let bad = t.path().join("S");
        fs::write(&bad, b"not a dir").unwrap();
        let opts = Options {
            source: src.clone(),
            primary: t.path().join("P"),
            secondary: Some(bad.clone()),
            folder_template: String::new(),
            only_new: false,
            ..Default::default()
        };
        let plan = build_plan(&opts, &Ledger::in_memory()).unwrap();
        let mut ledger = Ledger::in_memory();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_failed(), 2);
        assert!(!report.all_verified(&plan));
        assert!(
            t.path().join("P/A.NEF").is_file(),
            "primary still succeeded"
        );
        assert!(
            ledger.is_empty(),
            "nothing recorded as ingested when a destination failed"
        );
        // Cancellation stops before the next file.
        let cancel = AtomicBool::new(true);
        let plan2 = build_plan(
            &Options {
                primary: t.path().join("P2"),
                secondary: None,
                ..opts.clone()
            },
            &Ledger::in_memory(),
        )
        .unwrap();
        let r2 = run(&plan2, &mut Ledger::in_memory(), &cancel, |_| {});
        assert!(r2.cancelled && r2.outcomes.is_empty());
    }

    #[test]
    fn skipped_unreadable_files_block_all_verified() {
        // Brief item 6: a required file the planner skipped as unreadable
        // must not produce unconditional success (or auto-eject), even
        // when every planned copy verified. A validated already-ingested
        // skip is accounted for and does not block.
        use crate::plan::{Entry, Plan, Skip, SkipKind};
        let entry = Entry {
            source: PathBuf::from("/card/A.JPG"),
            size: 1,
            primary: PathBuf::from("/dest/A.JPG"),
            secondary: None,
            item: 0,
            fingerprint: None,
            companion: false,
            primary_resume: false,
            secondary_resume: false,
        };
        let outcome = FileOutcome {
            source: PathBuf::from("/card/A.JPG"),
            verified: vec![PathBuf::from("/dest/A.JPG")],
            failed: Vec::new(),
            warnings: Vec::new(),
        };
        let report = Report {
            outcomes: vec![outcome],
            ..Default::default()
        };
        let unreadable = Plan {
            entries: vec![entry.clone()],
            skipped: vec![Skip {
                source: PathBuf::from("/card/B.JPG"),
                reason: "could not read file size".into(),
                kind: SkipKind::UnreadableSource,
            }],
            ..Default::default()
        };
        assert!(
            !report.all_verified(&unreadable),
            "an unreadable skipped file blocks unconditional success"
        );
        let already = Plan {
            entries: vec![entry],
            skipped: vec![Skip {
                source: PathBuf::from("/card/B.JPG"),
                reason: "already ingested".into(),
                kind: SkipKind::AlreadyIngested,
            }],
            ..Default::default()
        };
        assert!(
            report.all_verified(&already),
            "a validated duplicate skip is accounted for"
        );
        // Nothing planned and nothing accounted for is not success.
        assert!(!Report::default().all_verified(&Plan::default()));
        // Weaker-flush durability and a failed history save are not
        // unconditional success either.
        let clean = Plan {
            entries: vec![unreadable.entries[0].clone()],
            ..Default::default()
        };
        let mut warned = report.clone();
        warned.warnings = vec!["fsynced only".into()];
        assert!(!warned.all_verified(&clean), "durability warning blocks");
        let mut unsaved = report.clone();
        unsaved.ledger_error = Some("disk full".into());
        assert!(!unsaved.all_verified(&clean), "history-save failure blocks");
        // The distinct states behind those booleans.
        assert_eq!(report.outcome(&unreadable), Outcome::Incomplete);
        assert_eq!(report.outcome(&already), Outcome::CompletedWithSkips);
        assert_eq!(
            Report::default().outcome(&Plan::default()),
            Outcome::Incomplete
        );
        assert_eq!(warned.outcome(&clean), Outcome::DurabilityWarning);
        assert!(warned.content_verified(&clean));
        assert_eq!(unsaved.outcome(&clean), Outcome::HistoryNotSaved);
        assert!(unsaved.content_verified(&clean));
        // All-skipped with validated duplicates is complete and eject-safe.
        let all_skipped = Plan {
            skipped: already.skipped.clone(),
            ..Default::default()
        };
        assert_eq!(
            Report::default().outcome(&all_skipped),
            Outcome::CompletedWithSkips
        );
        assert!(Report::default().all_verified(&all_skipped));
        // Cancelled and failed are their own states.
        let cancelled = Report {
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(cancelled.outcome(&clean), Outcome::Cancelled);
        let mut failed = report.clone();
        failed.outcomes[0].failed = vec![(PathBuf::from("/dest/A.JPG"), "boom".into())];
        assert_eq!(failed.outcome(&clean), Outcome::Failed);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subfolder_produces_warnings_and_blocks_all_verified() {
        use std::os::unix::fs::PermissionsExt;

        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("CARD");
        let sub = src.join("locked");
        fs::create_dir_all(&sub).unwrap();
        fs::write(src.join("A.JPG"), b"aaaa").unwrap();
        fs::write(sub.join("B.JPG"), b"bbbb").unwrap();

        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = fs::read_dir(&sub).is_err();
        let opts = Options {
            source: src.clone(),
            include_subfolders: true,
            primary: t.path().join("P"),
            folder_template: String::new(),
            only_new: false,
            ..Default::default()
        };
        let plan_res = build_plan(&opts, &Ledger::in_memory());
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        if !denied {
            eprintln!(
                "skipping unreadable_subfolder_produces_warnings_and_blocks_all_verified: \
                 permission bits do not deny this user (elevated privileges?)"
            );
            return;
        }

        let plan = plan_res.unwrap();
        assert!(!plan.warnings.is_empty(), "plan must carry scan warnings");
        assert_eq!(plan.entries.len(), 1, "readable photo is still planned");
        let mut ledger = Ledger::in_memory();
        let report = run(&plan, &mut ledger, &AtomicBool::new(false), |_| {});
        assert_eq!(report.files_ok(), 1);
        assert_eq!(report.files_failed(), 0);
        assert!(
            !report.scan_warnings.is_empty(),
            "report must carry scan warnings"
        );
        assert!(
            !report.all_verified(&plan),
            "scan warning must block all_verified even when all planned files copied"
        );
    }
}
