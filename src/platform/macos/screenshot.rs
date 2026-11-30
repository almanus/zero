//! Screenshot: converts a captured CVPixelBuffer to RGB on the CPU (BT.709, same range rule
//! as the shader) and writes an uncompressed-deflate PNG. Runs off the render thread.
use super::capture::{FOURCC_2VUY, FOURCC_420F, FOURCC_420V, FOURCC_BGRA, FOURCC_YUVS, Frame};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use std::path::{Path, PathBuf};

fn ycc(y: u8, cb: u8, cr: u8, full: bool) -> [u8; 3] {
    let (y, cb, cr) = if full {
        (y as f32 / 255.0, cb as f32 / 255.0 - 0.501_960_8, cr as f32 / 255.0 - 0.501_960_8)
    } else {
        ((y as f32 - 16.0) / 219.0, (cb as f32 - 128.0) / 224.0, (cr as f32 - 128.0) / 224.0)
    };
    let r = y + 1.5748 * cr;
    let g = y - 0.187_324_3 * cb - 0.468_124_3 * cr;
    let b = y + 1.8556 * cb;
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    [q(r), q(g), q(b)]
}

/// RGB8 pixels of the frame. `full_range`: None = auto (full only for '420f').
pub fn to_rgb(frame: &Frame, full_range: Option<bool>) -> Option<(u32, u32, Vec<u8>)> {
    let pb = &*frame.pixbuf;
    // SAFETY: balanced read-only lock; all reads stay within stride * height of each plane.
    unsafe {
        if CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let fmt = CVPixelBufferGetPixelFormatType(pb);
        let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb));
        let full = full_range.unwrap_or(fmt == FOURCC_420F);
        let mut out = vec![0u8; w * h * 3];
        let ok = match fmt {
            FOURCC_YUVS | FOURCC_2VUY => {
                let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
                let stride = CVPixelBufferGetBytesPerRow(pb);
                if base.is_null() {
                    false
                } else {
                    let data = std::slice::from_raw_parts(base, stride * h);
                    let (oy0, ocb, oy1, ocr) = if fmt == FOURCC_YUVS { (0, 1, 2, 3) } else { (1, 0, 3, 2) };
                    for y in 0..h {
                        let row = &data[y * stride..];
                        for x in 0..w {
                            let p = (x / 2) * 4;
                            let yy = if x % 2 == 0 { row[p + oy0] } else { row[p + oy1] };
                            let px = ycc(yy, row[p + ocb], row[p + ocr], full);
                            out[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&px);
                        }
                    }
                    true
                }
            }
            FOURCC_420V | FOURCC_420F => {
                let yb = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *const u8;
                let cbp = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *const u8;
                let ys = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let cs = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                if yb.is_null() || cbp.is_null() {
                    false
                } else {
                    let yp = std::slice::from_raw_parts(yb, ys * h);
                    let cp = std::slice::from_raw_parts(cbp, cs * h.div_ceil(2));
                    for y in 0..h {
                        for x in 0..w {
                            let c = (y / 2) * cs + (x / 2) * 2;
                            let px = ycc(yp[y * ys + x], cp[c], cp[c + 1], full);
                            out[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&px);
                        }
                    }
                    true
                }
            }
            FOURCC_BGRA => {
                let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
                let stride = CVPixelBufferGetBytesPerRow(pb);
                if base.is_null() {
                    false
                } else {
                    let data = std::slice::from_raw_parts(base, stride * h);
                    for y in 0..h {
                        for x in 0..w {
                            let p = y * stride + x * 4;
                            out[(y * w + x) * 3] = data[p + 2];
                            out[(y * w + x) * 3 + 1] = data[p + 1];
                            out[(y * w + x) * 3 + 2] = data[p];
                        }
                    }
                    true
                }
            }
            _ => false,
        };
        CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly);
        if ok { Some((w as u32, h as u32, out)) } else { None }
    }
}

fn crc32(data: &[u8], mut crc: u32) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let c = crc32(data, crc32(kind, 0));
    out.extend_from_slice(&c.to_be_bytes());
}

/// Encode RGB8 as PNG (zlib "stored" blocks: no compression, but tiny code and fast).
pub fn encode_png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let row = w as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        raw.extend_from_slice(&rgb[y * row..(y + 1) * row]);
    }
    let mut z = vec![0x78, 0x01];
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(c) = chunks.next() {
        z.push(if chunks.peek().is_none() { 1 } else { 0 });
        let len = c.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(c);
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

pub fn save(frame: &Frame, full_range: Option<bool>, path: &Path) -> Result<(), String> {
    let (w, h, rgb) = to_rgb(frame, full_range).ok_or("unsupported pixel format for screenshots")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, encode_png(w, h, &rgb)).map_err(|e| e.to_string())
}

/// ~/Pictures/Zero/Zero-YYYYMMDD-HHMMSS.png (UTC).
pub fn default_path() -> PathBuf {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Pictures/Zero").join(format!("Zero-{y:04}{m:02}{d:02}-{:02}{:02}{:02}.png", tod / 3600, (tod / 60) % 60, tod % 60))
}
