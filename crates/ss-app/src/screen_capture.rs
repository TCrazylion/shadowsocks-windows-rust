//! 多显示器 GDI 截屏并识别屏幕上的二维码。
//!
//! 仅由用户主动点击托盘菜单「扫描屏幕上的二维码...」触发，绝不在自动化测试中调用。

/// 枚举所有显示器并逐屏抓取、转灰度、交由 `ss_core::qrcode::decode_qr_from_luma_cropped` 识别，
/// 首个命中立刻返回。
pub fn scan_all_monitors_for_qr() -> Option<String> {
    #[cfg(windows)]
    {
        windows_impl::scan_all_monitors_for_qr()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors,
        GetDC, GetDIBits, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
        ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    struct ScreenDc(HDC);

    impl ScreenDc {
        fn acquire() -> Option<Self> {
            // SAFETY: 传入 NULL 获取整个虚拟桌面的屏幕 DC。
            let dc = unsafe { GetDC(null_mut()) };
            if dc.is_null() {
                None
            } else {
                Some(Self(dc))
            }
        }
    }

    impl Drop for ScreenDc {
        fn drop(&mut self) {
            // SAFETY: self.0 由 GetDC(NULL) 获取且尚未释放。
            unsafe {
                let _ = ReleaseDC(null_mut(), self.0);
            }
        }
    }

    struct MemDc(HDC);

    impl MemDc {
        fn new(screen_dc: HDC) -> Option<Self> {
            // SAFETY: screen_dc 为有效屏幕 DC。
            let dc = unsafe { CreateCompatibleDC(screen_dc) };
            if dc.is_null() {
                None
            } else {
                Some(Self(dc))
            }
        }
    }

    impl Drop for MemDc {
        fn drop(&mut self) {
            // SAFETY: self.0 由 CreateCompatibleDC 创建且尚未删除。
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }

    struct CompatibleBitmap(HBITMAP);

    impl CompatibleBitmap {
        fn new(screen_dc: HDC, width: i32, height: i32) -> Option<Self> {
            // SAFETY: screen_dc 有效且 width/height > 0。
            let bmp = unsafe { CreateCompatibleBitmap(screen_dc, width, height) };
            if bmp.is_null() {
                None
            } else {
                Some(Self(bmp))
            }
        }
    }

    impl Drop for CompatibleBitmap {
        fn drop(&mut self) {
            // SAFETY: self.0 由 CreateCompatibleBitmap 创建，且析构前已从 DC 切出。
            unsafe {
                let _ = DeleteObject(self.0 as HGDIOBJ);
            }
        }
    }

    struct SelectedObject {
        dc: HDC,
        old: HGDIOBJ,
    }

    impl SelectedObject {
        fn select(dc: HDC, obj: HGDIOBJ) -> Option<Self> {
            // SAFETY: dc 与 obj 均有效。
            let old = unsafe { SelectObject(dc, obj) };
            if old.is_null() {
                None
            } else {
                Some(Self { dc, old })
            }
        }
    }

    impl Drop for SelectedObject {
        fn drop(&mut self) {
            // SAFETY: dc 仍存活，恢复旧对象避免泄漏及允许安全删除位图。
            unsafe {
                let _ = SelectObject(self.dc, self.old);
            }
        }
    }

    unsafe extern "system" fn enum_monitors_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if lparam == 0 {
            return 0;
        }
        // SAFETY: 调用方传入指向有效 Vec<RECT> 的指针。
        let rects = unsafe { &mut *(lparam as *mut Vec<RECT>) };
        let mut info: MONITORINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        // SAFETY: info.cbSize 已正确初始化。
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            rects.push(info.rcMonitor);
        }
        1
    }

    fn enumerate_monitor_rects() -> Vec<RECT> {
        let mut rects: Vec<RECT> = Vec::new();
        // SAFETY: 回调与 Vec<RECT> 在整个同步枚举期间保持有效。
        unsafe {
            let _ = EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(enum_monitors_proc),
                (&mut rects as *mut Vec<RECT>) as LPARAM,
            );
        }
        if rects.is_empty() {
            // SAFETY: 只读查询主屏宽高。
            let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
            if w > 0 && h > 0 {
                rects.push(RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                });
            }
        }
        rects
    }

    fn capture_rect_luma(rect: &RECT) -> Option<(Vec<u8>, u32, u32)> {
        let w = rect.right.saturating_sub(rect.left);
        let h = rect.bottom.saturating_sub(rect.top);
        if w <= 0 || h <= 0 {
            return None;
        }
        let width = w as usize;
        let height = h as usize;
        let byte_len = width.checked_mul(height)?.checked_mul(4)?;

        let screen_dc = ScreenDc::acquire()?;
        let mem_dc = MemDc::new(screen_dc.0)?;
        let bitmap = CompatibleBitmap::new(screen_dc.0, w, h)?;
        {
            let _selected = SelectedObject::select(mem_dc.0, bitmap.0 as HGDIOBJ)?;
            // SAFETY: mem_dc 已选入兼容位图，从虚拟桌面矩形复制像素。
            let ok = unsafe {
                BitBlt(
                    mem_dc.0,
                    0,
                    0,
                    w,
                    h,
                    screen_dc.0,
                    rect.left,
                    rect.top,
                    SRCCOPY | CAPTUREBLT,
                )
            };
            if ok == 0 {
                return None;
            }
            // `_selected` 在此离开作用域并恢复旧位图，满足 GetDIBits 对位图未选入 DC 的要求
        }

        let mut bmi: BITMAPINFO = unsafe { zeroed() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..unsafe { zeroed() }
        };

        let mut bgra = vec![0u8; byte_len];
        // SAFETY: bgra 缓冲区大小与 top-down 32bpp 位图精确匹配。
        let scan_lines = unsafe {
            GetDIBits(
                mem_dc.0,
                bitmap.0,
                0,
                h as u32,
                bgra.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if scan_lines == 0 {
            return None;
        }

        let mut luma = Vec::with_capacity(width * height);
        for px in bgra.as_chunks::<4>().0 {
            let b = px[0] as u32;
            let g = px[1] as u32;
            let r = px[2] as u32;
            luma.push(((77 * r + 150 * g + 29 * b) >> 8) as u8);
        }
        Some((luma, w as u32, h as u32))
    }

    pub(super) fn scan_all_monitors_for_qr() -> Option<String> {
        for rect in enumerate_monitor_rects() {
            if let Some((luma, width, height)) = capture_rect_luma(&rect) {
                if let Some(text) =
                    ss_core::qrcode::decode_qr_from_luma_cropped(&luma, width, height)
                {
                    return Some(text);
                }
            }
        }
        None
    }
}
