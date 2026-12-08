//! Writing EXIF for exported JPEGs. Two cases:
//!
//! * the source JPEG had an Exif APP1: it is copied and only the fields the
//!   export changed are patched in place (Orientation → 1 because the pixels
//!   are now upright, PixelX/YDimension → the new size);
//! * the source was a RAW whose embedded preview has no EXIF: a minimal
//!   block is built from the [`ExifSummary`] so the desk still sees the
//!   camera, lens, capture time and exposure.

use apature_core::tiff::{tag, Tiff};

use crate::ExifSummary;

const T_BYTE: u16 = 1;
const T_ASCII: u16 = 2;
const T_SHORT: u16 = 3;
const T_LONG: u16 = 4;
const T_RATIONAL: u16 = 5;
const T_UNDEFINED: u16 = 7;

const EXIF_IFD: u16 = 0x8769;
const PIXEL_X: u16 = 0xA002;
const PIXEL_Y: u16 = 0xA003;

struct E {
    tag: u16,
    typ: u16,
    count: u32,
    data: Vec<u8>,
}

fn ascii(tag: u16, s: &str) -> E {
    let mut data = s.as_bytes().to_vec();
    data.push(0);
    E {
        tag,
        typ: T_ASCII,
        count: data.len() as u32,
        data,
    }
}
fn short(tag: u16, v: u16) -> E {
    E {
        tag,
        typ: T_SHORT,
        count: 1,
        data: v.to_le_bytes().to_vec(),
    }
}
fn long(tag: u16, v: u32) -> E {
    E {
        tag,
        typ: T_LONG,
        count: 1,
        data: v.to_le_bytes().to_vec(),
    }
}
fn rational(tag: u16, n: u32, d: u32) -> E {
    let mut data = n.to_le_bytes().to_vec();
    data.extend_from_slice(&d.to_le_bytes());
    E {
        tag,
        typ: T_RATIONAL,
        count: 1,
        data,
    }
}
fn undefined(tag: u16, bytes: &[u8]) -> E {
    E {
        tag,
        typ: T_UNDEFINED,
        count: bytes.len() as u32,
        data: bytes.to_vec(),
    }
}

/// Size of an IFD with its out-of-line values.
fn ifd_size(entries: &[E]) -> usize {
    2 + entries.len() * 12
        + 4
        + entries
            .iter()
            .filter(|e| e.data.len() > 4)
            .map(|e| (e.data.len() + 1) & !1)
            .sum::<usize>()
}

/// Append an IFD at the current end of `buf` (little-endian).
fn write_ifd(buf: &mut Vec<u8>, mut entries: Vec<E>, next: u32) {
    entries.sort_by_key(|e| e.tag);
    let base = buf.len();
    let mut data_at = base + 2 + entries.len() * 12 + 4;
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut tail: Vec<u8> = Vec::new();
    for e in &entries {
        buf.extend_from_slice(&e.tag.to_le_bytes());
        buf.extend_from_slice(&e.typ.to_le_bytes());
        buf.extend_from_slice(&e.count.to_le_bytes());
        if e.data.len() <= 4 {
            let mut v = [0u8; 4];
            v[..e.data.len()].copy_from_slice(&e.data);
            buf.extend_from_slice(&v);
        } else {
            buf.extend_from_slice(&(data_at as u32).to_le_bytes());
            tail.extend_from_slice(&e.data);
            if e.data.len() % 2 == 1 {
                tail.push(0);
            }
            data_at += (e.data.len() + 1) & !1;
        }
    }
    buf.extend_from_slice(&next.to_le_bytes());
    buf.extend_from_slice(&tail);
}

fn to_rational(v: f64) -> (u32, u32) {
    if v <= 0.0 {
        return (0, 1);
    }
    let d = if v < 10.0 { 1000 } else { 10 };
    ((v * d as f64).round() as u32, d)
}

/// A TIFF block (no "Exif\0\0" prefix) with IFD0 and an Exif IFD built from
/// `s`, sized `width`×`height`, upright.
pub fn minimal(
    s: &ExifSummary,
    width: u32,
    height: u32,
    artist: Option<&str>,
    copyright: Option<&str>,
) -> Vec<u8> {
    minimal_oriented(s, width, height, artist, copyright, 1)
}

/// [`minimal`] for pixels that are not upright (a RAW's embedded preview):
/// Orientation says how to turn them.
pub fn minimal_oriented(
    s: &ExifSummary,
    width: u32,
    height: u32,
    artist: Option<&str>,
    copyright: Option<&str>,
    orientation: u16,
) -> Vec<u8> {
    let mut ifd0 = vec![
        short(tag::ORIENTATION, orientation.clamp(1, 8)),
        ascii(0x0131, "Apature"),
        short(0x0213, 1), // YCbCrPositioning centered
        rational(0x011A, 72, 1),
        rational(0x011B, 72, 1),
        short(0x0128, 2),
    ];
    if let Some(v) = &s.make {
        ifd0.push(ascii(tag::MAKE, v));
    }
    if let Some(v) = &s.model {
        ifd0.push(ascii(tag::MODEL, v));
    }
    if let Some(v) = &s.date_time_original {
        ifd0.push(ascii(0x0132, v));
    }
    if let Some(a) = artist.filter(|a| !a.is_empty()) {
        ifd0.push(ascii(0x013B, a));
    }
    if let Some(c) = copyright.filter(|c| !c.is_empty()) {
        ifd0.push(ascii(0x8298, c));
    }
    let mut exif = vec![
        undefined(0x9000, b"0232"),
        undefined(0x9101, &[1, 2, 3, 0]), // ComponentsConfiguration YCbCr
        short(0xA001, 1),                 // sRGB
        long(PIXEL_X, width),
        long(PIXEL_Y, height),
        undefined(0xA000, b"0100"),
    ];
    if let Some((n, d)) = s.exposure_time {
        exif.push(rational(0x829A, n, d));
    }
    if let Some(f) = s.f_number {
        let (n, d) = to_rational(f);
        exif.push(rational(0x829D, n, d));
    }
    if let Some(iso) = s.iso {
        exif.push(short(0x8827, iso.min(65535) as u16));
    }
    if let Some(v) = &s.date_time_original {
        exif.push(ascii(0x9003, v));
        exif.push(ascii(0x9004, v));
    }
    if let Some(mm) = s.focal_length_mm {
        let (n, d) = to_rational(mm);
        exif.push(rational(0x920A, n, d));
    }
    if let Some(l) = &s.lens {
        exif.push(ascii(0xA434, l));
    }
    let exif_off = 8 + ifd_size(&ifd0) + 12; // + the pointer entry itself
    ifd0.push(long(EXIF_IFD, exif_off as u32));
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"II\x2A\x00\x08\x00\x00\x00");
    write_ifd(&mut buf, ifd0, 0);
    debug_assert_eq!(buf.len(), exif_off);
    write_ifd(&mut buf, exif, 0);
    buf
}

/// Patch a copied EXIF block so it describes the exported pixels:
/// Orientation becomes 1 and the Exif IFD's PixelX/YDimension the new size
/// (only when those tags exist; nothing is added). Returns false when the
/// block could not be parsed, in which case it is left untouched.
/// A TIFF block holding only IFD0's Orientation.
pub fn orientation_only(orientation: u16) -> Vec<u8> {
    let mut buf = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
    write_ifd(
        &mut buf,
        vec![short(tag::ORIENTATION, orientation.clamp(1, 8))],
        0,
    );
    buf
}

/// Write one inline IFD value in the block's own byte order. Orientation is
/// met in the wild as BYTE, SHORT and LONG; a type we don't understand is
/// refused rather than written at the wrong width.
fn write_inline_value(block: &mut [u8], pos: usize, typ: u16, v: u32, little: bool) -> bool {
    let bytes: Vec<u8> = match typ {
        T_BYTE => vec![v.min(u8::MAX as u32) as u8],
        T_SHORT => {
            let v = v.min(u16::MAX as u32) as u16;
            if little {
                v.to_le_bytes().to_vec()
            } else {
                v.to_be_bytes().to_vec()
            }
        }
        T_LONG => {
            if little {
                v.to_le_bytes().to_vec()
            } else {
                v.to_be_bytes().to_vec()
            }
        }
        _ => return false,
    };
    match block.get_mut(pos..pos + bytes.len()) {
        Some(s) => {
            s.copy_from_slice(&bytes);
            true
        }
        None => false,
    }
}

/// Set IFD0's Orientation in a copied block in place. False when the block
/// can't be parsed or has no one-value BYTE/SHORT/LONG Orientation to set.
pub fn set_orientation(block: &mut [u8], orientation: u16) -> bool {
    let little = block.starts_with(b"II");
    let entry = {
        let Ok((t, first)) = Tiff::parse(block) else {
            return false;
        };
        let Ok(ifd0) = t.read_ifd(first) else {
            return false;
        };
        match ifd0.get(tag::ORIENTATION) {
            Some(e) if e.count == 1 && matches!(e.typ, T_BYTE | T_SHORT | T_LONG) => *e,
            _ => return false,
        }
    };
    write_inline_value(
        block,
        entry.pos,
        entry.typ,
        orientation.clamp(1, 8) as u32,
        little,
    )
}

pub fn patch_for_export(block: &mut [u8], width: u32, height: u32) -> bool {
    let little = block.starts_with(b"II");
    let mut writes: Vec<(usize, u16, u32)> = Vec::new();
    {
        let Ok((t, first)) = Tiff::parse(block) else {
            return false;
        };
        let Ok(ifd0) = t.read_ifd(first) else {
            return false;
        };
        if let Some(e) = ifd0.get(tag::ORIENTATION) {
            // The pixels are upright now, so a block whose Orientation we
            // cannot reset must not be copied as-is: say so and let the
            // caller write a clean block instead of exporting a photo that
            // viewers will turn again.
            if e.count == 1 && matches!(e.typ, T_BYTE | T_SHORT | T_LONG) {
                writes.push((e.pos, e.typ, 1));
            } else {
                return false;
            }
        }
        if let Some(p) = ifd0.get(EXIF_IFD).and_then(|e| t.uint(e, 0)) {
            if let Ok(exif) = t.read_ifd(p as u32) {
                for (tg, v) in [(PIXEL_X, width), (PIXEL_Y, height)] {
                    if let Some(e) = exif.get(tg) {
                        if (e.typ == T_SHORT || e.typ == T_LONG) && e.count == 1 {
                            writes.push((e.pos, e.typ, v));
                        }
                    }
                }
            }
        }
    }
    let mut ok = true;
    for (pos, typ, v) in writes {
        ok &= write_inline_value(block, pos, typ, v, little);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exif;

    fn summary() -> ExifSummary {
        ExifSummary {
            make: Some("NIKON CORPORATION".into()),
            model: Some("NIKON Z 6_2".into()),
            lens: Some("NIKKOR Z 24-70mm f/2.8 S".into()),
            date_time_original: Some("2026:10:06 14:03:11".into()),
            orientation: 1,
            exposure_time: Some((1, 640)),
            f_number: Some(2.8),
            iso: Some(400),
            focal_length_mm: Some(70.0),
            ..Default::default()
        }
    }

    #[test]
    fn minimal_block_reads_back_with_our_own_reader() {
        let block = minimal(&summary(), 2048, 1365, Some("Caleb"), Some("© 2026"));
        let back = exif::from_bytes(&block).expect("parses");
        assert_eq!(back.model.as_deref(), Some("NIKON Z 6_2"));
        assert_eq!(
            back.date_time_original.as_deref(),
            Some("2026:10:06 14:03:11")
        );
        assert_eq!(back.exposure_time, Some((1, 640)));
        assert_eq!(back.f_number, Some(2.8));
        assert_eq!(back.iso, Some(400));
        assert_eq!(back.focal_length_mm, Some(70.0));
        assert_eq!(back.lens.as_deref(), Some("NIKKOR Z 24-70mm f/2.8 S"));
        assert_eq!(back.orientation, 1);
        // Pixel dimensions live in the Exif IFD and are readable by the walker.
        let (t, first) = Tiff::parse(&block).unwrap();
        let ifd0 = t.read_ifd(first).unwrap();
        let p = t.uint(ifd0.get(EXIF_IFD).unwrap(), 0).unwrap() as u32;
        let ex = t.read_ifd(p).unwrap();
        assert_eq!(t.uint(ex.get(PIXEL_X).unwrap(), 0), Some(2048));
        assert_eq!(t.uint(ex.get(PIXEL_Y).unwrap(), 0), Some(1365));
    }

    /// A hand-built big-endian ("MM") block, the shape a camera writes:
    /// IFD0 { Make (data at 50), Orientation 6, ExifIFD → 56 }, and an
    /// Exif IFD { PixelXDimension 6000, PixelYDimension 4000 }.
    fn be_block() -> Vec<u8> {
        let mut b = b"MM\0\x2A".to_vec();
        b.extend_from_slice(&8u32.to_be_bytes());
        b.extend_from_slice(&3u16.to_be_bytes());
        let entry = |b: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: [u8; 4]| {
            b.extend_from_slice(&tag.to_be_bytes());
            b.extend_from_slice(&typ.to_be_bytes());
            b.extend_from_slice(&count.to_be_bytes());
            b.extend_from_slice(&val);
        };
        entry(&mut b, tag::MAKE, 2, 6, 50u32.to_be_bytes());
        entry(&mut b, tag::ORIENTATION, 3, 1, [0, 6, 0, 0]);
        entry(&mut b, EXIF_IFD, 4, 1, 56u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(b.len(), 50);
        b.extend_from_slice(b"Canon\0");
        assert_eq!(b.len(), 56);
        b.extend_from_slice(&2u16.to_be_bytes());
        entry(&mut b, PIXEL_X, 4, 1, 6000u32.to_be_bytes());
        entry(&mut b, PIXEL_Y, 4, 1, 4000u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b
    }

    #[test]
    fn patch_a_big_endian_block_touches_only_the_patched_fields() {
        let mut block = be_block();
        let before = block.clone();
        // The fixture parses and says what was built into it.
        let s = exif::from_bytes(&block).expect("fixture parses");
        assert_eq!(s.make.as_deref(), Some("Canon"));
        assert_eq!(s.orientation, 6);

        assert!(patch_for_export(&mut block, 1365, 2048));

        let s = exif::from_bytes(&block).expect("still parses");
        assert_eq!(s.orientation, 1);
        let (t, first) = Tiff::parse(&block).unwrap();
        let ifd0 = t.read_ifd(first).unwrap();
        let p = t.uint(ifd0.get(EXIF_IFD).unwrap(), 0).unwrap() as u32;
        let ex = t.read_ifd(p).unwrap();
        assert_eq!(t.uint(ex.get(PIXEL_X).unwrap(), 0), Some(1365));
        assert_eq!(t.uint(ex.get(PIXEL_Y).unwrap(), 0), Some(2048));
        // Only the three patched value fields may differ: Orientation's
        // SHORT at 30..32, PixelXDimension at 66..70, PixelYDimension at
        // 78..82. Every other byte is untouched.
        let patched = [30..32, 66..70, 78..82];
        for (i, (a, b)) in before.iter().zip(&block).enumerate() {
            if !patched.iter().any(|r| r.contains(&i)) {
                assert_eq!(a, b, "byte {i} changed");
            }
        }
    }

    #[test]
    fn patch_resets_orientation_and_dimensions() {
        let mut block = minimal(&summary(), 6000, 4000, None, None);
        // Pretend the camera said "rotate 90°".
        {
            let (t, first) = Tiff::parse(&block).unwrap();
            let pos = t
                .read_ifd(first)
                .unwrap()
                .get(tag::ORIENTATION)
                .unwrap()
                .pos;
            block[pos..pos + 2].copy_from_slice(&6u16.to_le_bytes());
        }
        assert_eq!(exif::from_bytes(&block).unwrap().orientation, 6);
        assert!(patch_for_export(&mut block, 1365, 2048));
        assert_eq!(exif::from_bytes(&block).unwrap().orientation, 1);
        let (t, first) = Tiff::parse(&block).unwrap();
        let ifd0 = t.read_ifd(first).unwrap();
        let p = t.uint(ifd0.get(EXIF_IFD).unwrap(), 0).unwrap() as u32;
        let ex = t.read_ifd(p).unwrap();
        assert_eq!(t.uint(ex.get(PIXEL_X).unwrap(), 0), Some(1365));
        assert_eq!(t.uint(ex.get(PIXEL_Y).unwrap(), 0), Some(2048));
        assert!(!patch_for_export(&mut [0u8; 4], 1, 1), "garbage is refused");
    }

    /// A big-endian ("MM") EXIF block as cameras such as Nikon and Canon
    /// RAWs write it: IFD0 then the Exif IFD, values after both.
    fn big_endian_block() -> Vec<u8> {
        type Ent = (u16, u16, u32, Vec<u8>);
        let ascii = |s: &str| [s.as_bytes(), b"\0"].concat();
        let ratl = |n: u32, d: u32| [n.to_be_bytes(), d.to_be_bytes()].concat();
        let model = ascii("NIKON D850");
        let date = ascii("2026:10:06 14:03:11");
        let mut ifd0: Vec<Ent> = vec![
            (0x0110, 2, model.len() as u32, model),
            (tag::ORIENTATION, T_SHORT, 1, 6u16.to_be_bytes().to_vec()),
            (EXIF_IFD, T_LONG, 1, vec![]), // offset filled in below
        ];
        let exif: Vec<Ent> = vec![
            (0x829A, 5, 1, ratl(1, 250)),
            (0x829D, 5, 1, ratl(28, 10)),
            (0x8827, T_SHORT, 1, 800u16.to_be_bytes().to_vec()),
            (0x9003, 2, date.len() as u32, date),
            (PIXEL_X, T_LONG, 1, 6000u32.to_be_bytes().to_vec()),
            (PIXEL_Y, T_SHORT, 1, 4000u16.to_be_bytes().to_vec()),
        ];
        let ifd_len = |n: usize| 2 + n * 12 + 4;
        let exif_at = 8 + ifd_len(ifd0.len());
        ifd0[2].3 = (exif_at as u32).to_be_bytes().to_vec();
        let mut data_at = exif_at + ifd_len(exif.len());
        let mut out = b"MM\0\x2a\0\0\0\x08".to_vec();
        let mut data = Vec::new();
        for ents in [&ifd0, &exif] {
            out.extend_from_slice(&(ents.len() as u16).to_be_bytes());
            for (tg, ty, n, v) in ents.iter() {
                out.extend_from_slice(&tg.to_be_bytes());
                out.extend_from_slice(&ty.to_be_bytes());
                out.extend_from_slice(&n.to_be_bytes());
                if v.len() <= 4 {
                    let mut inline = v.clone();
                    inline.resize(4, 0);
                    out.extend_from_slice(&inline);
                } else {
                    out.extend_from_slice(&(data_at as u32).to_be_bytes());
                    data.extend_from_slice(v);
                    data_at += v.len();
                }
            }
            out.extend_from_slice(&0u32.to_be_bytes());
        }
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn big_endian_exif_reads_and_patches() {
        let mut block = big_endian_block();
        let back = exif::from_bytes(&block).expect("parses");
        assert_eq!(back.model.as_deref(), Some("NIKON D850"));
        assert_eq!(
            back.date_time_original.as_deref(),
            Some("2026:10:06 14:03:11")
        );
        assert_eq!(back.exposure_time, Some((1, 250)));
        assert_eq!(back.f_number, Some(2.8));
        assert_eq!(back.iso, Some(800));
        assert_eq!(back.orientation, 6);

        assert!(patch_for_export(&mut block, 2048, 1365));
        assert!(block.starts_with(b"MM"), "stays big-endian");
        let back = exif::from_bytes(&block).unwrap();
        assert_eq!(back.orientation, 1);
        assert_eq!(
            back.model.as_deref(),
            Some("NIKON D850"),
            "the rest is untouched"
        );
        let (t, first) = Tiff::parse(&block).unwrap();
        let p = t
            .uint(t.read_ifd(first).unwrap().get(EXIF_IFD).unwrap(), 0)
            .unwrap() as u32;
        let ex = t.read_ifd(p).unwrap();
        assert_eq!(t.uint(ex.get(PIXEL_X).unwrap(), 0), Some(2048));
        assert_eq!(t.uint(ex.get(PIXEL_Y).unwrap(), 0), Some(1365));

        assert!(set_orientation(&mut block, 8));
        assert_eq!(exif::from_bytes(&block).unwrap().orientation, 8);
    }

    #[test]
    fn orientation_is_patched_whatever_integer_width_it_uses() {
        // Cameras (and some editors) store Orientation as a BYTE or a LONG,
        // not only as a SHORT. Refusing those made the export keep the old
        // turn, so a photo that had been made upright was displayed sideways.
        use apature_core::tiff::testutil::build_le;
        for typ in [T_BYTE, T_SHORT, T_LONG] {
            let mut block = build_le(&[(tag::ORIENTATION, typ, 1, 6u32.to_le_bytes())], b"", 0);
            assert_eq!(
                exif::from_bytes(&block).unwrap().orientation,
                6,
                "fixture type {typ}"
            );
            assert!(set_orientation(&mut block, 8), "set type {typ}");
            assert_eq!(exif::from_bytes(&block).unwrap().orientation, 8);
            assert!(patch_for_export(&mut block, 100, 50), "patch type {typ}");
            assert_eq!(exif::from_bytes(&block).unwrap().orientation, 1);
        }
    }

    #[test]
    fn a_patch_that_cannot_reset_orientation_is_reported() {
        // SLONG is not an Orientation type we can safely rewrite. Reporting
        // false is what lets the caller fall back to a clean minimal block
        // instead of shipping an upright image that still says "turn 6".
        use apature_core::tiff::testutil::build_le;
        let mut block = build_le(&[(tag::ORIENTATION, 9, 1, 6u32.to_le_bytes())], b"", 0);
        assert!(!patch_for_export(&mut block, 100, 50));
        assert!(!set_orientation(&mut block, 1));
    }
}
