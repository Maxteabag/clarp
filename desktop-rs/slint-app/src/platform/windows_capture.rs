//! Quick Summon context, focus restoration, and user-requested screenshots.
use clarp_presenter::quick_summon::{ActiveWindow, WindowGeometry};
use std::{path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::*,
};

fn geometry(hwnd: HWND) -> Option<WindowGeometry> {
    let mut rect = RECT::default();
    // SAFETY: GetWindowRect validates the handle and fills this RECT.
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    Some(WindowGeometry {
        x: rect.left,
        y: rect.top,
        width: rect.right.checked_sub(rect.left)?,
        height: rect.bottom.checked_sub(rect.top)?,
    })
}

pub fn active() -> Option<ActiveWindow> {
    let mut title = [0u16; 1024];
    let mut class = [0u16; 256];
    let mut pid = 0;
    // SAFETY: all handles are borrowed and the buffers include NUL space.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null()
            || GetWindowThreadProcessId(hwnd, &mut pid) == 0
            || pid == std::process::id()
        {
            return None;
        }
        let n = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let m = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        Some(ActiveWindow {
            app: String::from_utf16_lossy(&class[..m as usize]),
            title: String::from_utf16_lossy(&title[..n as usize]),
            address: pid.to_string(),
            window_id: Some(hwnd as u64),
            geometry: geometry(hwnd),
        })
    }
}

fn existing(window: &ActiveWindow) -> Option<HWND> {
    let hwnd = window.window_id? as HWND;
    let mut pid = 0;
    // SAFETY: Windows validates the handle. Check the original owner too,
    // as a closed window's handle may already have been reused.
    unsafe {
        if hwnd.is_null()
            || IsWindowVisible(hwnd) == 0
            || GetWindowThreadProcessId(hwnd, &mut pid) == 0
        {
            return None;
        }
    }
    (pid.to_string() == window.address).then_some(hwnd)
}

pub fn restore(window: &ActiveWindow) {
    if let Some(hwnd) = existing(window) {
        // SAFETY: existing checks that the target still belongs to this app.
        unsafe {
            SetForegroundWindow(hwnd);
        }
    }
}

pub fn capture(path: &Path, window: Option<&ActiveWindow>) -> bool {
    let Some((width, height, mut pixels)) = pixels(window) else {
        return false;
    };
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    image::save_buffer(path, &pixels, width, height, image::ColorType::Rgba8).is_ok()
}

fn pixels(window: Option<&ActiveWindow>) -> Option<(u32, u32, Vec<u8>)> {
    // SAFETY: read only the requested window (or the virtual screen when the
    // composer asks for a screenshot). Never expand a failed window request.
    let (hwnd, x, y, width, height) = if let Some(window) = window {
        let hwnd = existing(window)?;
        let rect = geometry(hwnd)?;
        (hwnd, 0, 0, rect.width, rect.height)
    } else {
        unsafe {
            (
                null_mut(),
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    };
    if width <= 0 || height <= 0 {
        return None;
    }
    let len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let mut data = Vec::<u8>::new();
    data.try_reserve_exact(len).ok()?;
    data.resize(len, 0);
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: top-down 32-bit pixels have exactly width * 4 bytes per row.
    // Restore the previous bitmap before reading, then free every GDI object.
    let ok = unsafe {
        let source = GetWindowDC(hwnd);
        if source.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(source);
        let bitmap = CreateCompatibleBitmap(source, width, height);
        let mut ok = false;
        if !dc.is_null() && !bitmap.is_null() {
            let old = SelectObject(dc, bitmap);
            if !old.is_null() {
                let copied = BitBlt(dc, 0, 0, width, height, source, x, y, SRCCOPY);
                SelectObject(dc, old);
                ok = copied != 0
                    && GetDIBits(
                        dc,
                        bitmap,
                        0,
                        height as u32,
                        data.as_mut_ptr().cast(),
                        &mut info,
                        DIB_RGB_COLORS,
                    ) == height;
            }
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !dc.is_null() {
            DeleteDC(dc);
        }
        ReleaseDC(hwnd, source);
        ok
    };
    ok.then_some((width as u32, height as u32, data))
}
