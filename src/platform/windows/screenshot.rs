//! Screenshots: PNG via WIC and CF_DIB on the clipboard. Never on the render thread's hot path:
//! the renderer only produces a BGRA readback, encoding happens on a worker thread.
use super::util;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{GENERIC_WRITE, HANDLE, HWND};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::core::{GUID, HSTRING};

/// Tightly packed BGRA8 image (alpha ignored).
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Default folder: the user's Pictures known folder (follows OneDrive redirection) \Zero,
/// falling back to %USERPROFILE%\Pictures\Zero.
pub fn default_dir() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) }.ok().map(|p| {
        let s = unsafe { p.to_string() }.unwrap_or_default();
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _)) };
        PathBuf::from(s)
    });
    let base = known
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Pictures"));
    base.join("Zero")
}

pub fn default_path() -> PathBuf {
    let (y, mo, d, h, mi, s) = util::local_time();
    default_dir().join(format!("Zero_{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}.png"))
}

/// Encode as 24-bit PNG with WIC. COM must be initialised on the calling thread.
pub fn save_png(img: &Image, path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let (w, h) = (img.width as usize, img.height as usize);
    let mut bgr = vec![0u8; w * 3 * h];
    for (src, dst) in img.bgra.chunks_exact(4).zip(bgr.chunks_exact_mut(3)) {
        dst.copy_from_slice(&src[..3]);
    }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("WIC: {e}"))?;
        let stream = f.CreateStream().map_err(|e| format!("WIC stream: {e}"))?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0).map_err(|e| format!("open {}: {e}", path.display()))?;
        let enc = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).map_err(|e| format!("PNG encoder: {e}"))?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache).map_err(|e| e.to_string())?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props = None;
        enc.CreateNewFrame(&mut frame, &mut props).map_err(|e| e.to_string())?;
        let frame = frame.ok_or("no frame")?;
        frame.Initialize(props.as_ref()).map_err(|e| e.to_string())?;
        frame.SetSize(img.width, img.height).map_err(|e| e.to_string())?;
        let mut fmt: GUID = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt).map_err(|e| e.to_string())?;
        if fmt != GUID_WICPixelFormat24bppBGR {
            return Err("PNG encoder refused 24bpp BGR".into());
        }
        frame.WritePixels(img.height, (w * 3) as u32, &bgr).map_err(|e| e.to_string())?;
        frame.Commit().map_err(|e| e.to_string())?;
        enc.Commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Put the image on the clipboard as CF_DIB (32-bit, bottom-up). Call on the window's thread.
pub fn copy_to_clipboard(img: &Image, owner: HWND) -> Result<(), String> {
    const CF_DIB: u32 = 8;
    let (w, h) = (img.width as usize, img.height as usize);
    let hdr = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32, // bottom-up: most compatible
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (w * h * 4) as u32,
        ..Default::default()
    };
    let total = std::mem::size_of::<BITMAPINFOHEADER>() + w * h * 4;
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, total).map_err(|e| e.to_string())?;
        let p = GlobalLock(mem) as *mut u8;
        if p.is_null() {
            return Err("GlobalLock failed".into());
        }
        std::ptr::copy_nonoverlapping(&hdr as *const BITMAPINFOHEADER as *const u8, p, std::mem::size_of::<BITMAPINFOHEADER>());
        let px = p.add(std::mem::size_of::<BITMAPINFOHEADER>());
        for y in 0..h {
            let src = &img.bgra[y * w * 4..(y + 1) * w * 4];
            let dst = px.add((h - 1 - y) * w * 4);
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, w * 4);
        }
        let _ = GlobalUnlock(mem);
        OpenClipboard(Some(owner)).map_err(|e| format!("clipboard busy: {e}"))?;
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_DIB, Some(HANDLE(mem.0)));
        let _ = CloseClipboard();
        r.map(|_| ()).map_err(|e| e.to_string())
    }
}

/// Average luma-ish brightness and a coarse "is it just black" check (for CLI reporting).
pub fn describe(img: &Image) -> String {
    let n = (img.width * img.height) as usize;
    if n == 0 {
        return "empty".into();
    }
    let step = (n / 4096).max(1);
    let (mut sum, mut cnt, mut min, mut max) = (0u64, 0u64, 255u8, 0u8);
    for i in (0..n).step_by(step) {
        let p = &img.bgra[i * 4..i * 4 + 3];
        let l = ((p[2] as u32 * 54 + p[1] as u32 * 183 + p[0] as u32 * 19) >> 8) as u8;
        sum += l as u64;
        cnt += 1;
        min = min.min(l);
        max = max.max(l);
    }
    format!("{}x{}, mean luma {}, range {}..{}", img.width, img.height, sum / cnt.max(1), min, max)
}
