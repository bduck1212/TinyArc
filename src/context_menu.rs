use std::path::Path;

#[cfg(windows)]
const EXTENSIONS: [&str; 5] = [".zip", ".tar", ".gz", ".tgz", ".7z"];

#[cfg(windows)]
const LEGACY_SUBMENU_KEY: &str = "TinyArc";

#[cfg(windows)]
const MENU_KEYS: [&str; 3] = ["TinyArc.ExtractFolder", "TinyArc.ExtractHere", "TinyArc.Open"];

#[cfg(windows)]
const PREVIEW_CLSID: &str = "{9E4B7C2A-6F31-4D8E-B5A2-1C8D4E7F3A01}";

#[cfg(windows)]
const LEGACY_PREVIEW_HANDLER_NAME: &str = "TinyArcPreview";

#[cfg(windows)]
const STAR_HANDLER_NAME: &str = "zzTinyArc";

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
struct RegKeyGuard(windows::Win32::System::Registry::HKEY);

#[cfg(windows)]
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn set_reg_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let subkey_w = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    let create_err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if create_err != ERROR_SUCCESS {
        return Err(format!(
            "레지스트리 키 생성 실패 ({}): {:?}",
            subkey, create_err
        ));
    }
    let _guard = RegKeyGuard(hkey);

    let data_w = to_wide_null(data);
    let bytes = unsafe {
        std::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2)
    };
    let name_w = value_name.map(to_wide_null);
    let name_ptr = match &name_w {
        Some(w) => PCWSTR(w.as_ptr()),
        None => PCWSTR::null(),
    };

    let set_err = unsafe { RegSetValueExW(hkey, name_ptr, None, REG_SZ, Some(bytes)) };
    if set_err != ERROR_SUCCESS {
        return Err(format!(
            "레지스트리 값 저장 실패 ({}): {:?}",
            subkey, set_err
        ));
    }

    Ok(())
}

#[cfg(windows)]
fn delete_reg_tree(subkey: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};

    let subkey_w = to_wide_null(subkey);
    let err = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    if err != ERROR_SUCCESS && err != ERROR_FILE_NOT_FOUND {
        return Err(format!("레지스트리 삭제 실패 ({}): {:?}", subkey, err));
    }
    Ok(())
}

#[cfg(windows)]
fn notify_shell_assoc_changed() {
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

#[cfg(windows)]
pub fn is_registered() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ};

    let subkey_w =
        to_wide_null(&format!("Software\\Classes\\*\\shellex\\ContextMenuHandlers\\{}", STAR_HANDLER_NAME));
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if err == ERROR_SUCCESS {
        let _guard = RegKeyGuard(hkey);
        true
    } else {
        false
    }
}

#[cfg(not(windows))]
pub fn is_registered() -> bool {
    false
}

#[cfg(windows)]
fn shell_stage_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(base).join("TinyArc").join("shell"))
}

#[cfg(windows)]
fn cleanup_staged_shell_dlls() {
    let Some(dir) = shell_stage_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("tinyarc_shell_") && name.ends_with(".dll") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(windows)]
fn stage_shell_dll(src_dll: &Path) -> std::path::PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};

    cleanup_staged_shell_dlls();
    let Some(stage_dir) = shell_stage_dir() else {
        return src_dll.to_path_buf();
    };
    if std::fs::create_dir_all(&stage_dir).is_err() {
        return src_dll.to_path_buf();
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dst = stage_dir.join(format!("tinyarc_shell_{}.dll", millis));
    match std::fs::copy(src_dll, &dst) {
        Ok(_) => dst,
        Err(_) => src_dll.to_path_buf(),
    }
}

#[cfg(windows)]
pub fn register(exe_path: &Path) -> Result<(), String> {
    let exe = exe_path.display().to_string();

    // 기존 상단(shell) 및 확장자별 shellex 레거시 키 정리
    for ext in EXTENSIONS {
        let legacy = format!(
            "Software\\Classes\\SystemFileAssociations\\{}\\shell\\{}",
            ext, LEGACY_SUBMENU_KEY
        );
        delete_reg_tree(&legacy)?;

        for key_name in MENU_KEYS {
            let base = format!(
                "Software\\Classes\\SystemFileAssociations\\{}\\shell\\{}",
                ext, key_name
            );
            delete_reg_tree(&base)?;
        }

        let legacy_handler = format!(
            "Software\\Classes\\SystemFileAssociations\\{}\\shellex\\ContextMenuHandlers\\{}",
            ext, LEGACY_PREVIEW_HANDLER_NAME
        );
        delete_reg_tree(&legacy_handler)?;
    }

    let dll_path = exe_path
        .parent()
        .map(|p| p.join("tinyarc_shell.dll"))
        .filter(|p| p.is_file())
        .ok_or_else(|| "tinyarc_shell.dll 파일을 찾을 수 없습니다.".to_string())?;

    let registered_dll = stage_shell_dll(&dll_path);
    let clsid_key = format!("Software\\Classes\\CLSID\\{}", PREVIEW_CLSID);
    set_reg_sz(&clsid_key, None, "TinyArc Archive Preview")?;
    set_reg_sz(&clsid_key, Some("TinyArcExe"), &exe)?;
    let inproc_key = format!("{}\\InprocServer32", clsid_key);
    set_reg_sz(&inproc_key, None, &registered_dll.display().to_string())?;
    set_reg_sz(&inproc_key, Some("ThreadingModel"), "Apartment")?;

    // WinRAR/Bandizip과 같은 하단 셸 확장 영역에 배치되도록 * 및 Directory에 등록
    let star_handler_key = format!(
        "Software\\Classes\\*\\shellex\\ContextMenuHandlers\\{}",
        STAR_HANDLER_NAME
    );
    set_reg_sz(&star_handler_key, None, PREVIEW_CLSID)?;

    let dir_handler_key = format!(
        "Software\\Classes\\Directory\\shellex\\ContextMenuHandlers\\{}",
        STAR_HANDLER_NAME
    );
    set_reg_sz(&dir_handler_key, None, PREVIEW_CLSID)?;

    notify_shell_assoc_changed();
    Ok(())
}

#[cfg(not(windows))]
pub fn register(_exe_path: &Path) -> Result<(), String> {
    Err("현재 OS에서는 탐색기 컨텍스트 메뉴 등록을 지원하지 않습니다.".to_string())
}

#[cfg(windows)]
pub fn unregister() -> Result<(), String> {
    for ext in EXTENSIONS {
        let legacy = format!(
            "Software\\Classes\\SystemFileAssociations\\{}\\shell\\{}",
            ext, LEGACY_SUBMENU_KEY
        );
        delete_reg_tree(&legacy)?;

        for key_name in MENU_KEYS {
            let base = format!(
                "Software\\Classes\\SystemFileAssociations\\{}\\shell\\{}",
                ext, key_name
            );
            delete_reg_tree(&base)?;
        }

        let handler_key = format!(
            "Software\\Classes\\SystemFileAssociations\\{}\\shellex\\ContextMenuHandlers\\{}",
            ext, LEGACY_PREVIEW_HANDLER_NAME
        );
        delete_reg_tree(&handler_key)?;
    }

    let star_handler_key = format!(
        "Software\\Classes\\*\\shellex\\ContextMenuHandlers\\{}",
        STAR_HANDLER_NAME
    );
    delete_reg_tree(&star_handler_key)?;

    let dir_handler_key = format!(
        "Software\\Classes\\Directory\\shellex\\ContextMenuHandlers\\{}",
        STAR_HANDLER_NAME
    );
    delete_reg_tree(&dir_handler_key)?;

    let clsid_key = format!("Software\\Classes\\CLSID\\{}", PREVIEW_CLSID);
    delete_reg_tree(&clsid_key)?;
    cleanup_staged_shell_dlls();

    notify_shell_assoc_changed();
    Ok(())
}

#[cfg(not(windows))]
pub fn unregister() -> Result<(), String> {
    Err("현재 OS에서는 탐색기 컨텍스트 메뉴 해제를 지원하지 않습니다.".to_string())
}
