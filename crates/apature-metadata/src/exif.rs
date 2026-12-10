use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use apature_core::tiff::{tag, Tiff};

/// The EXIF fields worth showing on a contact sheet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExifSummary {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    /// "YYYY:MM:DD HH:MM:SS" as written by the camera.
    pub date_time_original: Option<String>,
    /// EXIF orientation 1..=8; 1 when absent.
    pub orientation: u32,
    pub exposure_time: Option<(u32, u32)>,
    pub f_number: Option<f64>,
    pub iso: Option<u32>,
    pub focal_length_mm: Option<f64>,
    /// Firmware, exposure program, white balance and the like, already
    /// human-readable; only the ones the file has.
    pub details: CameraDetails,
}

/// Photo Mechanic-style camera fields beyond the exposure line. ISO,
/// aperture, shutter and focal length are on `exposure_line` already.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CameraDetails {
    pub firmware: Option<String>,
    pub exposure_comp: Option<String>,
    pub flash_comp: Option<String>,
    pub program: Option<String>,
    pub focus_mode: Option<String>,
    pub white_balance: Option<String>,
    pub icc_profile: Option<String>,
    pub contrast: Option<String>,
    pub sharpening: Option<String>,
    pub quality: Option<String>,
}

impl CameraDetails {
    /// (label, value) for each field present, in Photo Mechanic's order.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        [
            ("Firmware", &self.firmware),
            ("Exp. Comp.", &self.exposure_comp),
            ("Flash Comp.", &self.flash_comp),
            ("Program", &self.program),
            ("Focus Mode", &self.focus_mode),
            ("White Bal.", &self.white_balance),
            ("ICC Profile", &self.icc_profile),
            ("Contrast", &self.contrast),
            ("Sharpening", &self.sharpening),
            ("Quality", &self.quality),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.clone().map(|v| (k, v)))
        .collect()
    }
}

// Standard tags read for the details (not needed elsewhere, so kept here).
const SOFTWARE: u16 = 0x0131;
const EXPOSURE_PROGRAM: u16 = 0x8822;
const EXPOSURE_BIAS: u16 = 0x9204;
const COLOR_SPACE: u16 = 0xA001;
const INTEROP_IFD: u16 = 0xA005;
const WHITE_BALANCE: u16 = 0xA403;
const CONTRAST: u16 = 0xA408;
const SHARPNESS: u16 = 0xA40A;

/// "-0.3 EV", "+1 EV", "0 EV".
pub fn format_ev(v: f64) -> String {
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 {
        "0 EV".into()
    } else if r.fract() == 0.0 {
        format!("{r:+.0} EV")
    } else {
        format!("{r:+.1} EV")
    }
}

/// Canon's EV encoding (1/32 steps, with 0x0c and 0x14 meaning 1/3 and 2/3).
pub fn canon_ev(raw: i16) -> f64 {
    let sign = if raw < 0 { -1.0 } else { 1.0 };
    let v = (raw as i32).abs();
    let frac = v & 0x1f;
    let whole = (v - frac) as f64;
    let frac = match frac {
        0x0c => 32.0 / 3.0,
        0x14 => 64.0 / 3.0,
        f => f as f64,
    };
    sign * (whole + frac) / 32.0
}

/// EXIF ExposureProgram.
pub fn exposure_program(v: u64) -> Option<&'static str> {
    Some(match v {
        1 => "Manual",
        2 => "Program AE",
        3 => "Aperture-priority AE",
        4 => "Shutter speed priority AE",
        5 => "Creative (Slow speed)",
        6 => "Action (High speed)",
        7 => "Portrait",
        8 => "Landscape",
        9 => "Bulb",
        _ => return None,
    })
}

/// EXIF WhiteBalance (Auto or Manual only).
pub fn exif_white_balance(v: u64) -> Option<&'static str> {
    match v {
        0 => Some("Auto"),
        1 => Some("Manual"),
        _ => None,
    }
}

/// EXIF Contrast (`sharpness` false) or Sharpness (true): 0 Normal, 1 Low/Soft, 2 High/Hard.
pub fn exif_level(v: u64, sharpness: bool) -> Option<&'static str> {
    match (v, sharpness) {
        (0, _) => Some("Normal"),
        (1, false) => Some("Low"),
        (2, false) => Some("High"),
        (1, true) => Some("Soft"),
        (2, true) => Some("Hard"),
        _ => None,
    }
}

/// EXIF ColorSpace / Canon ColorSpace: 1 sRGB, 2 Adobe RGB.
pub fn color_space(v: u64) -> Option<&'static str> {
    match v {
        1 => Some("sRGB"),
        2 => Some("Adobe RGB"),
        0xFFFF => Some("Uncalibrated"),
        _ => None,
    }
}

/// Canon CameraSettings FocusMode.
pub fn canon_focus_mode(v: i16) -> Option<&'static str> {
    Some(match v {
        0 => "One-shot AF",
        1 => "AI Servo AF",
        2 => "AI Focus AF",
        3 | 6 => "Manual Focus",
        4 => "Single",
        5 => "Continuous",
        16 => "Pan Focus",
        256 => "One-shot AF (Live View)",
        257 => "AI Servo AF (Live View)",
        258 => "AI Focus AF (Live View)",
        512 => "Movie Snap Focus",
        519 => "Movie Servo AF",
        _ => return None,
    })
}

/// Canon CameraSettings Quality.
pub fn canon_quality(v: i16) -> Option<&'static str> {
    Some(match v {
        1 => "Economy",
        2 => "Normal",
        3 => "Fine",
        4 => "RAW",
        5 => "Superfine",
        7 => "CRAW",
        130 => "Light (RAW)",
        131 => "Standard (RAW)",
        _ => return None,
    })
}

/// Canon ShotInfo WhiteBalance.
pub fn canon_white_balance(v: i16) -> Option<&'static str> {
    Some(match v {
        0 => "Auto",
        1 => "Daylight",
        2 => "Cloudy",
        3 => "Tungsten",
        4 => "Fluorescent",
        5 => "Flash",
        6 => "Custom",
        7 => "Black & White",
        8 => "Shade",
        9 => "Manual Temperature (Kelvin)",
        14 => "Daylight Fluorescent",
        15 => "Custom 1",
        16 => "Custom 2",
        17 => "Underwater",
        _ => return None,
    })
}

/// Canon's signed picture-style levels: 0 Normal, else "+1" / "-1"; 0x7fff is n/a.
pub fn canon_level(v: i16) -> Option<String> {
    match v {
        i16::MIN..=-100 | 100..=i16::MAX => None,
        0 => Some("Normal".into()),
        v if v > 0 => Some(format!("+{v}")),
        v => Some(v.to_string()),
    }
}

/// Canon picture-style strength (ProcessingInfo), "0".."10"; out of range is n/a.
pub fn canon_strength(v: i16) -> Option<String> {
    (0..=10).contains(&v).then(|| v.to_string())
}

/// "Firmware Version 1.0.2" → "1.0.2"; other text as written.
pub fn firmware_text(s: &str) -> String {
    let s = s.trim();
    for p in ["Firmware Version ", "Firmware Ver.", "Firmware "] {
        if let Some(rest) = s.strip_prefix(p) {
            return rest.trim().to_string();
        }
    }
    s.to_string()
}

/// IFD0 Software is the camera firmware only when no editor wrote it.
pub fn software_is_firmware(s: &str) -> bool {
    let l = s.to_lowercase();
    let editors = [
        "adobe",
        "lightroom",
        "photoshop",
        "capture one",
        "gimp",
        "darktable",
        "rawtherapee",
        "photo mechanic",
        "apature",
        "windows",
        "mac os",
        "macos",
        "picasa",
        "affinity",
        "luminar",
        "dxo",
        "snapseed",
        "digital photo professional",
        "aftershoot",
        "imagemagick",
    ];
    !l.is_empty() && l.chars().any(|c| c.is_ascii_digit()) && !editors.iter().any(|e| l.contains(e))
}

impl ExifSummary {
    /// e.g. "1/640 · f/2.8 · ISO 400 · 70mm"
    pub fn exposure_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some((n, d)) = self.exposure_time {
            if n != 0 && d != 0 {
                if n >= d {
                    parts.push(format!("{}s", trim_float(n as f64 / d as f64)));
                } else {
                    parts.push(format!("1/{}", trim_float(d as f64 / n as f64)));
                }
            }
        }
        if let Some(f) = self.f_number {
            parts.push(format!("f/{}", trim_float(f)));
        }
        if let Some(iso) = self.iso {
            parts.push(format!("ISO {iso}"));
        }
        if let Some(fl) = self.focal_length_mm {
            parts.push(format!("{}mm", trim_float(fl)));
        }
        parts.join(" · ")
    }

    pub fn camera_line(&self) -> String {
        match (&self.make, &self.model) {
            (Some(mk), Some(md)) if !md.to_lowercase().starts_with(&mk.to_lowercase()) => {
                format!("{mk} {md}")
            }
            (_, Some(md)) => md.clone(),
            (Some(mk), None) => mk.clone(),
            _ => String::new(),
        }
    }
}

fn trim_float(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExifError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("no EXIF/TIFF structure found")]
    NotFound,
}

/// How far into a file the fast path reads before falling back to a
/// whole-file read. EXIF lives in the header of every format handled
/// here (JPEG APP1, the RAF embedded JPEG, TIFF IFDs, CR3 boxes), so
/// a bounded prefix plus a completeness check covers real files; the
/// fallback keeps odd layouts byte-for-byte identical to a full read.
const PREFIX_BYTES: usize = 1 << 20;

/// Outcome of the bounded read in [`read`].
enum FastRead {
    Found(Box<ExifSummary>),
    /// The header was walked cleanly and carries no EXIF.
    Absent,
    /// The fast path cannot prove its answer; read the whole file.
    Fallback,
}

/// Read the summary from a file (RAW/TIFF or JPEG).
pub fn read(path: &Path) -> Result<ExifSummary, ExifError> {
    // Folder open reads EXIF for every photo before the first frame;
    // loading each 25 MB RAW whole made a 994-pair folder pull ~40 GB
    // off the drive. Read only the header bytes the parsers actually
    // touch, and fall back to the whole-file read whenever the bounded
    // read cannot prove the same answer.
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    match read_fast(&mut f, file_len)? {
        FastRead::Found(s) => Ok(*s),
        FastRead::Absent => Err(ExifError::NotFound),
        FastRead::Fallback => {
            // An owned read, not a memory map: a file truncated or a
            // volume dropped mid-read must surface as an IO error, not
            // a SIGBUS that kills the app (audit P1-8).
            let data = std::fs::read(path)?;
            from_bytes(&data).ok_or(ExifError::NotFound)
        }
    }
}

fn read_fast(f: &mut File, file_len: u64) -> Result<FastRead, ExifError> {
    // A 128-byte probe identifies the container; each format then
    // reads only the header structures its parser touches.
    let probe_len = (file_len as usize).min(128);
    let mut probe = vec![0u8; probe_len];
    f.read_exact(&mut probe)?;
    if probe.starts_with(b"FUJIFILMCCD-RAW ") {
        return raf_fast(f, &probe, file_len);
    }
    if probe.starts_with(&[0xFF, 0xD8]) {
        return jpeg_fast(f, file_len);
    }
    if probe.get(4..8) == Some(b"ftyp") && probe.get(8..12) == Some(b"crx ") {
        // `from_cr3` only searches the first megabyte itself; a hit
        // there is the full answer, a miss may be a box past the prefix.
        let prefix = read_prefix(f, file_len, PREFIX_BYTES)?;
        return Ok(match from_cr3(&prefix) {
            Some(s) => FastRead::Found(Box::new(s)),
            None => FastRead::Fallback,
        });
    }
    // TIFF-based RAW: most headers fit in 256 KB; widen once before
    // giving up to the whole-file read.
    for cap in [64 << 10, 256 << 10, PREFIX_BYTES] {
        let prefix = read_prefix(f, file_len, cap)?;
        if let Some(s) = from_tiff(&prefix) {
            if tiff_complete(&prefix, file_len) {
                return Ok(FastRead::Found(Box::new(s)));
            }
        }
        if file_len <= cap as u64 {
            break;
        }
    }
    Ok(FastRead::Fallback)
}

fn read_prefix(f: &mut File, file_len: u64, cap: usize) -> Result<Vec<u8>, ExifError> {
    let want = (file_len as usize).min(cap);
    let mut buf = vec![0u8; want];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// RAF: the EXIF sits in the embedded JPEG named by the header. Read
/// that slice's head (its APP1 is at its start), not the whole RAW.
fn raf_fast(f: &mut File, prefix: &[u8], file_len: u64) -> Result<FastRead, ExifError> {
    let be = |at: usize| -> Option<u64> {
        Some(u32::from_be_bytes(prefix.get(at..at + 4)?.try_into().ok()?) as u64)
    };
    let (Some(off), Some(len)) = (be(84), be(88)) else {
        return Ok(FastRead::Fallback);
    };
    // A slice reaching past EOF is a truncated file; the whole-file
    // read reproduces the old answer for it.
    if off.checked_add(len).is_none_or(|end| end > file_len) {
        return Ok(FastRead::Fallback);
    }
    // The embedded JPEG's EXIF APP1 sits at its start; widen the head
    // only while the answer is still missing.
    let mut jpeg: Vec<u8> = Vec::new();
    for cap in [64 << 10, 256 << 10, PREFIX_BYTES, len as usize] {
        let want = (len as usize).min(cap);
        if want <= jpeg.len() {
            continue;
        }
        let mut chunk = vec![0u8; want - jpeg.len()];
        f.seek(SeekFrom::Start(off + jpeg.len() as u64))?;
        f.read_exact(&mut chunk)?;
        jpeg.extend_from_slice(&chunk);
        if !jpeg.starts_with(&[0xFF, 0xD8]) {
            return Ok(FastRead::Fallback);
        }
        if let Some(s) = exif_segment_in_jpeg(&jpeg).and_then(from_tiff) {
            return Ok(FastRead::Found(Box::new(s)));
        }
        if want == len as usize {
            break;
        }
    }
    Ok(FastRead::Fallback)
}

/// JPEG: walk the header segments, reading only APP1 payloads and
/// seeking past everything else. Mirrors `exif_segment_in_jpeg`:
/// the scan stops at SOS or one megabyte in, whichever comes first.
fn jpeg_fast(f: &mut File, file_len: u64) -> Result<FastRead, ExifError> {
    let limit = file_len.min(PREFIX_BYTES as u64);
    f.seek(SeekFrom::Start(2))?;
    let mut pos = 2u64;
    loop {
        if pos + 4 > limit {
            return Ok(FastRead::Absent);
        }
        let mut head = [0u8; 4];
        match f.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(FastRead::Absent),
            Err(e) => return Err(e.into()),
        }
        if head[0] != 0xFF {
            return Ok(FastRead::Absent);
        }
        let marker = head[1];
        if marker == 0xFF {
            // Padding byte before the real marker: step one byte.
            pos += 1;
            f.seek(SeekFrom::Start(pos))?;
            continue;
        }
        if matches!(marker, 0xD8 | 0x01 | 0xD0..=0xD7) {
            pos += 2;
            f.seek(SeekFrom::Start(pos))?;
            continue;
        }
        let len = u16::from_be_bytes([head[2], head[3]]) as u64;
        if len < 2 {
            return Ok(FastRead::Absent);
        }
        let payload = len - 2;
        if marker == 0xDA {
            return Ok(FastRead::Absent);
        }
        if marker == 0xE1 {
            let mut seg = vec![0u8; payload as usize];
            match f.read_exact(&mut seg) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(FastRead::Absent),
                Err(e) => return Err(e.into()),
            }
            if seg.starts_with(b"Exif\0\0") {
                return Ok(match from_tiff(&seg[6..]) {
                    Some(s) => FastRead::Found(Box::new(s)),
                    None => FastRead::Absent,
                });
            }
        } else {
            f.seek(SeekFrom::Current(payload as i64))?;
        }
        pos += 2 + len;
    }
}

/// True when every IFD `from_tiff` reads (IFD0, the Exif IFD, and a
/// Canon maker-note IFD) and every out-of-line entry value lies inside
/// `data`, so parsing the prefix cannot silently drop a field the
/// whole-file parse would have found.
fn tiff_complete(data: &[u8], file_len: u64) -> bool {
    if file_len <= data.len() as u64 {
        return true;
    }
    let Ok((t, first)) = Tiff::parse(data) else {
        return false;
    };
    if !ifd_complete(&t, first, data.len()) {
        return false;
    }
    let Ok(ifd0) = t.read_ifd(first) else {
        return false;
    };
    let Some(exif_off) = ifd0.get(tag::EXIF_IFD).and_then(|e| t.uint(e, 0)) else {
        return true;
    };
    if !ifd_complete(&t, exif_off as u32, data.len()) {
        return false;
    }
    // The Canon maker-note IFD is the last structure `from_tiff` reads.
    let is_canon = ifd0
        .get(tag::MAKE)
        .and_then(|e| t.ascii(e))
        .is_some_and(|m| m.to_lowercase().starts_with("canon"));
    if is_canon {
        if let Ok(exif) = t.read_ifd(exif_off as u32) {
            if let Some(e) = exif.get(tag::MAKER_NOTE) {
                if let Ok(off) = t.u32(e.pos) {
                    return ifd_complete(&t, off, data.len());
                }
            }
        }
    }
    true
}

fn ifd_complete(t: &Tiff, off: u32, data_len: usize) -> bool {
    let Ok(declared) = t.u16(off as usize) else {
        return false;
    };
    let declared = (declared as usize).min(4096);
    if off as usize + 2 + declared * 12 + 4 > data_len {
        return false;
    }
    let Ok(ifd) = t.read_ifd(off) else {
        return false;
    };
    if ifd.entries.len() != declared {
        return false;
    }
    ifd.entries.iter().all(|e| {
        let bytes = e.count as usize * Tiff::type_size(e.typ);
        if bytes <= 4 {
            return true;
        }
        match t.u32(e.pos) {
            Ok(voff) => voff as usize + bytes <= data_len,
            Err(_) => false,
        }
    })
}

/// Read the summary from in-memory bytes. Returns `None` if no TIFF header
/// can be found (neither a TIFF container nor a JPEG with an Exif APP1).
pub fn from_bytes(data: &[u8]) -> Option<ExifSummary> {
    // Fujifilm RAF keeps its Exif (orientation included) in the embedded
    // JPEG named by the big-endian offset and length at bytes 84 and 88.
    if let Some(jpeg) = raf_jpeg(data) {
        return from_bytes(jpeg);
    }
    if let Some(tiff_bytes) = exif_segment_in_jpeg(data) {
        return from_tiff(tiff_bytes);
    }
    if let Some(s) = from_cr3(data) {
        return Some(s);
    }
    from_tiff(data)
}

/// Canon CR3 is an ISO-BMFF file: IFD0 (make, model, orientation) is a
/// whole TIFF stream in the `CMT1` box and the Exif IFD is one in `CMT2`,
/// both inside the Canon `uuid` box near the start of `moov`.
fn from_cr3(data: &[u8]) -> Option<ExifSummary> {
    if data.get(4..8)? != b"ftyp" || data.get(8..12)? != b"crx " {
        return None;
    }
    let boxed = |name: &[u8; 4]| -> Option<&[u8]> {
        let head = &data[..data.len().min(1 << 20)];
        let at = head.windows(4).position(|w| w == name)?;
        let size = u32::from_be_bytes(data.get(at.checked_sub(4)?..at)?.try_into().ok()?) as usize;
        data.get(at + 4..(at - 4).checked_add(size)?)
    };
    let mut s = boxed(b"CMT1").and_then(from_tiff).unwrap_or(ExifSummary {
        orientation: 1,
        ..Default::default()
    });
    let exif = boxed(b"CMT2")?;
    let (t, first) = Tiff::parse(exif).ok()?;
    read_exif_ifd(&t, first, &mut s);
    // CMT3 is the Canon maker notes as their own TIFF stream.
    if let Some((t, first)) = boxed(b"CMT3").and_then(|b| Tiff::parse(b).ok()) {
        read_canon_makernote(&t, first, &mut s);
    }
    Some(s)
}

fn raf_jpeg(data: &[u8]) -> Option<&[u8]> {
    if !data.starts_with(b"FUJIFILMCCD-RAW ") {
        return None;
    }
    let be = |at: usize| -> Option<usize> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let (off, len) = (be(84)?, be(88)?);
    let jpeg = data.get(off..off.checked_add(len)?)?;
    jpeg.starts_with(&[0xFF, 0xD8]).then_some(jpeg)
}

fn from_tiff(data: &[u8]) -> Option<ExifSummary> {
    let (t, first) = Tiff::parse(data).ok()?;
    let ifd0 = t.read_ifd(first).ok()?;
    let mut s = ExifSummary {
        orientation: 1,
        ..Default::default()
    };
    s.make = ifd0
        .get(tag::MAKE)
        .and_then(|e| t.ascii(e))
        .filter(|v| !v.is_empty());
    s.model = ifd0
        .get(tag::MODEL)
        .and_then(|e| t.ascii(e))
        .filter(|v| !v.is_empty());
    if let Some(o) = ifd0.get(tag::ORIENTATION).and_then(|e| t.uint(e, 0)) {
        if (1..=8).contains(&o) {
            s.orientation = o as u32;
        }
    }
    s.details.firmware = ifd0
        .get(SOFTWARE)
        .and_then(|e| t.ascii(e))
        .filter(|v| software_is_firmware(v))
        .map(|v| firmware_text(&v));
    if let Some(exif_off) = ifd0.get(tag::EXIF_IFD).and_then(|e| t.uint(e, 0)) {
        read_exif_ifd(&t, exif_off as u32, &mut s);
    }
    Some(s)
}

/// Date, exposure, ISO, focal length and lens from the Exif IFD at `at`.
fn read_exif_ifd(t: &Tiff, at: u32, s: &mut ExifSummary) {
    if let Ok(exif) = t.read_ifd(at) {
        s.date_time_original = exif
            .get(tag::DATE_TIME_ORIGINAL)
            .and_then(|e| t.ascii(e))
            .filter(|v| !v.is_empty());
        s.exposure_time = exif.get(tag::EXPOSURE_TIME).and_then(|e| t.rational(e, 0));
        s.f_number = exif
            .get(tag::F_NUMBER)
            .and_then(|e| t.rational(e, 0))
            .filter(|(_, d)| *d != 0)
            .map(|(n, d)| n as f64 / d as f64);
        s.iso = exif
            .get(tag::ISO)
            .and_then(|e| t.uint(e, 0))
            .map(|v| v as u32);
        s.focal_length_mm = exif
            .get(tag::FOCAL_LENGTH)
            .and_then(|e| t.rational(e, 0))
            .filter(|(_, d)| *d != 0)
            .map(|(n, d)| n as f64 / d as f64);
        s.lens = exif
            .get(tag::LENS_MODEL)
            .and_then(|e| t.ascii(e))
            .filter(|v| !v.is_empty());
        read_exif_details(t, &exif, s);
        // Canon maker notes are a plain IFD with offsets from the TIFF start.
        if is_canon(s) {
            if let Some(e) = exif.get(tag::MAKER_NOTE) {
                if let Ok(off) = t.u32(e.pos) {
                    read_canon_makernote(t, off, s);
                }
            }
        }
    }
}

fn is_canon(s: &ExifSummary) -> bool {
    s.make
        .as_deref()
        .is_some_and(|m| m.to_lowercase().starts_with("canon"))
}

/// Exposure comp, program, white balance, colour space, contrast,
/// and sharpness from the Exif IFD.
fn read_exif_details(t: &Tiff, exif: &apature_core::tiff::Ifd, s: &mut ExifSummary) {
    let d = &mut s.details;
    let u = |tg: u16| exif.get(tg).and_then(|e| t.uint(e, 0));
    if let Some((n, den)) = exif
        .get(EXPOSURE_BIAS)
        .and_then(|e| t.rational(e, 0))
        .filter(|(_, den)| *den != 0)
    {
        d.exposure_comp = Some(format_ev(n as i32 as f64 / den as i32 as f64));
    }
    d.program = u(EXPOSURE_PROGRAM)
        .and_then(exposure_program)
        .map(Into::into);
    d.white_balance = u(WHITE_BALANCE)
        .and_then(exif_white_balance)
        .map(Into::into);
    d.contrast = u(CONTRAST)
        .and_then(|v| exif_level(v, false))
        .map(Into::into);
    d.sharpening = u(SHARPNESS)
        .and_then(|v| exif_level(v, true))
        .map(Into::into);
    d.icc_profile = u(COLOR_SPACE).and_then(color_space).map(Into::into);
    // Uncalibrated with interop index R03 is how cameras mark Adobe RGB.
    if d.icc_profile.as_deref() == Some("Uncalibrated") {
        let r03 = u(INTEROP_IFD)
            .and_then(|off| t.read_ifd(off as u32).ok())
            .and_then(|i| i.get(0x0001).and_then(|e| t.ascii(e)))
            .is_some_and(|v| v == "R03");
        if r03 {
            d.icc_profile = Some("Adobe RGB".into());
        }
    }
}

/// Firmware, focus mode, quality, white balance, flash comp (and
/// what the Exif IFD lacked) from a Canon maker-note IFD at `at`.
fn read_canon_makernote(t: &Tiff, at: u32, s: &mut ExifSummary) {
    let Ok(mn) = t.read_ifd(at) else { return };
    let d = &mut s.details;
    let short = |tg: u16, i: usize| -> Option<i16> {
        mn.get(tg)
            .and_then(|e| t.uint(e, i))
            .map(|v| v as u16 as i16)
    };
    if let Some(fw) = mn
        .get(0x0007)
        .and_then(|e| t.ascii(e))
        .filter(|v| !v.is_empty())
    {
        d.firmware = Some(firmware_text(&fw));
    }
    // CameraSettings (0x0001): 3 quality, 7 focus mode, 13 contrast, 15 sharpness.
    if let Some(q) = short(0x0001, 3).and_then(canon_quality) {
        d.quality = Some(q.into());
    }
    if let Some(f) = short(0x0001, 7).and_then(canon_focus_mode) {
        d.focus_mode = Some(f.into());
    }
    if d.contrast.is_none() {
        d.contrast = short(0x0001, 13).and_then(canon_level);
    }
    if d.sharpening.is_none() {
        // ProcessingInfo (0x00a0) 2 is the picture style's sharpness
        // strength on newer bodies (0 = none), shown as the number.
        d.sharpening = short(0x00a0, 2)
            .and_then(canon_strength)
            .or_else(|| short(0x0001, 15).and_then(canon_level));
    }
    // ShotInfo (0x0004): 6 exposure comp, 7 white balance, 15 flash comp.
    if d.exposure_comp.is_none() {
        d.exposure_comp = short(0x0004, 6).map(|v| format_ev(canon_ev(v)));
    }
    if let Some(wb) = short(0x0004, 7).and_then(canon_white_balance) {
        d.white_balance = Some(wb.into());
    }
    d.flash_comp = short(0x0004, 15).map(|v| format_ev(canon_ev(v)));
    if d.icc_profile.is_none() || d.icc_profile.as_deref() == Some("Uncalibrated") {
        if let Some(c) = mn
            .get(0x00b4)
            .and_then(|e| t.uint(e, 0))
            .and_then(color_space)
        {
            d.icc_profile = Some(c.into());
        }
    }
}

/// If `data` is a JPEG, return the TIFF bytes inside its Exif APP1 segment.
fn exif_segment_in_jpeg(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    let limit = data.len().min(1 << 20);
    while i + 4 <= limit {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if matches!(marker, 0xD8 | 0x01 | 0xD0..=0xD7) {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if len < 2 {
            return None;
        }
        let seg = data.get(i + 4..i + 2 + len)?;
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return Some(&seg[6..]);
        }
        if marker == 0xDA {
            return None;
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use apature_core::tiff::testutil::build_le;

    /// "No EXIF" and "could not read the file" must stay distinguishable:
    /// the inspector says which one happened, so a permission error must not
    /// collapse into `NotFound`.
    #[cfg(unix)]
    #[test]
    fn unreadable_file_is_io_error_and_plain_bytes_are_not_found() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("notes.bin");
        std::fs::write(&plain, b"not an image and no TIFF header").unwrap();
        assert!(matches!(read(&plain), Err(ExifError::NotFound)));

        let locked = dir.path().join("locked.jpg");
        std::fs::write(&locked, b"\xFF\xD8\xFF\xD9").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Probe the denial itself: root and CAP_DAC_OVERRIDE ignore these
        // bits, and then there is no unreadable file to test against.
        let denied = std::fs::File::open(&locked).is_err();
        let got = read(&locked);
        // Restore before asserting, so a failed assertion cannot leave the
        // temp dir unremovable.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        if !denied {
            eprintln!(
                "skipping unreadable_file_is_io_error_and_plain_bytes_are_not_found: \
                 permission bits do not deny this user (elevated privileges?)"
            );
            return;
        }
        assert!(
            matches!(&got, Err(ExifError::Io(_))),
            "an unreadable file is an Io error, not NotFound: {:?}",
            got.err().map(|e| e.to_string())
        );
    }

    /// A TIFF truncated mid-IFD (card pulled during a copy) returns an
    /// error; with the old memory map this could SIGBUS the process
    /// (audit P1-8).
    #[test]
    fn a_truncated_file_returns_an_error_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.tif");
        std::fs::write(&path, tiff_ascii(tag::MODEL, "NIKON Z 6_2")).unwrap();
        assert_eq!(read(&path).unwrap().model.as_deref(), Some("NIKON Z 6_2"));
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(9).unwrap(); // header + half an entry count
        drop(f);
        assert!(read(&path).is_err(), "truncated TIFF must error, not crash");
        // Mid-entry truncation degrades to an empty summary, still no crash.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(16).unwrap();
        drop(f);
        let _ = read(&path);
    }

    /// Folder open must not load whole RAWs: EXIF is read from header
    /// bytes only, widening the prefix (then falling back to a full
    /// read) when an IFD sits further into the file.
    #[test]
    fn header_only_reads_find_far_exif_ifds() {
        let dir = tempfile::tempdir().unwrap();
        for far in [100_000usize, 2_000_000] {
            // Exif IFD at `far`: one DateTimeOriginal entry, string after it.
            let mut exif_ifd = Vec::new();
            exif_ifd.extend(1u16.to_le_bytes());
            exif_ifd.extend(tag::DATE_TIME_ORIGINAL.to_le_bytes());
            exif_ifd.extend(2u16.to_le_bytes());
            exif_ifd.extend(20u32.to_le_bytes());
            exif_ifd.extend(((far + 18) as u32).to_le_bytes());
            exif_ifd.extend(0u32.to_le_bytes());
            exif_ifd.extend(b"2026:11:24 10:00:00\0");
            let tiff = build_le(
                &[(tag::EXIF_IFD, 4, 1, (far as u32).to_le_bytes())],
                &exif_ifd,
                far,
            );
            let path = dir.path().join(format!("far{far}.tif"));
            std::fs::write(&path, &tiff).unwrap();
            assert_eq!(
                read(&path).unwrap().date_time_original.as_deref(),
                Some("2026:11:24 10:00:00"),
                "Exif IFD at {far} must be found"
            );
        }
    }

    #[test]
    fn header_only_reads_handle_raf_and_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        // JPEG: APP0, a 60 KB APP2 to seek past, EXIF APP1, then scan junk.
        let tiff = tiff_ascii(tag::MODEL, "X-T30 II");
        let mut jpeg = vec![0xFF, 0xD8];
        let seg = |jpeg: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            jpeg.extend([0xFF, marker]);
            jpeg.extend(((payload.len() + 2) as u16).to_be_bytes());
            jpeg.extend(payload);
        };
        seg(&mut jpeg, 0xE0, b"JFIF\0");
        seg(&mut jpeg, 0xE2, &vec![7u8; 60_000]);
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(&tiff);
        seg(&mut jpeg, 0xE1, &app1);
        jpeg.extend([0xFF, 0xDA]);
        jpeg.resize(2_000_000, 0xAB);
        let jpg = dir.path().join("a.jpg");
        std::fs::write(&jpg, &jpeg).unwrap();
        assert_eq!(read(&jpg).unwrap().model.as_deref(), Some("X-T30 II"));

        // RAF: header points at the same JPEG; RAW junk after it.
        let mut raf = b"FUJIFILMCCD-RAW ".to_vec();
        raf.resize(84, 0);
        raf.extend(512u32.to_be_bytes());
        raf.extend((jpeg.len() as u32).to_be_bytes());
        raf.resize(512, 0);
        raf.extend(&jpeg);
        raf.resize(3_000_000, 0xCD);
        let raf_path = dir.path().join("a.RAF");
        std::fs::write(&raf_path, &raf).unwrap();
        assert_eq!(read(&raf_path).unwrap().model.as_deref(), Some("X-T30 II"));
    }

    /// A little-endian TIFF with one ASCII entry in its first IFD.
    fn tiff_ascii(tag: u16, text: &str) -> Vec<u8> {
        let mut v = b"II*\0".to_vec();
        v.extend(8u32.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(tag.to_le_bytes());
        v.extend(2u16.to_le_bytes());
        v.extend((text.len() as u32 + 1).to_le_bytes());
        v.extend(26u32.to_le_bytes());
        v.extend(0u32.to_le_bytes());
        v.extend(text.as_bytes());
        v.push(0);
        v
    }

    fn bmff(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend(name);
        v.extend(payload);
        v
    }

    /// The big-endian ("MM") twin of the TIFF built in
    /// `reads_fields_from_tiff_and_jpeg_wrapper`: IFD0 holds Model (data at
    /// 100), Orientation 6 and the Exif IFD pointer (at 150); the Exif IFD
    /// holds the same DateTimeOriginal, ExposureTime and ISO 800.
    fn tiff_be() -> Vec<u8> {
        let mut v = b"MM\0\x2A".to_vec();
        v.extend(8u32.to_be_bytes()); // IFD0 at 8
        v.extend(3u16.to_be_bytes());
        let entry = |v: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: [u8; 4]| {
            v.extend_from_slice(&tag.to_be_bytes());
            v.extend_from_slice(&typ.to_be_bytes());
            v.extend_from_slice(&count.to_be_bytes());
            v.extend_from_slice(&val);
        };
        entry(&mut v, tag::MODEL, 2, 6, 100u32.to_be_bytes());
        // A big-endian SHORT sits in the first two bytes of the value field.
        entry(&mut v, tag::ORIENTATION, 3, 1, [0, 6, 0, 0]);
        entry(&mut v, tag::EXIF_IFD, 4, 1, 150u32.to_be_bytes());
        v.extend(0u32.to_be_bytes()); // no next IFD
        assert_eq!(v.len(), 50);
        v.resize(100, 0);
        v.extend_from_slice(b"Z 6_2\0");
        v.resize(150, 0);
        v.extend(3u16.to_be_bytes());
        entry(&mut v, tag::DATE_TIME_ORIGINAL, 2, 20, 200u32.to_be_bytes());
        entry(&mut v, tag::EXPOSURE_TIME, 5, 1, 220u32.to_be_bytes());
        entry(&mut v, tag::ISO, 3, 1, [0x03, 0x20, 0, 0]); // 800
        v.extend(0u32.to_be_bytes());
        v.resize(200, 0);
        v.extend_from_slice(b"2026:10:06 14:03:11\0");
        v.resize(220, 0);
        v.extend(1u32.to_be_bytes());
        v.extend(640u32.to_be_bytes());
        v
    }

    #[test]
    fn cr3_reads_camera_and_date_from_cmt_boxes() {
        let mut f = bmff(b"ftyp", b"crx \0\0\0\x01crx isom");
        let mut uuid = vec![0u8; 16];
        uuid.extend(bmff(b"CMT1", &tiff_ascii(0x010F, "Canon")));
        uuid.extend(bmff(b"CMT2", &tiff_ascii(0x9003, "2021:05:12 12:21:21")));
        f.extend(bmff(b"moov", &bmff(b"uuid", &uuid)));
        let s = from_bytes(&f).expect("summary");
        assert_eq!(s.make.as_deref(), Some("Canon"));
        assert_eq!(s.date_time_original.as_deref(), Some("2021:05:12 12:21:21"));
        assert_eq!(s.orientation, 1);
    }

    #[test]
    fn reads_fields_from_tiff_and_jpeg_wrapper() {
        // IFD0: Model at 100, Orientation 6, ExifIFD at 150.
        // Exif IFD (at 150): DateTimeOriginal (20 bytes at 200), ExposureTime rational at 220, ISO 800.
        let mut payload = vec![0u8; 0];
        let mut data = build_le(
            &[
                (tag::MODEL, 2, 6, 100u32.to_le_bytes()),
                (tag::ORIENTATION, 3, 1, [6, 0, 0, 0]),
                (tag::EXIF_IFD, 4, 1, 150u32.to_le_bytes()),
            ],
            &payload,
            100,
        );
        data.extend_from_slice(b"Z 6_2\0");
        data.resize(150, 0);
        // Exif IFD with 3 entries.
        data.extend_from_slice(&3u16.to_le_bytes());
        for (tg, ty, ct, val) in [
            (tag::DATE_TIME_ORIGINAL, 2u16, 20u32, 200u32.to_le_bytes()),
            (tag::EXPOSURE_TIME, 5, 1, 220u32.to_le_bytes()),
            (tag::ISO, 3, 1, [0x20, 0x03, 0, 0]),
        ] {
            data.extend_from_slice(&tg.to_le_bytes());
            data.extend_from_slice(&ty.to_le_bytes());
            data.extend_from_slice(&ct.to_le_bytes());
            data.extend_from_slice(&val);
        }
        data.extend_from_slice(&0u32.to_le_bytes());
        data.resize(200, 0);
        data.extend_from_slice(b"2026:10:06 14:03:11\0");
        data.resize(220, 0);
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&640u32.to_le_bytes());
        payload.clear();

        let s = from_bytes(&data).unwrap();
        assert_eq!(s.model.as_deref(), Some("Z 6_2"));
        assert_eq!(s.orientation, 6);
        assert_eq!(s.date_time_original.as_deref(), Some("2026:10:06 14:03:11"));
        assert_eq!(s.iso, Some(800));
        assert_eq!(s.exposure_line(), "1/640 · ISO 800");

        // Wrap the same TIFF in a JPEG APP1 segment.
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let seg_len = 2 + 6 + data.len();
        jpg.extend_from_slice(&(seg_len as u16).to_be_bytes());
        jpg.extend_from_slice(b"Exif\0\0");
        jpg.extend_from_slice(&data);
        jpg.extend_from_slice(&[0xFF, 0xDA, 0, 2]);
        let j = from_bytes(&jpg).unwrap();
        assert_eq!(j.model.as_deref(), Some("Z 6_2"));
        assert_eq!(from_bytes(b"nothing here"), None);

        // The same JPEG inside a Fujifilm RAF header: orientation comes through.
        let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        raf.resize(100, 0);
        raf[84..88].copy_from_slice(&100u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(jpg.len() as u32).to_be_bytes());
        raf.extend_from_slice(&jpg);
        let r = from_bytes(&raf).unwrap();
        assert_eq!(r.orientation, 6);
        assert_eq!(r.model.as_deref(), Some("Z 6_2"));
    }

    #[test]
    fn big_endian_tiff_reads_the_same_fields() {
        let data = tiff_be();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("be.tiff");
        std::fs::write(&path, &data).unwrap();
        let s = read(&path).unwrap();
        // The same values the little-endian fixture asserts.
        assert_eq!(s.model.as_deref(), Some("Z 6_2"));
        assert_eq!(s.orientation, 6);
        assert_eq!(s.date_time_original.as_deref(), Some("2026:10:06 14:03:11"));
        assert_eq!(s.iso, Some(800));
        assert_eq!(s.exposure_line(), "1/640 · ISO 800");
    }

    #[test]
    fn truncated_files_never_panic() {
        let fixtures = [tiff_be(), tiff_ascii(tag::MAKE, "Canon")];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.tiff");
        for data in &fixtures {
            for n in 0..=data.len() {
                let cut = &data[..n];
                std::fs::write(&path, cut).unwrap();
                // Ok, Err and None are all acceptable; panicking is not.
                let _ = read(&path);
                let _ = from_bytes(cut);
            }
        }
    }

    #[test]
    fn detail_value_helpers() {
        assert_eq!(format_ev(-1.0 / 3.0), "-0.3 EV");
        assert_eq!(format_ev(2.0 / 3.0), "+0.7 EV");
        assert_eq!(format_ev(1.0), "+1 EV");
        assert_eq!(format_ev(0.0), "0 EV");
        assert_eq!(format_ev(-0.01), "0 EV");
        assert!((canon_ev(-12) + 1.0 / 3.0).abs() < 1e-9);
        assert!((canon_ev(0x14) - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(canon_ev(32), 1.0);
        assert_eq!(canon_ev(0), 0.0);
        assert_eq!(exposure_program(2), Some("Program AE"));
        assert_eq!(exposure_program(1), Some("Manual"));
        assert_eq!(exposure_program(0), None);
        assert_eq!(exif_white_balance(0), Some("Auto"));
        assert_eq!(exif_level(0, false), Some("Normal"));
        assert_eq!(exif_level(2, true), Some("Hard"));
        assert_eq!(exif_level(7, true), None);
        assert_eq!(color_space(1), Some("sRGB"));
        assert_eq!(color_space(2), Some("Adobe RGB"));
        assert_eq!(canon_focus_mode(1), Some("AI Servo AF"));
        assert_eq!(canon_focus_mode(6), Some("Manual Focus"));
        assert_eq!(canon_quality(4), Some("RAW"));
        assert_eq!(canon_quality(-1), None);
        assert_eq!(canon_white_balance(1), Some("Daylight"));
        assert_eq!(canon_level(0).as_deref(), Some("Normal"));
        assert_eq!(canon_level(2).as_deref(), Some("+2"));
        assert_eq!(canon_level(-1).as_deref(), Some("-1"));
        assert_eq!(canon_level(0x7fff), None);
        assert_eq!(canon_strength(0).as_deref(), Some("0"));
        assert_eq!(canon_strength(0x7fff), None);
        assert_eq!(firmware_text("Firmware Version 1.0.2"), "1.0.2");
        assert_eq!(firmware_text("Ver.1.10"), "Ver.1.10");
        assert!(software_is_firmware("Ver.1.10"));
        assert!(!software_is_firmware(
            "Adobe Lightroom Classic 13.2 (Macintosh)"
        ));
        assert!(!software_is_firmware("Picture Style Editor"));
    }

    #[test]
    fn detail_rows_skip_missing_and_keep_order() {
        let d = CameraDetails {
            quality: Some("RAW".into()),
            firmware: Some("1.0.2".into()),
            program: Some("Manual".into()),
            ..Default::default()
        };
        assert_eq!(
            d.rows(),
            vec![
                ("Firmware", "1.0.2".to_string()),
                ("Program", "Manual".to_string()),
                ("Quality", "RAW".to_string()),
            ]
        );
        assert!(CameraDetails::default().rows().is_empty());
    }
}
