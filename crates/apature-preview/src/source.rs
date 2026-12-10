//! A photo file read into memory plus its embedded-JPEG index.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::decode::{decode_jpeg, thumbnail, DecodeError, Rgb};
use crate::embedded::{find_embedded_jpegs, pick, rgb_thumbnail, EmbeddedJpeg, Prefer};

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("{path}: {err}")]
    Io { path: PathBuf, err: std::io::Error },
    #[error("{0}: no embedded JPEG preview found")]
    NoPreview(PathBuf),
    #[error("{0}: every embedded preview is larger than {1} bytes")]
    TooLarge(PathBuf, usize),
    #[error("{0}: {1}")]
    Decode(PathBuf, DecodeError),
}

pub struct Source {
    path: PathBuf,
    data: Vec<u8>,
    candidates: Vec<EmbeddedJpeg>,
    /// A JPEG made from an uncompressed RGB thumbnail, for files with no
    /// JPEG preview (Hasselblad, Phase One). Its candidate is the only one.
    encoded: Option<Vec<u8>>,
    /// Ranged sources ([`Source::open_for`] on CR3/RAF): every preview in the
    /// file with file offsets, largest first. `data` then holds only the
    /// preview chosen for the job and `candidates` only what is in it.
    index: Option<Vec<EmbeddedJpeg>>,
    bytes_read: u64,
}

/// Read a whole file in bounded chunks. Owned bytes, not a memory map:
/// a file truncated or a volume dropped mid-read must surface as an IO
/// error, not a SIGBUS that kills the app (audit P1-8). The worker pool
/// opens one Source per job and drops it after decoding, so residency
/// is bounded by pool concurrency; candidate decoding still works on
/// slices of the buffer exactly as it did on the map.
fn read_owned(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    read_owned_from(&mut file)
}

fn read_owned_from(file: &mut File) -> io::Result<Vec<u8>> {
    let cap = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let mut data = Vec::with_capacity(cap);
    let mut chunk = [0u8; 1 << 20];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    Ok(data)
}

impl Source {
    /// Read the file and index its embedded JPEGs.
    pub fn open(path: &Path) -> Result<Self, SourceError> {
        let data = read_owned(path).map_err(|err| SourceError::Io {
            path: path.into(),
            err,
        })?;
        let mut candidates = find_embedded_jpegs(&data);
        let mut encoded = None;
        if candidates.is_empty() {
            if let Some((c, jpeg)) =
                encode_rgb_thumbnail(&data).or_else(|| decode_flat_image(path, &data))
            {
                candidates.push(c);
                encoded = Some(jpeg);
            }
        }
        Ok(Source {
            path: path.to_path_buf(),
            bytes_read: data.len() as u64,
            data,
            candidates,
            encoded,
            index: None,
        })
    }

    /// Open for one decode at `long_side`: for CR3 and RAF read only the
    /// box headers and the preview [`Source::best_for`] would pick, not the
    /// whole RAW; every other file is read whole as by [`Source::open`].
    /// A preview cut short by truncation is [`SourceError::Io`].
    pub fn open_for(path: &Path, long_side: u32) -> Result<Self, SourceError> {
        let io = |err| SourceError::Io {
            path: path.into(),
            err,
        };
        let mut file = File::open(path).map_err(io)?;
        let len = file.metadata().map_err(io)?.len();
        if let Some(r) = crate::ranged::open(&mut file, len, long_side).map_err(io)? {
            return Ok(Source {
                path: path.to_path_buf(),
                data: r.data,
                candidates: r.loaded,
                encoded: None,
                index: Some(r.index),
                bytes_read: r.read,
            });
        }
        drop(file);
        Self::open(path)
    }

    /// Only a preview was read (see [`Source::open_for`]): `data()` is not
    /// the whole file, so EXIF must come from elsewhere.
    pub fn is_ranged(&self) -> bool {
        self.index.is_some()
    }

    /// Bytes read from the file to build this source.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// All embedded JPEGs, largest first.
    pub fn candidates(&self) -> &[EmbeddedJpeg] {
        &self.candidates
    }

    /// The biggest preview in the file (from the index for ranged sources;
    /// its bytes may not be loaded, use it for its size).
    pub fn largest(&self) -> Option<&EmbeddedJpeg> {
        self.index
            .as_ref()
            .and_then(|i| i.first())
            .or_else(|| self.candidates.first())
    }

    /// The smallest candidate whose long side is at least `long_side`, or
    /// the largest available if none is big enough.
    pub fn best_for(&self, long_side: u32) -> Option<&EmbeddedJpeg> {
        self.candidates
            .iter()
            .filter(|c| c.long_side() >= long_side)
            .min_by_key(|c| c.long_side())
            .or_else(|| self.candidates.first())
    }

    pub fn bytes(&self, c: &EmbeddedJpeg) -> &[u8] {
        match &self.encoded {
            Some(jpeg) => jpeg,
            None => self
                .data
                .get(c.offset..c.offset.saturating_add(c.length))
                .unwrap_or(&[]),
        }
    }

    /// Decode the best candidate for `long_side`, downscaled in the DCT domain.
    pub fn decode_for(&self, long_side: u32) -> Result<Rgb, SourceError> {
        let c = self
            .best_for(long_side)
            .ok_or_else(|| SourceError::NoPreview(self.path.clone()))?;
        decode_jpeg(self.bytes(c), Some(long_side))
            .map_err(|e| SourceError::Decode(self.path.clone(), e))
    }
}

/// The preview `prefer` asks for, no bigger than `max_bytes`
/// ([`crate::DEFAULT_MAX_BYTES`] is 8 MiB), with its bytes.
pub fn extract(
    path: &Path,
    prefer: Prefer,
    max_bytes: usize,
) -> Result<(EmbeddedJpeg, Vec<u8>), SourceError> {
    let src = Source::open(path)?;
    if src.candidates.is_empty() {
        return Err(SourceError::NoPreview(path.into()));
    }
    let c = pick(src.candidates.clone(), prefer, max_bytes)
        .ok_or_else(|| SourceError::TooLarge(path.into(), max_bytes))?;
    let bytes = src.bytes(&c).to_vec();
    Ok((c, bytes))
}

/// Every embedded preview in the file, largest first.
pub fn list_all(path: &Path) -> Result<Vec<EmbeddedJpeg>, SourceError> {
    Ok(Source::open(path)?.candidates)
}

/// The largest preview built from a PNG or TIFF file. Its full decode is
/// bounded so a 100-megapixel scan is not held in memory just to fill a cell.
const FLAT_MAX_SIDE: u32 = 2048;

/// PNG and single-image TIFF files have no embedded JPEG preview. Decode one
/// directly and re-encode it as a JPEG so thumbnails and previews use the
/// same path as every other file.
fn decode_flat_image(path: &Path, data: &[u8]) -> Option<(EmbeddedJpeg, Vec<u8>)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "tif" | "tiff") {
        return None;
    }
    let img = image::load_from_memory(data).ok()?.to_rgb8();
    let rgb = thumbnail(&Rgb::from_image(img), FLAT_MAX_SIDE);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(
            &rgb.data,
            rgb.width,
            rgb.height,
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    let c = EmbeddedJpeg {
        offset: 0,
        length: jpeg.len(),
        width: rgb.width,
        height: rgb.height,
        source: format!("{ext} decoded"),
    };
    Some((c, jpeg))
}

/// Re-encode a RAW's uncompressed RGB thumbnail as a JPEG (quality 90).
fn encode_rgb_thumbnail(data: &[u8]) -> Option<(EmbeddedJpeg, Vec<u8>)> {
    let t = rgb_thumbnail(data)?;
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(&t.data, t.width, t.height, image::ExtendedColorType::Rgb8)
        .ok()?;
    let c = EmbeddedJpeg {
        offset: 0,
        length: jpeg.len(),
        width: t.width,
        height: t.height,
        source: format!("{}:RGB thumbnail (re-encoded)", t.source),
    };
    Some((c, jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn jpeg(w: u32, h: u32, shade: u8) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb([shade, 100, 200]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    const CANON: [u8; 16] = [
        0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a,
        0x48,
    ];
    const PREV: [u8; 16] = [
        0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d,
        0x16,
    ];

    /// A CR3-shaped file: THMB 160x120 in moov, PRVW 800x560 in the
    /// preview uuid, a 1000x700 JPEG as trak 1's first sample at the start
    /// of an `mdat` padded with `pad` bytes of "sensor data".
    fn cr3(mdat_first: bool, pad: usize) -> Vec<u8> {
        let ftyp = bx(b"ftyp", b"crx \0\0\0\x01crx isom");
        let full = jpeg(1000, 700, 30);
        let mut mdat_body = full.clone();
        mdat_body.extend(std::iter::repeat_n(0xA5u8, pad));
        let mdat = bx(b"mdat", &mdat_body);
        let moov = |sample_at: u64| {
            let mut thmb = vec![0u8; 16];
            thmb.extend_from_slice(&jpeg(160, 120, 60));
            let mut canon = CANON.to_vec();
            canon.extend_from_slice(&bx(b"THMB", &thmb));
            let mut stsz = vec![0u8; 4];
            stsz.extend_from_slice(&0u32.to_be_bytes());
            stsz.extend_from_slice(&1u32.to_be_bytes());
            stsz.extend_from_slice(&(full.len() as u32).to_be_bytes());
            let mut co64 = vec![0u8; 4];
            co64.extend_from_slice(&1u32.to_be_bytes());
            co64.extend_from_slice(&sample_at.to_be_bytes());
            let mut stbl = bx(b"stsz", &stsz);
            stbl.extend_from_slice(&bx(b"co64", &co64));
            let trak = bx(b"trak", &bx(b"mdia", &bx(b"minf", &bx(b"stbl", &stbl))));
            let mut body = bx(b"uuid", &canon);
            body.extend_from_slice(&trak);
            bx(b"moov", &body)
        };
        let mut prvw = vec![0u8; 24];
        prvw.extend_from_slice(&jpeg(800, 560, 90));
        let mut pu = PREV.to_vec();
        pu.extend_from_slice(&[0u8; 8]);
        pu.extend_from_slice(&bx(b"PRVW", &prvw));
        let prev = bx(b"uuid", &pu);
        let mut f = ftyp.clone();
        if mdat_first {
            let at = (ftyp.len() + 8) as u64;
            f.extend_from_slice(&mdat);
            f.extend_from_slice(&moov(at));
        } else {
            let m = moov(0);
            let at = (ftyp.len() + m.len() + prev.len() + 8) as u64;
            f.extend_from_slice(&moov(at));
            f.extend_from_slice(&prev);
            f.extend_from_slice(&mdat);
            return f;
        }
        f.extend_from_slice(&prev);
        f
    }

    /// A thumbnail job on a CR3 reads box headers and the PRVW preview,
    /// never the sensor data, wherever `mdat` sits.
    #[test]
    fn cr3_thumb_reads_headers_and_preview_only() {
        for mdat_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("IMG_0001.CR3");
            std::fs::write(&path, cr3(mdat_first, 8 << 20)).unwrap();
            let src = Source::open_for(&path, 640).unwrap();
            assert!(src.is_ranged(), "mdat_first={mdat_first}");
            assert!(
                src.bytes_read() < 300_000,
                "read {} bytes (mdat_first={mdat_first})",
                src.bytes_read()
            );
            let c = src.best_for(640).unwrap();
            assert_eq!((c.width, c.height), (800, 560));
            assert_eq!(
                src.largest().map(|c| (c.width, c.height)),
                Some((1000, 700))
            );
            let dims: Vec<_> = src
                .index
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| (c.width, c.height))
                .collect();
            assert_eq!(dims, vec![(1000, 700), (800, 560), (160, 120)]);
            // A grid-cell-size request takes the THMB.
            let tiny = Source::open_for(&path, 100).unwrap();
            assert_eq!(tiny.decode_for(100).unwrap().long_side(), 160);
            let rgb = src.decode_for(640).unwrap();
            assert_eq!(rgb.long_side(), 800);
            // A loupe-size request reads the full-size sample by its stsz size.
            let big = Source::open_for(&path, 1000).unwrap();
            assert!(big.is_ranged());
            assert_eq!(big.decode_for(1000).unwrap().long_side(), 1000);
            assert!(big.bytes_read() < 400_000);
        }
    }

    /// A CR3 cut inside the preview it needs is an IO error, not a crash.
    #[test]
    fn a_truncated_cr3_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.CR3");
        let data = cr3(false, 1 << 20);
        let full_len = jpeg(1000, 700, 30).len();
        // Keep the headers and half of the full-size JPEG at mdat's start.
        let cut = data.len() - (1 << 20) - full_len / 2;
        std::fs::write(&path, &data[..cut]).unwrap();
        let got = Source::open_for(&path, 1000);
        assert!(
            matches!(got, Err(SourceError::Io { .. })),
            "{:?}",
            got.err().map(|e| e.to_string())
        );
        // The thumbnail preview before the cut still opens.
        assert!(Source::open_for(&path, 640)
            .unwrap()
            .decode_for(640)
            .is_ok());
    }

    /// Every truncation point of a CR3 (header boxes included) gives a
    /// result or an error, never a panic.
    #[test]
    fn cr3_cut_anywhere_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.CR3");
        let data = cr3(true, 4096);
        for cut in (0..data.len()).step_by(37) {
            std::fs::write(&path, &data[..cut]).unwrap();
            for side in [100, 640, 4000] {
                if let Ok(src) = Source::open_for(&path, side) {
                    let _ = src.decode_for(side);
                }
            }
        }
    }

    /// Validation against real files: `APATURE_CR3_DIR=... cargo test -p
    /// apature-preview real_cr3 -- --ignored --nocapture`. Read-only.
    #[test]
    #[ignore]
    fn real_cr3_ranged_matches_full_scan() {
        let dir = std::env::var("APATURE_CR3_DIR").expect("APATURE_CR3_DIR");
        let max: usize = std::env::var("APATURE_CR3_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(150);
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cr3"))
                    && !p.file_name().unwrap().to_string_lossy().starts_with("._")
            })
            .collect();
        files.sort();
        let step = (files.len() / max).max(1);
        let (mut n, mut same, mut fallback, mut ranged_bytes, mut full_bytes) =
            (0, 0, 0, 0u64, 0u64);
        for p in files.iter().step_by(step).take(max) {
            n += 1;
            let full = Source::open(p).unwrap();
            let r = Source::open_for(p, 640).unwrap();
            full_bytes += full.bytes_read();
            ranged_bytes += r.bytes_read();
            if !r.is_ranged() {
                fallback += 1;
                continue;
            }
            let (a, b) = (full.best_for(640).unwrap(), r.best_for(640).unwrap());
            let la = full.largest().map(|c| (c.width, c.height));
            let lb = r.largest().map(|c| (c.width, c.height));
            if full.bytes(a) == r.bytes(b) && (a.width, a.height) == (b.width, b.height) && la == lb
            {
                same += 1;
            } else {
                eprintln!(
                    "DIFF {}: full {:?}/{:?} ranged {:?}/{:?}",
                    p.display(),
                    a,
                    la,
                    b,
                    lb
                );
            }
        }
        eprintln!(
            "real CR3: {n} files, {same} identical, {fallback} fell back; read {} MB ranged vs {} MB full",
            ranged_bytes >> 20,
            full_bytes >> 20
        );
        assert_eq!(same + fallback, n);
        // The small THMB is indexed too (same pick as the full scan at 160).
        let p = &files[0];
        let (full, r) = (Source::open(p).unwrap(), Source::open_for(p, 160).unwrap());
        let (a, b) = (full.best_for(160).unwrap(), r.best_for(160).unwrap());
        assert_eq!(full.bytes(a), r.bytes(b), "THMB pick differs");
    }

    #[test]
    fn png_without_embedded_jpeg_decodes_and_previews() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.png");
        let img = image::RgbImage::from_pixel(40, 30, image::Rgb([10, 20, 30]));
        img.save(&path).unwrap();
        let src = Source::open(&path).unwrap();
        let rgb = src.decode_for(320).unwrap();
        assert_eq!((rgb.width, rgb.height), (40, 30));
        assert!(rgb.data.chunks(3).all(|p| p == [10, 20, 30]));
    }

    /// A file truncated after it was written (card pulled mid-copy, volume
    /// dropped) must produce an error, never crash the process: with the
    /// old mmap this was the SIGBUS path (audit P1-8).
    #[test]
    fn a_truncated_file_errors_instead_of_crashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.png");
        let img = image::RgbImage::from_pixel(40, 30, image::Rgb([10, 20, 30]));
        img.save(&path).unwrap();
        assert!(Source::open(&path).unwrap().decode_for(320).is_ok());
        // Truncate to a stub of the PNG header.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(20).unwrap();
        drop(f);
        let src = Source::open(&path).unwrap();
        assert!(
            src.decode_for(320).is_err(),
            "a truncated file reports an error instead of crashing"
        );
        // And a file that vanishes between listing and open is Io.
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(Source::open(&path), Err(SourceError::Io { .. })));
    }

    /// A file that cannot be opened is a volume problem, not a corrupt
    /// picture: it must classify as `Io` so the app aggregates it once
    /// instead of reporting one preview failure per file.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_an_io_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.jpg");
        std::fs::write(&path, b"\xFF\xD8\xFF\xD9").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Probe the denial itself: root and CAP_DAC_OVERRIDE ignore these
        // bits, and then there is no unreadable file to test against.
        let denied = std::fs::File::open(&path).is_err();
        let got = Source::open(&path);
        // Restore before asserting, so a failed assertion cannot leave the
        // temp dir unremovable.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        if !denied {
            eprintln!(
                "skipping an_unreadable_file_is_an_io_error: \
                 permission bits do not deny this user (elevated privileges?)"
            );
            return;
        }
        assert!(
            matches!(&got, Err(SourceError::Io { .. })),
            "an unreadable file must be Io, not Decode or NoPreview: {:?}",
            got.err().map(|e| e.to_string())
        );
    }
}

#[cfg(test)]
mod loupe_bench {
    use super::*;
    use std::time::Instant;

    /// `APATURE_CR3_DIR=... cargo test --release -p apature-preview loupe_bench -- --ignored --nocapture`
    /// Per-photo cost of a loupe preview job: open (whole vs ranged) and decode.
    #[test]
    #[ignore]
    fn loupe_bench() {
        let dir = std::env::var("APATURE_CR3_DIR").expect("APATURE_CR3_DIR");
        let skip: usize = std::env::var("APATURE_SKIP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cr3")))
            .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with("._"))
            .collect();
        files.sort();
        for side in [1620u32, 3024] {
            let (mut whole_o, mut ranged_o, mut dec, mut rot, mut thumb, mut n) =
                (0f64, 0f64, 0f64, 0f64, 0f64, 0);
            for p in files
                .iter()
                .skip(skip + if side == 1620 { 0 } else { 20 })
                .take(20)
            {
                let t = Instant::now();
                let w = Source::open(p).unwrap();
                whole_o += t.elapsed().as_secs_f64();
                drop(w);
                let t = Instant::now();
                let r = Source::open_for(p, side).unwrap();
                ranged_o += t.elapsed().as_secs_f64();
                let t = Instant::now();
                let rgb = r.decode_for(side).unwrap();
                dec += t.elapsed().as_secs_f64();
                let t = Instant::now();
                let rgb = crate::rotate(rgb, 6);
                rot += t.elapsed().as_secs_f64();
                let t = Instant::now();
                let small = crate::thumbnail(&rgb, side.min(3024) * 87 / 100);
                thumb += t.elapsed().as_secs_f64();
                let _ = small;
                n += 1;
                if n == 1 {
                    eprintln!(
                        "side {side}: picked {:?} -> {}x{}",
                        r.best_for(side).map(|c| (c.width, c.height, c.length)),
                        rgb.width,
                        rgb.height
                    );
                }
            }
            let ms = |v: f64| v * 1000.0 / n as f64;
            eprintln!(
                "side {side}: n={n} whole-open {:.1} ms, ranged-open {:.1} ms, decode {:.1} ms, rotate {:.1} ms, box-downscale {:.1} ms",
                ms(whole_o), ms(ranged_o), ms(dec), ms(rot), ms(thumb)
            );
        }
    }
}
