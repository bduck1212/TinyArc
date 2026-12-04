use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

pub fn folder_icon() -> slint::Image {
    #[cfg(windows)]
    {
        ICON_CACHE.with(|cache| cache.borrow_mut().folder_icon())
    }
    #[cfg(not(windows))]
    {
        slint::Image::default()
    }
}

pub fn file_icon_for_name(file_name: &str) -> slint::Image {
    #[cfg(windows)]
    {
        ICON_CACHE.with(|cache| cache.borrow_mut().file_icon_for_name(file_name))
    }
    #[cfg(not(windows))]
    {
        let _ = file_name;
        slint::Image::default()
    }
}

pub fn icon_for_disk_path(path: &Path, is_dir: bool) -> slint::Image {
    #[cfg(windows)]
    {
        ICON_CACHE.with(|cache| cache.borrow_mut().icon_for_disk_path(path, is_dir))
    }
    #[cfg(not(windows))]
    {
        let _ = (path, is_dir);
        slint::Image::default()
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsStr;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_SMALLICON,
        SHGFI_USEFILEATTRIBUTES,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

    thread_local! {
        pub(super) static ICON_CACHE: RefCell<IconCache> = RefCell::new(IconCache::new());
    }

    struct ComGuard(bool);

    impl ComGuard {
        fn init() -> Self {
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                if hr == S_OK || hr == S_FALSE {
                    Self(true)
                } else {
                    let _ = RPC_E_CHANGED_MODE;
                    Self(false)
                }
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct IconGuard(HICON);

    impl Drop for IconGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(self.0);
                }
            }
        }
    }

    struct BitmapGuard(HBITMAP);

    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.0 .0));
                }
            }
        }
    }

    struct DcGuard(HDC);

    impl Drop for DcGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn top_down_bmi(width: i32, height: i32) -> BITMAPINFO {
        let mut bmi: BITMAPINFO = unsafe { zeroed() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        bmi
    }

    fn hicon_to_rgba(hicon: HICON) -> Option<(Vec<u8>, u32, u32)> {
        let mut info = ICONINFO::default();
        unsafe {
            GetIconInfo(hicon, &mut info).ok()?;
        }
        let color_guard = BitmapGuard(info.hbmColor);
        let mask_guard = BitmapGuard(info.hbmMask);

        let has_color = !color_guard.0.is_invalid();
        let has_mask = !mask_guard.0.is_invalid();
        if !has_color && !has_mask {
            return None;
        }

        let mut bmp = BITMAP::default();
        let (width, height) = if has_color {
            let copied = unsafe {
                GetObjectW(
                    HGDIOBJ(color_guard.0 .0),
                    size_of::<BITMAP>() as i32,
                    Some(&mut bmp as *mut BITMAP as *mut _),
                )
            };
            if copied == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
                return None;
            }
            (bmp.bmWidth as u32, bmp.bmHeight as u32)
        } else {
            let copied = unsafe {
                GetObjectW(
                    HGDIOBJ(mask_guard.0 .0),
                    size_of::<BITMAP>() as i32,
                    Some(&mut bmp as *mut BITMAP as *mut _),
                )
            };
            if copied == 0 || bmp.bmWidth <= 0 || bmp.bmHeight < 2 {
                return None;
            }
            (bmp.bmWidth as u32, (bmp.bmHeight / 2) as u32)
        };

        let dc = DcGuard(unsafe { CreateCompatibleDC(None) });
        if dc.0.is_invalid() {
            return None;
        }

        let pixel_count = (width as usize).checked_mul(height as usize)?;
        let byte_len = pixel_count.checked_mul(4)?;

        if has_color {
            let mut color_bgra = vec![0u8; byte_len];
            let mut bmi = top_down_bmi(width as i32, height as i32);
            let lines = unsafe {
                GetDIBits(
                    dc.0,
                    color_guard.0,
                    0,
                    height,
                    Some(color_bgra.as_mut_ptr().cast()),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if lines == 0 {
                return None;
            }

            let has_alpha = color_bgra.chunks_exact(4).any(|px| px[3] != 0);
            let mut rgba = vec![0u8; byte_len];

            if has_alpha {
                for (dst, src) in rgba.chunks_exact_mut(4).zip(color_bgra.chunks_exact(4)) {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = src[3];
                }
            } else if has_mask {
                let mut mask_bgra = vec![0u8; byte_len];
                let mut mask_bmi = top_down_bmi(width as i32, height as i32);
                let mask_lines = unsafe {
                    GetDIBits(
                        dc.0,
                        mask_guard.0,
                        0,
                        height,
                        Some(mask_bgra.as_mut_ptr().cast()),
                        &mut mask_bmi,
                        DIB_RGB_COLORS,
                    )
                };
                for i in 0..pixel_count {
                    let off = i * 4;
                    let is_transparent = mask_lines > 0 && mask_bgra[off] != 0;
                    if is_transparent {
                        rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        rgba[off] = color_bgra[off + 2];
                        rgba[off + 1] = color_bgra[off + 1];
                        rgba[off + 2] = color_bgra[off];
                        rgba[off + 3] = 255;
                    }
                }
            } else {
                for (dst, src) in rgba.chunks_exact_mut(4).zip(color_bgra.chunks_exact(4)) {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = 255;
                }
            }

            Some((rgba, width, height))
        } else {
            // 모노크롬 아이콘: 상단 절반은 AND 마스크, 하단 절반은 XOR 마스크
            let full_height = height.checked_mul(2)?;
            let mut mask_bgra = vec![0u8; byte_len.checked_mul(2)?];
            let mut mask_bmi = top_down_bmi(width as i32, full_height as i32);
            let lines = unsafe {
                GetDIBits(
                    dc.0,
                    mask_guard.0,
                    0,
                    full_height,
                    Some(mask_bgra.as_mut_ptr().cast()),
                    &mut mask_bmi,
                    DIB_RGB_COLORS,
                )
            };
            if lines == 0 {
                return None;
            }

            let mut rgba = vec![0u8; byte_len];
            for i in 0..pixel_count {
                let off = i * 4;
                let and_bit = mask_bgra[off] != 0;
                let xor_bit = mask_bgra[byte_len + off] != 0;
                let px = match (and_bit, xor_bit) {
                    (true, false) => [0, 0, 0, 0],
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, true) => [128, 128, 128, 192],
                };
                rgba[off..off + 4].copy_from_slice(&px);
            }
            Some((rgba, width, height))
        }
    }

    pub(super) fn fetch_shell_icon_rgba(
        path_str: &str,
        attrs: FILE_FLAGS_AND_ATTRIBUTES,
        use_file_attributes: bool,
    ) -> Option<(Vec<u8>, u32, u32, i32)> {
        let _com = ComGuard::init();
        let wide = to_wide_null(path_str);
        let mut sfi = SHFILEINFOW::default();
        let mut flags = SHGFI_ICON | SHGFI_SMALLICON;
        if use_file_attributes {
            flags |= SHGFI_USEFILEATTRIBUTES;
        } else {
            flags |= SHGFI_FLAGS(0);
        }

        let res = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                attrs,
                Some(&mut sfi),
                size_of::<SHFILEINFOW>() as u32,
                flags,
            )
        };
        if res == 0 || sfi.hIcon.is_invalid() {
            return None;
        }
        let icon_guard = IconGuard(sfi.hIcon);
        let (rgba, w, h) = hicon_to_rgba(icon_guard.0)?;
        Some((rgba, w, h, sfi.iIcon))
    }

    fn rgba_to_image(rgba: &[u8], width: u32, height: u32) -> slint::Image {
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            rgba, width, height,
        );
        slint::Image::from_rgba8(buffer)
    }

    pub(super) struct IconCache {
        cache: HashMap<String, slint::Image>,
        generic_file_sys_index: Option<i32>,
    }

    impl IconCache {
        pub(super) fn new() -> Self {
            Self {
                cache: HashMap::new(),
                generic_file_sys_index: None,
            }
        }

        fn ensure_generic_file_icon(&mut self) -> slint::Image {
            if let Some(img) = self.cache.get("<FILE>") {
                return img.clone();
            }
            let img = if let Some((rgba, w, h, sys_idx)) =
                fetch_shell_icon_rgba("file", FILE_ATTRIBUTE_NORMAL, true)
            {
                self.generic_file_sys_index = Some(sys_idx);
                rgba_to_image(&rgba, w, h)
            } else {
                slint::Image::default()
            };
            self.cache.insert("<FILE>".to_string(), img.clone());
            img
        }

        pub(super) fn folder_icon(&mut self) -> slint::Image {
            if let Some(img) = self.cache.get("<DIR>") {
                return img.clone();
            }
            let img = match fetch_shell_icon_rgba("folder", FILE_ATTRIBUTE_DIRECTORY, true) {
                Some((rgba, w, h, _)) => rgba_to_image(&rgba, w, h),
                None => slint::Image::default(),
            };
            self.cache.insert("<DIR>".to_string(), img.clone());
            img
        }

        pub(super) fn file_icon_for_name(&mut self, file_name: &str) -> slint::Image {
            let ext = crate::archive::extract_extension(file_name);
            if ext.is_empty() {
                return self.ensure_generic_file_icon();
            }

            let key = format!(".{}", ext);
            if let Some(img) = self.cache.get(&key) {
                return img.clone();
            }

            let _ = self.ensure_generic_file_icon();

            let probe = format!("a.{}", ext);
            let img = match fetch_shell_icon_rgba(&probe, FILE_ATTRIBUTE_NORMAL, true) {
                Some((rgba, w, h, sys_idx)) => {
                    if crate::archive::is_archive_file_name(file_name)
                        && ext != "zip"
                        && self.generic_file_sys_index == Some(sys_idx)
                    {
                        self.file_icon_for_name("a.zip")
                    } else {
                        rgba_to_image(&rgba, w, h)
                    }
                }
                None => self.ensure_generic_file_icon(),
            };

            self.cache.insert(key, img.clone());
            img
        }

        pub(super) fn icon_for_disk_path(&mut self, path: &Path, is_dir: bool) -> slint::Image {
            if is_dir {
                return self.folder_icon();
            }

            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let ext = crate::archive::extract_extension(&file_name);

            if matches!(ext.as_str(), "exe" | "ico" | "lnk" | "cur" | "scr") && path.exists() {
                let path_str = path.to_string_lossy();
                let key = format!("PATH:{}", path_str.to_lowercase());
                if let Some(img) = self.cache.get(&key) {
                    return img.clone();
                }
                if let Some((rgba, w, h, _)) =
                    fetch_shell_icon_rgba(&path_str, FILE_ATTRIBUTE_NORMAL, false)
                {
                    let img = rgba_to_image(&rgba, w, h);
                    self.cache.insert(key, img.clone());
                    return img;
                }
            }

            self.file_icon_for_name(&file_name)
        }
    }
}

#[cfg(windows)]
use imp::ICON_CACHE;

#[cfg(all(test, windows))]
mod tests {
    use super::imp::{fetch_shell_icon_rgba, IconCache};
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};

    #[test]
    fn test_windows_shell_icons() {
        let (folder_rgba, fw, fh, _) =
            fetch_shell_icon_rgba("folder", FILE_ATTRIBUTE_DIRECTORY, true)
                .expect("folder shell icon");
        assert!(fw > 0 && fh > 0);
        assert!(folder_rgba.chunks_exact(4).any(|px| px[3] > 0));

        let (txt_rgba, tw, th, _) =
            fetch_shell_icon_rgba("a.txt", FILE_ATTRIBUTE_NORMAL, true)
                .expect("txt shell icon");
        assert!(tw > 0 && th > 0);
        assert!(txt_rgba.chunks_exact(4).any(|px| px[3] > 0));
        assert_ne!(folder_rgba, txt_rgba);

        for probe in ["a.bat", "a.docx", "a.zip", "a.gz", "file"] {
            let (rgba, w, h, _) = fetch_shell_icon_rgba(probe, FILE_ATTRIBUTE_NORMAL, true)
                .unwrap_or_else(|| panic!("expected shell icon for {}", probe));
            assert!(w > 0 && h > 0, "zero size for {}", probe);
            assert!(
                rgba.chunks_exact(4).any(|px| px[3] > 0),
                "fully transparent icon for {}",
                probe
            );
        }

        let mut cache = IconCache::new();
        for name in [
            "notes.txt",
            "script.bat",
            "report.docx",
            "archive.zip",
            "archive.tar.gz",
            "README",
        ] {
            let img = cache.file_icon_for_name(name);
            let sz = img.size();
            assert!(sz.width > 0 && sz.height > 0, "empty image for {}", name);
        }
        let f_img = cache.folder_icon();
        assert!(f_img.size().width > 0 && f_img.size().height > 0);
    }
}
