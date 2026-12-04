use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_bin) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }

    None
}

fn main() {
    slint_build::compile("ui/app.slint").unwrap();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/tinyarc.ico");
        println!("cargo:rerun-if-changed=assets/tinyarc.rc");

        let rc_exe = find_rc_exe().expect("Windows SDK rc.exe를 찾을 수 없습니다.");
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let res_path = out_dir.join("tinyarc.res");

        let status = Command::new(rc_exe)
            .args([
                "/nologo",
                "/fo",
                res_path.to_str().unwrap(),
                "assets/tinyarc.rc",
            ])
            .status()
            .expect("rc.exe 실행 실패");
        assert!(status.success(), "rc.exe가 실패했습니다.");

        println!("cargo:rustc-link-arg-bin=tinyarc={}", res_path.display());
    }
}
