//! Ranged reads for containers whose previews sit at known offsets (Canon
//! CR3, Fujifilm RAF): read box headers and the one preview a job needs,
//! never the whole RAW. Owned buffers, not a memory map, so a truncated
//! file or a dropped volume is an IO error, not a SIGBUS (audit P1-8).
//!
//! The CR3 box layout (`moov`/Canon `uuid`/`THMB`, `trak` first sample via
//! `stsz` + `co64`/`stco`, top-level preview `uuid`/`PRVW`) is adapted from
//! upstream McCal-Codes/apature `crates/apature-core/src/bmff.rs`
//! (MIT OR Apache-2.0).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use crate::embedded::EmbeddedJpeg;
use crate::jpeg_info;

const CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];
const PREVIEW_UUID: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];
const MAX_BOXES: usize = 1024;
const MAX_MOOV: u64 = 16 << 20;
const MAX_PREVIEW: u64 = 64 << 20;
/// Bytes read from the front of each candidate to find its frame header.
const PROBE: u64 = 64 << 10;

pub(crate) struct Ranged {
    /// The chosen preview's bytes (RAF: the header JPEG).
    pub data: Vec<u8>,
    /// Candidates inside `data`, offsets relative to it.
    pub loaded: Vec<EmbeddedJpeg>,
    /// Every candidate in the file (file offsets), largest first.
    pub index: Vec<EmbeddedJpeg>,
    /// Bytes read from the file.
    pub read: u64,
}

struct Reader<'f> {
    f: &'f mut File,
    len: u64,
    read: u64,
}

impl Reader<'_> {
    /// Exactly `n` bytes at `off`; a range past the end is `UnexpectedEof`.
    fn at(&mut self, off: u64, n: u64) -> io::Result<Vec<u8>> {
        let end = off
            .checked_add(n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "range overflow"))?;
        if end > self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "preview range runs past the end of the file",
            ));
        }
        self.f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; n as usize];
        self.f.read_exact(&mut buf)?;
        self.read += n;
        Ok(buf)
    }
    /// Up to `n` bytes at `off`, fewer at the end of the file.
    fn upto(&mut self, off: u64, n: u64) -> io::Result<Vec<u8>> {
        let n = n.min(self.len.saturating_sub(off));
        self.at(off, n)
    }
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// (kind, uuid, payload offset in `d`, payload length).
type Child = ([u8; 4], Option<[u8; 16]>, usize, usize);

/// The boxes directly inside `d`; stops at the first malformed header.
fn children(d: &[u8]) -> Vec<Child> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while out.len() < MAX_BOXES && d.len().saturating_sub(pos) >= 8 {
        let size32 = be32(d, pos).unwrap_or(0) as u64;
        let kind: [u8; 4] = d[pos + 4..pos + 8].try_into().unwrap_or_default();
        let rest = (d.len() - pos) as u64;
        let mut header = 8usize;
        let size = match size32 {
            0 => rest,
            1 => match d.get(pos + 8..pos + 16) {
                Some(b) => {
                    header = 16;
                    u64::from_be_bytes(b.try_into().unwrap_or_default())
                }
                None => break,
            },
            n => n,
        };
        if size < header as u64 || size > rest {
            break;
        }
        let size = size as usize;
        let mut uuid = None;
        if &kind == b"uuid" {
            if size < header + 16 {
                break;
            }
            uuid = d[pos + header..pos + header + 16].try_into().ok();
            header += 16;
        }
        out.push((kind, uuid, pos + header, size - header));
        pos += size;
    }
    out
}

fn find<'a>(d: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(d)
        .into_iter()
        .find(|c| &c.0 == kind)
        .map(|(_, _, o, l)| &d[o..o + l])
}

/// trak / mdia / minf / stbl: the first sample's file offset and size.
fn first_sample(trak: &[u8]) -> Option<(u64, u64)> {
    let stbl = find(find(find(trak, b"mdia")?, b"minf")?, b"stbl")?;
    let stsz = find(stbl, b"stsz")?;
    let fixed = be32(stsz, 4)?;
    let size = if fixed != 0 { fixed } else { be32(stsz, 12)? };
    let offset = if let Some(co64) = find(stbl, b"co64") {
        u64::from_be_bytes(co64.get(8..16)?.try_into().ok()?)
    } else {
        be32(find(stbl, b"stco")?, 8)? as u64
    };
    Some((offset, size as u64))
}

/// A JPEG start marker in the first 64 bytes of `payload`.
fn soi_in(payload: &[u8]) -> Option<usize> {
    payload[..payload.len().min(64)]
        .windows(3)
        .position(|w| w == [0xFF, 0xD8, 0xFF])
}

/// A candidate: file offset, length (`exact`) or upper bound, name.
struct Cand {
    off: u64,
    len: u64,
    exact: bool,
    name: &'static str,
}

/// `Ok(None)`: not a container this reads, or its index is incomplete; the
/// caller reads the whole file instead.
pub(crate) fn open(f: &mut File, len: u64, long_side: u32) -> io::Result<Option<Ranged>> {
    let mut r = Reader { f, len, read: 0 };
    let head = r.upto(0, 92)?;
    if head.starts_with(b"FUJIFILMCCD-RAW ") {
        return raf(&mut r, &head);
    }
    if !(head.get(4..8) == Some(b"ftyp") && head.get(8..12) == Some(b"crx ")) {
        return Ok(None);
    }
    let mut cands: Vec<Cand> = Vec::new();
    let (mut pos, mut n) = (0u64, 0usize);
    while pos + 8 <= len && n < MAX_BOXES {
        let h = r.upto(pos, 16)?;
        let size32 = be32(&h, 0).unwrap_or(0) as u64;
        let kind: [u8; 4] = h[4..8].try_into().unwrap_or_default();
        let mut header = 8u64;
        let size = match size32 {
            0 => len - pos,
            1 if h.len() >= 16 => {
                header = 16;
                u64::from_be_bytes(h[8..16].try_into().unwrap_or_default())
            }
            1 => break,
            s => s,
        };
        if size < header || size > len - pos {
            break; // truncated or malformed: stop at what was seen
        }
        let payload = pos + header;
        match &kind {
            b"moov" => {
                if size > MAX_MOOV {
                    return Ok(None);
                }
                let moov = r.at(payload, size - header)?;
                for (k, uuid, o, l) in children(&moov) {
                    let b = &moov[o..o + l];
                    if uuid == Some(CANON_UUID) {
                        // `children` already stripped the 16-byte uuid.
                        for (ck, _, co, cl) in children(b) {
                            if &ck == b"THMB" {
                                let p = &b[co..co + cl];
                                if let Some(at) = soi_in(p) {
                                    cands.push(Cand {
                                        off: payload + (o + co + at) as u64,
                                        len: (cl - at) as u64,
                                        exact: false,
                                        name: "CR3 THMB",
                                    });
                                }
                            }
                        }
                    } else if &k == b"trak" {
                        if let Some((off, l)) = first_sample(b) {
                            cands.push(Cand {
                                off,
                                len: l,
                                exact: true,
                                name: "CR3 mdat",
                            });
                        }
                    }
                }
            }
            b"uuid" => {
                // 16-byte uuid, 8 undocumented bytes, then the PRVW box.
                let p = r.upto(payload, 16 + 8 + 8 + 64)?;
                if p.get(..16) == Some(&PREVIEW_UUID[..]) && p.get(28..32) == Some(b"PRVW") {
                    let prvw_size = be32(&p, 24).unwrap_or(0) as u64;
                    if let Some(at) = p.get(32..).and_then(soi_in) {
                        let start = payload + 32 + at as u64;
                        let end = (payload + 24 + prvw_size).min(pos + size);
                        if end > start {
                            cands.push(Cand {
                                off: start,
                                len: end - start,
                                exact: false,
                                name: "CR3 PRVW",
                            });
                        }
                    }
                }
            }
            _ => {} // mdat and the rest: skipped by size, never scanned
        }
        pos += size;
        n += 1;
    }
    // Frame headers: size each candidate from the front of its bytes.
    let mut index = Vec::new();
    let mut kept = Vec::new();
    for c in cands {
        // A bounded (THMB/PRVW) range past the end is a cut box: skip it. An
        // exact one is kept so that choosing it reports the truncation.
        if c.len <= 4 || (!c.exact && c.off.saturating_add(c.len) > len) {
            continue;
        }
        let probe = r.upto(c.off, c.len.min(PROBE))?;
        if !jpeg_info::is_jpeg(&probe) {
            continue; // a RAW track's sample, not a JPEG
        }
        match jpeg_info::frame(&probe) {
            Some(fr) if fr.decodable() && fr.width > 0 && fr.height > 0 => {
                index.push(EmbeddedJpeg {
                    offset: c.off as usize,
                    length: c.len as usize,
                    width: fr.width,
                    height: fr.height,
                    source: c.name.into(),
                });
                kept.push(c.exact);
            }
            Some(_) => {}
            None => return Ok(None), // frame header beyond the probe: read it all
        }
    }
    if index.is_empty() {
        return Ok(None);
    }
    let mut order: Vec<usize> = (0..index.len()).collect();
    order.sort_by(|&a, &b| {
        index[b]
            .long_side()
            .cmp(&index[a].long_side())
            .then(index[b].length.cmp(&index[a].length))
    });
    let index: Vec<(EmbeddedJpeg, bool)> = order
        .into_iter()
        .map(|i| (index[i].clone(), kept[i]))
        .collect();
    let chosen = index
        .iter()
        .filter(|(c, _)| c.long_side() >= long_side)
        .min_by_key(|(c, _)| c.long_side())
        .or_else(|| index.first())
        .cloned();
    let Some((mut c, exact)) = chosen else {
        return Ok(None);
    };
    if c.length as u64 > MAX_PREVIEW {
        return Ok(None);
    }
    // A short read here (the file was cut inside the preview) is an IO error.
    let mut data = r.at(c.offset as u64, c.length as u64)?;
    if !exact {
        let Some(n) = jpeg_info::byte_length(&data) else {
            return Ok(None);
        };
        data.truncate(n);
        c.length = n;
    }
    let loaded = vec![EmbeddedJpeg {
        offset: 0,
        ..c.clone()
    }];
    Ok(Some(Ranged {
        data,
        loaded,
        index: index.into_iter().map(|(c, _)| c).collect(),
        read: r.read,
    }))
}

/// Fujifilm RAF: a big-endian JPEG offset and length at bytes 84 and 88.
fn raf(r: &mut Reader, head: &[u8]) -> io::Result<Option<Ranged>> {
    let (Some(off), Some(n)) = (be32(head, 84), be32(head, 88)) else {
        return Ok(None);
    };
    if n == 0 || n as u64 > MAX_PREVIEW {
        return Ok(None);
    }
    let data = r.at(off as u64, n as u64)?;
    let loaded = crate::embedded::find_embedded_jpegs(&data);
    if loaded.is_empty() {
        return Ok(None);
    }
    let index = loaded
        .iter()
        .map(|c| EmbeddedJpeg {
            offset: c.offset + off as usize,
            ..c.clone()
        })
        .collect();
    Ok(Some(Ranged {
        data,
        loaded,
        index,
        read: r.read,
    }))
}
