#[cfg(windows)]
#[path = "../../src/encoding.rs"]
mod encoding;
#[cfg(not(windows))]
#[path = "../../src/encoding.rs"]
mod encoding;

mod preview;

#[cfg(windows)]
mod win_com {
    use std::collections::HashMap;
    use std::ffi::{c_void, OsStr};
    use std::fs;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::core::{implement, GUID, HRESULT, Interface, PCWSTR, PSTR, PWSTR};
    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, COLORREF, ERROR_SUCCESS, E_FAIL,
        E_INVALIDARG, E_NOTIMPL, E_POINTER, HINSTANCE, HMODULE, LPARAM, LRESULT, RECT, SIZE,
        S_FALSE, S_OK, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DeleteDC, DeleteObject,
        DrawTextW, FillRect, GetDIBits, GetObjectW, GetSysColor, GetSysColorBrush,
        GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_MENU,
        COLOR_MENUTEXT, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        HBITMAP, HDC, HFONT, HGDIOBJ, TRANSPARENT,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    };
    use windows::Win32::System::Com::{
        IClassFactory, IClassFactory_Impl, IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM,
        TYMED_HGLOBAL,
    };
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    use windows::Win32::System::Ole::{ReleaseStgMedium, CF_HDROP};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU};
    use windows::Win32::UI::Shell::{
        DragQueryFileW, IContextMenu2_Impl, IContextMenu3, IContextMenu3_Impl, IContextMenu_Impl,
        IShellExtInit, IShellExtInit_Impl, SHGetFileInfoW, CMINVOKECOMMANDINFO, CMF_DEFAULTONLY,
        HDROP, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, DrawIconEx, GetIconInfo, GetMenuItemCount, GetMenuItemInfoW, GetSystemMetrics,
        InsertMenuItemW, LoadImageW, SystemParametersInfoW, DI_NORMAL, HICON, HMENU, ICONINFO,
        IMAGE_ICON, LR_DEFAULTCOLOR, MENUITEMINFOW, MFT_OWNERDRAW, MFT_SEPARATOR, MIIM_BITMAP,
        MIIM_DATA, MIIM_FTYPE, MIIM_ID, MIIM_STRING, MNC_IGNORE, NONCLIENTMETRICSW, SM_CXSMICON,
        SPI_GETNONCLIENTMETRICS, WM_DRAWITEM, WM_MEASUREITEM, WM_MENUCHAR,
    };

    use super::preview::{self, ArchiveFormat};

    // {9E4B7C2A-6F31-4D8E-B5A2-1C8D4E7F3A01}
    const CLSID_TINYARC_PREVIEW: GUID = GUID::from_u128(0x9E4B7C2A_6F31_4D8E_B5A2_1C8D4E7F3A01);
    const CLSID_TINYARC_PREVIEW_STR: &str = "{9E4B7C2A-6F31-4D8E-B5A2-1C8D4E7F3A01}";
    const MAX_INLINE_PREVIEW_LINES: usize = 6;

    static DLL_REF_COUNT: AtomicU32 = AtomicU32::new(0);
    static DLL_MODULE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

    #[derive(Clone, Copy)]
    enum MenuAction {
        OpenArchive,
        ExtractHere,
        ExtractFolder,
        QuickCompressZip,
        OpenCompressDialog,
    }

    struct RenderRow {
        indent: u8,
        text: String,
        icon: Option<HICON>,
        is_muted: bool,
    }

    struct MenuState {
        selected_paths: Vec<PathBuf>,
        archive_path: Option<PathBuf>,
        actions: Vec<MenuAction>,
        preview_cmd_id: Option<u32>,
        rows: Vec<RenderRow>,
        owned_icons: Vec<HICON>,
        owned_bitmaps: Vec<HBITMAP>,
        menu_font: Option<HFONT>,
        icon_size: i32,
    }

    impl Default for MenuState {
        fn default() -> Self {
            Self {
                selected_paths: Vec::new(),
                archive_path: None,
                actions: Vec::new(),
                preview_cmd_id: None,
                rows: Vec::new(),
                owned_icons: Vec::new(),
                owned_bitmaps: Vec::new(),
                menu_font: None,
                icon_size: 16,
            }
        }
    }

    impl MenuState {
        fn clear_gdi(&mut self) {
            for hicon in self.owned_icons.drain(..) {
                if !hicon.is_invalid() {
                    unsafe {
                        let _ = DestroyIcon(hicon);
                    }
                }
            }
            for hbm in self.owned_bitmaps.drain(..) {
                if !hbm.is_invalid() {
                    unsafe {
                        let _ = DeleteObject(HGDIOBJ(hbm.0));
                    }
                }
            }
            if let Some(hfont) = self.menu_font.take() {
                if !hfont.is_invalid() {
                    unsafe {
                        let _ = DeleteObject(HGDIOBJ(hfont.0));
                    }
                }
            }
            self.rows.clear();
            self.actions.clear();
            self.preview_cmd_id = None;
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

    struct LayoutMetrics {
        icon_size: i32,
        left_pad: i32,
        right_pad: i32,
        icon_text_gap: i32,
        indent_step: i32,
        row_height: i32,
        header_extra: i32,
        top_pad: i32,
        bottom_pad: i32,
    }

    impl LayoutMetrics {
        fn from_icon_size(icon_size: i32) -> Self {
            let s = icon_size.max(16);
            Self {
                icon_size: s,
                left_pad: (s / 8).max(2),
                right_pad: (s / 2).max(6),
                icon_text_gap: (s / 5).max(3),
                indent_step: (s * 3 / 4).max(12),
                row_height: s + 4,
                header_extra: (s / 8).max(2),
                top_pad: (s / 4).max(3),
                bottom_pad: (s / 4).max(3),
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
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

    fn hicon_to_menu_bitmap(hicon: HICON) -> Option<HBITMAP> {
        if hicon.is_invalid() {
            return None;
        }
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
        let mut premul_bgra = vec![0u8; byte_len];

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
            if has_alpha {
                for (dst, src) in premul_bgra
                    .chunks_exact_mut(4)
                    .zip(color_bgra.chunks_exact(4))
                {
                    let a = src[3] as u32;
                    dst[0] = ((src[0] as u32 * a + 127) / 255) as u8;
                    dst[1] = ((src[1] as u32 * a + 127) / 255) as u8;
                    dst[2] = ((src[2] as u32 * a + 127) / 255) as u8;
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
                    let transparent = mask_lines > 0 && mask_bgra[off] != 0;
                    if transparent {
                        premul_bgra[off..off + 4].copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        premul_bgra[off] = color_bgra[off];
                        premul_bgra[off + 1] = color_bgra[off + 1];
                        premul_bgra[off + 2] = color_bgra[off + 2];
                        premul_bgra[off + 3] = 255;
                    }
                }
            } else {
                for (dst, src) in premul_bgra
                    .chunks_exact_mut(4)
                    .zip(color_bgra.chunks_exact(4))
                {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 255;
                }
            }
        } else {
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
            for i in 0..pixel_count {
                let off = i * 4;
                let and_bit = mask_bgra[off] != 0;
                let xor_bit = mask_bgra[byte_len + off] != 0;
                let px = match (and_bit, xor_bit) {
                    (true, false) => [0, 0, 0, 0],
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, true) => [96, 96, 96, 192],
                };
                premul_bgra[off..off + 4].copy_from_slice(&px);
            }
        }

        let mut bits: *mut c_void = ptr::null_mut();
        let dib_bmi = top_down_bmi(width as i32, height as i32);
        let hbm = unsafe {
            CreateDIBSection(
                Some(dc.0),
                &dib_bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
        }
        .ok()?;
        if hbm.is_invalid() || bits.is_null() {
            if !hbm.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(hbm.0));
                }
            }
            return None;
        }
        unsafe {
            ptr::copy_nonoverlapping(premul_bgra.as_ptr(), bits as *mut u8, byte_len);
        }
        Some(hbm)
    }

    fn load_embedded_app_icon(icon_size: i32) -> Option<HICON> {
        let hinst_raw = DLL_MODULE.load(Ordering::Relaxed);
        if hinst_raw.is_null() {
            return None;
        }
        let hinst = HINSTANCE(hinst_raw);
        let size = icon_size.max(16);
        let handle = unsafe {
            LoadImageW(
                Some(hinst),
                PCWSTR(1usize as *const u16),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
        }
        .ok()?;
        let hicon = HICON(handle.0);
        if hicon.is_invalid() {
            None
        } else {
            Some(hicon)
        }
    }

    fn fetch_shell_small_icon(
        probe: &str,
        attrs: FILE_FLAGS_AND_ATTRIBUTES,
    ) -> Option<HICON> {
        let wide = to_wide_null(probe);
        let mut sfi = SHFILEINFOW::default();
        let res = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                attrs,
                Some(&mut sfi),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            )
        };
        if res == 0 || sfi.hIcon.is_invalid() {
            None
        } else {
            Some(sfi.hIcon)
        }
    }

    struct MenuIconBank {
        folder_icon: Option<HICON>,
        file_icons: HashMap<String, Option<HICON>>,
        owned: Vec<HICON>,
    }

    impl MenuIconBank {
        fn new() -> Self {
            Self {
                folder_icon: None,
                file_icons: HashMap::new(),
                owned: Vec::new(),
            }
        }

        fn register_owned(&mut self, icon: Option<HICON>) -> Option<HICON> {
            if let Some(hicon) = icon {
                if !hicon.is_invalid() {
                    self.owned.push(hicon);
                    return Some(hicon);
                }
            }
            None
        }

        fn folder(&mut self) -> Option<HICON> {
            if let Some(hicon) = self.folder_icon {
                return Some(hicon);
            }
            let icon = fetch_shell_small_icon("folder", FILE_ATTRIBUTE_DIRECTORY);
            let res = self.register_owned(icon);
            if res.is_some() {
                self.folder_icon = res;
            }
            res
        }

        fn file_for_name(&mut self, file_name: &str) -> Option<HICON> {
            let ext = Path::new(file_name)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let key = if ext.is_empty() {
                "<FILE>".to_string()
            } else {
                format!(".{}", ext)
            };
            if let Some(cached) = self.file_icons.get(&key) {
                return *cached;
            }
            let probe = if ext.is_empty() {
                "file".to_string()
            } else {
                format!("a.{}", ext)
            };
            let icon = fetch_shell_small_icon(&probe, FILE_ATTRIBUTE_NORMAL);
            let res = self.register_owned(icon);
            self.file_icons.insert(key, res);
            res
        }
    }

    fn create_system_menu_font() -> Option<HFONT> {
        let mut ncm: NONCLIENTMETRICSW = unsafe { zeroed() };
        ncm.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                ncm.cbSize,
                Some(&mut ncm as *mut NONCLIENTMETRICSW as *mut c_void),
                Default::default(),
            )
        }
        .is_ok();
        if !ok {
            return None;
        }
        let hfont = unsafe { CreateFontIndirectW(&ncm.lfMenuFont) };
        if hfont.is_invalid() {
            None
        } else {
            Some(hfont)
        }
    }

    fn get_item_ftype(hmenu: HMENU, pos: u32) -> Option<u32> {
        let mut mii = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE,
            ..Default::default()
        };
        if unsafe { GetMenuItemInfoW(hmenu, pos, true, &mut mii) }.is_ok() {
            Some(mii.fType.0)
        } else {
            None
        }
    }

    fn is_separator_at(hmenu: HMENU, pos: u32) -> bool {
        get_item_ftype(hmenu, pos).is_some_and(|t| (t & MFT_SEPARATOR.0) != 0)
    }

    fn insert_separator_at(hmenu: HMENU, pos: u32) -> bool {
        let mii = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE,
            fType: MFT_SEPARATOR,
            ..Default::default()
        };
        unsafe { InsertMenuItemW(hmenu, pos, true, &mii) }.is_ok()
    }

    fn insert_action_item_at(
        hmenu: HMENU,
        pos: u32,
        cmd_id: u32,
        text: &str,
        bitmap: Option<HBITMAP>,
    ) -> bool {
        let mut wide = to_wide_null(text);
        let mut mask = MIIM_STRING | MIIM_ID;
        if bitmap.is_some() {
            mask |= MIIM_BITMAP;
        }
        let mii = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: mask,
            wID: cmd_id,
            dwTypeData: PWSTR(wide.as_mut_ptr()),
            hbmpItem: bitmap.unwrap_or_default(),
            ..Default::default()
        };
        unsafe { InsertMenuItemW(hmenu, pos, true, &mii) }.is_ok()
    }

    fn insert_preview_item_at(hmenu: HMENU, pos: u32, cmd_id: u32) -> bool {
        let mii = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE | MIIM_ID | MIIM_DATA,
            fType: MFT_OWNERDRAW,
            wID: cmd_id,
            dwItemData: cmd_id as usize,
            ..Default::default()
        };
        unsafe { InsertMenuItemW(hmenu, pos, true, &mii) }.is_ok()
    }

    fn read_registered_tinyarc_exe() -> Option<PathBuf> {
        let subkey_w =
            to_wide_null(&format!("Software\\Classes\\CLSID\\{}", CLSID_TINYARC_PREVIEW_STR));
        let value_w = to_wide_null("TinyArcExe");
        let mut buf = vec![0u16; 1024];
        let mut byte_len = (buf.len() * 2) as u32;

        let err = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                PCWSTR(value_w.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut byte_len),
            )
        };
        if err != ERROR_SUCCESS || byte_len < 2 {
            return None;
        }
        let char_len = (byte_len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..char_len]);
        let trimmed = s.trim_end_matches('\0').trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        if path.is_file() {
            Some(path)
        } else {
            None
        }
    }

    fn resolve_tinyarc_exe() -> Option<PathBuf> {
        if let Some(reg_path) = read_registered_tinyarc_exe() {
            return Some(reg_path);
        }
        let hmod_raw = DLL_MODULE.load(Ordering::Relaxed);
        if hmod_raw.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetModuleFileNameW(Some(HMODULE(hmod_raw)), &mut buf) } as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let dll_path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        let exe_path = dll_path.parent()?.join("tinyarc.exe");
        if exe_path.is_file() {
            Some(exe_path)
        } else {
            None
        }
    }

    fn suggest_quick_zip_name(paths: &[PathBuf]) -> String {
        let base = if paths.len() == 1 {
            let p = &paths[0];
            if p.is_file() {
                p.file_stem().or_else(|| p.file_name())
            } else {
                p.file_name()
            }
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "archive".to_string())
        } else {
            paths
                .first()
                .and_then(|p| p.parent())
                .and_then(|d| d.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "archive".to_string())
        };
        format!("{}.zip", base)
    }

    fn spawn_tinyarc_with_targets(
        exe_path: &Path,
        direct_flag: &str,
        list_flag: &str,
        targets: &[PathBuf],
    ) -> std::io::Result<()> {
        let total_chars: usize = targets.iter().map(|p| p.as_os_str().len() + 3).sum();
        if targets.len() <= 8 && total_chars <= 4000 {
            let mut cmd = Command::new(exe_path);
            cmd.arg(direct_flag);
            for path in targets {
                cmd.arg(path);
            }
            cmd.spawn().map(|_| ())
        } else {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let list_path = std::env::temp_dir()
                .join(format!("tinyarc_ctx_{}_{}.txt", std::process::id(), nanos));
            let content = targets
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            fs::write(&list_path, content.as_bytes())?;
            match Command::new(exe_path).arg(list_flag).arg(&list_path).spawn() {
                Ok(_) => Ok(()),
                Err(err) => {
                    let _ = fs::remove_file(&list_path);
                    Err(err)
                }
            }
        }
    }

    #[implement(IShellExtInit, IContextMenu3)]
    struct TinyArcPreviewMenu {
        state: Mutex<MenuState>,
    }

    impl TinyArcPreviewMenu {
        fn new() -> Self {
            DLL_REF_COUNT.fetch_add(1, Ordering::SeqCst);
            Self {
                state: Mutex::new(MenuState::default()),
            }
        }

        fn handle_menu_message(
            &self,
            umsg: u32,
            _wparam: WPARAM,
            lparam: LPARAM,
            plresult: Option<*mut LRESULT>,
        ) -> windows::core::Result<()> {
            match umsg {
                WM_MEASUREITEM => {
                    if lparam.0 == 0 {
                        return Ok(());
                    }
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| windows::core::Error::from(E_FAIL))?;
                    let Some(cmd_id) = guard.preview_cmd_id else {
                        return Ok(());
                    };
                    let mis = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
                    if mis.CtlType != ODT_MENU
                        || (mis.itemID != cmd_id && mis.itemData != cmd_id as usize)
                    {
                        return Ok(());
                    }

                    let m = LayoutMetrics::from_icon_size(guard.icon_size);
                    let dc = DcGuard(unsafe { CreateCompatibleDC(None) });
                    let old_font = if !dc.0.is_invalid() {
                        guard
                            .menu_font
                            .map(|hfont| unsafe { SelectObject(dc.0, HGDIOBJ(hfont.0)) })
                    } else {
                        None
                    };

                    let mut max_w = m.icon_size * 12;
                    for row in &guard.rows {
                        let x_text = m.left_pad
                            + (row.indent as i32) * m.indent_step
                            + if row.icon.is_some() {
                                m.icon_size + m.icon_text_gap
                            } else {
                                0
                            };
                        let text_w = if !dc.0.is_invalid() && !row.text.is_empty() {
                            let wide: Vec<u16> = row.text.encode_utf16().collect();
                            let mut sz = SIZE::default();
                            if unsafe { GetTextExtentPoint32W(dc.0, &wide, &mut sz) }.as_bool() {
                                sz.cx
                            } else {
                                0
                            }
                        } else {
                            0
                        };
                        max_w = max_w.max(x_text + text_w + m.right_pad);
                    }

                    if let Some(old) = old_font {
                        if !old.is_invalid() {
                            unsafe {
                                let _ = SelectObject(dc.0, old);
                            }
                        }
                    }

                    let clamped_w = max_w.clamp(m.icon_size * 12, m.icon_size * 22);
                    let extra = if guard.rows.len() > 1 {
                        m.header_extra
                    } else {
                        0
                    };
                    let total_h =
                        m.top_pad + (guard.rows.len() as i32) * m.row_height + extra + m.bottom_pad;

                    mis.itemWidth = clamped_w.max(1) as u32;
                    mis.itemHeight = total_h.max(1) as u32;

                    if let Some(plr) = plresult {
                        if !plr.is_null() {
                            unsafe { *plr = LRESULT(1) };
                        }
                    }
                    Ok(())
                }
                WM_DRAWITEM => {
                    if lparam.0 == 0 {
                        return Ok(());
                    }
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| windows::core::Error::from(E_FAIL))?;
                    let Some(cmd_id) = guard.preview_cmd_id else {
                        return Ok(());
                    };
                    let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
                    if dis.CtlType != ODT_MENU
                        || (dis.itemID != cmd_id && dis.itemData != cmd_id as usize)
                    {
                        return Ok(());
                    }

                    let hdc = dis.hDC;
                    let rc = dis.rcItem;
                    let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
                    let bg_brush = unsafe {
                        GetSysColorBrush(if selected {
                            COLOR_HIGHLIGHT
                        } else {
                            COLOR_MENU
                        })
                    };
                    unsafe {
                        let _ = FillRect(hdc, &rc, bg_brush);
                    }

                    let old_font = guard
                        .menu_font
                        .map(|hfont| unsafe { SelectObject(hdc, HGDIOBJ(hfont.0)) });
                    unsafe {
                        let _ = SetBkMode(hdc, TRANSPARENT);
                    }

                    let m = LayoutMetrics::from_icon_size(guard.icon_size);
                    for (idx, row) in guard.rows.iter().enumerate() {
                        let mut y = rc.top + m.top_pad + (idx as i32) * m.row_height;
                        if idx > 0 {
                            y += m.header_extra;
                        }
                        let mut x = rc.left + m.left_pad + (row.indent as i32) * m.indent_step;

                        if let Some(hicon) = row.icon {
                            let icon_y = y + (m.row_height - m.icon_size) / 2;
                            unsafe {
                                let _ = DrawIconEx(
                                    hdc,
                                    x,
                                    icon_y,
                                    hicon,
                                    m.icon_size,
                                    m.icon_size,
                                    0,
                                    None,
                                    DI_NORMAL,
                                );
                            }
                            x += m.icon_size + m.icon_text_gap;
                        }

                        let color_idx = if selected {
                            COLOR_HIGHLIGHTTEXT
                        } else if row.is_muted {
                            COLOR_GRAYTEXT
                        } else {
                            COLOR_MENUTEXT
                        };
                        let color = unsafe { GetSysColor(color_idx) };
                        unsafe {
                            let _ = SetTextColor(hdc, COLORREF(color));
                        }

                        let mut text_rc = RECT {
                            left: x,
                            top: y,
                            right: (rc.right - m.right_pad).max(x),
                            bottom: y + m.row_height,
                        };
                        let mut wide: Vec<u16> = row.text.encode_utf16().collect();
                        if !wide.is_empty() {
                            unsafe {
                                let _ = DrawTextW(
                                    hdc,
                                    &mut wide,
                                    &mut text_rc,
                                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                                );
                            }
                        }
                    }

                    if let Some(old) = old_font {
                        if !old.is_invalid() {
                            unsafe {
                                let _ = SelectObject(hdc, old);
                            }
                        }
                    }

                    if let Some(plr) = plresult {
                        if !plr.is_null() {
                            unsafe { *plr = LRESULT(1) };
                        }
                    }
                    Ok(())
                }
                WM_MENUCHAR => {
                    if let Some(plr) = plresult {
                        if !plr.is_null() {
                            unsafe { *plr = LRESULT((MNC_IGNORE << 16) as isize) };
                        }
                    }
                    Ok(())
                }
                _ => Ok(()),
            }
        }
    }

    impl Drop for TinyArcPreviewMenu {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.state.lock() {
                guard.clear_gdi();
            }
            DLL_REF_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl IShellExtInit_Impl for TinyArcPreviewMenu_Impl {
        fn Initialize(
            &self,
            _pidlfolder: *const windows::Win32::UI::Shell::Common::ITEMIDLIST,
            pdtobj: windows::core::Ref<IDataObject>,
            _hkeyprogid: windows::Win32::System::Registry::HKEY,
        ) -> windows::core::Result<()> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(data_obj) = pdtobj.as_ref() else {
                    return Err(windows::core::Error::from(E_INVALIDARG));
                };

                let fmt = FORMATETC {
                    cfFormat: CF_HDROP.0,
                    ptd: ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                };

                let mut medium: STGMEDIUM = unsafe { data_obj.GetData(&fmt)? };
                struct MediumGuard(*mut STGMEDIUM);
                impl Drop for MediumGuard {
                    fn drop(&mut self) {
                        unsafe { ReleaseStgMedium(self.0) };
                    }
                }
                let _medium_guard = MediumGuard(&mut medium);

                let hdrop = HDROP(unsafe { medium.u.hGlobal.0 });
                if hdrop.0.is_null() {
                    return Err(windows::core::Error::from(E_FAIL));
                }

                let file_count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) };
                let mut selected_paths = Vec::with_capacity(file_count as usize);

                for idx in 0..file_count {
                    let needed = unsafe { DragQueryFileW(hdrop, idx, None) };
                    if needed > 0 {
                        let mut buf = vec![0u16; needed as usize + 1];
                        let copied =
                            unsafe { DragQueryFileW(hdrop, idx, Some(&mut buf)) } as usize;
                        if copied > 0 {
                            let path = PathBuf::from(String::from_utf16_lossy(&buf[..copied]));
                            if path.exists() {
                                selected_paths.push(path);
                            }
                        }
                    }
                }

                let selected_archive = if selected_paths.len() == 1
                    && selected_paths[0].is_file()
                    && ArchiveFormat::from_path(&selected_paths[0]).is_some()
                {
                    Some(selected_paths[0].clone())
                } else {
                    None
                };

                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| windows::core::Error::from(E_FAIL))?;
                guard.selected_paths = selected_paths;
                guard.archive_path = selected_archive;
                guard.clear_gdi();
                Ok(())
            }));

            match res {
                Ok(inner) => inner,
                Err(_) => Err(windows::core::Error::from(E_FAIL)),
            }
        }
    }

    impl IContextMenu_Impl for TinyArcPreviewMenu_Impl {
        fn QueryContextMenu(
            &self,
            hmenu: HMENU,
            indexmenu: u32,
            idcmdfirst: u32,
            idcmdlast: u32,
            uflags: u32,
        ) -> HRESULT {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if (uflags & CMF_DEFAULTONLY) != 0 || hmenu.is_invalid() {
                    return S_OK;
                }

                let Ok(mut guard) = self.state.lock() else {
                    return S_OK;
                };
                if guard.selected_paths.is_empty() {
                    return S_OK;
                }
                let selected_paths = guard.selected_paths.clone();
                let archive_path = guard.archive_path.clone();
                if idcmdlast < idcmdfirst {
                    return S_OK;
                }
                let max_commands = ((idcmdlast - idcmdfirst) as usize).saturating_add(1);
                if max_commands == 0 {
                    return S_OK;
                }

                guard.clear_gdi();

                let icon_size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
                let mut icons = MenuIconBank::new();
                let app_icon = icons.register_owned(load_embedded_app_icon(icon_size));
                let app_bitmap = app_icon.and_then(hicon_to_menu_bitmap);
                if let Some(hbm) = app_bitmap {
                    guard.owned_bitmaps.push(hbm);
                }

                let count = unsafe { GetMenuItemCount(Some(hmenu)) }.max(0) as u32;
                let mut preview_anchor = indexmenu.min(count);
                let mut action_pos = preview_anchor;

                // 직전에 이미 다른 아카이브 도구의 격리된 MFT_OWNERDRAW 미리보기 블록([구분선] + OWNERDRAW + [구분선])이 있으면
                // 액션 항목을 그 블록의 시작 구분선 앞(= 다른 압축 도구 액션들과 같은 위치)에 둔다.
                if preview_anchor >= 2 {
                    let mut probe = preview_anchor - 1;
                    if is_separator_at(hmenu, probe) && probe > 0 {
                        probe -= 1;
                    }
                    if get_item_ftype(hmenu, probe).is_some_and(|t| (t & MFT_OWNERDRAW.0) != 0)
                        && probe > 0
                    {
                        if is_separator_at(hmenu, probe - 1) {
                            action_pos = probe - 1;
                        } else {
                            action_pos = probe;
                        }
                    }
                }

                if let Some(archive_path) = archive_path {
                    let mut rows = Vec::new();
                    rows.push(RenderRow {
                        indent: 0,
                        text: "압축 파일 미리 보기".to_string(),
                        icon: app_icon,
                        is_muted: false,
                    });

                    match preview::load_preview(&archive_path) {
                        Ok(archive_preview) => {
                            for line in preview::flatten_inline_preview(
                                &archive_preview,
                                MAX_INLINE_PREVIEW_LINES,
                            ) {
                                let icon = if line.is_muted {
                                    None
                                } else if line.is_dir {
                                    icons.folder()
                                } else {
                                    icons.file_for_name(&line.name)
                                };
                                rows.push(RenderRow {
                                    indent: line.depth.saturating_add(1),
                                    text: line.name,
                                    icon,
                                    is_muted: line.is_muted,
                                });
                            }
                        }
                        Err(_) => {
                            rows.push(RenderRow {
                                indent: 1,
                                text: "(압축 목록을 읽을 수 없습니다)".to_string(),
                                icon: None,
                                is_muted: true,
                            });
                        }
                    }

                    guard.rows = rows;
                    guard.owned_icons = icons.owned;
                    guard.menu_font = create_system_menu_font();
                    guard.icon_size = icon_size;

                    if max_commands >= 4 {
                        let action_defs = [
                            (MenuAction::ExtractFolder, "폴더에 압축 풀기 (TinyArc)"),
                            (MenuAction::ExtractHere, "여기에 압축 풀기 (TinyArc)"),
                            (MenuAction::OpenArchive, "TinyArc로 열기"),
                        ];
                        for (action, label) in action_defs {
                            let cmd_id = idcmdfirst + guard.actions.len() as u32;
                            if insert_action_item_at(hmenu, action_pos, cmd_id, label, app_bitmap) {
                                guard.actions.push(action);
                                if action_pos <= preview_anchor {
                                    preview_anchor += 1;
                                }
                                action_pos += 1;
                            }
                        }
                    }

                    if guard.actions.len() < max_commands {
                        if preview_anchor > 0 && !is_separator_at(hmenu, preview_anchor - 1) {
                            if insert_separator_at(hmenu, preview_anchor) {
                                preview_anchor += 1;
                            }
                        }

                        let preview_cmd = idcmdfirst + guard.actions.len() as u32;
                        if insert_preview_item_at(hmenu, preview_anchor, preview_cmd) {
                            guard.actions.push(MenuAction::OpenArchive);
                            guard.preview_cmd_id = Some(preview_cmd);
                            preview_anchor += 1;

                            let new_count = unsafe { GetMenuItemCount(Some(hmenu)) }.max(0) as u32;
                            if preview_anchor < new_count && !is_separator_at(hmenu, preview_anchor) {
                                let _ = insert_separator_at(hmenu, preview_anchor);
                            }
                        }
                    }
                } else {
                    guard.owned_icons = icons.owned;
                    guard.icon_size = icon_size;

                    let quick_zip_label =
                        format!("\"{}\"로 빠른 압축 (TinyArc)", suggest_quick_zip_name(&selected_paths));
                    let compress_defs = [
                        (MenuAction::QuickCompressZip, quick_zip_label),
                        (
                            MenuAction::OpenCompressDialog,
                            "압축 설정 열기 (TinyArc)...".to_string(),
                        ),
                    ];
                    for (action, label) in compress_defs {
                        if guard.actions.len() >= max_commands {
                            break;
                        }
                        let cmd_id = idcmdfirst + guard.actions.len() as u32;
                        if insert_action_item_at(hmenu, action_pos, cmd_id, &label, app_bitmap) {
                            guard.actions.push(action);
                            action_pos += 1;
                        }
                    }
                }

                if guard.actions.is_empty() {
                    guard.clear_gdi();
                    S_OK
                } else {
                    HRESULT(guard.actions.len() as i32)
                }
            }));

            res.unwrap_or(S_OK)
        }

        fn InvokeCommand(&self, pici: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if pici.is_null() {
                    return Err(windows::core::Error::from(E_INVALIDARG));
                }
                let ici = unsafe { &*pici };
                let verb_raw = ici.lpVerb.0 as usize;
                if (verb_raw >> 16) != 0 {
                    return Err(windows::core::Error::from(E_INVALIDARG));
                }
                let offset = verb_raw & 0xFFFF;

                let (selected_paths, archive_path, action) = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| windows::core::Error::from(E_FAIL))?;
                    let Some(&action) = guard.actions.get(offset) else {
                        return Err(windows::core::Error::from(E_INVALIDARG));
                    };
                    (
                        guard.selected_paths.clone(),
                        guard.archive_path.clone(),
                        action,
                    )
                };

                let Some(exe_path) = resolve_tinyarc_exe() else {
                    return Err(windows::core::Error::from(E_FAIL));
                };

                let spawn_res: std::io::Result<()> = match action {
                    MenuAction::OpenArchive => {
                        let p = archive_path
                            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                        Command::new(&exe_path).arg(&p).spawn().map(|_| ())
                    }
                    MenuAction::ExtractHere => {
                        let p = archive_path
                            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                        Command::new(&exe_path)
                            .arg("--extract-here")
                            .arg(&p)
                            .spawn()
                            .map(|_| ())
                    }
                    MenuAction::ExtractFolder => {
                        let p = archive_path
                            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                        Command::new(&exe_path)
                            .arg("--extract-folder")
                            .arg(&p)
                            .spawn()
                            .map(|_| ())
                    }
                    MenuAction::QuickCompressZip => {
                        if selected_paths.is_empty() {
                            return Err(windows::core::Error::from(E_FAIL));
                        }
                        spawn_tinyarc_with_targets(
                            &exe_path,
                            "--compress-zip",
                            "--compress-zip-list",
                            &selected_paths,
                        )
                    }
                    MenuAction::OpenCompressDialog => {
                        if selected_paths.is_empty() {
                            return Err(windows::core::Error::from(E_FAIL));
                        }
                        spawn_tinyarc_with_targets(
                            &exe_path,
                            "--compress",
                            "--compress-list",
                            &selected_paths,
                        )
                    }
                };

                spawn_res.map_err(|_| windows::core::Error::from(E_FAIL))
            }));

            match res {
                Ok(inner) => inner,
                Err(_) => Err(windows::core::Error::from(E_FAIL)),
            }
        }

        fn GetCommandString(
            &self,
            _idcmd: usize,
            _utype: u32,
            _preserved: *const u32,
            _pszname: PSTR,
            _cchmax: u32,
        ) -> windows::core::Result<()> {
            Err(windows::core::Error::from(E_NOTIMPL))
        }
    }

    impl IContextMenu2_Impl for TinyArcPreviewMenu_Impl {
        fn HandleMenuMsg(
            &self,
            umsg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> windows::core::Result<()> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.handle_menu_message(umsg, wparam, lparam, None)
            }));
            match res {
                Ok(inner) => inner,
                Err(_) => Err(windows::core::Error::from(E_FAIL)),
            }
        }
    }

    impl IContextMenu3_Impl for TinyArcPreviewMenu_Impl {
        fn HandleMenuMsg2(
            &self,
            umsg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            plresult: *mut LRESULT,
        ) -> windows::core::Result<()> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.handle_menu_message(umsg, wparam, lparam, Some(plresult))
            }));
            match res {
                Ok(inner) => inner,
                Err(_) => Err(windows::core::Error::from(E_FAIL)),
            }
        }
    }

    #[implement(IClassFactory)]
    struct PreviewClassFactory;

    impl PreviewClassFactory {
        fn new() -> Self {
            DLL_REF_COUNT.fetch_add(1, Ordering::SeqCst);
            Self
        }
    }

    impl Drop for PreviewClassFactory {
        fn drop(&mut self) {
            DLL_REF_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl IClassFactory_Impl for PreviewClassFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: windows::core::Ref<windows::core::IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> windows::core::Result<()> {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if ppvobject.is_null() {
                    return Err(windows::core::Error::from(E_POINTER));
                }
                unsafe { *ppvobject = ptr::null_mut() };
                if !punkouter.is_null() {
                    return Err(windows::core::Error::from(CLASS_E_NOAGGREGATION));
                }
                let unknown: windows::core::IUnknown = TinyArcPreviewMenu::new().into();
                unsafe { unknown.query(riid, ppvobject).ok() }
            }));

            match res {
                Ok(inner) => inner,
                Err(_) => Err(windows::core::Error::from(E_FAIL)),
            }
        }

        fn LockServer(&self, flock: windows::core::BOOL) -> windows::core::Result<()> {
            if flock.as_bool() {
                DLL_REF_COUNT.fetch_add(1, Ordering::SeqCst);
            } else {
                DLL_REF_COUNT.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllMain(
        hinst_dll: HINSTANCE,
        fdw_reason: u32,
        _lpv_reserved: *const c_void,
    ) -> windows::core::BOOL {
        if fdw_reason == 1 {
            DLL_MODULE.store(hinst_dll.0, Ordering::Relaxed);
        }
        windows::core::BOOL(1)
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        let res = std::panic::catch_unwind(|| {
            if ppv.is_null() {
                return E_POINTER;
            }
            *ppv = ptr::null_mut();
            if rclsid.is_null() || riid.is_null() {
                return E_INVALIDARG;
            }
            if *rclsid != CLSID_TINYARC_PREVIEW {
                return CLASS_E_CLASSNOTAVAILABLE;
            }
            let factory: IClassFactory = PreviewClassFactory::new().into();
            factory.query(riid, ppv)
        });
        res.unwrap_or(E_FAIL)
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
        if DLL_REF_COUNT.load(Ordering::SeqCst) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }
}
