//! 远程看屏幕：按需抓取本机当前屏幕截图并编码为 JPEG。
//!
//! 只在 Windows 上实现（应用进程本体调用 GDI / GDI+，不经过命令沙箱）：
//! GDI `StretchBlt` 从虚拟屏幕（含多显示器）抓图并按 `max_width` 等比缩放，
//! 再用 GDI+ 把位图编码为 JPEG。其余平台返回未实现，端点据此回 501。
//! 抓图权限由调用方（agent API）按「允许远程看屏幕」开关 / 完全控制状态把关，
//! 本模块只负责抓图本身。

/// 一张截图：JPEG 字节与缩放后的像素尺寸。
pub struct ScreenShot {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 抓取当前屏幕截图。`max_width` 为目标最大宽度（像素），原图更窄时不放大。
pub fn capture_jpeg(max_width: u32) -> Result<ScreenShot, String> {
    #[cfg(windows)]
    {
        win::capture_jpeg(max_width)
    }
    #[cfg(not(windows))]
    {
        let _ = max_width;
        Err("screen capture is only supported on Windows builds".to_string())
    }
}

#[cfg(windows)]
mod win {
    use super::ScreenShot;
    use std::path::PathBuf;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, HALFTONE,
        HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode, StretchBlt,
    };
    use windows_sys::Win32::Graphics::GdiPlus::{
        GdipCreateBitmapFromHBITMAP, GdipDisposeImage, GdipSaveImageToFile, GdiplusShutdown,
        GdiplusStartup, GdiplusStartupInput, GpBitmap, GpImage,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    use windows_sys::core::GUID;

    /// JPEG 编码器的 CLSID（GDI+ 内置 image/jpeg 编码器，微软公开常量）。
    const JPEG_ENCODER_CLSID: GUID = GUID {
        data1: 0x557c_f401,
        data2: 0x1a04,
        data3: 0x11d3,
        data4: [0x9a, 0x73, 0x00, 0x00, 0xf8, 0x1e, 0xf3, 0x2e],
    };

    pub fn capture_jpeg(max_width: u32) -> Result<ScreenShot, String> {
        unsafe {
            let src_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let src_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let src_w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let src_h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if src_w <= 0 || src_h <= 0 {
                return Err("no display available for capture".to_string());
            }
            let scale = if max_width > 0 && (src_w as u32) > max_width {
                f64::from(max_width) / f64::from(src_w)
            } else {
                1.0
            };
            let dst_w = ((f64::from(src_w) * scale).round() as i32).max(1);
            let dst_h = ((f64::from(src_h) * scale).round() as i32).max(1);

            let screen_dc: HDC = GetDC(std::ptr::null_mut());
            if screen_dc.is_null() {
                return Err("failed to acquire the screen device context".to_string());
            }
            let shot = capture_with_dc(screen_dc, src_x, src_y, src_w, src_h, dst_w, dst_h);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            let (bitmap, mem_dc) = shot?;
            let jpeg = encode_jpeg(bitmap);
            DeleteObject(bitmap as HGDIOBJ);
            DeleteDC(mem_dc);
            jpeg.map(|bytes| ScreenShot {
                jpeg: bytes,
                width: dst_w as u32,
                height: dst_h as u32,
            })
        }
    }

    /// 在内存 DC 里用 StretchBlt 完成抓图＋缩放，成功后返回 (位图, 内存 DC)，
    /// 两者的释放由调用方在 JPEG 编码后统一处理。
    #[allow(clippy::too_many_arguments)]
    unsafe fn capture_with_dc(
        screen_dc: HDC,
        src_x: i32,
        src_y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: i32,
        dst_h: i32,
    ) -> Result<(HBITMAP, HDC), String> {
        unsafe {
            let mem_dc: HDC = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                return Err("failed to create a compatible device context".to_string());
            }
            let bitmap: HBITMAP = CreateCompatibleBitmap(screen_dc, dst_w, dst_h);
            if bitmap.is_null() {
                DeleteDC(mem_dc);
                return Err("failed to create a compatible bitmap".to_string());
            }
            let previous = SelectObject(mem_dc, bitmap as HGDIOBJ);
            SetStretchBltMode(mem_dc, HALFTONE);
            let ok = StretchBlt(
                mem_dc, 0, 0, dst_w, dst_h, screen_dc, src_x, src_y, src_w, src_h, SRCCOPY,
            );
            SelectObject(mem_dc, previous);
            if ok == 0 {
                DeleteObject(bitmap as HGDIOBJ);
                DeleteDC(mem_dc);
                return Err(
                    "screen capture failed (the desktop may be locked or unavailable)".to_string(),
                );
            }
            Ok((bitmap, mem_dc))
        }
    }

    /// 用 GDI+ 把位图编码为 JPEG：先落临时文件再读回（避开 COM 流接口的繁琐样板）。
    unsafe fn encode_jpeg(bitmap: HBITMAP) -> Result<Vec<u8>, String> {
        unsafe {
            let mut token: usize = 0;
            let mut input: GdiplusStartupInput = std::mem::zeroed();
            input.GdiplusVersion = 1;
            if GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != 0 {
                return Err("failed to start GDI+".to_string());
            }
            let result = encode_jpeg_started(bitmap);
            GdiplusShutdown(token);
            result
        }
    }

    unsafe fn encode_jpeg_started(bitmap: HBITMAP) -> Result<Vec<u8>, String> {
        unsafe {
            let mut image: *mut GpBitmap = std::ptr::null_mut();
            if GdipCreateBitmapFromHBITMAP(bitmap, std::ptr::null_mut(), &mut image) != 0
                || image.is_null()
            {
                return Err("failed to wrap the captured bitmap for encoding".to_string());
            }
            let temp = temp_jpeg_path();
            let wide: Vec<u16> = temp
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let status = GdipSaveImageToFile(
                image as *mut GpImage,
                wide.as_ptr(),
                &JPEG_ENCODER_CLSID,
                std::ptr::null(),
            );
            GdipDisposeImage(image as *mut GpImage);
            if status != 0 {
                let _ = std::fs::remove_file(&temp);
                return Err("failed to encode the screenshot as JPEG".to_string());
            }
            let bytes = std::fs::read(&temp)
                .map_err(|e| format!("failed to read the encoded screenshot: {e}"));
            let _ = std::fs::remove_file(&temp);
            bytes
        }
    }

    fn temp_jpeg_path() -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "muselink-screen-{}-{stamp}.jpg",
            std::process::id()
        ))
    }
}
