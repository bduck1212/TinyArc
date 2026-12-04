use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOutcome {
    Moved,
    Copied,
    Cancelled,
}

const DND_TEMP_PREFIX: &str = "tinyarc_dnd_";

pub fn cleanup_stale_dnd_temp_dirs() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(DND_TEMP_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub fn create_staging_dir() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "{}{}_{}",
        DND_TEMP_PREFIX,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("임시 드래그 폴더 생성 실패: {}", e))?;
    Ok(dir)
}

#[cfg(windows)]
pub fn is_left_mouse_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
pub fn is_left_mouse_down() -> bool {
    false
}

#[cfg(windows)]
pub fn start_file_drag(extracted_path: &Path) -> Result<DragOutcome, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{IDropSource, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{ILFree, IShellFolder, SHBindToParent, SHDoDragDrop, SHParseDisplayName};

    struct PidlGuard(*mut ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ILFree(Some(self.0)) };
            }
        }
    }

    let wide: Vec<u16> = OsStr::new(extracted_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut raw_pidl: *mut ITEMIDLIST = ptr::null_mut();
        SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut raw_pidl, 0, None)
            .map_err(|e| format!("경로 셸 변환 실패: {}", e))?;
        let pidl_guard = PidlGuard(raw_pidl);

        let mut child_pidl: *mut ITEMIDLIST = ptr::null_mut();
        let parent_folder: IShellFolder = SHBindToParent(pidl_guard.0, Some(&mut child_pidl))
            .map_err(|e| format!("상위 셸 폴더 바인딩 실패: {}", e))?;

        let children = [child_pidl as *const ITEMIDLIST];
        let data_object: IDataObject = parent_folder
            .GetUIObjectOf(HWND::default(), &children, None)
            .map_err(|e| format!("드래그 데이터 생성 실패: {}", e))?;

        let effect: DROPEFFECT = SHDoDragDrop(
            None,
            &data_object,
            None::<&IDropSource>,
            DROPEFFECT_COPY | DROPEFFECT_MOVE,
        )
        .map_err(|e| format!("드래그 작업 실패: {}", e))?;

        if effect == DROPEFFECT_NONE {
            Ok(DragOutcome::Cancelled)
        } else if (effect.0 & DROPEFFECT_MOVE.0) != 0 {
            Ok(DragOutcome::Moved)
        } else {
            Ok(DragOutcome::Copied)
        }
    }
}

#[cfg(not(windows))]
pub fn start_file_drag(_extracted_path: &Path) -> Result<DragOutcome, String> {
    Err("현재 OS에서는 외부 드래그 앤 드롭을 지원하지 않습니다.".to_string())
}
