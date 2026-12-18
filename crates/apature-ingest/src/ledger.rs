//! "Only new photos": a small JSON set of records of files that were
//! ingested and verified. Each record is a quick fingerprint — size + a
//! hash of the file name, its first 64 KiB and its last 64 KiB, cheap
//! enough to compute for a thousand files on a card reader — plus the
//! full SHA-256 verified during the copy. The fingerprint is only a
//! candidate lookup: a file is skipped as already ingested only when its
//! full digest matches a recorded one, because two different files can
//! share sampled ends and differ in the middle. Records written before
//! full digests were stored carry no digest and never skip a file on
//! their own; the file is offered again and recorded properly after
//! that copy. History is global, not per destination: changing the
//! destination folder does not reset it, so "only new" can skip a file
//! that was ingested to a different destination earlier.
//!
//! The stored format is versioned. Version 1 was a bare JSON array of
//! `"<size>-<12 hex>"` keys; version 2 tags each key with `v2-` and keeps the
//! whole 32-byte digest. A version 1 file still loads (its entries are kept
//! untouched), and saving writes version 2 without dropping them.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// How many bytes are sampled from each end of a file.
const SAMPLE: u64 = 64 * 1024;
/// Prefix on a version 2 fingerprint.
const V2: &str = "v2";

#[derive(Clone, Debug, Default)]
pub struct Ledger {
    path: Option<PathBuf>,
    seen: BTreeSet<String>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Stored {
    /// Version 1: a bare array of keys.
    V1(Vec<String>),
    /// Version 2 onwards: an object that says which format it is.
    Tagged { version: u32, entries: Vec<String> },
}

#[derive(serde::Serialize)]
struct StoredV2<'a> {
    version: u32,
    entries: Vec<&'a str>,
}

impl Ledger {
    pub fn load(path: &Path) -> Ledger {
        // A missing file is a first run and stays silent. A file that is
        // there but cannot be read or parsed is not silent: the ledger is
        // what "only new photos" trusts, and an empty ledger re-offers
        // photos already copied, so the loss is worth a warning in the log.
        let seen = match fs::read_to_string(path) {
            Ok(t) => match serde_json::from_str::<Stored>(&t) {
                Ok(Stored::V1(v)) => v.into_iter().collect(),
                Ok(Stored::Tagged { version, entries }) => {
                    if version > 2 {
                        log::warn!(
                            "ingest ledger at {} was written by a newer version ({version}); reading the entries it has",
                            path.display()
                        );
                    }
                    entries.into_iter().collect()
                }
                Err(e) => {
                    log::warn!(
                        "ingest ledger at {} is unreadable ({e}); treating it as empty — 'only new photos' will re-offer photos already copied",
                        path.display()
                    );
                    BTreeSet::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => {
                log::warn!(
                    "ingest ledger at {} cannot be read ({e}); treating it as empty — 'only new photos' will re-offer photos already copied",
                    path.display()
                );
                BTreeSet::new()
            }
        };
        Ledger {
            path: Some(path.to_path_buf()),
            seen,
        }
    }

    pub fn in_memory() -> Ledger {
        Ledger::default()
    }

    /// Whether this exact record string is stored. A bare fingerprint
    /// here is legacy, sample-only history — presence alone must never
    /// skip a file; see [`Ledger::digests_for`].
    pub fn contains(&self, fingerprint: &str) -> bool {
        self.seen.contains(fingerprint)
    }

    pub fn insert(&mut self, fingerprint: String) {
        self.seen.insert(fingerprint);
    }

    /// Record a verified ingest: the quick fingerprint for candidate
    /// lookup, bound to the full SHA-256 the copy verified.
    pub fn record(&mut self, fingerprint: &str, sha256: &str) {
        self.seen.insert(format!("{fingerprint}+{sha256}"));
    }

    /// Every full digest recorded under this fingerprint. More than one
    /// is possible when different files share sampled ends. Empty for
    /// legacy sample-only history, which therefore cannot skip.
    pub fn digests_for(&self, fingerprint: &str) -> Vec<&str> {
        let prefix = format!("{fingerprint}+");
        self.seen
            .range(prefix.clone()..)
            .take_while(|e| e.starts_with(&prefix))
            .filter_map(|e| e.strip_prefix(&prefix))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
        let body = StoredV2 {
            version: 2,
            entries: self.seen.iter().map(String::as_str).collect(),
        };
        let tmp = p.with_extension("json.tmp");
        apature_core::write_private(&tmp, serde_json::to_string(&body)?.as_bytes())?;
        fs::rename(tmp, p)
    }
}

/// Quick fingerprint: `v2-<size>-<hex(sha256(name + head + tail))>`.
///
/// The whole 256-bit digest is kept. Truncating it to 12 hex characters
/// (48 bits) made a collision — two different card files sharing a
/// fingerprint — silently skip the second as "already ingested".
///
/// Only the ends of the file are read. Hashing just the first 64 KiB missed a
/// file whose head was unchanged but whose body was edited past that mark;
/// adding the last 64 KiB catches that without reading a multi-gigabyte video
/// on a card reader. A file whose head and tail are both unchanged and whose
/// size is unchanged can still share a fingerprint — this is a quick cache
/// key, not verification.
pub fn fingerprint(path: &Path) -> io::Result<String> {
    let len = fs::metadata(path)?.len();
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    h.update(
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
            .as_bytes(),
    );

    let head_len = len.min(SAMPLE) as usize;
    let mut head = vec![0u8; head_len];
    f.read_exact(&mut head)?;
    h.update(&head);

    // `tail_len` never overlaps the head: for a file of `SAMPLE + k` bytes
    // the tail is that last `k` bytes, starting exactly where the head ended.
    if len > SAMPLE {
        let tail_len = (len - SAMPLE).min(SAMPLE) as usize;
        f.seek(SeekFrom::Start(len - tail_len as u64))?;
        let mut tail = vec![0u8; tail_len];
        f.read_exact(&mut tail)?;
        h.update(&tail);
    }

    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{V2}-{len}-{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("DSC_0001.NEF");
        fs::write(&a, b"abc").unwrap();
        let fp = fingerprint(&a).unwrap();
        assert!(fp.starts_with("v2-3-"));
        let b = dir.path().join("DSC_0002.NEF");
        fs::write(&b, b"abc").unwrap();
        assert_ne!(
            fp,
            fingerprint(&b).unwrap(),
            "same bytes, different name → different card file"
        );
        let lp = dir.path().join("ledger/ingested.json");
        let mut l = Ledger::load(&lp);
        assert!(l.is_empty());
        l.insert(fp.clone());
        l.save().unwrap();
        let l2 = Ledger::load(&lp);
        assert!(l2.contains(&fp));
        assert_eq!(l2.len(), 1);
    }

    #[test]
    fn the_whole_digest_is_kept_so_fingerprints_cannot_collide() {
        // A 12-hex (48-bit) digest can collide by brute force, and a
        // collision makes a new photo look already ingested, so it is never
        // copied. The full SHA-256 must be stored.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("DSC_0001.NEF");
        fs::write(&a, b"abc").unwrap();
        let fp = fingerprint(&a).unwrap();
        let mut parts = fp.split('-');
        assert_eq!(parts.next(), Some("v2"));
        assert_eq!(parts.next(), Some("3"));
        let hex = parts.next().unwrap();
        assert_eq!(hex.len(), 64, "fingerprint digest was truncated: {fp}");
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn a_photo_edited_past_the_head_sample_gets_a_new_fingerprint() {
        // Same name and size, same first 64 KiB, different body. Hashing only
        // the head reported this as "already ingested" and skipped the new
        // photo, so the tail is sampled too.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("DSC_0001.NEF");
        let mut bytes = vec![7u8; 200 * 1024];
        fs::write(&a, &bytes).unwrap();
        let before = fingerprint(&a).unwrap();
        let last = bytes.len() - 1;
        bytes[last] = 9;
        fs::write(&a, &bytes).unwrap();
        let after = fingerprint(&a).unwrap();
        assert_ne!(before, after, "a changed tail must change the fingerprint");
    }

    #[test]
    fn an_old_ledger_file_still_loads_and_keeps_its_entries() {
        // Version 1 was a bare JSON array and its keys were short. Upgrading
        // must read that file without error and must not lose what it held.
        let dir = tempfile::tempdir().unwrap();
        let lp = dir.path().join("ingested.json");
        fs::write(&lp, r#"["3-0123456789ab","4-ffffffffffff"]"#).unwrap();
        let mut l = Ledger::load(&lp);
        assert_eq!(l.len(), 2);
        assert!(l.contains("3-0123456789ab"));

        let a = dir.path().join("DSC_0001.NEF");
        fs::write(&a, b"abc").unwrap();
        let fp = fingerprint(&a).unwrap();
        l.insert(fp.clone());
        l.save().unwrap();

        let saved = fs::read_to_string(&lp).unwrap();
        assert!(saved.contains("\"version\":2"), "saved as v2: {saved}");
        let l2 = Ledger::load(&lp);
        assert!(l2.contains(&fp));
        assert!(l2.contains("3-0123456789ab"), "old entry preserved");
        assert_eq!(l2.len(), 3);
    }
}
