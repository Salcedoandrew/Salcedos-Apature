//! Manual performance probe for folder-open metadata reads.
//! Run: cargo test -p apature-metadata --test perf_probe -- --ignored --nocapture

use std::fs;
use std::time::Instant;

fn tiff_with_exif() -> Vec<u8> {
    // Little-endian TIFF: IFD0 (Make, Model, Orientation, ExifIFD ptr),
    // Exif IFD (DateTimeOriginal, ISO), string data after the IFDs.
    let mut t = Vec::new();
    let u16le = |t: &mut Vec<u8>, v: u16| t.extend_from_slice(&v.to_le_bytes());
    let u32le = |t: &mut Vec<u8>, v: u32| t.extend_from_slice(&v.to_le_bytes());
    t.extend_from_slice(b"II");
    u16le(&mut t, 42);
    u32le(&mut t, 8); // IFD0 at 8
                      // IFD0: 4 entries, 2 + 4*12 + 4 = 54 bytes -> ends at 62
    u16le(&mut t, 4);
    let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: u32| {
        u16le(t, tag);
        u16le(t, typ);
        u32le(t, count);
        u32le(t, val);
    };
    entry(&mut t, 0x010F, 2, 9, 62); // Make -> offset 62 "FUJIFILM\0"
    entry(&mut t, 0x0110, 2, 7, 71); // Model -> offset 71 "X-T30\0" + pad
    entry(&mut t, 0x0112, 3, 1, 1); // Orientation inline
    entry(&mut t, 0x8769, 4, 1, 80); // Exif IFD at 80
    u32le(&mut t, 0);
    t.extend_from_slice(b"FUJIFILM\0"); // 62..71
    t.extend_from_slice(b"X-T30\0\0\0"); // 71..79 (count 7 incl NUL; one pad byte)
    t.push(0); // 79 -> pad to 80
               // Exif IFD at 80: 2 entries -> 2 + 24 + 4 = 30 bytes, ends 110
    u16le(&mut t, 2);
    entry(&mut t, 0x9003, 2, 20, 110); // DateTimeOriginal at 110
    entry(&mut t, 0x8827, 3, 1, 200); // ISO inline
    u32le(&mut t, 0);
    t.extend_from_slice(b"2026:11:24 10:00:00\0"); // 110..130
    t
}

fn jpeg_with_exif_and_xmp(pad_to: usize) -> Vec<u8> {
    let mut j = vec![0xFF, 0xD8];
    let tiff = tiff_with_exif();
    let mut app1 = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    j.extend_from_slice(&[0xFF, 0xE1]);
    j.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    j.extend_from_slice(&app1);
    let xmp = b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"4\"/></rdf:RDF></x:xmpmeta>";
    j.extend_from_slice(&[0xFF, 0xE1]);
    j.extend_from_slice(&((xmp.len() + 2) as u16).to_be_bytes());
    j.extend_from_slice(xmp);
    j.extend_from_slice(&[0xFF, 0xDA]); // SOS
    j.resize(pad_to, 0xAB);
    j
}

fn raf_with_jpeg(jpeg: &[u8], pad_to: usize) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend_from_slice(b"FUJIFILMCCD-RAW ");
    r.resize(84, 0);
    r.extend_from_slice(&512u32.to_be_bytes()); // jpeg offset
    r.extend_from_slice(&(jpeg.len() as u32).to_be_bytes()); // jpeg len
    r.resize(512, 0);
    r.extend_from_slice(jpeg);
    r.resize(pad_to, 0xCD);
    r
}

fn read_bytes() -> u64 {
    fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("read_bytes:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

#[test]
#[ignore]
fn folder_open_metadata_reads() {
    let dir = tempfile::tempdir().unwrap();
    let pairs = 120;
    let jpg = jpeg_with_exif_and_xmp(15_000_000);
    let raf = raf_with_jpeg(&jpg, 25_000_000);
    for i in 0..pairs {
        fs::write(dir.path().join(format!("DSCF{i:04}.RAF")), &raf).unwrap();
        fs::write(dir.path().join(format!("DSCF{i:04}.JPG")), &jpg).unwrap();
    }
    // Warm the page cache the way a second open would; still counts bytes
    // the process asks the kernel for via read_bytes deltas on cold-ish data.
    let before = read_bytes();
    let t0 = Instant::now();
    let mut exif_ok = 0;
    let mut xmp_ok = 0;
    for i in 0..pairs {
        let e = apature_metadata::exif::read(&dir.path().join(format!("DSCF{i:04}.RAF"))).unwrap();
        if e.date_time_original.is_some() {
            exif_ok += 1;
        }
        let m = apature_metadata::xmp::read_embedded(&dir.path().join(format!("DSCF{i:04}.JPG")))
            .unwrap();
        if m.and_then(|m| m.rating) == Some(4) {
            xmp_ok += 1;
        }
    }
    let dt = t0.elapsed();
    let read = read_bytes() - before;
    println!(
        "pairs={pairs} exif_ok={exif_ok} xmp_ok={xmp_ok} time={dt:?} kernel_read_bytes={read} ({:.1} MB)",
        read as f64 / 1e6
    );
    assert_eq!(exif_ok, pairs);
    assert_eq!(xmp_ok, pairs);
}
