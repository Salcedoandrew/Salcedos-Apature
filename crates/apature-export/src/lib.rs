//! Delivery export: one photo in, one JPEG out, sized for the desk, with
//! EXIF, XMP, IPTC-IIM and the ICC profile carried across.
//!
//! Pixels come from the JPEG of a pair or a plain JPEG; a RAW alone uses its
//! largest embedded preview (never a RAW decode: there is no copyleft-free
//! demosaic in this workspace and the camera's own rendering is what the
//! photographer saw). The image is cropped and rotated as the sidecar says
//! (`crs:Crop*`, `tiff:Orientation`; see [`apature_metadata::edits`]), else
//! rotated upright by its EXIF, resized so the long side is
//! `Settings::long_side`, and re-encoded at `Settings::quality`.
//!
//! Colour: the source's ICC profile is copied (an Adobe RGB JPEG stays
//! Adobe RGB and tagged); no conversion to sRGB happens for JPEG sources.
//!
//! RAW decode: with [`RawPixels::SystemDecode`] a RAW alone is rendered by
//! the operating system's RAW engine (macOS ImageIO through `sips`,
//! matched to sRGB) instead of its embedded preview. Slower, full quality,
//! macOS only; other platforms fall back to the preview and say so.

pub mod extract;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use apature_core::{Kind, PhotoItem};
use apature_metadata::jpeg_xmp::{header_segments, is_exif_segment, segment as jpeg_segment};
use apature_metadata::{edits, exif, exif_write, iim, iptc, ExifSummary, Iptc};
use apature_preview::{decode_jpeg, find_embedded_jpegs, rotate, Rgb};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RawPixels {
    /// The camera's embedded full-size JPEG (fast, the camera's rendering).
    #[default]
    EmbeddedPreview,
    /// Demosaic with the system RAW engine (macOS), matched to sRGB.
    SystemDecode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Long side in pixels; 0 keeps the source size.
    pub long_side: u32,
    /// JPEG quality 1..=100.
    pub quality: u8,
    pub keep_exif: bool,
    pub write_xmp: bool,
    pub write_iim: bool,
    pub keep_icc: bool,
    pub overwrite: bool,
    pub raw: RawPixels,
    /// Apply the rotation and crop stored in the sidecar.
    pub apply_edits: bool,
    /// Container: JPEG, or JPEG XL (the finished JPEG is transcoded losslessly
    /// by `cjxl`, metadata included; needs libjxl's `cjxl` on the Mac).
    pub format: Format,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Jpeg,
    JpegXl,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            Format::JpegXl => "jxl",
        }
    }
}

/// Where `cjxl` lives, if anywhere: `APATURE_CJXL`, Homebrew, /usr/local, PATH.
pub fn cjxl_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("APATURE_CJXL") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    for p in [
        "/opt/homebrew/bin/cjxl",
        "/usr/local/bin/cjxl",
        "/usr/bin/cjxl",
    ] {
        if Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("cjxl"))
            .find(|p| p.is_file())
    })
}

/// Transcode a finished JPEG to JPEG XL losslessly (`cjxl --lossless_jpeg=1`),
/// which keeps the JPEG's EXIF, XMP and ICC and makes the file about a fifth
/// smaller; the JPEG can be reconstructed bit for bit with `djxl`.
fn transcode_jxl(jpeg: &Path, jxl: &Path) -> Result<(), String> {
    let cjxl = cjxl_path().ok_or_else(|| {
        "JPEG XL needs cjxl (brew install jpeg-xl) or APATURE_CJXL set".to_string()
    })?;
    let out = std::process::Command::new(cjxl)
        .arg(jpeg)
        .arg(jxl)
        .arg("--lossless_jpeg=1")
        .arg("--quiet")
        .output()
        .map_err(|e| format!("cjxl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cjxl failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            long_side: 2048,
            quality: 90,
            keep_exif: true,
            write_xmp: true,
            write_iim: true,
            keep_icc: true,
            overwrite: false,
            raw: RawPixels::EmbeddedPreview,
            apply_edits: true,
            format: Format::Jpeg,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExifSource {
    /// Copied from the source JPEG, orientation and size patched.
    Copied,
    /// Built from the EXIF summary (RAW-only source).
    Minimal,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelSource {
    Jpeg,
    EmbeddedPreview,
    SystemRawDecode,
    /// A TIFF or PNG decoded at full resolution by `image`'s own decoder.
    FullDecode,
}

/// Source formats exported as themselves, never transcoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RasterFormat {
    Tiff,
    Png,
}

impl RasterFormat {
    fn of(kind: Kind) -> Option<Self> {
        match kind {
            Kind::Tiff => Some(RasterFormat::Tiff),
            Kind::Png => Some(RasterFormat::Png),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub source: PathBuf,
    pub pixels: PixelSource,
    pub out: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub exif: ExifSource,
    /// The sidecar's rotation and/or crop were applied.
    pub edited: bool,
    pub millis: u128,
    /// Ways this export fell short of the source or the settings (unreadable
    /// sidecar edits, a crop that could not be applied, a RAW decode that
    /// fell back to the embedded preview, EXIF that could not be read, a
    /// metadata block that was omitted). Empty means the export is exactly
    /// what was asked for; non-empty must be shown to the user, and delivery
    /// must not auto-send on it.
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("{0}: no JPEG and no embedded preview to export")]
    NoPixels(PathBuf),
    #[error("{0}: HEIC export is not supported yet")]
    Heic(PathBuf),
    #[error("{0}: {1}")]
    Raster(PathBuf, image::ImageError),
    #[error("{0}: {1}")]
    Tiff(PathBuf, tiff::TiffError),
    #[error("{0} exists; export does not overwrite")]
    Exists(PathBuf),
    #[error("{0}: export would overwrite the photo or its sidecar")]
    SelfOverwrite(PathBuf),
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("decode {0}: {1}")]
    Decode(PathBuf, apature_preview::DecodeError),
    #[error("encode: {0}")]
    Encode(image::ImageError),
    #[error("metadata: {0}")]
    Xmp(#[from] apature_metadata::xmp::XmpError),
    #[error("metadata: {0}")]
    Iim(#[from] apature_metadata::iim::IimError),
    #[error("JPEG segment of {0} bytes exceeds the 65,535-byte segment limit")]
    SegmentTooLarge(usize),
    #[error("{0}")]
    Jpeg(#[from] apature_metadata::jpeg_xmp::JpegXmpError),
    #[error("system RAW decode of {0} failed: {1}")]
    RawDecode(PathBuf, String),
}

/// Sequence for export temp names: exports run in parallel (the desktop's
/// export pool), and two jobs writing the same output — or the same stem
/// in different folders — must never share a temp file.
static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Reserve a unique temporary file in the output directory, created
/// exclusively: an existing file at the name — or a source photo that
/// happens to carry the temp suffix — is never truncated. Returns the
/// path and the open handle; the caller keeps the handle through the
/// write and releases it before publishing.
fn reserve_temp(out: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pid = std::process::id();
    for _ in 0..100 {
        let n = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{stem}.apature-export.tmp.{pid}.{n}.jpg");
        let path = parent.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not reserve a unique export temp file",
    ))
}

/// Publish `tmp` at `out`. When overwrite is disabled the publish refuses
/// an existing destination instead of replacing it: `hard_link` fails
/// with EEXIST where `rename` would silently replace the file. The temp
/// file is removed either way.
fn publish(tmp: &Path, out: &Path, overwrite: bool) -> Result<(), ExportError> {
    if overwrite {
        std::fs::rename(tmp, out).map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
    } else {
        match std::fs::hard_link(tmp, out) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ExportError::Exists(out.to_path_buf()));
            }
            Err(e) => return Err(ExportError::Io(out.to_path_buf(), e)),
        }
    }
    let _ = std::fs::remove_file(tmp);
    Ok(())
}

/// Normalize `.` and `..` components without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !path.is_absolute() {
                    out.push(comp);
                }
            }
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                out.push(comp);
            }
        }
    }
    out
}

/// Canonicalize `p` for path-equality checks. When `p` does not exist yet
/// (e.g., an output folder not created yet, or an absent sidecar), resolve the
/// deepest existing ancestor with `fs::canonicalize` and append the normalized
/// remaining segments so symlinks and `.`/`..` still compare equal.
fn canonical_for_compare(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p.to_path_buf()
    };
    let normalized = lexical_normalize(&abs);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    normalized
}

/// Refuse an export whose destination canonicalizes to the source photo, any
/// of its variants, or its XMP sidecar, regardless of `settings.overwrite`.
fn refuse_self_overwrite(item: &PhotoItem, out: &Path) -> Result<(), ExportError> {
    let out_canon = canonical_for_compare(out);
    let protected = item
        .variants()
        .map(|v| v.path.clone())
        .chain(std::iter::once(item.sidecar_path()));
    for p in protected {
        if canonical_for_compare(&p) == out_canon {
            return Err(ExportError::SelfOverwrite(out.to_path_buf()));
        }
    }
    Ok(())
}

/// Render a RAW with the macOS RAW engine (ImageIO via `sips`) to a JPEG at
/// quality 100, matched to sRGB, optionally resampled so the long side is
/// `long_side` (0 = full size). Returns the JPEG bytes.
#[cfg(target_os = "macos")]
pub fn system_decode_raw(path: &Path, long_side: u32) -> Result<Vec<u8>, String> {
    let tmp = std::env::temp_dir().join(raw_tmp_name(path));
    let mut cmd = std::process::Command::new("/usr/bin/sips");
    cmd.args(["-s", "format", "jpeg", "-s", "formatOptions", "100"]);
    cmd.args([
        "--matchTo",
        "/System/Library/ColorSync/Profiles/sRGB Profile.icc",
    ]);
    if long_side > 0 {
        cmd.args(["--resampleHeightWidthMax", &long_side.to_string()]);
    }
    cmd.arg(path).arg("--out").arg(&tmp);
    let out = cmd.output().map_err(|e| e.to_string())?;
    let result = if out.status.success() && tmp.is_file() {
        std::fs::read(&tmp).map_err(|e| e.to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

/// A temp name no other decode shares: parallel exports of `a/X.CR2` and
/// `b/X.NEF` used to write (and delete) the same file.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn raw_tmp_name(path: &Path) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "apature-raw-{}-{}-{}.jpg",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    )
}

#[cfg(not(target_os = "macos"))]
pub fn system_decode_raw(_path: &Path, _long_side: u32) -> Result<Vec<u8>, String> {
    Err("system RAW decode is only available on macOS".into())
}

/// Record one export degradation: logged with the source path, and carried
/// on the [`Outcome`] so the caller can show it instead of reporting a
/// clean export.
fn push_warning(warnings: &mut Vec<String>, src: &Path, msg: String) {
    log::warn!("{}: {msg}", src.display());
    warnings.push(msg);
}

/// Which file supplies the pixels, and whether it is a real JPEG (with its
/// own EXIF/ICC) or a preview inside a RAW.
fn pixel_source(item: &PhotoItem) -> Result<(PathBuf, bool), ExportError> {
    if let Some(v) = item.variants().find(|v| v.kind == Kind::Jpeg) {
        return Ok((v.path.clone(), true));
    }
    match item.primary.kind {
        Kind::Raw => Ok((item.primary.path.clone(), false)),
        Kind::Heic => Err(ExportError::Heic(item.primary.path.clone())),
        // Handled by `export_raster` before this is reached; a plain decode
        // here would find no embedded JPEG and report NoPixels.
        Kind::Tiff | Kind::Png => Ok((item.primary.path.clone(), false)),
        Kind::Jpeg => Ok((item.primary.path.clone(), true)),
    }
}

fn resize_to(img: Rgb, long_side: u32) -> Rgb {
    if long_side == 0 || img.long_side() <= long_side {
        return img;
    }
    let s = long_side as f64 / img.long_side() as f64;
    let w = ((img.width as f64) * s).round().max(1.0) as u32;
    let h = ((img.height as f64) * s).round().max(1.0) as u32;
    let Some(src) = img.into_image() else {
        return Rgb {
            width: 0,
            height: 0,
            data: Vec::new(),
        };
    };
    let out = image::imageops::resize(&src, w, h, image::imageops::FilterType::Lanczos3);
    Rgb::from_image(out)
}

/// Export a TIFF or PNG as itself: a full-resolution decode in the source's
/// own channels and depth, the same crop/rotation edits and long-side resize
/// as the JPEG path (through separate, generic helpers), then that format's
/// encoder plus best-effort EXIF/XMP/IPTC.
fn export_raster(
    item: &PhotoItem,
    iptc: &Iptc,
    settings: &Settings,
    format: RasterFormat,
    out: &Path,
    t0: std::time::Instant,
) -> Result<Outcome, ExportError> {
    refuse_self_overwrite(item, out)?;
    let src_path = item.primary.path.clone();
    let mut warnings: Vec<String> = Vec::new();
    let data = std::fs::read(&src_path).map_err(|e| ExportError::Io(src_path.clone(), e))?;
    let summary = match exif::from_bytes(&data) {
        Some(s) => s,
        None => {
            push_warning(
                &mut warnings,
                &src_path,
                "no readable EXIF in the source; orientation assumed upright".into(),
            );
            ExifSummary::default()
        }
    };
    let edits = if settings.apply_edits {
        edits::read(&item.sidecar_path()).unwrap_or_else(|e| {
            push_warning(
                &mut warnings,
                &src_path,
                format!("sidecar edits unreadable ({e}); exported unedited"),
            );
            edits::Edits::default()
        })
    } else {
        edits::Edits::default()
    };
    if edits.straightened_crop {
        push_warning(
            &mut warnings,
            &src_path,
            "the sidecar's crop has a straighten angle Apature cannot apply; exported uncropped"
                .into(),
        );
    }
    // Deliberately not the 2048 px preview the contact sheet uses: an export
    // at full size must be the whole file. The DynamicImage keeps the
    // source's native channels and bit depth through every step below.
    let decoded =
        image::load_from_memory(&data).map_err(|e| ExportError::Raster(src_path.clone(), e))?;
    let img = raster_edit(decoded, &edits, summary.orientation, settings.long_side);
    let (width, height) = (img.width(), img.height());

    // Metadata is best-effort: a block that cannot be built is logged and
    // omitted, never turned into a failed export.
    let xmp = if settings.write_xmp {
        match iptc::apply("", iptc) {
            Ok(packet) if !packet.trim().is_empty() => Some(packet.into_bytes()),
            Ok(_) => None,
            Err(e) => {
                push_warning(&mut warnings, &src_path, format!("XMP not written: {e}"));
                None
            }
        }
    } else {
        None
    };
    let iim = (settings.write_iim && !iptc.is_empty()).then(|| iim::datasets(iptc));

    let (file, exif_written) = match format {
        RasterFormat::Png => {
            let file = encode_png(&img, &src_path)?;
            let mut chunks = Vec::new();
            let mut exif_written = false;
            if settings.keep_exif {
                let block = exif_write::minimal(
                    &summary,
                    width,
                    height,
                    iptc.creator
                        .as_ref()
                        .and_then(|c| c.first())
                        .map(String::as_str),
                    iptc.copyright.as_deref(),
                );
                chunks.push(png_chunk(b"eXIf", &block));
                exif_written = true;
            }
            if let Some(packet) = &xmp {
                chunks.push(png_itxt_xmp(packet));
            }
            (png_insert_after_ihdr(file, &chunks), exif_written)
        }
        RasterFormat::Tiff => {
            let exif = settings.keep_exif.then_some(&summary);
            let file = encode_tiff(
                img,
                &src_path,
                exif,
                xmp.as_deref(),
                iim.as_deref(),
                &mut warnings,
            )?;
            (file, settings.keep_exif)
        }
    };

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ExportError::Io(parent.to_path_buf(), e))?;
    }
    let (tmp, mut f) = reserve_temp(out).map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
    let result: Result<(), ExportError> = (|| {
        use std::io::Write;
        f.write_all(&file)
            .map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
        f.sync_all()
            .map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = result.and_then(|()| publish(&tmp, out, settings.overwrite)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let bytes_written = std::fs::metadata(out)
        .map(|m| m.len())
        .unwrap_or(file.len() as u64);
    Ok(Outcome {
        source: src_path,
        pixels: PixelSource::FullDecode,
        out: out.to_path_buf(),
        width,
        height,
        bytes: bytes_written,
        exif: if exif_written {
            ExifSource::Minimal
        } else {
            ExifSource::None
        },
        edited: edits.is_edited(),
        millis: t0.elapsed().as_millis(),
        warnings,
    })
}

/// Crop, turn and resize a decoded image without leaving its native pixel
/// type: every step works on the ImageBuffer's own channel type. This is the
/// raster path's counterpart to `crop_to`/`rotate`/`resize_to`, which stay
/// untouched for JPEG and RAW exports.
fn raster_edit(
    img: image::DynamicImage,
    edits: &edits::Edits,
    file_orientation: u32,
    long_side: u32,
) -> image::DynamicImage {
    use image::DynamicImage as D;
    macro_rules! carry {
        ($buf:ident, $variant:ident, $edits:expr, $o:expr, $long:expr) => {{
            let $buf = raster_edit_buffer($buf, $edits, $o, $long);
            image::DynamicImage::$variant($buf)
        }};
    }
    match img {
        D::ImageLuma8(b) => carry!(b, ImageLuma8, edits, file_orientation, long_side),
        D::ImageLumaA8(b) => carry!(b, ImageLumaA8, edits, file_orientation, long_side),
        D::ImageRgb8(b) => carry!(b, ImageRgb8, edits, file_orientation, long_side),
        D::ImageRgba8(b) => carry!(b, ImageRgba8, edits, file_orientation, long_side),
        D::ImageLuma16(b) => carry!(b, ImageLuma16, edits, file_orientation, long_side),
        D::ImageLumaA16(b) => carry!(b, ImageLumaA16, edits, file_orientation, long_side),
        D::ImageRgb16(b) => carry!(b, ImageRgb16, edits, file_orientation, long_side),
        D::ImageRgba16(b) => carry!(b, ImageRgba16, edits, file_orientation, long_side),
        other => {
            // 32-bit float sources have no native encoder here; keep all
            // their channels by landing on 16-bit RGBA.
            let b = other.to_rgba16();
            carry!(b, ImageRgba16, edits, file_orientation, long_side)
        }
    }
}

fn raster_edit_buffer<P>(
    img: image::ImageBuffer<P, Vec<P::Subpixel>>,
    edits: &edits::Edits,
    file_orientation: u32,
    long_side: u32,
) -> image::ImageBuffer<P, Vec<P::Subpixel>>
where
    P: image::Pixel + 'static,
    P::Subpixel: 'static,
{
    let img = match edits.crop {
        Some(c) => {
            let (x, y, w, h) = c.pixels(img.width(), img.height());
            image::imageops::crop_imm(&img, x, y, w, h).to_image()
        }
        None => img,
    };
    let img = raster_turn_buffer(img, edits.orientation_or(file_orientation));
    raster_resize_buffer(img, long_side)
}

fn raster_turn_buffer<P>(
    img: image::ImageBuffer<P, Vec<P::Subpixel>>,
    orientation: u32,
) -> image::ImageBuffer<P, Vec<P::Subpixel>>
where
    P: image::Pixel + 'static,
    P::Subpixel: 'static,
{
    match orientation {
        2 => image::imageops::flip_horizontal(&img),
        3 => image::imageops::rotate180(&img),
        4 => image::imageops::flip_vertical(&img),
        5 => image::imageops::flip_horizontal(&image::imageops::rotate90(&img)),
        6 => image::imageops::rotate90(&img),
        7 => image::imageops::flip_horizontal(&image::imageops::rotate270(&img)),
        8 => image::imageops::rotate270(&img),
        _ => img,
    }
}

fn raster_resize_buffer<P>(
    img: image::ImageBuffer<P, Vec<P::Subpixel>>,
    long_side: u32,
) -> image::ImageBuffer<P, Vec<P::Subpixel>>
where
    P: image::Pixel + 'static,
    P::Subpixel: 'static,
{
    let long = img.width().max(img.height());
    if long_side == 0 || long == 0 || long <= long_side {
        return img;
    }
    let s = long_side as f64 / long as f64;
    let w = ((img.width() as f64) * s).round().max(1.0) as u32;
    let h = ((img.height() as f64) * s).round().max(1.0) as u32;
    image::imageops::resize(&img, w, h, image::imageops::FilterType::Lanczos3)
}

fn encode_png(img: &image::DynamicImage, src: &Path) -> Result<Vec<u8>, ExportError> {
    let mut out = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut out);
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| ExportError::Raster(src.to_path_buf(), e))?;
    }
    Ok(out)
}

/// A PNG chunk: length, type, data, CRC (over type and data).
fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 12);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(data.len() + 4);
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&crc_input).to_be_bytes());
    out
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `XML:com.adobe.xmp` iTXt chunk, uncompressed UTF-8 with empty language
/// and translated-keyword fields.
fn png_itxt_xmp(packet: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(packet.len() + 24);
    data.extend_from_slice(b"XML:com.adobe.xmp");
    data.push(0); // keyword terminator
    data.push(0); // compression flag: uncompressed
    data.push(0); // compression method
    data.push(0); // language tag (empty)
    data.push(0); // translated keyword (empty)
    data.extend_from_slice(packet);
    png_chunk(b"iTXt", &data)
}

/// Insert chunks right after IHDR. A buffer that is not a PNG with IHDR first
/// is returned untouched: metadata is best-effort.
fn png_insert_after_ihdr(mut png: Vec<u8>, chunks: &[Vec<u8>]) -> Vec<u8> {
    if chunks.is_empty() || png.len() < 16 || &png[12..16] != b"IHDR" {
        return png;
    }
    let Ok(len) = <[u8; 4]>::try_from(&png[8..12]) else {
        return png;
    };
    let at = 8 + 12 + u32::from_be_bytes(len) as usize;
    if at > png.len() {
        return png;
    }
    let tail = png.split_off(at);
    for chunk in chunks {
        png.extend_from_slice(chunk);
    }
    png.extend_from_slice(&tail);
    png
}

/// TIFF needs a directory writer to carry real tags, so this path uses the
/// `tiff` crate directly rather than `image`'s encoder. All tag writes are
/// best-effort; only the pixel data and the container itself must succeed.
fn encode_tiff(
    img: image::DynamicImage,
    src: &Path,
    summary: Option<&ExifSummary>,
    xmp: Option<&[u8]>,
    iim: Option<&[u8]>,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, ExportError> {
    use image::DynamicImage as D;
    use tiff::encoder::colortype;
    match img {
        D::ImageLuma8(b) => tiff_buffer::<colortype::Gray8, _>(b, src, summary, xmp, iim, warnings),
        D::ImageLuma16(b) => {
            tiff_buffer::<colortype::Gray16, _>(b, src, summary, xmp, iim, warnings)
        }
        D::ImageRgb8(b) => tiff_buffer::<colortype::RGB8, _>(b, src, summary, xmp, iim, warnings),
        D::ImageRgb16(b) => tiff_buffer::<colortype::RGB16, _>(b, src, summary, xmp, iim, warnings),
        D::ImageRgba8(b) => tiff_buffer::<colortype::RGBA8, _>(b, src, summary, xmp, iim, warnings),
        D::ImageRgba16(b) => {
            tiff_buffer::<colortype::RGBA16, _>(b, src, summary, xmp, iim, warnings)
        }
        // TIFF has no gray+alpha colour type here: carry both channels as RGBA.
        D::ImageLumaA8(b) => tiff_buffer::<colortype::RGBA8, _>(
            D::ImageLumaA8(b).to_rgba8(),
            src,
            summary,
            xmp,
            iim,
            warnings,
        ),
        D::ImageLumaA16(b) => tiff_buffer::<colortype::RGBA16, _>(
            D::ImageLumaA16(b).to_rgba16(),
            src,
            summary,
            xmp,
            iim,
            warnings,
        ),
        other => {
            tiff_buffer::<colortype::RGBA16, _>(other.to_rgba16(), src, summary, xmp, iim, warnings)
        }
    }
}

fn tiff_buffer<C, P>(
    buf: image::ImageBuffer<P, Vec<P::Subpixel>>,
    src: &Path,
    summary: Option<&ExifSummary>,
    xmp: Option<&[u8]>,
    iim: Option<&[u8]>,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, ExportError>
where
    C: tiff::encoder::colortype::ColorType,
    P: image::Pixel<Subpixel = C::Inner> + 'static,
    [C::Inner]: tiff::encoder::TiffValue,
{
    use tiff::tags::Tag;
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut tiff = tiff::encoder::TiffEncoder::new(&mut cursor)
        .map_err(|e| ExportError::Tiff(src.to_path_buf(), e))?;

    // EXIF is its own unchained directory written first; its offset becomes
    // tag 34665 in the image directory below.
    let exif_ptr = match summary {
        Some(s) => match tiff.extra_directory() {
            Ok(mut dir) => {
                let mut wrote = false;
                let mut tag_failed = false;
                let mut tag = |ok: bool| {
                    wrote |= ok;
                    tag_failed |= !ok;
                };
                if let Some(v) = s.make.as_deref() {
                    tag(dir.write_tag(Tag::Make, v).is_ok());
                }
                if let Some(v) = s.model.as_deref() {
                    tag(dir.write_tag(Tag::Model, v).is_ok());
                }
                if let Some(v) = s.lens.as_deref() {
                    tag(dir.write_tag(Tag::Unknown(0xA434), v).is_ok());
                }
                if let Some(v) = s.date_time_original.as_deref() {
                    tag(dir.write_tag(Tag::Unknown(0x9003), v).is_ok());
                }
                if let Some((n, d)) = s.exposure_time {
                    tag(dir
                        .write_tag(Tag::Unknown(0x829A), tiff::encoder::Rational { n, d })
                        .is_ok());
                }
                if let Some(v) = s.f_number {
                    tag(dir
                        .write_tag(
                            Tag::Unknown(0x829D),
                            tiff::encoder::Rational {
                                n: (v * 10.0).round() as u32,
                                d: 10,
                            },
                        )
                        .is_ok());
                }
                if let Some(v) = s.iso {
                    tag(dir
                        .write_tag(Tag::Unknown(0x8827), v.min(u16::MAX as u32) as u16)
                        .is_ok());
                }
                if let Some(v) = s.focal_length_mm {
                    tag(dir
                        .write_tag(
                            Tag::Unknown(0x920A),
                            tiff::encoder::Rational {
                                n: (v * 10.0).round() as u32,
                                d: 10,
                            },
                        )
                        .is_ok());
                }
                tag(dir.write_tag(Tag::Software, "Apature").is_ok());
                tag(dir.write_tag(Tag::Unknown(0xA002), buf.width()).is_ok());
                tag(dir.write_tag(Tag::Unknown(0xA003), buf.height()).is_ok());
                if tag_failed && wrote {
                    push_warning(warnings, src, "some EXIF tags could not be written".into());
                }
                if !wrote {
                    let _ = dir.finish();
                    push_warning(
                        warnings,
                        src,
                        "EXIF directory not written: no EXIF tag could be written".into(),
                    );
                    None
                } else {
                    match dir.finish_with_offsets() {
                        Ok(ptr) => Some(ptr),
                        Err(e) => {
                            push_warning(warnings, src, format!("EXIF directory not written: {e}"));
                            None
                        }
                    }
                }
            }
            Err(e) => {
                push_warning(warnings, src, format!("EXIF directory not started: {e}"));
                None
            }
        },
        None => None,
    };

    let mut image = tiff
        .new_image::<C>(buf.width(), buf.height())
        .map_err(|e| ExportError::Tiff(src.to_path_buf(), e))?;
    if let Some(ptr) = exif_ptr {
        if let Err(e) = image
            .encoder()
            .write_tag(Tag::ExifDirectory, ptr.pointer.0 as u32)
        {
            push_warning(warnings, src, format!("EXIF pointer not written: {e}"));
        }
    }
    if let Some(packet) = xmp {
        if let Err(e) = image.encoder().write_tag(Tag::Unknown(700), packet) {
            push_warning(warnings, src, format!("XMP tag not written: {e}"));
        }
    }
    if let Some(datasets) = iim {
        if let Err(e) = image.encoder().write_tag(Tag::Unknown(33723), datasets) {
            push_warning(warnings, src, format!("IPTC tag not written: {e}"));
        }
    }
    image
        .write_data(buf.as_raw())
        .map_err(|e| ExportError::Tiff(src.to_path_buf(), e))?;
    Ok(cursor.into_inner())
}

fn crop_to(img: Rgb, c: edits::Crop) -> Rgb {
    let (x, y, w, h) = c.pixels(img.width, img.height);
    if (x, y, w, h) == (0, 0, img.width, img.height) {
        return img;
    }
    let Some(src) = img.into_image() else {
        return Rgb {
            width: 0,
            height: 0,
            data: Vec::new(),
        };
    };
    Rgb::from_image(image::imageops::crop_imm(&src, x, y, w, h).to_image())
}

/// One APP1 segment (marker included), built by the shared guard in
/// `apature_metadata::jpeg_xmp`: a body too big for the 16-bit length is an
/// error, never a wrapped length that would silently corrupt the JPEG.
pub(crate) fn app1(sig: &[u8], body: &[u8]) -> Result<Vec<u8>, ExportError> {
    jpeg_segment(0xE1, "APP1", sig, body).map_err(|e| match e {
        // The shared guard counts sig + body; our error counts the whole
        // length field, which is two bytes more.
        apature_metadata::jpeg_xmp::JpegXmpError::SegmentTooLarge(_, n) => {
            ExportError::SegmentTooLarge(n + 2)
        }
        other => ExportError::Jpeg(other),
    })
}

/// `encoded` with `segs` spliced in right after SOI and the encoder's
/// APP0 (JFIF header) when it comes first.
pub(crate) fn splice_after_app0(encoded: &[u8], segs: &[Vec<u8>]) -> Vec<u8> {
    let mut ins = 2;
    // Six bytes are the marker pair and the two length bytes; a shorter buffer
    // simply has no APP0 to step over.
    if let Some(hdr) = encoded.get(2..6) {
        if hdr[0] == 0xFF && hdr[1] == 0xE0 {
            let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
            // A length that runs past the buffer would splice out of bounds;
            // leave the file alone (segments go right after SOI) instead.
            let after = 2 + 2 + len;
            if after <= encoded.len() {
                ins = after;
            }
        }
    }
    let ins = ins.min(encoded.len());
    let mut file = Vec::with_capacity(encoded.len() + segs.iter().map(Vec::len).sum::<usize>());
    file.extend_from_slice(&encoded[..ins]);
    for s in segs {
        file.extend_from_slice(s);
    }
    file.extend_from_slice(&encoded[ins..]);
    file
}

/// Export `item` to `out` with `settings`, embedding `iptc` as XMP and IIM.
pub fn export(
    item: &PhotoItem,
    iptc: &Iptc,
    settings: &Settings,
    out: &Path,
) -> Result<Outcome, ExportError> {
    let t0 = std::time::Instant::now();
    refuse_self_overwrite(item, out)?;
    if out.exists() && !settings.overwrite {
        return Err(ExportError::Exists(out.to_path_buf()));
    }
    // TIFF and PNG keep their own format and are decoded at full size; their
    // lossless encoders have no quality knob, so `settings.quality` is unused.
    if let Some(format) = RasterFormat::of(item.primary.kind) {
        return export_raster(item, iptc, settings, format, out, t0);
    }
    let (src_path, mut is_jpeg) = pixel_source(item)?;
    let mut pixels = if is_jpeg {
        PixelSource::Jpeg
    } else {
        PixelSource::EmbeddedPreview
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut data = std::fs::read(&src_path).map_err(|e| ExportError::Io(src_path.clone(), e))?;
    let edits = if settings.apply_edits {
        edits::read(&item.sidecar_path()).unwrap_or_else(|e| {
            push_warning(
                &mut warnings,
                &src_path,
                format!("sidecar edits unreadable ({e}); exported unedited"),
            );
            edits::Edits::default()
        })
    } else {
        edits::Edits::default()
    };
    if edits.straightened_crop {
        push_warning(
            &mut warnings,
            &src_path,
            "the sidecar's crop has a straighten angle Apature cannot apply; exported uncropped"
                .into(),
        );
    }
    // A crop keeps only part of the frame, so decode (or render) enough
    // pixels for the cropped part to still reach the long side.
    let target = match (settings.long_side, edits.crop) {
        (0, _) => None,
        (n, None) => Some(n),
        (n, Some(c)) => {
            let keep = (c.right - c.left).min(c.bottom - c.top).max(0.01);
            Some(((n as f32) / keep).ceil() as u32)
        }
    };
    // The RAW's own orientation, read from the bytes already in memory;
    // a system decode replaces `data` with the render, whose summary
    // alone can't always supply it (see `file_orientation` below).
    let mut raw_orientation = 1;
    let mut exif_unreadable_warned = false;
    if !is_jpeg && settings.raw == RawPixels::SystemDecode {
        raw_orientation = match exif::from_bytes(&data) {
            Some(s) => s.orientation,
            None => {
                exif_unreadable_warned = true;
                push_warning(
                    &mut warnings,
                    &src_path,
                    "RAW EXIF unreadable; orientation assumed upright".into(),
                );
                1
            }
        };
        match system_decode_raw(&src_path, target.unwrap_or(0)) {
            Ok(rendered) => {
                data = rendered;
                is_jpeg = true;
                pixels = PixelSource::SystemRawDecode;
            }
            Err(e) => {
                push_warning(
                    &mut warnings,
                    &src_path,
                    format!("{e}; used the embedded preview instead of a full RAW decode"),
                );
            }
        }
    }
    let jpeg_bytes: &[u8] = if is_jpeg {
        &data
    } else {
        let best = find_embedded_jpegs(&data)
            .into_iter()
            .max_by_key(|e| e.long_side())
            .ok_or_else(|| ExportError::NoPixels(src_path.clone()))?;
        best.bytes(&data)
    };
    // Parse the summary from the bytes already loaded: `exif::read` would
    // map the file and run this same parser over it, a second full read
    // of a file `data` already holds (the source, or the system render).
    let summary = match exif::from_bytes(&data) {
        Some(s) => s,
        None => {
            if !exif_unreadable_warned {
                push_warning(
                    &mut warnings,
                    &src_path,
                    "no readable EXIF in the source; orientation assumed upright".into(),
                );
            }
            ExifSummary::default()
        }
    };
    let mut img =
        decode_jpeg(jpeg_bytes, target).map_err(|e| ExportError::Decode(src_path.clone(), e))?;
    // The crop is in the stored frame, so it comes before the rotation. A
    // system RAW render may already be turned (its own tag says how); bring
    // it back to the RAW's stored frame first so crop and turn mean the same
    // thing for every pixel source.
    let file_orientation = if pixels == PixelSource::SystemRawDecode {
        if edits.is_edited() {
            img = rotate(
                rotate(img, summary.orientation),
                edits::inverse(raw_orientation),
            );
            raw_orientation
        } else {
            summary.orientation
        }
    } else {
        summary.orientation
    };
    let img = match edits.crop {
        Some(c) => crop_to(img, c),
        None => img,
    };
    let img = rotate(img, edits.orientation_or(file_orientation));
    let img = resize_to(img, settings.long_side);
    let (width, height) = (img.width, img.height);
    let encoded = apature_preview::decode::encode_jpeg(&img, settings.quality.clamp(1, 100))
        .map_err(ExportError::Encode)?;

    // ---- metadata segments ----
    let mut segs: Vec<Vec<u8>> = Vec::new();
    let mut exif_source = ExifSource::None;
    let src_segs = if is_jpeg {
        header_segments(&data)?
    } else {
        Vec::new()
    };
    if settings.keep_exif {
        // A system RAW render carries the RAW's TIFF-flavoured IFD0, which
        // validators reject in a JPEG; build a clean block from the summary.
        let copied = if pixels == PixelSource::SystemRawDecode {
            None
        } else {
            src_segs
                .iter()
                .find(|s| is_exif_segment(&data, s))
                .map(|s| s.payload(&data)[6..].to_vec())
        };
        let minimal = || {
            exif_write::minimal(
                &summary,
                width,
                height,
                iptc.creator
                    .as_ref()
                    .and_then(|c| c.first())
                    .map(String::as_str),
                iptc.copyright.as_deref(),
            )
        };
        match copied {
            Some(mut block) => {
                // The pixels below are upright, so the copied block must be
                // reset to Orientation 1. If it can't be patched (an
                // Orientation stored as a type we can't rewrite, or a block
                // that no longer parses), do not ship it unchanged: viewers
                // would turn the already-turned image again. Build the
                // clean block instead and say why.
                if exif_write::patch_for_export(
                    &mut block,
                    width,
                    height,
                    iptc.creator
                        .as_ref()
                        .and_then(|c| c.first())
                        .map(String::as_str),
                    iptc.copyright.as_deref(),
                ) {
                    segs.push(app1(b"Exif\0\0", &block)?);
                    exif_source = ExifSource::Copied;
                } else {
                    push_warning(
                        &mut warnings,
                        &src_path,
                        "copied EXIF could not be patched for the export; wrote a minimal EXIF block instead"
                            .into(),
                    );
                    segs.push(app1(b"Exif\0\0", &minimal())?);
                    exif_source = ExifSource::Minimal;
                }
            }
            None => {
                segs.push(app1(b"Exif\0\0", &minimal())?);
                exif_source = ExifSource::Minimal;
            }
        }
    }
    if settings.write_xmp {
        let packet = iptc::apply("", iptc)?;
        segs.push(app1(b"http://ns.adobe.com/xap/1.0/\0", packet.as_bytes())?);
    }
    if settings.keep_icc {
        for s in src_segs
            .iter()
            .filter(|s| s.marker == 0xE2 && s.payload(&data).starts_with(b"ICC_PROFILE\0"))
        {
            segs.push(data[s.start..s.end].to_vec());
        }
    }
    if settings.write_iim && !iptc.is_empty() {
        segs.push(iim::app13_segment(iptc)?);
    }

    // ---- splice after SOI (and the encoder's APP0 when present) ----
    let file = splice_after_app0(&encoded, &segs);

    // ---- atomic write ----
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ExportError::Io(parent.to_path_buf(), e))?;
    }
    // JPEG XL: the finished JPEG goes to a temp file and cjxl writes the
    // final .jxl next to it; the JPEG temp is removed either way.
    let out_path: PathBuf = if settings.format == Format::JpegXl {
        out.with_extension("jxl")
    } else {
        out.to_path_buf()
    };
    let out = out_path.as_path();
    // The temp file is reserved exclusively, so it can never be the source
    // photo (or an unrelated file) under another name, and two parallel
    // jobs never share one. Publishing refuses an existing destination
    // when overwrite is off instead of replacing it.
    let (tmp, mut f) = reserve_temp(out).map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
    let mut part: Option<PathBuf> = None;
    let result: Result<(), ExportError> = (|| {
        use std::io::Write;
        f.write_all(&file)
            .map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
        f.sync_all()
            .map_err(|e| ExportError::Io(out.to_path_buf(), e))?;
        Ok(())
    })();
    drop(f);
    let result = result.and_then(|()| {
        if settings.format == Format::JpegXl {
            let p = tmp.with_extension("jxl.part");
            part = Some(p.clone());
            transcode_jxl(&tmp, &p)
                .map_err(|e| ExportError::Io(out.to_path_buf(), std::io::Error::other(e)))?;
            let _ = std::fs::remove_file(&tmp);
            publish(&p, out, settings.overwrite)
        } else {
            publish(&tmp, out, settings.overwrite)
        }
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        if let Some(p) = &part {
            let _ = std::fs::remove_file(p);
        }
        return Err(e);
    }
    let bytes_written = std::fs::metadata(out)
        .map(|m| m.len())
        .unwrap_or(file.len() as u64);
    Ok(Outcome {
        source: src_path,
        pixels,
        out: out.to_path_buf(),
        width,
        height,
        bytes: bytes_written,
        exif: exif_source,
        edited: edits.is_edited(),
        millis: t0.elapsed().as_millis(),
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use apature_core::item::Variant;

    fn item_for(path: &Path) -> PhotoItem {
        PhotoItem {
            id: 0,
            stem: path.file_stem().unwrap().to_string_lossy().into_owned(),
            primary: Variant {
                path: path.to_path_buf(),
                kind: Kind::Jpeg,
                size: Some(0),
                modified: None,
            },
            secondary: Vec::new(),
        }
    }

    fn item_of_kind(path: &Path, kind: Kind) -> PhotoItem {
        let mut item = item_for(path);
        item.primary.kind = kind;
        item
    }

    #[test]
    fn a_copied_exif_block_that_cannot_be_patched_falls_back_to_minimal() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0002.jpg");
        half_and_half(&src);
        // Give the source an EXIF block whose Orientation is a SLONG, a type
        // the patcher cannot safely rewrite. The old code ignored the false
        // result and shipped the block unchanged, so the upright export still
        // said "turn 6" and viewers turned it a second time.
        let mut block = exif_write::orientation_only(6);
        block[12..14].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(exif::from_bytes(&block).unwrap().orientation, 6);
        let bytes = std::fs::read(&src).unwrap();
        let seg = app1(b"Exif\0\0", &block).unwrap();
        std::fs::write(&src, splice_after_app0(&bytes, &[seg])).unwrap();

        let item = item_for(&src);
        let out = dir.path().join("out").join("DSC_0002.jpg");
        let o = export(&item, &Iptc::default(), &Settings::default(), &out).unwrap();
        assert_eq!(
            o.exif,
            ExifSource::Minimal,
            "an unpatchable copied block must not be used"
        );
        assert!(
            o.warnings.iter().any(|w| w.contains("minimal EXIF block")),
            "the fallback must be reported, not silent: {:?}",
            o.warnings
        );
        let got = std::fs::read(&out).unwrap();
        assert_eq!(
            exif::from_bytes(&got).unwrap().orientation,
            1,
            "the exported pixels are upright, so the tag must say so"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const STRAIGHTENED_XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
    crs:HasCrop="True"
    crs:CropTop="0.1"
    crs:CropLeft="0.2"
    crs:CropBottom="0.9"
    crs:CropRight="0.8"
    crs:CropAngle="2.5"/>
 </rdf:RDF>
</x:xmpmeta>"#;

    #[test]
    fn unreadable_sidecar_edits_warn_on_jpeg_and_raster_paths() {
        let dir = tempfile::tempdir().unwrap();
        // JPEG path.
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let item = item_for(&src);
        // A directory where the sidecar belongs: reading it fails outright.
        std::fs::create_dir(item.sidecar_path()).unwrap();
        let out = dir.path().join("out.jpg");
        let o = export(&item, &Iptc::default(), &Settings::default(), &out).unwrap();
        assert!(
            o.warnings
                .iter()
                .any(|w| w.contains("sidecar edits unreadable")),
            "{:?}",
            o.warnings
        );
        assert!(!o.edited, "the export really is unedited");
        // Raster path.
        let png = dir.path().join("shot.png");
        image::RgbImage::from_fn(20, 10, |_, _| image::Rgb([9, 9, 9]))
            .save(&png)
            .unwrap();
        let item = item_of_kind(&png, Kind::Png);
        std::fs::create_dir(item.sidecar_path()).unwrap();
        let out = dir.path().join("out.png");
        let o = export(&item, &Iptc::default(), &Settings::default(), &out).unwrap();
        assert!(
            o.warnings
                .iter()
                .any(|w| w.contains("sidecar edits unreadable")),
            "{:?}",
            o.warnings
        );
    }

    #[test]
    fn a_straightened_crop_warns_on_jpeg_and_raster_paths() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let item = item_for(&src);
        std::fs::write(item.sidecar_path(), STRAIGHTENED_XMP).unwrap();
        let out = dir.path().join("out.jpg");
        let o = export(&item, &Iptc::default(), &Settings::default(), &out).unwrap();
        assert!(
            o.warnings.iter().any(|w| w.contains("straighten angle")),
            "{:?}",
            o.warnings
        );
        assert_eq!((o.width, o.height), (400, 200), "exported uncropped");

        let png = dir.path().join("shot.png");
        image::RgbImage::from_fn(20, 10, |_, _| image::Rgb([9, 9, 9]))
            .save(&png)
            .unwrap();
        let item = item_of_kind(&png, Kind::Png);
        std::fs::write(item.sidecar_path(), STRAIGHTENED_XMP).unwrap();
        let out = dir.path().join("out.png");
        let o = export(&item, &Iptc::default(), &Settings::default(), &out).unwrap();
        assert!(
            o.warnings.iter().any(|w| w.contains("straighten angle")),
            "{:?}",
            o.warnings
        );
        assert_eq!((o.width, o.height), (20, 10), "exported uncropped");
    }

    #[test]
    fn a_failed_raw_decode_falls_back_to_the_embedded_preview_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let jpg = dir.path().join("preview.jpg");
        half_and_half(&jpg);
        let jpeg = std::fs::read(&jpg).unwrap();
        // A TIFF-based "RAW" no system decoder will accept, carrying a real
        // preview at its JPEGInterchangeFormat pointer.
        let src = dir.path().join("DSC_0001.NEF");
        let payload_off = 200usize;
        let raw = apature_core::tiff::testutil::build_le(
            &[
                (
                    apature_core::tiff::tag::JPEG_INTERCHANGE_FORMAT,
                    4,
                    1,
                    (payload_off as u32).to_le_bytes(),
                ),
                (
                    apature_core::tiff::tag::JPEG_INTERCHANGE_FORMAT_LENGTH,
                    4,
                    1,
                    (jpeg.len() as u32).to_le_bytes(),
                ),
            ],
            &jpeg,
            payload_off,
        );
        std::fs::write(&src, raw).unwrap();
        let item = item_of_kind(&src, Kind::Raw);
        let out = dir.path().join("out.jpg");
        let o = export(
            &item,
            &Iptc::default(),
            &Settings {
                raw: RawPixels::SystemDecode,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert_eq!(o.pixels, PixelSource::EmbeddedPreview);
        assert!(
            o.warnings.iter().any(|w| w.contains("embedded preview")),
            "{:?}",
            o.warnings
        );
    }

    #[test]
    fn unreadable_exif_warns_and_a_clean_export_has_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        // No EXIF at all: orientation is assumed, and that is reported.
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let out = dir.path().join("out.jpg");
        let o = export(
            &item_for(&src),
            &Iptc::default(),
            &Settings::default(),
            &out,
        )
        .unwrap();
        assert!(
            o.warnings.iter().any(|w| w.contains("no readable EXIF")),
            "{:?}",
            o.warnings
        );
        // The same pixels with a readable, patchable EXIF block: no warnings.
        let bytes = std::fs::read(&src).unwrap();
        let seg = app1(b"Exif\0\0", &exif_write::orientation_only(1)).unwrap();
        std::fs::write(&src, splice_after_app0(&bytes, &[seg])).unwrap();
        let out2 = dir.path().join("out2.jpg");
        let o = export(
            &item_for(&src),
            &Iptc::default(),
            &Settings::default(),
            &out2,
        )
        .unwrap();
        assert!(o.warnings.is_empty(), "{:?}", o.warnings);
        // Raster path: a PNG without EXIF warns the same way.
        let png = dir.path().join("shot.png");
        image::RgbImage::from_fn(20, 10, |_, _| image::Rgb([9, 9, 9]))
            .save(&png)
            .unwrap();
        let out3 = dir.path().join("out3.png");
        let o = export(
            &item_of_kind(&png, Kind::Png),
            &Iptc::default(),
            &Settings::default(),
            &out3,
        )
        .unwrap();
        assert!(
            o.warnings.iter().any(|w| w.contains("no readable EXIF")),
            "{:?}",
            o.warnings
        );
    }

    #[test]
    fn tiff_metadata_writes_without_warnings_when_every_block_lands() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(8, 4, |_, _| {
            image::Rgb([1, 2, 3])
        }));
        let summary = ExifSummary {
            make: Some("Canon".into()),
            model: Some("EOS R6".into()),
            orientation: 1,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        let bytes = encode_tiff(
            img,
            Path::new("shot.tif"),
            Some(&summary),
            Some(b"<x:xmpmeta/>"),
            Some(b"iptc-bytes"),
            &mut warnings,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
            "a real TIFF came out"
        );
    }

    #[test]
    fn tiff_and_png_export_in_their_own_format_full_size_and_resized() {
        let dir = tempfile::tempdir().unwrap();
        for (name, kind) in [("shot.tif", Kind::Tiff), ("shot.png", Kind::Png)] {
            let src = dir.path().join(name);
            image::RgbImage::from_fn(120, 60, |x, y| {
                image::Rgb([(x % 251) as u8, (y % 251) as u8, 40])
            })
            .save(&src)
            .unwrap();
            let item = item_of_kind(&src, kind);
            // Full size (0), with a quality that would ruin a JPEG: the
            // lossless encoders ignore it.
            let out = dir.path().join("out").join(name);
            let o = export(
                &item,
                &Iptc::default(),
                &Settings {
                    long_side: 0,
                    quality: 1,
                    ..Default::default()
                },
                &out,
            )
            .unwrap();
            assert_eq!((o.width, o.height), (120, 60), "{name} full size");
            assert_eq!(o.pixels, PixelSource::FullDecode);
            let bytes = std::fs::read(&out).unwrap();
            match kind {
                Kind::Tiff => assert!(
                    bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
                    "{name} is still a TIFF"
                ),
                _ => assert!(
                    bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "{name} is still a PNG"
                ),
            }
            let back = image::open(&out).unwrap();
            assert_eq!((back.width(), back.height()), (120, 60));

            // The long side still applies.
            let small = dir.path().join("small").join(name);
            let o = export(
                &item,
                &Iptc::default(),
                &Settings {
                    long_side: 30,
                    ..Default::default()
                },
                &small,
            )
            .unwrap();
            assert_eq!((o.width, o.height), (30, 15));
            let back = image::open(&small).unwrap();
            assert_eq!((back.width(), back.height()), (30, 15));
        }
    }

    /// Test-local IIM dataset walker: unpack the Photoshop resource in
    /// an APP13 payload and walk its datasets (the production read-back
    /// pair in apature-metadata was deleted as dead code).
    fn iim_sets(payload: &[u8]) -> Vec<(u8, u8, Vec<u8>)> {
        let p = payload.strip_prefix(b"Photoshop 3.0\0").unwrap();
        assert_eq!(&p[..4], b"8BIM");
        assert_eq!(u16::from_be_bytes([p[4], p[5]]), 0x0404);
        let name_len = p[6] as usize;
        let name_total = (1 + name_len + 1) & !1; // Pascal string padded to even
        let len_at = 6 + name_total;
        let len = u32::from_be_bytes(p[len_at..len_at + 4].try_into().unwrap()) as usize;
        let mut d = &p[len_at + 4..len_at + 4 + len];
        let mut out = Vec::new();
        while d.len() >= 5 && d[0] == 0x1C {
            let n = u16::from_be_bytes([d[3], d[4]]) as usize;
            if d.len() < 5 + n {
                break;
            }
            out.push((d[1], d[2], d[5..5 + n].to_vec()));
            d = &d[5 + n..];
        }
        out
    }

    fn sample_iptc() -> Iptc {
        Iptc {
            description: Some("A caption. Photog/Example Press".into()),
            credit: Some("Example Press".into()),
            creator: Some(vec!["Caleb".into()]),
            copyright: Some("© 2026 Example Press".into()),
            headline: Some("100726 SPO BGLF".into()),
            ..Default::default()
        }
    }

    /// 400×200, left half black, right half white.
    fn half_and_half(path: &Path) {
        let mut data = Vec::with_capacity(400 * 200 * 3);
        for _y in 0..200 {
            for x in 0..400 {
                let v = if x < 200 { 0 } else { 255 };
                data.extend_from_slice(&[v, v, v]);
            }
        }
        let img = Rgb {
            width: 400,
            height: 200,
            data,
        };
        std::fs::write(
            path,
            apature_preview::decode::encode_jpeg(&img, 95).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn sidecar_rotation_and_crop_shape_the_export() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let item = item_for(&src);
        // Keep the white right half, then a quarter turn clockwise.
        edits::write(
            &item.sidecar_path(),
            &edits::Change {
                orientation: Some(Some(6)),
                crop: Some(Some(edits::Crop {
                    top: 0.0,
                    left: 0.5,
                    bottom: 1.0,
                    right: 1.0,
                })),
            },
        )
        .unwrap();
        let out = dir.path().join("edited.jpg");
        let o = export(
            &item,
            &Iptc::default(),
            &Settings {
                long_side: 0,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert!(o.edited);
        assert_eq!((o.width, o.height), (200, 200), "half of 400×200, turned");
        let back = decode_jpeg(&std::fs::read(&out).unwrap(), None).unwrap();
        let mean = back.data.iter().map(|&v| v as u64).sum::<u64>() / back.data.len() as u64;
        assert!(mean > 240, "only the white half is left, mean {mean}");

        // Rotation alone swaps the sides; the long side still lands on 100.
        edits::write(
            &item.sidecar_path(),
            &edits::Change {
                crop: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        let out2 = dir.path().join("turned.jpg");
        let o2 = export(
            &item,
            &Iptc::default(),
            &Settings {
                long_side: 100,
                ..Default::default()
            },
            &out2,
        )
        .unwrap();
        assert_eq!((o2.width, o2.height), (50, 100));
        // Switched off, the sidecar is ignored.
        let out3 = dir.path().join("plain.jpg");
        let o3 = export(
            &item,
            &Iptc::default(),
            &Settings {
                long_side: 100,
                apply_edits: false,
                ..Default::default()
            },
            &out3,
        )
        .unwrap();
        assert!(!o3.edited);
        assert_eq!((o3.width, o3.height), (100, 50));
    }

    #[test]
    fn oversized_xmp_packet_errors_instead_of_wrapping() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.jpg");
        half_and_half(&src);
        // A 70 KB caption makes the XMP APP1 pass the 65,535-byte segment
        // limit; the export must fail, not write a wrapped length.
        let big = Iptc {
            description: Some("x".repeat(70_000)),
            ..Default::default()
        };
        let out = dir.path().join("big-out.jpg");
        assert!(matches!(
            export(&item_for(&src), &big, &Settings::default(), &out),
            Err(ExportError::SegmentTooLarge(_))
        ));
        assert!(!out.exists(), "no wrapped file was written");
    }

    #[test]
    fn a_tight_crop_still_reaches_the_long_side() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0002.jpg");
        half_and_half(&src);
        let item = item_for(&src);
        edits::write(
            &item.sidecar_path(),
            &edits::Change {
                crop: Some(Some(edits::Crop {
                    top: 0.25,
                    left: 0.25,
                    bottom: 0.75,
                    right: 0.75,
                })),
                ..Default::default()
            },
        )
        .unwrap();
        let out = dir.path().join("tight.jpg");
        let o = export(
            &item,
            &Iptc::default(),
            &Settings {
                long_side: 180,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert_eq!((o.width, o.height), (180, 90));
    }

    /// A camera EXIF block with a thumbnail chain, GPS and stale rights:
    /// IFD0 { Orientation 6, Artist, Copyright, GPSIFD } → IFD1 { thumb }.
    fn leaky_exif_block() -> Vec<u8> {
        fn entry(b: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: [u8; 4]) {
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&typ.to_le_bytes());
            b.extend_from_slice(&count.to_le_bytes());
            b.extend_from_slice(&val);
        }
        let mut b = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
        b.extend_from_slice(&4u16.to_le_bytes());
        entry(&mut b, 0x0112, 3, 1, [6, 0, 0, 0]);
        entry(&mut b, 0x013B, 2, 17, 110u32.to_le_bytes());
        entry(&mut b, 0x8298, 2, 22, 128u32.to_le_bytes());
        entry(&mut b, 0x8825, 4, 1, 62u32.to_le_bytes());
        b.extend_from_slice(&80u32.to_le_bytes()); // IFD1 at 80
        assert_eq!(b.len(), 62);
        b.extend_from_slice(&1u16.to_le_bytes()); // GPS IFD at 62
        entry(&mut b, 0x0002, 5, 3, 150u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(b.len(), 80);
        b.extend_from_slice(&2u16.to_le_bytes()); // IFD1 at 80
        entry(&mut b, 0x0201, 4, 1, 174u32.to_le_bytes());
        entry(&mut b, 0x0202, 4, 1, 4u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(b.len(), 110);
        b.extend_from_slice(b"Old Photographer\0"); // 110..127
        b.push(0);
        assert_eq!(b.len(), 128);
        b.extend_from_slice(b"Copyright Old Camera\0"); // 128..149
        b.push(0); // pad to the declared 22-byte allocation
        for (n, d) in [(37u32, 1u32), (20, 1), (3000, 100)] {
            b.extend_from_slice(&n.to_le_bytes());
            b.extend_from_slice(&d.to_le_bytes());
        }
        assert_eq!(b.len(), 174);
        b.extend_from_slice(b"THMB");
        b
    }

    #[test]
    fn a_copied_exif_export_carries_no_thumbnail_gps_or_stale_rights() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("leaky.jpg");
        let img = Rgb {
            width: 400,
            height: 200,
            data: (0..400 * 200 * 3).map(|i| (i % 251) as u8).collect(),
        };
        let plain = apature_preview::decode::encode_jpeg(&img, 85).unwrap();
        let seg = app1(b"Exif\0\0", &leaky_exif_block()).unwrap();
        std::fs::write(&src, splice_after_app0(&plain, &[seg])).unwrap();
        let out = dir.path().join("out.jpg");
        let o = export(&item_for(&src), &sample_iptc(), &Settings::default(), &out).unwrap();
        assert_eq!(
            o.exif,
            ExifSource::Copied,
            "the block was sanitised, not dropped"
        );
        let bytes = std::fs::read(&out).unwrap();
        let segs = header_segments(&bytes).unwrap();
        let exif_seg = segs.iter().find(|s| is_exif_segment(&bytes, s)).unwrap();
        let block = &exif_seg.payload(&bytes)[6..];
        let (t, first) = apature_core::tiff::Tiff::parse(block).unwrap();
        let ifd0 = t.read_ifd(first).unwrap();
        assert_eq!(ifd0.next, 0, "no IFD1 thumbnail chain in the export");
        let gps = ifd0.get(0x8825).unwrap();
        assert_eq!((gps.count, t.u32(gps.pos)), (0, Ok(0)), "GPS unreachable");
        assert_eq!(
            t.ascii(ifd0.get(0x013B).unwrap()).as_deref(),
            Some("Caleb"),
            "Artist matches the written IPTC creator"
        );
        assert_eq!(
            t.ascii(ifd0.get(0x8298).unwrap()).as_deref(),
            Some("© 2026 Example Press"),
            "Copyright matches the written IPTC"
        );
        assert_eq!(exif::from_bytes(block).unwrap().orientation, 1);
    }

    #[test]
    fn synthetic_jpeg_resizes_and_carries_every_block() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("wide.jpg");
        let img = Rgb {
            width: 400,
            height: 200,
            data: (0..400 * 200 * 3).map(|i| (i % 251) as u8).collect(),
        };
        std::fs::write(
            &src,
            apature_preview::decode::encode_jpeg(&img, 85).unwrap(),
        )
        .unwrap();
        let out = dir.path().join("out/wide-export.jpg");
        let o = export(
            &item_for(&src),
            &sample_iptc(),
            &Settings {
                long_side: 100,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert_eq!((o.width, o.height), (100, 50));
        assert_eq!(
            o.exif,
            ExifSource::Minimal,
            "a plain encoder JPEG has no EXIF"
        );
        let bytes = std::fs::read(&out).unwrap();
        let segs = header_segments(&bytes).unwrap();
        let markers: Vec<u8> = segs.iter().map(|s| s.marker).collect();
        assert!(
            markers.contains(&0xE1) && markers.contains(&0xED),
            "{markers:?}"
        );
        assert!(segs.iter().any(|s| is_exif_segment(&bytes, s)));
        let packet = apature_metadata::xmp::embedded_packet_in_jpeg(&bytes).expect("xmp");
        let back = iptc::parse(packet);
        assert_eq!(
            back.description.as_deref(),
            Some("A caption. Photog/Example Press")
        );
        let app13 = segs.iter().find(|s| s.marker == 0xED).unwrap();
        let sets = iim_sets(app13.payload(&bytes));
        assert!(sets
            .iter()
            .any(|(r, s, v)| *r == 2 && *s == 110 && v == b"Example Press"));
        // Decodes again at the new size.
        let back = decode_jpeg(&bytes, None).unwrap();
        assert_eq!((back.width, back.height), (100, 50));
        // Refuses to overwrite.
        assert!(matches!(
            export(&item_for(&src), &sample_iptc(), &Settings::default(), &out),
            Err(ExportError::Exists(_))
        ));
        // No temp file is left behind: temp names are unique per export.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("out"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("apature-export.tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn temp_file_never_consumes_the_source() {
        // Finding #1: a source named like the old temp file. Exporting
        // `photo.apature-export.tmp.jpg` to `photo.jpg` used to truncate
        // the source and rename it away while reporting success.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.apature-export.tmp.jpg");
        half_and_half(&src);
        let before = std::fs::read(&src).unwrap();
        let out = dir.path().join("photo.jpg");
        let o = export(
            &item_for(&src),
            &Iptc::default(),
            &Settings::default(),
            &out,
        )
        .unwrap();
        assert_eq!((o.width, o.height), (400, 200));
        assert_eq!(
            std::fs::read(&src).unwrap(),
            before,
            "the source must survive the export byte for byte"
        );
        assert!(out.exists());
        // Overwrite still publishes through the same path.
        let o2 = export(
            &item_for(&src),
            &Iptc::default(),
            &Settings {
                overwrite: true,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert_eq!((o2.width, o2.height), (400, 200));
    }

    #[test]
    fn unrelated_file_at_the_old_temp_name_survives() {
        // Finding #1: the old deterministic temp name truncated whatever
        // sat at it. Temp names are unique now, so a bystander is untouched.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let bystander = dir.path().join("other.apature-export.tmp.jpg");
        std::fs::write(&bystander, b"do not touch").unwrap();
        let out = dir.path().join("other.jpg");
        export(
            &item_for(&src),
            &Iptc::default(),
            &Settings::default(),
            &out,
        )
        .unwrap();
        assert_eq!(std::fs::read(&bystander).unwrap(), b"do not touch");
    }

    #[test]
    fn parallel_exports_to_the_same_output_do_not_corrupt_each_other() {
        // Finding #1: parallel jobs to the same output shared one temp
        // file. Now exactly one wins; the rest are refused, and the file
        // left behind is a whole, decodable export.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let out = dir.path().join("same.jpg");
        let results: Vec<_> = std::thread::scope(|s| {
            (0..4)
                .map(|_| {
                    s.spawn(|| {
                        export(
                            &item_for(&src),
                            &Iptc::default(),
                            &Settings::default(),
                            &out,
                        )
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        let ok = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, 1, "exactly one export wins: {results:?}");
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| matches!(r, Err(ExportError::Exists(_)))),
            "losers are refused, not corrupted: {results:?}"
        );
        let back = decode_jpeg(&std::fs::read(&out).unwrap(), None).unwrap();
        assert_eq!((back.width, back.height), (400, 200));
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("apature-export.tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn a_caption_too_long_for_one_segment_fails_instead_of_corrupting() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("long.jpg");
        let img = Rgb {
            width: 64,
            height: 32,
            data: vec![128; 64 * 32 * 3],
        };
        std::fs::write(
            &src,
            apature_preview::decode::encode_jpeg(&img, 85).unwrap(),
        )
        .unwrap();
        let mut iptc = sample_iptc();
        iptc.description = Some("Long caption test.".repeat(4000)); // 72 KB
        let out = dir.path().join("out/long.jpg");
        let r = export(&item_for(&src), &iptc, &Settings::default(), &out);
        assert!(matches!(r, Err(ExportError::SegmentTooLarge(_))), "{r:?}");
        assert!(!out.exists(), "no corrupt file is left behind");
    }

    #[test]
    fn splicing_never_indexes_past_a_short_or_lying_header() {
        let seg = vec![0xFF, 0xE1, 0x00, 0x02];
        // Shorter than the six bytes an APP0 header needs.
        assert_eq!(
            splice_after_app0(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00], std::slice::from_ref(&seg)),
            vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x02, 0xFF, 0xE0, 0x00]
        );
        // An APP0 whose length claims more than the file holds.
        let lying = [0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF, 0x00, 0x01];
        let out = splice_after_app0(&lying, &[seg]);
        assert_eq!(&out[..2], &[0xFF, 0xD8]);
        assert_eq!(out.len(), lying.len() + 4);
        // Nothing at all: no panic.
        assert_eq!(splice_after_app0(&[], &[]), Vec::<u8>::new());
    }

    #[test]
    fn raw_decode_temp_names_never_repeat() {
        let a = raw_tmp_name(Path::new("/a/X.CR2"));
        let b = raw_tmp_name(Path::new("/b/X.NEF"));
        assert_ne!(a, b);
        assert!(a.ends_with("-X.jpg") && b.ends_with("-X.jpg"), "{a} {b}");
    }

    fn png_chunk_data<'a>(png: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        let mut at = 8;
        while at + 12 <= png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().ok()?) as usize;
            let ty = png.get(at + 4..at + 8)?;
            if ty == kind {
                return png.get(at + 8..at + 8 + len);
            }
            at += 12 + len;
        }
        None
    }

    #[test]
    fn a_16_bit_tiff_export_keeps_16_bits() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("deep.tif");
        let img = image::ImageBuffer::<image::Rgb<u16>, Vec<u16>>::from_fn(64, 32, |x, y| {
            image::Rgb([x as u16 * 900, y as u16 * 1500, 60_000])
        });
        image::DynamicImage::ImageRgb16(img).save(&src).unwrap();
        let out = dir.path().join("out/deep.tif");
        let o = export(
            &item_of_kind(&src, Kind::Tiff),
            &Iptc::default(),
            &Settings {
                long_side: 0,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        assert_eq!((o.width, o.height), (64, 32));
        let back = image::open(&out).unwrap();
        assert_eq!(
            back.color(),
            image::ColorType::Rgb16,
            "16-bit depth must survive the export"
        );
        assert_eq!(back.to_rgb16().get_pixel(1, 1).0[1], 1500);
    }

    #[test]
    fn a_png_with_alpha_keeps_its_alpha_channel() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("alpha.png");
        let img = image::RgbaImage::from_fn(10, 8, |x, _| {
            image::Rgba([200, 100, 50, if x == 0 { 0 } else { 255 }])
        });
        image::DynamicImage::ImageRgba8(img).save(&src).unwrap();
        let out = dir.path().join("out/alpha.png");
        export(
            &item_of_kind(&src, Kind::Png),
            &Iptc::default(),
            &Settings {
                long_side: 0,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        let back = image::open(&out).unwrap();
        assert!(
            matches!(back, image::DynamicImage::ImageRgba8(_)),
            "the alpha channel must still be there"
        );
        let rgba = back.to_rgba8();
        assert_eq!(rgba.get_pixel(0, 0).0[3], 0);
        assert_eq!(rgba.get_pixel(1, 0).0[3], 255);
    }

    #[test]
    fn a_png_export_carries_readable_exif_and_xmp() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tagged.png");
        image::RgbImage::from_pixel(20, 10, image::Rgb([1, 2, 3]))
            .save(&src)
            .unwrap();
        let out = dir.path().join("out/tagged.png");
        export(
            &item_of_kind(&src, Kind::Png),
            &sample_iptc(),
            &Settings {
                long_side: 0,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let exif = png_chunk_data(&bytes, b"eXIf").expect("eXIf chunk");
        assert!(
            exif.starts_with(b"II*\0") || exif.starts_with(b"MM\0*"),
            "eXIf payload is a TIFF block"
        );
        let summary = apature_metadata::exif::from_bytes(exif).expect("readable EXIF block");
        assert_eq!((summary.orientation), 1);
        let itxt = png_chunk_data(&bytes, b"iTXt").expect("iTXt XMP chunk");
        let text = std::str::from_utf8(itxt).unwrap();
        assert!(text.starts_with("XML:com.adobe.xmp\0"));
        assert!(
            text.contains("A caption."),
            "the IPTC text is carried inside the XMP packet"
        );
    }

    #[test]
    fn a_tiff_export_carries_readable_exif_xmp_and_iptc_tags() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tagged.tif");
        image::RgbImage::from_pixel(20, 10, image::Rgb([1, 2, 3]))
            .save(&src)
            .unwrap();
        let out = dir.path().join("out/tagged.tif");
        export(
            &item_of_kind(&src, Kind::Tiff),
            &sample_iptc(),
            &Settings {
                long_side: 0,
                ..Default::default()
            },
            &out,
        )
        .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        let exif_ptr = decoder
            .find_tag(tiff::tags::Tag::ExifDirectory)
            .unwrap()
            .expect("EXIF IFD pointer tag")
            .into_ifd_pointer()
            .unwrap();
        let xmp = decoder
            .get_tag_u8_vec(tiff::tags::Tag::Unknown(700))
            .unwrap();
        let xmp = String::from_utf8(xmp).unwrap();
        assert!(xmp.contains("A caption."));
        let iim = decoder
            .get_tag_u8_vec(tiff::tags::Tag::Unknown(33723))
            .unwrap();
        assert!(iim.starts_with(&[0x1c, 1, 90]), "raw IIM datasets");
        let dir = decoder.read_directory(exif_ptr).unwrap();
        let software = decoder
            .read_directory_tags(&dir)
            .find_tag(tiff::tags::Tag::Software)
            .unwrap();
        assert!(software.is_some(), "the EXIF directory is readable");
    }

    #[test]
    fn self_overwrite_is_refused_for_source_variants_and_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("DSC_0001.jpg");
        half_and_half(&src);
        let original = std::fs::read(&src).unwrap();

        let raw = dir.path().join("DSC_0001.NEF");
        std::fs::write(&raw, b"raw-bytes").unwrap();

        let mut item = PhotoItem {
            id: 0,
            stem: "DSC_0001".into(),
            primary: Variant {
                path: raw.clone(),
                kind: Kind::Raw,
                size: Some(9),
                modified: None,
            },
            secondary: vec![Variant {
                path: src.clone(),
                kind: Kind::Jpeg,
                size: Some(original.len() as u64),
                modified: None,
            }],
        };
        let sidecar = item.sidecar_path();
        std::fs::write(&sidecar, b"<xmp/>").unwrap();

        for overwrite in [false, true] {
            let settings = Settings {
                overwrite,
                ..Default::default()
            };
            // Primary (RAW), secondary variant (JPEG), and sidecar are all refused.
            assert!(matches!(
                export(&item, &Iptc::default(), &settings, &raw),
                Err(ExportError::SelfOverwrite(_))
            ));
            assert!(matches!(
                export(&item, &Iptc::default(), &settings, &src),
                Err(ExportError::SelfOverwrite(_))
            ));
            assert!(matches!(
                export(&item, &Iptc::default(), &settings, &sidecar),
                Err(ExportError::SelfOverwrite(_))
            ));
        }

        // Canonical-equivalent path via a non-existent subdir + `..` is refused too.
        let dotdot = dir.path().join("nope").join("..").join("DSC_0001.jpg");
        assert!(matches!(
            export(
                &item,
                &Iptc::default(),
                &Settings {
                    overwrite: true,
                    ..Default::default()
                },
                &dotdot,
            ),
            Err(ExportError::SelfOverwrite(_))
        ));

        #[cfg(unix)]
        {
            let link = dir.path().join("alias.jpg");
            std::os::unix::fs::symlink(&src, &link).unwrap();
            assert!(matches!(
                export(
                    &item,
                    &Iptc::default(),
                    &Settings {
                        overwrite: true,
                        ..Default::default()
                    },
                    &link,
                ),
                Err(ExportError::SelfOverwrite(_))
            ));
        }

        // Plain single-JPEG item onto itself is refused, and bytes are untouched.
        item = item_for(&src);
        assert!(matches!(
            export(
                &item,
                &Iptc::default(),
                &Settings {
                    overwrite: true,
                    ..Default::default()
                },
                &src,
            ),
            Err(ExportError::SelfOverwrite(_))
        ));
        assert_eq!(std::fs::read(&src).unwrap(), original);
        assert_eq!(std::fs::read(&raw).unwrap(), b"raw-bytes");
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"<xmp/>");

        // Raster (PNG) export onto itself is refused both via export() and export_raster().
        let png = dir.path().join("shot.png");
        image::RgbImage::from_pixel(16, 16, image::Rgb([10, 20, 30]))
            .save(&png)
            .unwrap();
        let png_bytes = std::fs::read(&png).unwrap();
        let png_item = item_of_kind(&png, Kind::Png);
        let overwrite_settings = Settings {
            long_side: 0,
            overwrite: true,
            ..Default::default()
        };
        assert!(matches!(
            export(&png_item, &Iptc::default(), &overwrite_settings, &png),
            Err(ExportError::SelfOverwrite(_))
        ));
        assert!(matches!(
            export_raster(
                &png_item,
                &Iptc::default(),
                &overwrite_settings,
                RasterFormat::Png,
                &png,
                std::time::Instant::now(),
            ),
            Err(ExportError::SelfOverwrite(_))
        ));
        assert_eq!(std::fs::read(&png).unwrap(), png_bytes);
    }
}
