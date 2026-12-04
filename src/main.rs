#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod archive;
mod context_menu;
mod drag_out;
mod encoding;
mod icons;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use archive::{
    ArchiveEntry, ArchiveFormat, ArchiveTree, CompressionLevel, FileListItem, SortColumn,
};
use drag_out::DragOutcome;
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::{ModelRc, SharedString, VecModel};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::keyboard::{Key, NamedKey};

slint::include_modules!();

#[derive(Default)]
struct NavHistory {
    entries: Vec<String>,
    cursor: usize,
}

impl NavHistory {
    fn reset(&mut self, initial: String) {
        self.entries = vec![initial];
        self.cursor = 0;
    }

    fn visit(&mut self, path: String) -> bool {
        if self.entries.get(self.cursor).map(String::as_str) == Some(path.as_str()) {
            return false;
        }
        if !self.entries.is_empty() {
            self.entries.truncate(self.cursor + 1);
        }
        self.entries.push(path);
        self.cursor = self.entries.len() - 1;
        true
    }

    fn go_back(&mut self) -> Option<&str> {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.entries.get(self.cursor).map(String::as_str)
        } else {
            None
        }
    }

    fn go_forward(&mut self) -> Option<&str> {
        if self.cursor + 1 < self.entries.len() {
            self.cursor += 1;
            self.entries.get(self.cursor).map(String::as_str)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    #[cfg(test)]
    fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }
}

#[derive(Default)]
struct CompressDraft {
    targets: Vec<PathBuf>,
    output_path: Option<PathBuf>,
    format_index: i32,
    custom_output: bool,
}

#[derive(Clone)]
struct PendingCompressJob {
    targets: Vec<PathBuf>,
    output_path: PathBuf,
    level: CompressionLevel,
    split_bytes: Option<u64>,
}

struct ExplorerState {
    archive_path: Option<PathBuf>,
    archive_total_summary: String,
    tree: Option<ArchiveTree>,
    expanded: HashSet<String>,
    selected_folder: String,
    current_items: Vec<FileListItem>,
    history: NavHistory,
    sort_column: SortColumn,
    sort_ascending: bool,
    compress_draft: CompressDraft,
    pending_compress_job: Option<PendingCompressJob>,
    add_targets: Vec<PathBuf>,
    pending_drop_paths: Vec<PathBuf>,
}

impl Default for ExplorerState {
    fn default() -> Self {
        Self {
            archive_path: None,
            archive_total_summary: String::new(),
            tree: None,
            expanded: HashSet::new(),
            selected_folder: String::new(),
            current_items: Vec::new(),
            history: NavHistory::default(),
            sort_column: SortColumn::Name,
            sort_ascending: true,
            compress_draft: CompressDraft::default(),
            pending_compress_job: None,
            add_targets: Vec::new(),
            pending_drop_paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Normal,
    OpenArchive(PathBuf),
    OpenEntry {
        archive_path: PathBuf,
        entry_path: String,
    },
    ExtractToFolder(PathBuf),
    ExtractHere(PathBuf),
    CompressQuickZip(Vec<PathBuf>),
    CompressDialog(Vec<PathBuf>),
    RegisterContextMenu,
    UnregisterContextMenu,
}

fn read_targets_list_file(list_path: &Path) -> Vec<PathBuf> {
    let paths = match fs::read_to_string(list_path) {
        Ok(content) => content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect(),
        Err(_) => Vec::new(),
    };
    let _ = fs::remove_file(list_path);
    paths
}

fn parse_cli_action(args: &[OsString]) -> CliAction {
    let mut iter = args.iter().skip(1);
    let Some(first) = iter.next() else {
        return CliAction::Normal;
    };

    let flag = first.to_string_lossy();
    match flag.as_ref() {
        "--register-context-menu" => CliAction::RegisterContextMenu,
        "--unregister-context-menu" => CliAction::UnregisterContextMenu,
        "--extract-folder" => match iter.next() {
            Some(path) => CliAction::ExtractToFolder(PathBuf::from(path)),
            None => CliAction::Normal,
        },
        "--extract-here" => match iter.next() {
            Some(path) => CliAction::ExtractHere(PathBuf::from(path)),
            None => CliAction::Normal,
        },
        "--compress-zip" => {
            let paths: Vec<PathBuf> = iter.map(PathBuf::from).collect();
            if paths.is_empty() {
                CliAction::Normal
            } else {
                CliAction::CompressQuickZip(paths)
            }
        }
        "--compress-zip-list" => match iter.next() {
            Some(list_path) => {
                let paths = read_targets_list_file(Path::new(list_path));
                if paths.is_empty() {
                    CliAction::Normal
                } else {
                    CliAction::CompressQuickZip(paths)
                }
            }
            None => CliAction::Normal,
        },
        "--compress" => {
            let paths: Vec<PathBuf> = iter.map(PathBuf::from).collect();
            if paths.is_empty() {
                CliAction::Normal
            } else {
                CliAction::CompressDialog(paths)
            }
        }
        "--compress-list" => match iter.next() {
            Some(list_path) => {
                let paths = read_targets_list_file(Path::new(list_path));
                if paths.is_empty() {
                    CliAction::Normal
                } else {
                    CliAction::CompressDialog(paths)
                }
            }
            None => CliAction::Normal,
        },
        "--open-entry" => match (iter.next(), iter.next()) {
            (Some(archive_path), Some(entry_path)) => CliAction::OpenEntry {
                archive_path: PathBuf::from(archive_path),
                entry_path: entry_path.to_string_lossy().into_owned(),
            },
            _ => CliAction::Normal,
        },
        _ => CliAction::OpenArchive(PathBuf::from(first)),
    }
}

fn compute_extract_destination(archive_path: &Path, into_named_folder: bool) -> PathBuf {
    let parent = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if !into_named_folder {
        return parent.to_path_buf();
    }

    let file_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extracted".to_string());
    let lower_full = file_name.to_lowercase();
    let effective = if lower_full.ends_with(".001") && file_name.len() > 4 {
        &file_name[..file_name.len() - 4]
    } else {
        file_name.as_str()
    };
    let lower = effective.to_lowercase();
    let stem = if lower.ends_with(".tar.gz") {
        &effective[..effective.len() - 7]
    } else if lower.ends_with(".tgz") || lower.ends_with(".tar") || lower.ends_with(".zip") {
        &effective[..effective.len() - 4]
    } else if lower.ends_with(".7z") {
        &effective[..effective.len() - 3]
    } else {
        Path::new(effective)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(effective)
    };
    let folder_name = if stem.is_empty() { "extracted" } else { stem };
    archive::unique_dest_path(parent, folder_name, true)
}

fn suggest_quick_zip_output_path(targets: &[PathBuf]) -> Option<PathBuf> {
    let first = targets.first()?;
    let parent = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = if targets.len() == 1 {
        if first.is_file() {
            first.file_stem().or_else(|| first.file_name())
        } else {
            first.file_name()
        }
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "archive".to_string())
    } else {
        parent
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "archive".to_string())
    };
    Some(archive::unique_dest_path(
        parent,
        &format!("{}.zip", base),
        false,
    ))
}

fn create_progress_window(
    window_title: &str,
    headline: &str,
    detail: &str,
    quit_on_close: bool,
) -> Result<ProgressWindow, slint::PlatformError> {
    let dialog = ProgressWindow::new()?;
    dialog.set_window_title(window_title.into());
    dialog.set_headline(headline.into());
    dialog.set_detail_text(detail.into());
    dialog.set_percent_text("".into());
    dialog.set_indeterminate(true);
    dialog.set_progress(0.0);
    dialog.set_is_done(false);
    dialog.set_has_error(false);

    if quit_on_close {
        dialog.on_close_requested(|| {
            let _ = slint::quit_event_loop();
        });
        dialog.window().on_close_requested(|| {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    } else {
        let dialog_weak = dialog.as_weak();
        dialog.on_close_requested(move || {
            if let Some(d) = dialog_weak.upgrade() {
                let _ = d.hide();
            }
        });
    }

    let dialog_weak = dialog.as_weak();
    dialog.window().on_winit_window_event(move |_window, event| {
        if let WindowEvent::KeyboardInput { event, .. } = event {
            if event.state == ElementState::Pressed
                && !event.repeat
                && matches!(
                    event.logical_key,
                    Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)
                )
            {
                if let Some(d) = dialog_weak.upgrade() {
                    if d.get_has_error() || d.get_is_done() {
                        d.invoke_close_requested();
                        return EventResult::PreventDefault;
                    }
                }
            }
        }
        EventResult::Propagate
    });

    Ok(dialog)
}

fn finish_progress_window_ok(dialog: &ProgressWindow, headline: &str, detail: &str) {
    dialog.set_is_done(true);
    dialog.set_has_error(false);
    dialog.set_indeterminate(false);
    dialog.set_progress(1.0);
    dialog.set_percent_text("100%".into());
    dialog.set_headline(headline.into());
    dialog.set_detail_text(detail.into());
}

fn finish_progress_window_err(dialog: &ProgressWindow, headline: &str, err: &str) {
    dialog.set_has_error(true);
    dialog.set_is_done(false);
    dialog.set_indeterminate(false);
    dialog.set_percent_text("".into());
    dialog.set_headline(headline.into());
    dialog.set_detail_text(err.into());
}

fn update_progress_window(dialog: &ProgressWindow, done: usize, total: usize, name: &str) {
    if total > 0 {
        let ratio = ((done as f32) / (total as f32)).clamp(0.0, 1.0);
        let pct = ((ratio * 100.0).round() as i32).clamp(0, 100);
        dialog.set_indeterminate(false);
        dialog.set_progress(ratio);
        dialog.set_percent_text(format!("{}%", pct).into());
        dialog.set_detail_text(format!("({}/{}) {}", done, total, name).into());
    } else {
        dialog.set_indeterminate(true);
        dialog.set_percent_text("".into());
        dialog.set_detail_text(format!("({}개) {}", done, name).into());
    }
}

fn run_quick_zip(targets: Vec<PathBuf>) -> Result<(), slint::PlatformError> {
    let valid_targets: Vec<PathBuf> = targets.into_iter().filter(|p| p.exists()).collect();
    let Some(output_path) = suggest_quick_zip_output_path(&valid_targets) else {
        let dialog = create_progress_window(
            "TinyArc - 압축 실패",
            "압축 실패",
            "압축할 대상 파일이나 폴더를 찾을 수 없습니다.",
            true,
        )?;
        dialog.set_has_error(true);
        return dialog.run();
    };

    let out_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| output_path.display().to_string());

    let dialog = create_progress_window(
        &format!("TinyArc - 압축 중: {}", out_name),
        &format!("압축 중: {}", out_name),
        &format!("대상 파일: {}", output_path.display()),
        true,
    )?;

    let dialog_weak = dialog.as_weak();
    std::thread::spawn(move || {
        let mut last_tick = Instant::now() - Duration::from_millis(100);
        let result = archive::compress_paths(
            &valid_targets,
            &output_path,
            CompressionLevel::Normal,
            |done, total, name| {
                let is_last = total > 0 && done >= total;
                if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                    last_tick = Instant::now();
                    let dialog_cb = dialog_weak.clone();
                    let name = name.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(d) = dialog_cb.upgrade() {
                            update_progress_window(&d, done, total, &name);
                        }
                    });
                }
            },
        );

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(d) = dialog_weak.upgrade() {
                match result {
                    Ok(count) => {
                        finish_progress_window_ok(
                            &d,
                            &format!("압축 완료: {}", out_name),
                            &format!("{}개 항목 -> {}", count, output_path.display()),
                        );
                    }
                    Err(err) => {
                        finish_progress_window_err(&d, "압축 실패", &err);
                    }
                }
            }
        });
    });

    dialog.run()
}

fn run_quick_extract(archive_path: PathBuf, into_named_folder: bool) -> Result<(), slint::PlatformError> {
    let file_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| archive_path.display().to_string());
    let dest_dir = compute_extract_destination(&archive_path, into_named_folder);

    let dialog = create_progress_window(
        &format!("TinyArc - 압축 풀기: {}", file_name),
        &format!("압축 푸는 중: {}", file_name),
        &format!("대상 폴더: {}", dest_dir.display()),
        true,
    )?;

    let dialog_weak = dialog.as_weak();
    std::thread::spawn(move || {
        let mut last_tick = Instant::now() - Duration::from_millis(100);
        let result = archive::extract_archive(&archive_path, &dest_dir, |done, total, name| {
            let is_last = total > 0 && done >= total;
            if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                last_tick = Instant::now();
                let dialog_cb = dialog_weak.clone();
                let name = name.to_string();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(d) = dialog_cb.upgrade() {
                        update_progress_window(&d, done, total, &name);
                    }
                });
            }
        });

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(d) = dialog_weak.upgrade() {
                match result {
                    Ok(count) => {
                        finish_progress_window_ok(
                            &d,
                            &format!("압축 풀기 완료: {}", file_name),
                            &format!("{}개 항목 -> {}", count, dest_dir.display()),
                        );
                    }
                    Err(err) => {
                        finish_progress_window_err(&d, "압축 풀기 실패", &err);
                    }
                }
            }
        });
    });

    dialog.run()
}

fn split_first_volume_path(output_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.001", output_path.display()))
}

fn compress_conflict_path(output_path: &Path, split_bytes: Option<u64>) -> Option<PathBuf> {
    if split_bytes.is_some() {
        let first_part = split_first_volume_path(output_path);
        if first_part.exists() {
            return Some(first_part);
        }
    }
    if output_path.exists() {
        return Some(output_path.to_path_buf());
    }
    None
}

fn split_archive_base_and_ext(file_name: &str) -> (&str, &str) {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") && file_name.len() > 7 {
        let split_idx = file_name.len() - 7;
        return (&file_name[..split_idx], &file_name[split_idx..]);
    }
    if let Some(dot) = file_name.rfind('.') {
        if dot > 0 {
            return (&file_name[..dot], &file_name[dot..]);
        }
    }
    (file_name, "")
}

fn unique_compress_output_path(output_path: &Path, split_bytes: Option<u64>) -> PathBuf {
    if compress_conflict_path(output_path, split_bytes).is_none() {
        return output_path.to_path_buf();
    }
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "archive.zip".to_string());
    let (stem, ext) = split_archive_base_and_ext(&file_name);
    for idx in 2usize.. {
        let candidate = parent.join(format!("{} ({}){}", stem, idx, ext));
        if compress_conflict_path(&candidate, split_bytes).is_none() {
            return candidate;
        }
    }
    output_path.to_path_buf()
}

fn display_archive_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn start_standalone_compress_with_progress(
    dialog_weak: slint::Weak<CompressDialogWindow>,
    job: PendingCompressJob,
) {
    let out_name = display_archive_name(&job.output_path);
    let prog = match create_progress_window(
        &format!("TinyArc - 압축 중: {}", out_name),
        &format!("압축 중: {}", out_name),
        &format!("대상 파일: {}", job.output_path.display()),
        true,
    ) {
        Ok(p) => p,
        Err(err) => {
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text(format!("진행률 창을 열지 못했습니다: {}", err).into());
            }
            return;
        }
    };

    if prog.show().is_err() {
        let _ = slint::quit_event_loop();
        return;
    }
    if let Some(d) = dialog_weak.upgrade() {
        let _ = d.hide();
    }

    let prog_weak = prog.as_weak();
    std::thread::spawn(move || {
        let mut last_tick = Instant::now() - Duration::from_millis(100);
        let result = archive::compress_paths_with_split(
            &job.targets,
            &job.output_path,
            job.level,
            job.split_bytes,
            |done, total, name| {
                let is_last = total > 0 && done >= total;
                if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                    last_tick = Instant::now();
                    let prog_cb = prog_weak.clone();
                    let name = name.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(p) = prog_cb.upgrade() {
                            update_progress_window(&p, done, total, &name);
                        }
                    });
                }
            },
        );

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(p) = prog_weak.upgrade() {
                match result {
                    Ok(report) => {
                        let detail = if report.part_count > 1 {
                            format!(
                                "{}개 항목 ({}개 파일) -> {}",
                                report.entry_count,
                                report.part_count,
                                report.primary_output.display()
                            )
                        } else {
                            format!(
                                "{}개 항목 -> {}",
                                report.entry_count,
                                report.primary_output.display()
                            )
                        };
                        finish_progress_window_ok(
                            &p,
                            &format!("압축 완료: {}", out_name),
                            &detail,
                        );
                    }
                    Err(err) => {
                        finish_progress_window_err(&p, "압축 실패", &err);
                    }
                }
            }
        });
    });
}

fn refresh_standalone_compress_ui(dialog: &CompressDialogWindow, draft: &CompressDraft) {
    let items = build_compress_target_items(&draft.targets);
    dialog.set_targets(ModelRc::new(VecModel::from(items)));
    dialog.set_format_index(draft.format_index);
    let out_text = draft
        .output_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    dialog.set_output_path(out_text.into());

    let selected = dialog.get_selected_target();
    if selected < 0 || (selected as usize) >= draft.targets.len() {
        dialog.set_selected_target(-1);
    }
}

fn run_compress_dialog_only(targets: Vec<PathBuf>) -> Result<(), slint::PlatformError> {
    #[derive(Default)]
    struct DialogState {
        draft: CompressDraft,
        pending_job: Option<PendingCompressJob>,
    }

    let dialog = CompressDialogWindow::new()?;
    let state: Arc<Mutex<DialogState>> = Arc::new(Mutex::new(DialogState::default()));

    {
        let mut guard = state.lock().unwrap();
        add_compress_targets(&mut guard.draft, targets);
        refresh_standalone_compress_ui(&dialog, &guard.draft);
        dialog.set_level_index(2);
        dialog.set_split_index(0);
        dialog.set_custom_split_mb("".into());
        dialog.set_selected_target(-1);
        dialog.set_error_text("".into());
        dialog.set_conflict_path("".into());
        dialog.set_conflict_renamed_name("".into());
    }

    dialog.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });

    dialog.on_cancel(|| {
        let _ = slint::quit_event_loop();
    });

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_add_files(move || {
            let Some(files) = rfd::FileDialog::new()
                .set_title("압축할 파일 추가")
                .pick_files()
            else {
                return;
            };
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text("".into());
                let mut guard = state.lock().unwrap();
                add_compress_targets(&mut guard.draft, files);
                refresh_standalone_compress_ui(&d, &guard.draft);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_add_folder(move || {
            let Some(folder) = rfd::FileDialog::new()
                .set_title("압축할 폴더 추가")
                .pick_folder()
            else {
                return;
            };
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text("".into());
                let mut guard = state.lock().unwrap();
                add_compress_targets(&mut guard.draft, vec![folder]);
                refresh_standalone_compress_ui(&d, &guard.draft);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_remove_selected(move || {
            if let Some(d) = dialog_weak.upgrade() {
                let idx = d.get_selected_target();
                if idx < 0 {
                    return;
                }
                d.set_error_text("".into());
                let mut guard = state.lock().unwrap();
                if (idx as usize) < guard.draft.targets.len() {
                    guard.draft.targets.remove(idx as usize);
                    if !guard.draft.custom_output {
                        guard.draft.output_path =
                            suggest_output_path(&guard.draft.targets, guard.draft.format_index);
                    }
                    refresh_standalone_compress_ui(&d, &guard.draft);
                }
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_clear_targets(move || {
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text("".into());
                let mut guard = state.lock().unwrap();
                guard.draft.targets.clear();
                if !guard.draft.custom_output {
                    guard.draft.output_path = None;
                }
                refresh_standalone_compress_ui(&d, &guard.draft);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_select_format(move |format_idx| {
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text("".into());
                let mut guard = state.lock().unwrap();
                let draft = &mut guard.draft;
                draft.format_index = format_idx;
                if let Some(existing) = draft.output_path.take() {
                    draft.output_path = Some(replace_archive_extension(&existing, format_idx));
                } else {
                    draft.output_path = suggest_output_path(&draft.targets, format_idx);
                }
                refresh_standalone_compress_ui(&d, draft);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_edit_output(move |raw_text| {
            if let Some(d) = dialog_weak.upgrade() {
                d.set_error_text("".into());
            }
            let trimmed = trim_user_path_text(&raw_text);
            let mut guard = state.lock().unwrap();
            let draft = &mut guard.draft;
            if trimmed.is_empty() {
                draft.output_path = None;
                draft.custom_output = false;
            } else {
                let path = PathBuf::from(trimmed);
                if let Some(fmt) = ArchiveFormat::from_path(&path) {
                    if !archive::is_split_archive_path(&path) {
                        draft.format_index = format_to_index(fmt);
                        if let Some(d) = dialog_weak.upgrade() {
                            d.set_format_index(draft.format_index);
                        }
                    }
                }
                draft.output_path = Some(path);
                draft.custom_output = true;
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_pick_output(move || {
            let typed_text = dialog_weak
                .upgrade()
                .map(|d| d.get_output_path().to_string())
                .unwrap_or_default();
            let (current_output, targets, format_idx) = {
                let guard = state.lock().unwrap();
                let current = resolve_manual_output_path(&typed_text, guard.draft.format_index)
                    .or_else(|| guard.draft.output_path.clone());
                (
                    current,
                    guard.draft.targets.clone(),
                    guard.draft.format_index,
                )
            };

            let fallback = suggest_output_path(&targets, format_idx);
            let hint_path = current_output.as_ref().or(fallback.as_ref());
            if let Some(picked) = pick_save_archive_with_format(hint_path.map(PathBuf::as_path), format_idx) {
                if let Some(d) = dialog_weak.upgrade() {
                    d.set_error_text("".into());
                    let mut guard = state.lock().unwrap();
                    let draft = &mut guard.draft;
                    if let Some(fmt) = ArchiveFormat::from_path(&picked) {
                        draft.format_index = format_to_index(fmt);
                    }
                    draft.output_path = Some(picked);
                    draft.custom_output = true;
                    refresh_standalone_compress_ui(&d, draft);
                }
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_start(move || {
            let Some(d) = dialog_weak.upgrade() else {
                return;
            };
            d.set_error_text("".into());
            let typed_output = d.get_output_path().to_string();

            let (targets, output_path) = {
                let guard = state.lock().unwrap();
                let draft = &guard.draft;
                let out = resolve_manual_output_path(&typed_output, draft.format_index)
                    .or_else(|| draft.output_path.clone())
                    .or_else(|| suggest_output_path(&draft.targets, draft.format_index));
                (draft.targets.clone(), out)
            };

            if targets.is_empty() {
                d.set_error_text("압축할 파일이나 폴더를 추가해 주세요.".into());
                return;
            }
            let Some(output_path) = output_path else {
                d.set_error_text("저장할 압축 파일 경로를 입력해 주세요.".into());
                return;
            };

            let split_idx = d.get_split_index();
            let custom_mb = d.get_custom_split_mb().to_string();
            let split_bytes = match parse_split_size_bytes(split_idx, &custom_mb) {
                Ok(v) => v,
                Err(err) => {
                    d.set_error_text(err.into());
                    return;
                }
            };
            let level = CompressionLevel::from_index(d.get_level_index());
            let job = PendingCompressJob {
                targets,
                output_path,
                level,
                split_bytes,
            };

            if let Some(conflict) = compress_conflict_path(&job.output_path, job.split_bytes) {
                let renamed = unique_compress_output_path(&job.output_path, job.split_bytes);
                let renamed_name = display_archive_name(&renamed);
                state.lock().unwrap().pending_job = Some(job);
                d.set_conflict_path(conflict.display().to_string().into());
                d.set_conflict_renamed_name(renamed_name.into());
                return;
            }

            start_standalone_compress_with_progress(dialog_weak.clone(), job);
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_conflict_overwrite(move || {
            let job = state.lock().unwrap().pending_job.take();
            if let Some(d) = dialog_weak.upgrade() {
                d.set_conflict_path("".into());
                d.set_conflict_renamed_name("".into());
            }
            if let Some(job) = job {
                start_standalone_compress_with_progress(dialog_weak.clone(), job);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_conflict_rename(move || {
            let job = state.lock().unwrap().pending_job.take();
            if let Some(d) = dialog_weak.upgrade() {
                d.set_conflict_path("".into());
                d.set_conflict_renamed_name("".into());
            }
            if let Some(mut job) = job {
                job.output_path = unique_compress_output_path(&job.output_path, job.split_bytes);
                start_standalone_compress_with_progress(dialog_weak.clone(), job);
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.on_conflict_cancel(move || {
            state.lock().unwrap().pending_job = None;
            if let Some(d) = dialog_weak.upgrade() {
                d.set_conflict_path("".into());
                d.set_conflict_renamed_name("".into());
            }
        });
    }

    {
        let dialog_weak = dialog.as_weak();
        let state = Arc::clone(&state);
        dialog.window().on_winit_window_event(move |_window, event| match event {
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && event.logical_key == Key::Named(NamedKey::Escape)
                {
                    if let Some(d) = dialog_weak.upgrade() {
                        if !d.get_conflict_path().is_empty() {
                            d.invoke_conflict_cancel();
                        } else {
                            let _ = slint::quit_event_loop();
                        }
                        return EventResult::PreventDefault;
                    }
                }
                EventResult::Propagate
            }
            WindowEvent::HoveredFile(path) => {
                if let Some(d) = dialog_weak.upgrade() {
                    let name = display_archive_name(path);
                    d.set_drag_over_text(format!("압축 목록에 추가: {}", name).into());
                    d.set_is_drag_over(true);
                }
                EventResult::PreventDefault
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(d) = dialog_weak.upgrade() {
                    d.set_is_drag_over(false);
                }
                EventResult::PreventDefault
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(d) = dialog_weak.upgrade() {
                    d.set_is_drag_over(false);
                    d.set_error_text("".into());
                    let mut guard = state.lock().unwrap();
                    add_compress_targets(&mut guard.draft, vec![path.to_path_buf()]);
                    refresh_standalone_compress_ui(&d, &guard.draft);
                }
                EventResult::PreventDefault
            }
            _ => EventResult::Propagate,
        });
    }

    dialog.show()?;
    slint::run_event_loop()
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli_action = parse_cli_action(&args);

    match &cli_action {
        CliAction::RegisterContextMenu => {
            let exe = std::env::current_exe().unwrap_or_else(|e| {
                eprintln!("실행 파일 경로 확인 실패: {}", e);
                std::process::exit(1);
            });
            if let Err(err) = context_menu::register(&exe) {
                eprintln!("컨텍스트 메뉴 등록 실패: {}", err);
                std::process::exit(1);
            }
            return Ok(());
        }
        CliAction::UnregisterContextMenu => {
            if let Err(err) = context_menu::unregister() {
                eprintln!("컨텍스트 메뉴 해제 실패: {}", err);
                std::process::exit(1);
            }
            return Ok(());
        }
        CliAction::ExtractToFolder(path) => {
            return run_quick_extract(path.clone(), true);
        }
        CliAction::ExtractHere(path) => {
            return run_quick_extract(path.clone(), false);
        }
        CliAction::CompressQuickZip(targets) => {
            return run_quick_zip(targets.clone());
        }
        CliAction::CompressDialog(targets) => {
            return run_compress_dialog_only(targets.clone());
        }
        CliAction::OpenEntry {
            archive_path,
            entry_path,
        } => {
            cleanup_stale_open_temp_dirs();
            if let Err(err) = run_open_single_entry(archive_path, entry_path) {
                eprintln!("항목 열기 실패: {}", err);
                std::process::exit(1);
            }
            return Ok(());
        }
        CliAction::OpenArchive(_) | CliAction::Normal => {}
    }

    drag_out::cleanup_stale_dnd_temp_dirs();
    cleanup_stale_open_temp_dirs();

    let ui = AppWindow::new()?;
    ui.set_context_menu_registered(context_menu::is_registered());
    let state: Arc<Mutex<ExplorerState>> = Arc::new(Mutex::new(ExplorerState::default()));
    let is_dragging_out: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));

    // 설정 모달 및 탐색기 우클릭 메뉴 통합
    {
        let ui_weak = ui.as_weak();
        ui.on_open_settings_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_context_menu_registered(context_menu::is_registered());
                ui.set_settings_message("".into());
                ui.set_show_settings_dialog(true);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_close_settings_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_settings_dialog(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_set_context_menu_enabled(move |enabled| {
            if let Some(ui) = ui_weak.upgrade() {
                if enabled {
                    match std::env::current_exe() {
                        Ok(exe) => match context_menu::register(&exe) {
                            Ok(()) => {
                                ui.set_context_menu_registered(true);
                                ui.set_settings_message("우클릭 메뉴가 등록되었습니다.".into());
                            }
                            Err(err) => {
                                ui.set_context_menu_registered(context_menu::is_registered());
                                ui.set_settings_message(format!("등록 실패: {}", err).into());
                            }
                        },
                        Err(err) => {
                            ui.set_context_menu_registered(context_menu::is_registered());
                            ui.set_settings_message(format!("실행 파일 경로 오류: {}", err).into());
                        }
                    }
                } else {
                    match context_menu::unregister() {
                        Ok(()) => {
                            ui.set_context_menu_registered(false);
                            ui.set_settings_message("우클릭 메뉴가 해제되었습니다.".into());
                        }
                        Err(err) => {
                            ui.set_context_menu_registered(context_menu::is_registered());
                            ui.set_settings_message(format!("해제 실패: {}", err).into());
                        }
                    }
                }
            }
        });
    }

    // 열기
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_open_archive(move || {
            let picked = rfd::FileDialog::new()
                .set_title("압축 파일 열기")
                .add_filter("압축 파일", &["zip", "7z", "tar", "gz", "tgz", "001"])
                .pick_file();
            if let Some(path) = picked {
                load_archive_async(ui_weak.clone(), Arc::clone(&state), path, false);
            }
        });
    }

    // 파일 추가 창 열기 및 등록·제거·일괄 추가
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_files_to_archive(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                guard.add_targets.clear();
                ui.set_selected_add_target(-1);
                ui.set_add_delete_originals(false);
                ui.set_add_level_index(2);
                let supports_level = guard
                    .archive_path
                    .as_deref()
                    .and_then(ArchiveFormat::from_path)
                    != Some(ArchiveFormat::Tar);
                ui.set_archive_supports_compression_level(supports_level);
                refresh_add_dialog_ui(&ui, &guard);
                ui.set_show_add_dialog(true);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_close_add_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                state.lock().unwrap().add_targets.clear();
                ui.set_is_drag_over(false);
                ui.set_add_delete_originals(false);
                ui.set_selected_add_target(-1);
                ui.set_show_add_dialog(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_dialog_pick_files(move || {
            let Some(files) = rfd::FileDialog::new()
                .set_title("추가할 파일 추가")
                .pick_files()
            else {
                return;
            };
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                append_unique_paths(&mut guard.add_targets, files);
                refresh_add_dialog_ui(&ui, &guard);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_dialog_pick_folder(move || {
            let Some(folder) = rfd::FileDialog::new()
                .set_title("추가할 폴더 추가")
                .pick_folder()
            else {
                return;
            };
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                append_unique_paths(&mut guard.add_targets, vec![folder]);
                refresh_add_dialog_ui(&ui, &guard);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_dialog_remove_selected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let idx = ui.get_selected_add_target();
                if idx < 0 {
                    return;
                }
                let mut guard = state.lock().unwrap();
                if (idx as usize) < guard.add_targets.len() {
                    guard.add_targets.remove(idx as usize);
                    refresh_add_dialog_ui(&ui, &guard);
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_dialog_clear(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                guard.add_targets.clear();
                refresh_add_dialog_ui(&ui, &guard);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_add_dialog_commit(move || {
            let targets = {
                let mut guard = state.lock().unwrap();
                std::mem::take(&mut guard.add_targets)
            };
            let (delete_originals, level) = ui_weak
                .upgrade()
                .map(|ui| {
                    let del = ui.get_add_delete_originals();
                    let lvl = CompressionLevel::from_index(ui.get_add_level_index());
                    ui.set_is_drag_over(false);
                    ui.set_add_delete_originals(false);
                    ui.set_selected_add_target(-1);
                    ui.set_show_add_dialog(false);
                    (del, lvl)
                })
                .unwrap_or((false, CompressionLevel::Normal));
            if !targets.is_empty() {
                add_paths_to_archive_async(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    targets,
                    delete_originals,
                    level,
                );
            }
        });
    }

    // 선택 항목 제거
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_remove_selected_entry(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let row = ui.get_selected_file_row();
                remove_selected_entry_async(ui_weak.clone(), Arc::clone(&state), row);
            }
        });
    }

    // 드래그 작업 선택 모달
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_close_drop_action_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                state.lock().unwrap().pending_drop_paths.clear();
                ui.set_drop_delete_originals(false);
                ui.set_show_drop_action_dialog(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_drop_action_open_archive(move || {
            let first = {
                let mut guard = state.lock().unwrap();
                let path = guard.pending_drop_paths.first().cloned();
                guard.pending_drop_paths.clear();
                path
            };
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_drop_delete_originals(false);
                ui.set_show_drop_action_dialog(false);
            }
            if let Some(path) = first {
                load_archive_async(ui_weak.clone(), Arc::clone(&state), path, false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_drop_action_add_files(move || {
            let paths = {
                let mut guard = state.lock().unwrap();
                std::mem::take(&mut guard.pending_drop_paths)
            };
            let (delete_originals, level) = ui_weak
                .upgrade()
                .map(|ui| {
                    let del = ui.get_drop_delete_originals();
                    let lvl = CompressionLevel::from_index(ui.get_drop_level_index());
                    ui.set_drop_delete_originals(false);
                    ui.set_show_drop_action_dialog(false);
                    (del, lvl)
                })
                .unwrap_or((false, CompressionLevel::Normal));
            if !paths.is_empty() {
                add_paths_to_archive_async(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    paths,
                    delete_originals,
                    level,
                );
            }
        });
    }

    // 압축 풀기
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_extract_archive(move || {
            let archive_path = {
                let guard = state.lock().unwrap();
                guard.archive_path.clone()
            };
            let Some(archive_path) = archive_path else {
                return;
            };

            let Some(dest_dir) = rfd::FileDialog::new()
                .set_title("압축을 풀 폴더 선택")
                .pick_folder()
            else {
                return;
            };

            let file_name = display_archive_name(&archive_path);
            let prog = create_progress_window(
                &format!("TinyArc - 압축 풀기: {}", file_name),
                &format!("압축 푸는 중: {}", file_name),
                &format!("대상 폴더: {}", dest_dir.display()),
                false,
            )
            .ok();
            let prog_weak = prog.as_ref().map(|p| {
                let _ = p.show();
                p.as_weak()
            });

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(true);
                ui.set_progress(0.0);
                ui.set_progress_indeterminate(true);
                ui.set_status_text("압축 푸는 중...".into());
            }

            let ui_weak_bg = ui_weak.clone();
            std::thread::spawn(move || {
                let mut last_tick = Instant::now() - Duration::from_millis(100);
                let result = archive::extract_archive(&archive_path, &dest_dir, |done, total, name| {
                    let is_last = total > 0 && done >= total;
                    if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                        last_tick = Instant::now();
                        let ui_weak_cb = ui_weak_bg.clone();
                        let prog_weak_cb = prog_weak.clone();
                        let name = name.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(p) = prog_weak_cb.as_ref().and_then(|w| w.upgrade()) {
                                update_progress_window(&p, done, total, &name);
                            }
                            if let Some(ui) = ui_weak_cb.upgrade() {
                                if total > 0 {
                                    ui.set_progress_indeterminate(false);
                                    ui.set_progress((done as f32) / (total as f32));
                                    ui.set_status_text(
                                        format!("압축 푸는 중 ({}/{}): {}", done, total, name).into(),
                                    );
                                } else {
                                    ui.set_progress_indeterminate(true);
                                    ui.set_status_text(
                                        format!("압축 푸는 중 ({}개): {}", done, name).into(),
                                    );
                                }
                            }
                        });
                    }
                });

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        ui.set_is_busy(false);
                        ui.set_progress_indeterminate(false);
                        ui.set_progress(0.0);
                        match &result {
                            Ok(count) => {
                                ui.set_status_text(
                                    format!(
                                        "압축 해제 완료: {}개 항목 -> {}",
                                        count,
                                        dest_dir.display()
                                    )
                                    .into(),
                                );
                            }
                            Err(err) => {
                                ui.set_status_text(format!("오류: {}", err).into());
                            }
                        }
                    }
                    if let Some(p) = prog_weak.as_ref().and_then(|w| w.upgrade()) {
                        match result {
                            Ok(count) => {
                                finish_progress_window_ok(
                                    &p,
                                    &format!("압축 풀기 완료: {}", file_name),
                                    &format!("{}개 항목 -> {}", count, dest_dir.display()),
                                );
                            }
                            Err(err) => {
                                finish_progress_window_err(&p, "압축 풀기 실패", &err);
                            }
                        }
                    }
                });
            });
        });
    }

    // 압축 모달 열기/닫기 및 대상·형식·실행
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_open_compress_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                guard.compress_draft = CompressDraft::default();
                guard.pending_compress_job = None;
                refresh_compress_dialog_ui(&ui, &guard.compress_draft);
                ui.set_compress_level_index(2);
                ui.set_compress_split_index(0);
                ui.set_compress_custom_split_mb("".into());
                ui.set_selected_compress_target(-1);
                ui.set_compress_error_text("".into());
                ui.set_compress_conflict_path("".into());
                ui.set_compress_conflict_renamed_name("".into());
                ui.set_show_compress_dialog(true);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_close_compress_dialog(move || {
            state.lock().unwrap().pending_compress_job = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_drag_over(false);
                ui.set_compress_error_text("".into());
                ui.set_compress_conflict_path("".into());
                ui.set_compress_conflict_renamed_name("".into());
                ui.set_show_compress_dialog(false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_add_files(move || {
            let Some(files) = rfd::FileDialog::new()
                .set_title("압축할 파일 추가")
                .pick_files()
            else {
                return;
            };
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_error_text("".into());
                let mut guard = state.lock().unwrap();
                add_compress_targets(&mut guard.compress_draft, files);
                refresh_compress_dialog_ui(&ui, &guard.compress_draft);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_add_folder(move || {
            let Some(folder) = rfd::FileDialog::new()
                .set_title("압축할 폴더 추가")
                .pick_folder()
            else {
                return;
            };
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_error_text("".into());
                let mut guard = state.lock().unwrap();
                add_compress_targets(&mut guard.compress_draft, vec![folder]);
                refresh_compress_dialog_ui(&ui, &guard.compress_draft);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_remove_selected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let idx = ui.get_selected_compress_target();
                if idx < 0 {
                    return;
                }
                ui.set_compress_error_text("".into());
                let mut guard = state.lock().unwrap();
                let draft = &mut guard.compress_draft;
                if (idx as usize) < draft.targets.len() {
                    draft.targets.remove(idx as usize);
                    if !draft.custom_output {
                        draft.output_path =
                            suggest_output_path(&draft.targets, draft.format_index);
                    }
                    refresh_compress_dialog_ui(&ui, draft);
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_clear_targets(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_error_text("".into());
                let mut guard = state.lock().unwrap();
                let draft = &mut guard.compress_draft;
                draft.targets.clear();
                if !draft.custom_output {
                    draft.output_path = None;
                }
                refresh_compress_dialog_ui(&ui, draft);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_select_format(move |format_idx| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_error_text("".into());
                let mut guard = state.lock().unwrap();
                let draft = &mut guard.compress_draft;
                draft.format_index = format_idx;
                if let Some(existing) = draft.output_path.take() {
                    draft.output_path = Some(replace_archive_extension(&existing, format_idx));
                } else {
                    draft.output_path = suggest_output_path(&draft.targets, format_idx);
                }
                refresh_compress_dialog_ui(&ui, draft);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_edit_output(move |raw_text| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_error_text("".into());
            }
            let trimmed = trim_user_path_text(&raw_text);
            let mut guard = state.lock().unwrap();
            let draft = &mut guard.compress_draft;
            if trimmed.is_empty() {
                draft.output_path = None;
                draft.custom_output = false;
            } else {
                let path = PathBuf::from(trimmed);
                if let Some(fmt) = ArchiveFormat::from_path(&path) {
                    if !archive::is_split_archive_path(&path) {
                        draft.format_index = format_to_index(fmt);
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_compress_format_index(draft.format_index);
                        }
                    }
                }
                draft.output_path = Some(path);
                draft.custom_output = true;
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_pick_output(move || {
            let typed_text = ui_weak
                .upgrade()
                .map(|ui| ui.get_compress_output_path().to_string())
                .unwrap_or_default();
            let (current_output, targets, format_idx) = {
                let guard = state.lock().unwrap();
                let current = resolve_manual_output_path(&typed_text, guard.compress_draft.format_index)
                    .or_else(|| guard.compress_draft.output_path.clone());
                (
                    current,
                    guard.compress_draft.targets.clone(),
                    guard.compress_draft.format_index,
                )
            };

            let fallback = suggest_output_path(&targets, format_idx);
            let hint_path = current_output.as_ref().or(fallback.as_ref());
            if let Some(picked) = pick_save_archive_with_format(hint_path.map(PathBuf::as_path), format_idx) {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_compress_error_text("".into());
                    let mut guard = state.lock().unwrap();
                    let draft = &mut guard.compress_draft;
                    if let Some(fmt) = ArchiveFormat::from_path(&picked) {
                        draft.format_index = format_to_index(fmt);
                    }
                    draft.output_path = Some(picked);
                    draft.custom_output = true;
                    refresh_compress_dialog_ui(&ui, draft);
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_start(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            ui.set_compress_error_text("".into());
            let typed_output = ui.get_compress_output_path().to_string();

            let (targets, output_path) = {
                let guard = state.lock().unwrap();
                let draft = &guard.compress_draft;
                let out = resolve_manual_output_path(&typed_output, draft.format_index)
                    .or_else(|| draft.output_path.clone())
                    .or_else(|| suggest_output_path(&draft.targets, draft.format_index));
                (draft.targets.clone(), out)
            };

            if targets.is_empty() {
                ui.set_compress_error_text("압축할 파일이나 폴더를 추가해 주세요.".into());
                return;
            }

            let Some(output_path) = output_path else {
                ui.set_compress_error_text("저장할 압축 파일 경로를 입력해 주세요.".into());
                return;
            };

            let split_idx = ui.get_compress_split_index();
            let custom_mb = ui.get_compress_custom_split_mb().to_string();
            let split_bytes = match parse_split_size_bytes(split_idx, &custom_mb) {
                Ok(v) => v,
                Err(err) => {
                    ui.set_compress_error_text(err.clone().into());
                    ui.set_status_text(format!("오류: {}", err).into());
                    return;
                }
            };
            let level = CompressionLevel::from_index(ui.get_compress_level_index());
            let job = PendingCompressJob {
                targets,
                output_path,
                level,
                split_bytes,
            };

            if let Some(conflict) = compress_conflict_path(&job.output_path, job.split_bytes) {
                let renamed = unique_compress_output_path(&job.output_path, job.split_bytes);
                let renamed_name = display_archive_name(&renamed);
                state.lock().unwrap().pending_compress_job = Some(job);
                ui.set_compress_conflict_path(conflict.display().to_string().into());
                ui.set_compress_conflict_renamed_name(renamed_name.into());
                return;
            }

            ui.set_is_drag_over(false);
            ui.set_show_compress_dialog(false);
            compress_async(
                ui_weak.clone(),
                Arc::clone(&state),
                job.targets,
                job.output_path,
                job.level,
                job.split_bytes,
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_conflict_overwrite(move || {
            let job = state.lock().unwrap().pending_compress_job.take();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_conflict_path("".into());
                ui.set_compress_conflict_renamed_name("".into());
                ui.set_is_drag_over(false);
                ui.set_show_compress_dialog(false);
            }
            if let Some(job) = job {
                compress_async(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    job.targets,
                    job.output_path,
                    job.level,
                    job.split_bytes,
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_conflict_rename(move || {
            let job = state.lock().unwrap().pending_compress_job.take();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_conflict_path("".into());
                ui.set_compress_conflict_renamed_name("".into());
                ui.set_is_drag_over(false);
                ui.set_show_compress_dialog(false);
            }
            if let Some(mut job) = job {
                job.output_path = unique_compress_output_path(&job.output_path, job.split_bytes);
                compress_async(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    job.targets,
                    job.output_path,
                    job.level,
                    job.split_bytes,
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_compress_conflict_cancel(move || {
            state.lock().unwrap().pending_compress_job = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_compress_conflict_path("".into());
                ui.set_compress_conflict_renamed_name("".into());
            }
        });
    }

    // 좌측 트리에서 폴더 선택
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_select_folder(move |path| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                navigate_to(&ui, &mut guard, path.to_string());
            }
        });
    }

    // 좌측 트리에서 폴더 펼치기/접기
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_toggle_folder(move |path| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                let key = path.to_string();
                if !guard.expanded.remove(&key) {
                    guard.expanded.insert(key);
                }
                refresh_explorer_ui(&ui, &mut guard);
            }
        });
    }

    // 열 클릭 정렬
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_sort_by_column(move |col_idx| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut guard = state.lock().unwrap();
                let col = SortColumn::from_index(col_idx);
                if guard.sort_column == col {
                    guard.sort_ascending = !guard.sort_ascending;
                } else {
                    guard.sort_column = col;
                    guard.sort_ascending = true;
                }
                refresh_explorer_ui(&ui, &mut guard);
            }
        });
    }

    // 우측 파일 뷰 행 더블클릭 탐색 또는 파일 실행/열기
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_open_file_row(move |row| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if ui.get_is_busy() {
                return;
            }
            let mut guard = state.lock().unwrap();
            let Some(item) = guard.current_items.get(row as usize).cloned() else {
                return;
            };
            if let Some(target) = item.target_folder {
                navigate_to(&ui, &mut guard, target);
            } else if !item.is_dir && !item.archive_path.is_empty() {
                drop(guard);
                open_archived_file_async(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    item.archive_path,
                    item.display_name,
                );
            }
        });
    }

    // 우측 파일 뷰에서 외부로 드래그 추출
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        let is_dragging_out = Arc::clone(&is_dragging_out);
        ui.on_drag_file_row(move |row| {
            let item = {
                let guard = state.lock().unwrap();
                guard.current_items.get(row as usize).cloned()
            };
            if let Some(item) = item {
                if !item.archive_path.is_empty() {
                    begin_drag_out_item(
                        ui_weak.clone(),
                        Arc::clone(&state),
                        Arc::clone(&is_dragging_out),
                        item.archive_path,
                        item.is_dir,
                        item.display_name,
                    );
                }
            }
        });
    }

    // 좌측 폴더 트리에서 외부로 드래그 추출
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        let is_dragging_out = Arc::clone(&is_dragging_out);
        ui.on_drag_folder_node(move |path| {
            let path_str = path.to_string();
            if !path_str.is_empty() {
                let name = path_str
                    .rsplit('/')
                    .next()
                    .unwrap_or(&path_str)
                    .to_string();
                begin_drag_out_item(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    Arc::clone(&is_dragging_out),
                    path_str,
                    true,
                    name,
                );
            }
        });
    }

    // 전역 마우스 엄지 버튼(뒤로/앞으로) 및 외부 파일 드롭 훅
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        let is_dragging_out = Arc::clone(&is_dragging_out);
        ui.window().on_winit_window_event(move |_window, event| {
            match event {
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Back,
                    ..
                } => {
                    if let Some(ui) = ui_weak.upgrade() {
                        if !ui.get_is_busy() {
                            let mut guard = state.lock().unwrap();
                            navigate_back(&ui, &mut guard);
                        }
                    }
                    EventResult::PreventDefault
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Forward,
                    ..
                } => {
                    if let Some(ui) = ui_weak.upgrade() {
                        if !ui.get_is_busy() {
                            let mut guard = state.lock().unwrap();
                            navigate_forward(&ui, &mut guard);
                        }
                    }
                    EventResult::PreventDefault
                }
                WindowEvent::MouseInput {
                    state: ElementState::Released,
                    button: MouseButton::Back | MouseButton::Forward,
                    ..
                } => EventResult::PreventDefault,
                WindowEvent::KeyboardInput { event, .. } => {
                    if event.state == ElementState::Pressed && !event.repeat {
                        if event.logical_key == Key::Named(NamedKey::Escape) {
                            if let Some(ui) = ui_weak.upgrade() {
                                if ui.get_show_settings_dialog() {
                                    ui.invoke_close_settings_dialog();
                                    return EventResult::PreventDefault;
                                } else if ui.get_show_add_dialog() {
                                    ui.invoke_close_add_dialog();
                                    return EventResult::PreventDefault;
                                } else if ui.get_show_compress_dialog() {
                                    if !ui.get_compress_conflict_path().is_empty() {
                                        ui.invoke_compress_conflict_cancel();
                                    } else {
                                        ui.invoke_close_compress_dialog();
                                    }
                                    return EventResult::PreventDefault;
                                } else if ui.get_show_drop_action_dialog() {
                                    ui.invoke_close_drop_action_dialog();
                                    return EventResult::PreventDefault;
                                }
                            }
                        } else if event.logical_key == Key::Named(NamedKey::Delete) {
                            if let Some(ui) = ui_weak.upgrade() {
                                if ui.get_show_add_dialog() && !ui.get_is_busy() {
                                    let idx = ui.get_selected_add_target();
                                    if idx >= 0 {
                                        let mut guard = state.lock().unwrap();
                                        if (idx as usize) < guard.add_targets.len() {
                                            guard.add_targets.remove(idx as usize);
                                            refresh_add_dialog_ui(&ui, &guard);
                                        }
                                        return EventResult::PreventDefault;
                                    }
                                } else if ui.get_has_archive()
                                    && !ui.get_is_busy()
                                    && !ui.get_show_compress_dialog()
                                    && !ui.get_show_settings_dialog()
                                    && !ui.get_show_drop_action_dialog()
                                    && !ui.get_show_add_dialog()
                                    && ui.get_can_remove_selected()
                                {
                                    let row = ui.get_selected_file_row();
                                    if row >= 0 {
                                        remove_selected_entry_async(
                                            ui_weak.clone(),
                                            Arc::clone(&state),
                                            row,
                                        );
                                        return EventResult::PreventDefault;
                                    }
                                }
                            }
                        }
                    }
                    EventResult::Propagate
                }
                WindowEvent::HoveredFile(path) => {
                    if is_dragging_out.load(Ordering::SeqCst) {
                        return EventResult::PreventDefault;
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        if !ui.get_is_busy()
                            && !ui.get_show_settings_dialog()
                            && !ui.get_show_drop_action_dialog()
                        {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            let hint = if ui.get_show_compress_dialog() {
                                format!("압축 목록에 추가: {}", name)
                            } else if ui.get_show_add_dialog() {
                                format!("추가 목록에 등록: {}", name)
                            } else if ui.get_has_archive() {
                                format!("여기에 놓아 작업 선택: {}", name)
                            } else if ArchiveFormat::from_path(path).is_some() {
                                format!("여기에 놓아서 열기: {}", name)
                            } else {
                                format!(
                                    "지원하지 않는 형식: {} (.zip, .7z, .tar, .tar.gz, .tgz)",
                                    name
                                )
                            };
                            ui.set_drag_over_text(hint.into());
                            ui.set_is_drag_over(true);
                        }
                    }
                    EventResult::PreventDefault
                }
                WindowEvent::HoveredFileCancelled => {
                    if is_dragging_out.load(Ordering::SeqCst) {
                        return EventResult::PreventDefault;
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_drag_over(false);
                    }
                    EventResult::PreventDefault
                }
                WindowEvent::DroppedFile(path) => {
                    if is_dragging_out.load(Ordering::SeqCst) {
                        return EventResult::PreventDefault;
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_drag_over(false);
                        if !ui.get_is_busy() && !ui.get_show_settings_dialog() {
                            if ui.get_show_compress_dialog() {
                                let mut guard = state.lock().unwrap();
                                add_compress_targets(
                                    &mut guard.compress_draft,
                                    vec![path.to_path_buf()],
                                );
                                refresh_compress_dialog_ui(&ui, &guard.compress_draft);
                            } else if ui.get_show_add_dialog() {
                                let mut guard = state.lock().unwrap();
                                append_unique_paths(
                                    &mut guard.add_targets,
                                    vec![path.to_path_buf()],
                                );
                                refresh_add_dialog_ui(&ui, &guard);
                            } else if ui.get_has_archive() {
                                let mut guard = state.lock().unwrap();
                                append_unique_paths(
                                    &mut guard.pending_drop_paths,
                                    vec![path.to_path_buf()],
                                );
                                if !guard.pending_drop_paths.is_empty() {
                                    if !ui.get_show_drop_action_dialog() {
                                        ui.set_drop_delete_originals(false);
                                    }
                                    refresh_drop_action_dialog(&ui, &guard);
                                    ui.set_show_drop_action_dialog(true);
                                }
                            } else {
                                match validate_dropped_archive(path) {
                                    Ok(archive_path) => {
                                        load_archive_async(
                                            ui_weak.clone(),
                                            Arc::clone(&state),
                                            archive_path,
                                            false,
                                        );
                                    }
                                    Err(msg) => {
                                        ui.set_status_text(msg.into());
                                    }
                                }
                            }
                        }
                    }
                    EventResult::PreventDefault
                }
                _ => EventResult::Propagate,
            }
        });
    }

    // CLI 인자로 압축 파일 열기
    if let CliAction::OpenArchive(path) = cli_action {
        if path.is_file() {
            load_archive_async(ui.as_weak(), Arc::clone(&state), path, false);
        }
    }

    ui.run()
}

const OPEN_TEMP_PREFIX: &str = "tinyarc_open_";

fn cleanup_stale_open_temp_dirs() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let own_prefix = format!("{}{}_", OPEN_TEMP_PREFIX, std::process::id());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(OPEN_TEMP_PREFIX) && !name_str.starts_with(&own_prefix) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn create_open_temp_dir() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "{}{}_{}",
        OPEN_TEMP_PREFIX,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("임시 열기 폴더 생성 실패: {}", e))?;
    Ok(dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellOpenResult {
    Opened,
    NeedsOpenWith,
    Cancelled,
}

fn is_direct_executable_file(path: &Path) -> bool {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    matches!(
        archive::extract_extension(&file_name).as_str(),
        "exe" | "com" | "msi" | "bat" | "cmd" | "scr" | "ps1"
    )
}

#[cfg(windows)]
struct ComStaGuard(bool);

#[cfg(windows)]
impl ComStaGuard {
    fn init() -> Self {
        use windows::Win32::Foundation::{S_FALSE, S_OK};
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr == S_OK || hr == S_FALSE)
    }
}

#[cfg(windows)]
impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn classify_shell_execute_failure(
    hr: windows::core::HRESULT,
    hinst_code: isize,
    file_exists: bool,
    is_direct_exec: bool,
    err_message: &str,
) -> Result<ShellOpenResult, String> {
    use windows::Win32::Foundation::{
        CO_E_APPNOTFOUND, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND,
        ERROR_NO_ASSOCIATION, ERROR_PATH_NOT_FOUND,
    };
    use windows::Win32::UI::Shell::SE_ERR_NOASSOC;

    if hr == ERROR_CANCELLED.to_hresult() {
        return Ok(ShellOpenResult::Cancelled);
    }

    let is_no_assoc = hr == ERROR_NO_ASSOCIATION.to_hresult()
        || hr == CO_E_APPNOTFOUND
        || hinst_code == SE_ERR_NOASSOC as isize;
    let is_access_denied = hr == ERROR_ACCESS_DENIED.to_hresult() || hinst_code == 5;
    let is_not_found = hr == ERROR_FILE_NOT_FOUND.to_hresult()
        || hr == ERROR_PATH_NOT_FOUND.to_hresult()
        || hinst_code == 2
        || hinst_code == 3;

    if file_exists && !is_direct_exec && (is_no_assoc || is_access_denied || is_not_found) {
        return Ok(ShellOpenResult::NeedsOpenWith);
    }
    if file_exists && is_no_assoc {
        return Ok(ShellOpenResult::NeedsOpenWith);
    }
    if is_not_found {
        return Err("파일 또는 경로를 찾을 수 없습니다.".to_string());
    }
    if is_access_denied {
        return Err("접근이 거부되었거나 실행 권한이 없습니다.".to_string());
    }
    Err(format!("파일을 열 수 없습니다: {}", err_message))
}

#[cfg(windows)]
fn try_shell_execute(path: &Path) -> Result<ShellOpenResult, String> {
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file_wide = to_wide_null(path.as_os_str());
    let dir_wide = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| to_wide_null(p.as_os_str()));
    let dir_ptr = dir_wide
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR::null(),
        lpFile: PCWSTR(file_wide.as_ptr()),
        lpDirectory: dir_ptr,
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    match unsafe { ShellExecuteExW(&mut sei) } {
        Ok(()) => Ok(ShellOpenResult::Opened),
        Err(err) => classify_shell_execute_failure(
            err.code(),
            sei.hInstApp.0 as isize,
            path.is_file(),
            is_direct_executable_file(path),
            &err.message(),
        ),
    }
}

#[cfg(not(windows))]
fn try_shell_execute(_path: &Path) -> Result<ShellOpenResult, String> {
    Err("현재 OS에서는 파일 실행을 지원하지 않습니다.".to_string())
}

#[cfg(windows)]
fn open_with_windows_dialog(path: &Path) -> Result<ShellOpenResult, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{
        SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO,
    };

    let _com = ComStaGuard::init();
    let file_wide = to_wide_null(path.as_os_str());
    let info = OPENASINFO {
        pcszFile: PCWSTR(file_wide.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
    };

    match unsafe { SHOpenWithDialog(None, &info) } {
        Ok(()) => Ok(ShellOpenResult::Opened),
        Err(err) => {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                Ok(ShellOpenResult::Cancelled)
            } else {
                Err(format!("연결 프로그램 창을 열 수 없습니다: {}", err.message()))
            }
        }
    }
}

#[cfg(not(windows))]
fn open_with_windows_dialog(_path: &Path) -> Result<ShellOpenResult, String> {
    Err("현재 OS에서는 연결 프로그램 선택을 지원하지 않습니다.".to_string())
}

fn run_open_single_entry(archive_path: &Path, entry_path: &str) -> Result<(), String> {
    #[cfg(windows)]
    let _com = ComStaGuard::init();

    let temp_dir = create_open_temp_dir()?;
    let extracted_path =
        match archive::extract_single_item(archive_path, entry_path, false, &temp_dir) {
            Ok(path) => path,
            Err(err) => {
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(err);
            }
        };

    let result = match try_shell_execute(&extracted_path)? {
        ShellOpenResult::Opened => Ok(()),
        ShellOpenResult::NeedsOpenWith => open_with_windows_dialog(&extracted_path).map(|res| {
            if res != ShellOpenResult::Opened {
                let _ = fs::remove_dir_all(&temp_dir);
            }
        }),
        ShellOpenResult::Cancelled => {
            let _ = fs::remove_dir_all(&temp_dir);
            Ok(())
        }
    };

    if result.is_err() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    result
}

fn open_archived_file_async(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    archive_item_path: String,
    display_name: String,
) {
    let archive_path = {
        let guard = state.lock().unwrap();
        guard.archive_path.clone()
    };
    let Some(archive_path) = archive_path else {
        return;
    };

    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_progress(0.0);
        ui.set_progress_indeterminate(true);
        ui.set_status_text(format!("여는 중: {}", display_name).into());
    }

    std::thread::spawn(move || {
        #[cfg(windows)]
        let _com = ComStaGuard::init();

        let extract_result = (|| -> Result<(PathBuf, PathBuf), String> {
            let temp_dir = create_open_temp_dir()?;
            match archive::extract_single_item(&archive_path, &archive_item_path, false, &temp_dir)
            {
                Ok(extracted_path) => Ok((temp_dir, extracted_path)),
                Err(err) => {
                    let _ = fs::remove_dir_all(&temp_dir);
                    Err(err)
                }
            }
        })();

        let (temp_dir, extracted_path) = match extract_result {
            Ok(pair) => pair,
            Err(err) => {
                let ui_weak_cb = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_cb.upgrade() {
                        ui.set_is_busy(false);
                        ui.set_progress_indeterminate(false);
                        ui.set_progress(0.0);
                        ui.set_status_text(format!("열기 실패 ({}): {}", display_name, err).into());
                    }
                });
                return;
            }
        };

        let first_attempt = try_shell_execute(&extracted_path);
        let final_result = match first_attempt {
            Ok(ShellOpenResult::NeedsOpenWith) => {
                let ui_weak_cb = ui_weak.clone();
                let selecting_name = display_name.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_cb.upgrade() {
                        ui.set_is_busy(false);
                        ui.set_progress_indeterminate(false);
                        ui.set_progress(0.0);
                        ui.set_status_text(
                            format!("연결 프로그램 선택 중: {}", selecting_name).into(),
                        );
                    }
                });
                open_with_windows_dialog(&extracted_path)
            }
            other => other,
        };

        let status_msg = match final_result {
            Ok(ShellOpenResult::Opened) => format!("열기 완료: {}", display_name),
            Ok(ShellOpenResult::Cancelled) => {
                let _ = fs::remove_dir_all(&temp_dir);
                format!("열기 취소됨: {}", display_name)
            }
            Ok(ShellOpenResult::NeedsOpenWith) => {
                let _ = fs::remove_dir_all(&temp_dir);
                format!(
                    "열기 실패 ({}): 연결된 프로그램이 없습니다.",
                    display_name
                )
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&temp_dir);
                format!("열기 실패 ({}): {}", display_name, err)
            }
        };

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(false);
                ui.set_progress_indeterminate(false);
                ui.set_progress(0.0);
                ui.set_status_text(status_msg.into());
            }
        });
    });
}

fn begin_drag_out_item(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    is_dragging_out: Arc<AtomicBool>,
    item_archive_path: String,
    is_dir: bool,
    display_name: String,
) {
    if is_dragging_out.load(Ordering::SeqCst) {
        return;
    }

    let archive_path = {
        let guard = state.lock().unwrap();
        guard.archive_path.clone()
    };
    let Some(archive_path) = archive_path else {
        return;
    };

    let _ = slint::invoke_from_event_loop(move || {
        struct DragFlagGuard(Arc<AtomicBool>);
        impl Drop for DragFlagGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        if is_dragging_out.load(Ordering::SeqCst) || !drag_out::is_left_mouse_down() {
            return;
        }
        is_dragging_out.store(true, Ordering::SeqCst);
        let _drag_guard = DragFlagGuard(Arc::clone(&is_dragging_out));

        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        if ui.get_is_busy() {
            return;
        }

        ui.set_status_text(format!("드래그 추출 준비 중: {}", display_name).into());

        let staging_dir = match drag_out::create_staging_dir() {
            Ok(dir) => dir,
            Err(err) => {
                ui.set_status_text(err.into());
                return;
            }
        };

        let extracted_path = match archive::extract_single_item(
            &archive_path,
            &item_archive_path,
            is_dir,
            &staging_dir,
        ) {
            Ok(path) => path,
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                ui.set_status_text(format!("추출 오류: {}", err).into());
                return;
            }
        };

        if !drag_out::is_left_mouse_down() {
            let _ = fs::remove_dir_all(&staging_dir);
            let mut guard = state.lock().unwrap();
            refresh_explorer_ui(&ui, &mut guard);
            return;
        }

        match drag_out::start_file_drag(&extracted_path) {
            Ok(DragOutcome::Moved) => {
                let _ = fs::remove_dir_all(&staging_dir);
                ui.set_status_text(format!("추출 완료 (이동): {}", display_name).into());
            }
            Ok(DragOutcome::Copied) => {
                ui.set_status_text(format!("추출 완료 (복사): {}", display_name).into());
            }
            Ok(DragOutcome::Cancelled) => {
                let _ = fs::remove_dir_all(&staging_dir);
                let mut guard = state.lock().unwrap();
                refresh_explorer_ui(&ui, &mut guard);
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                ui.set_status_text(format!("드래그 오류: {}", err).into());
            }
        }
    });
}

fn validate_dropped_archive(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    if !path.is_file() {
        return Err(format!(
            "폴더가 아닌 압축 파일을 드롭해 주세요: {} (.zip, .7z, .tar, .tar.gz, .tgz 지원)",
            name
        ));
    }
    if ArchiveFormat::from_path(path).is_none() {
        return Err(format!(
            "지원하지 않는 파일 형식입니다: {} (.zip, .7z, .tar, .tar.gz, .tgz 지원)",
            name
        ));
    }
    Ok(path.to_path_buf())
}

fn apply_folder_navigation(ui: &AppWindow, state: &mut ExplorerState, target: String) {
    state.selected_folder = target.clone();
    ArchiveTree::expand_ancestors(&target, &mut state.expanded);
    refresh_explorer_ui(ui, state);
}

fn navigate_to(ui: &AppWindow, state: &mut ExplorerState, target: String) {
    if state.tree.is_none() {
        return;
    }
    if state.history.visit(target.clone()) {
        apply_folder_navigation(ui, state, target);
    }
}

fn navigate_back(ui: &AppWindow, state: &mut ExplorerState) {
    if state.tree.is_none() {
        return;
    }
    if let Some(target) = state.history.go_back().map(str::to_string) {
        apply_folder_navigation(ui, state, target);
    }
}

fn navigate_forward(ui: &AppWindow, state: &mut ExplorerState) {
    if state.tree.is_none() {
        return;
    }
    if let Some(target) = state.history.go_forward().map(str::to_string) {
        apply_folder_navigation(ui, state, target);
    }
}

fn format_extension(format_index: i32) -> &'static str {
    match format_index {
        0 => "zip",
        1 => "tar.gz",
        2 => "tar",
        3 => "7z",
        _ => "zip",
    }
}

fn format_to_index(fmt: ArchiveFormat) -> i32 {
    match fmt {
        ArchiveFormat::Zip => 0,
        ArchiveFormat::TarGz => 1,
        ArchiveFormat::Tar => 2,
        ArchiveFormat::SevenZ => 3,
    }
}

fn trim_user_path_text(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

fn resolve_manual_output_path(raw: &str, format_index: i32) -> Option<PathBuf> {
    let trimmed = trim_user_path_text(raw);
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    let ext = format_extension(format_index);
    if path.is_dir() {
        return Some(path.join(format!("archive.{}", ext)));
    }
    if ArchiveFormat::from_path(&path).is_some() && !archive::is_split_archive_path(&path) {
        return Some(path);
    }
    let file_name = path.file_name()?.to_string_lossy();
    let lower = file_name.to_lowercase();
    let base = if lower.ends_with(".001") && file_name.len() > 4 {
        &file_name[..file_name.len() - 4]
    } else {
        file_name.as_ref()
    };
    let candidate = path.with_file_name(base);
    if ArchiveFormat::from_path(&candidate).is_some() {
        return Some(candidate);
    }
    Some(path.with_file_name(format!("{}.{}", base, ext)))
}

fn replace_archive_extension(path: &Path, format_index: i32) -> PathBuf {
    let ext = format_extension(format_index);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let lower = file_name.to_lowercase();
    let stem = if lower.ends_with(".tar.gz") {
        &file_name[..file_name.len() - 7]
    } else if lower.ends_with(".tgz") || lower.ends_with(".tar") || lower.ends_with(".zip") {
        &file_name[..file_name.len() - 4]
    } else if lower.ends_with(".7z") {
        &file_name[..file_name.len() - 3]
    } else {
        file_name.as_str()
    };
    let stem = if stem.is_empty() { "archive" } else { stem };
    let new_name = format!("{}.{}", stem, ext);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(new_name),
        _ => PathBuf::from(new_name),
    }
}

fn suggest_output_path(targets: &[PathBuf], format_index: i32) -> Option<PathBuf> {
    let first = targets.first()?;
    let parent = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = if targets.len() == 1 {
        if first.is_dir() {
            first.file_name()
        } else {
            first.file_stem().or_else(|| first.file_name())
        }
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "archive".to_string())
    } else {
        "archive".to_string()
    };
    Some(parent.join(format!("{}.{}", base, format_extension(format_index))))
}

fn append_unique_paths(list: &mut Vec<PathBuf>, paths: Vec<PathBuf>) -> usize {
    let mut added = 0;
    for path in paths {
        if path.exists() && !list.iter().any(|existing| existing == &path) {
            list.push(path);
            added += 1;
        }
    }
    added
}

fn add_compress_targets(draft: &mut CompressDraft, paths: Vec<PathBuf>) {
    let added = append_unique_paths(&mut draft.targets, paths);
    if added > 0 && !draft.custom_output {
        draft.output_path = suggest_output_path(&draft.targets, draft.format_index);
    }
}

fn refresh_add_dialog_ui(ui: &AppWindow, state: &ExplorerState) {
    let items: Vec<StagedFileItem> = state
        .add_targets
        .iter()
        .map(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let is_dir = p.is_dir();
            let size = if is_dir {
                "-".to_string()
            } else {
                fs::metadata(p)
                    .map(|m| archive::format_size(m.len()))
                    .unwrap_or_else(|_| "-".to_string())
            };
            StagedFileItem {
                name: SharedString::from(name.as_str()),
                kind: SharedString::from(if is_dir { "폴더" } else { "파일" }),
                size: SharedString::from(size.as_str()),
                path: SharedString::from(p.display().to_string().as_str()),
                is_dir,
                is_archive: !is_dir && archive::is_archive_file_name(&name),
                icon: icons::icon_for_disk_path(p, is_dir),
            }
        })
        .collect();
    ui.set_add_targets(ModelRc::new(VecModel::from(items)));

    let target_label = if state.selected_folder.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", state.selected_folder)
    };
    ui.set_add_target_folder_label(target_label.into());

    let selected = ui.get_selected_add_target();
    if selected < 0 || (selected as usize) >= state.add_targets.len() {
        ui.set_selected_add_target(-1);
    }
}

fn build_compress_target_items(targets: &[PathBuf]) -> Vec<CompressTargetItem> {
    targets
        .iter()
        .map(|p| {
            let name = display_archive_name(p);
            let is_dir = p.is_dir();
            CompressTargetItem {
                name: SharedString::from(name.as_str()),
                path: SharedString::from(p.display().to_string().as_str()),
                is_dir,
                is_archive: !is_dir && archive::is_archive_file_name(&name),
                icon: icons::icon_for_disk_path(p, is_dir),
            }
        })
        .collect()
}

fn refresh_compress_dialog_ui(ui: &AppWindow, draft: &CompressDraft) {
    let items = build_compress_target_items(&draft.targets);
    ui.set_compress_targets(ModelRc::new(VecModel::from(items)));
    ui.set_compress_format_index(draft.format_index);
    let out_text = draft
        .output_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    ui.set_compress_output_path(out_text.into());

    let selected = ui.get_selected_compress_target();
    if selected < 0 || (selected as usize) >= draft.targets.len() {
        ui.set_selected_compress_target(-1);
    }
}

fn pick_save_archive_with_format(
    hint_path: Option<&Path>,
    format_index: i32,
) -> Option<PathBuf> {
    let default_name = hint_path
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("archive.{}", format_extension(format_index)));

    let mut dialog = rfd::FileDialog::new()
        .set_title("압축 파일 저장")
        .set_file_name(&default_name);

    if let Some(dir) = hint_path.and_then(|p| p.parent()).filter(|d| d.exists()) {
        dialog = dialog.set_directory(dir);
    }

    let mut path = match format_index {
        1 => dialog
            .add_filter("TAR.GZ 압축", &["tar.gz", "tgz"])
            .add_filter("ZIP 압축", &["zip"])
            .add_filter("7Z 압축", &["7z"])
            .add_filter("TAR 아카이브", &["tar"]),
        2 => dialog
            .add_filter("TAR 아카이브", &["tar"])
            .add_filter("ZIP 압축", &["zip"])
            .add_filter("7Z 압축", &["7z"])
            .add_filter("TAR.GZ 압축", &["tar.gz", "tgz"]),
        3 => dialog
            .add_filter("7Z 압축", &["7z"])
            .add_filter("ZIP 압축", &["zip"])
            .add_filter("TAR.GZ 압축", &["tar.gz", "tgz"])
            .add_filter("TAR 아카이브", &["tar"]),
        _ => dialog
            .add_filter("ZIP 압축", &["zip"])
            .add_filter("7Z 압축", &["7z"])
            .add_filter("TAR.GZ 압축", &["tar.gz", "tgz"])
            .add_filter("TAR 아카이브", &["tar"]),
    }
    .save_file()?;

    if ArchiveFormat::from_path(&path).is_none() {
        let ext = format_extension(format_index);
        let file_name = path
            .file_name()
            .map(|n| format!("{}.{}", n.to_string_lossy(), ext))
            .unwrap_or_else(|| format!("archive.{}", ext));
        path.set_file_name(file_name);
    }
    Some(path)
}

fn load_archive_async(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    path: PathBuf,
    preserve_view: bool,
) {
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_progress_indeterminate(true);
        ui.set_progress(0.0);
        ui.set_status_text(format!("목록 읽는 중: {}", path.display()).into());
    }

    std::thread::spawn(move || {
        let result = archive::list_entries(&path);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(false);
                ui.set_progress_indeterminate(false);
                ui.set_progress(0.0);
                match result {
                    Ok(entries) => {
                        let root_name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "/".to_string());
                        let tree = ArchiveTree::from_entries(root_name, &entries);

                        ui.set_window_title(build_window_title(&path).into());
                        ui.set_archive_path(path.display().to_string().into());
                        ui.set_has_archive(true);
                        ui.set_archive_supports_compression_level(
                            ArchiveFormat::from_path(&path) != Some(ArchiveFormat::Tar),
                        );

                        let mut guard = state.lock().unwrap();
                        guard.archive_path = Some(path);
                        guard.archive_total_summary = build_summary(&entries);
                        if preserve_view {
                            guard.expanded.insert(String::new());
                            while !guard.selected_folder.is_empty()
                                && !tree.contains_folder(&guard.selected_folder)
                            {
                                guard.selected_folder =
                                    archive::parent_folder(&guard.selected_folder);
                            }
                            let selected = guard.selected_folder.clone();
                            ArchiveTree::expand_ancestors(&selected, &mut guard.expanded);
                            guard.history.reset(selected);
                        } else {
                            guard.expanded.clear();
                            guard.expanded.insert(String::new());
                            guard.selected_folder.clear();
                            guard.history.reset(String::new());
                        }
                        guard.tree = Some(tree);
                        refresh_explorer_ui(&ui, &mut guard);
                    }
                    Err(err) => {
                        ui.set_status_text(format!("열기 실패: {}", err).into());
                    }
                }
            }
        });
    });
}

fn delete_source_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut errors = Vec::new();
    for path in paths {
        let res = if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        if let Err(err) = res {
            errors.push(format!("{}: {}", path.display(), err));
        }
    }
    errors
}

fn add_paths_to_archive_async(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    inputs: Vec<PathBuf>,
    delete_originals: bool,
    level: CompressionLevel,
) {
    let (archive_path, target_folder) = {
        let guard = state.lock().unwrap();
        (guard.archive_path.clone(), guard.selected_folder.clone())
    };
    let Some(archive_path) = archive_path else {
        return;
    };

    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_progress(0.0);
        ui.set_progress_indeterminate(false);
        ui.set_status_text("파일 추가 중...".into());
    }

    std::thread::spawn(move || {
        let mut last_tick = Instant::now() - Duration::from_millis(100);
        let result = archive::add_paths_to_archive(
            &archive_path,
            &target_folder,
            &inputs,
            level,
            |done, total, name| {
                let is_last = total > 0 && done >= total;
                if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                    last_tick = Instant::now();
                    let ui_weak_cb = ui_weak.clone();
                    let name = name.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_cb.upgrade() {
                            ui.set_progress_indeterminate(false);
                            if total > 0 {
                                ui.set_progress((done as f32) / (total as f32));
                            }
                            ui.set_status_text(
                                format!("파일 추가 중 ({}/{}): {}", done, total, name).into(),
                            );
                        }
                    });
                }
            });

        let delete_errors = if result.is_ok() && delete_originals {
            delete_source_paths(&inputs)
        } else {
            Vec::new()
        };

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(false);
                ui.set_progress(0.0);
                match result {
                    Ok(_) => {
                        load_archive_async(ui_weak.clone(), state, archive_path, true);
                        if !delete_errors.is_empty() {
                            ui.set_status_text(
                                format!("추가 완료 (일부 원본 삭제 실패: {})", delete_errors[0])
                                    .into(),
                            );
                        }
                    }
                    Err(err) => {
                        ui.set_status_text(format!("파일 추가 실패: {}", err).into());
                    }
                }
            }
        });
    });
}

fn remove_selected_entry_async(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    row_idx: i32,
) {
    if row_idx < 0 {
        return;
    }

    let (archive_path, item) = {
        let guard = state.lock().unwrap();
        (
            guard.archive_path.clone(),
            guard.current_items.get(row_idx as usize).cloned(),
        )
    };
    let (Some(archive_path), Some(item)) = (archive_path, item) else {
        return;
    };
    if item.archive_path.is_empty() {
        return;
    }

    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_progress(0.0);
        ui.set_progress_indeterminate(true);
        ui.set_status_text(format!("제거 중: {}", item.display_name).into());
    }

    std::thread::spawn(move || {
        let result =
            archive::remove_entry_from_archive(&archive_path, &item.archive_path, item.is_dir);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(false);
                ui.set_progress_indeterminate(false);
                ui.set_progress(0.0);
                match result {
                    Ok(_) => {
                        load_archive_async(ui_weak.clone(), state, archive_path, true);
                    }
                    Err(err) => {
                        ui.set_status_text(format!("제거 실패: {}", err).into());
                    }
                }
            }
        });
    });
}

fn refresh_drop_action_dialog(ui: &AppWindow, state: &ExplorerState) {
    let paths = &state.pending_drop_paths;
    let first_name = paths
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "항목".to_string());
    let summary = if paths.len() <= 1 {
        first_name
    } else {
        format!("{} 외 {}개 항목", first_name, paths.len() - 1)
    };
    let can_open =
        paths.len() == 1 && paths[0].is_file() && ArchiveFormat::from_path(&paths[0]).is_some();
    let target_label = if state.selected_folder.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", state.selected_folder)
    };

    ui.set_drop_action_summary(summary.into());
    ui.set_drop_can_open_archive(can_open);
    ui.set_drop_target_folder_label(target_label.into());
    ui.set_drop_level_index(2);
    let supports_level = state
        .archive_path
        .as_deref()
        .and_then(ArchiveFormat::from_path)
        != Some(ArchiveFormat::Tar);
    ui.set_archive_supports_compression_level(supports_level);
}

fn parse_split_size_bytes(split_index: i32, custom_mb_text: &str) -> Result<Option<u64>, String> {
    const MB: u64 = 1024 * 1024;
    match split_index {
        0 => Ok(None),
        1 => Ok(Some(10 * MB)),
        2 => Ok(Some(100 * MB)),
        3 => Ok(Some(700 * MB)),
        4 => Ok(Some(4 * 1024 * MB)),
        5 => {
            let trimmed = custom_mb_text.trim();
            let mb: f64 = trimmed
                .parse()
                .map_err(|_| "분할 크기(MB)에 올바른 숫자를 입력해 주세요.".to_string())?;
            if !mb.is_finite() || mb <= 0.0 {
                return Err("분할 크기(MB)는 0보다 큰 숫자여야 합니다.".to_string());
            }
            let bytes = (mb * (MB as f64)).round();
            if !bytes.is_finite() || bytes < 1024.0 || bytes > (u64::MAX as f64) {
                return Err("유효한 분할 크기 범위가 아닙니다.".to_string());
            }
            Ok(Some(bytes as u64))
        }
        _ => Ok(None),
    }
}

fn compress_async(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<ExplorerState>>,
    inputs: Vec<PathBuf>,
    output_path: PathBuf,
    level: CompressionLevel,
    split_bytes: Option<u64>,
) {
    let out_name = display_archive_name(&output_path);
    let prog = create_progress_window(
        &format!("TinyArc - 압축 중: {}", out_name),
        &format!("압축 중: {}", out_name),
        &format!("대상 파일: {}", output_path.display()),
        false,
    )
    .ok();
    let prog_weak = prog.as_ref().map(|p| {
        let _ = p.show();
        p.as_weak()
    });

    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_progress(0.0);
        ui.set_progress_indeterminate(false);
        ui.set_status_text("압축 준비 중...".into());
    }

    std::thread::spawn(move || {
        let mut last_tick = Instant::now() - Duration::from_millis(100);
        let result = archive::compress_paths_with_split(
            &inputs,
            &output_path,
            level,
            split_bytes,
            |done, total, name| {
                let is_last = total > 0 && done >= total;
                if is_last || last_tick.elapsed() >= Duration::from_millis(50) {
                    last_tick = Instant::now();
                    let ui_weak_cb = ui_weak.clone();
                    let prog_weak_cb = prog_weak.clone();
                    let name = name.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(p) = prog_weak_cb.as_ref().and_then(|w| w.upgrade()) {
                            update_progress_window(&p, done, total, &name);
                        }
                        if let Some(ui) = ui_weak_cb.upgrade() {
                            ui.set_progress_indeterminate(false);
                            if total > 0 {
                                ui.set_progress((done as f32) / (total as f32));
                            }
                            ui.set_status_text(
                                format!("압축 중 ({}/{}): {}", done, total, name).into(),
                            );
                        }
                    });
                }
            },
        );

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(p) = prog_weak.as_ref().and_then(|w| w.upgrade()) {
                match &result {
                    Ok(report) => {
                        let detail = if report.part_count > 1 {
                            format!(
                                "{}개 항목 ({}개 파일) -> {}",
                                report.entry_count,
                                report.part_count,
                                report.primary_output.display()
                            )
                        } else {
                            format!(
                                "{}개 항목 -> {}",
                                report.entry_count,
                                report.primary_output.display()
                            )
                        };
                        finish_progress_window_ok(
                            &p,
                            &format!("압축 완료: {}", out_name),
                            &detail,
                        );
                    }
                    Err(err) => {
                        finish_progress_window_err(&p, "압축 실패", err);
                    }
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_busy(false);
                ui.set_progress(0.0);
                match result {
                    Ok(report) => {
                        let status = if report.part_count > 1 {
                            format!(
                                "분할 압축 완료 ({}개 항목, {}개 파일): {}",
                                report.entry_count,
                                report.part_count,
                                report.primary_output.display()
                            )
                        } else {
                            format!(
                                "압축 완료 ({}개 항목): {}",
                                report.entry_count,
                                report.primary_output.display()
                            )
                        };
                        ui.set_status_text(status.into());
                        load_archive_async(
                            ui_weak.clone(),
                            state,
                            report.primary_output,
                            false,
                        );
                    }
                    Err(err) => {
                        ui.set_status_text(format!("압축 실패: {}", err).into());
                    }
                }
            }
        });
    });
}

fn refresh_explorer_ui(ui: &AppWindow, state: &mut ExplorerState) {
    let Some(tree) = state.tree.as_ref() else {
        return;
    };

    let visible = tree.visible_folders(&state.expanded, &state.selected_folder);
    let folder_items: Vec<FolderItem> = visible
        .into_iter()
        .map(|f| {
            let icon = if f.depth == 0 {
                icons::file_icon_for_name(&f.name)
            } else {
                icons::folder_icon()
            };
            FolderItem {
                path: SharedString::from(f.path.as_str()),
                name: SharedString::from(f.name.as_str()),
                depth: f.depth,
                has_children: f.has_children,
                expanded: f.expanded,
                selected: f.selected,
                icon,
            }
        })
        .collect();
    ui.set_folder_tree(ModelRc::new(VecModel::from(folder_items)));

    let mut items = tree.list_folder_items(&state.selected_folder);
    archive::sort_folder_items(&mut items, state.sort_column, state.sort_ascending);
    ui.set_file_rows(build_file_rows(&items));
    ui.set_selected_file_row(-1);
    ui.set_can_remove_selected(false);
    state.current_items = items;

    ui.set_sort_column(state.sort_column.as_index());
    ui.set_sort_ascending(state.sort_ascending);

    if let Some(path) = state.archive_path.as_ref() {
        let left_status = if state.selected_folder.is_empty() {
            path.display().to_string()
        } else {
            format!("{}  ›  /{}", path.display(), state.selected_folder)
        };
        ui.set_status_text(left_status.into());
    }

    let (dir_cnt, file_cnt, total_bytes) = tree.folder_stats(&state.selected_folder);
    let right_summary = format!(
        "현재: 폴더 {} · 파일 {} ({})  |  {}",
        dir_cnt,
        file_cnt,
        archive::format_size(total_bytes),
        state.archive_total_summary
    );
    ui.set_archive_summary(right_summary.into());
}

fn build_window_title(path: &Path) -> String {
    let format_label = ArchiveFormat::from_path(path)
        .map(|f| f.label())
        .unwrap_or("ARCHIVE");
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    format!("[{}] {} - TinyArc", format_label, file_name)
}

fn build_summary(entries: &[ArchiveEntry]) -> String {
    let total_size: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    format!(
        "전체 {}개 · {}",
        entries.len(),
        archive::format_size(total_size)
    )
}

fn build_file_rows(items: &[FileListItem]) -> ModelRc<FileRow> {
    let rows: Vec<FileRow> = items
        .iter()
        .map(|item| {
            let is_parent = item.display_name == "..";
            let kind = if is_parent {
                ""
            } else if item.is_dir {
                "폴더"
            } else {
                "파일"
            };
            let orig_size = if item.is_dir {
                "-".to_string()
            } else {
                archive::format_size(item.size)
            };
            let comp_size = if item.is_dir {
                "-".to_string()
            } else {
                item.compressed_size
                    .map(archive::format_size)
                    .unwrap_or_else(|| "-".to_string())
            };

            let icon = if is_parent {
                slint::Image::default()
            } else if item.is_dir {
                icons::folder_icon()
            } else {
                icons::file_icon_for_name(&item.display_name)
            };

            FileRow {
                name: SharedString::from(item.display_name.as_str()),
                extension: SharedString::from(item.extension.as_str()),
                kind: SharedString::from(kind),
                size: SharedString::from(orig_size.as_str()),
                compressed_size: SharedString::from(comp_size.as_str()),
                modified: SharedString::from(item.modified.as_str()),
                is_dir: item.is_dir,
                is_parent,
                is_archive: !item.is_dir && archive::is_archive_file_name(&item.display_name),
                icon,
            }
        })
        .collect();

    ModelRc::new(VecModel::from(rows))
}

#[cfg(test)]
mod tests {
    use super::{
        append_unique_paths, compress_conflict_path, compute_extract_destination, parse_cli_action,
        parse_split_size_bytes, replace_archive_extension, resolve_manual_output_path,
        suggest_output_path, suggest_quick_zip_output_path, unique_compress_output_path,
        validate_dropped_archive, CliAction, NavHistory,
    };
    use std::env;
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_append_unique_paths() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_append_test_{}", nanos));
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        let missing = dir.join("missing.txt");
        fs::write(&f1, b"a").unwrap();
        fs::write(&f2, b"b").unwrap();

        let mut list = Vec::new();
        assert_eq!(
            append_unique_paths(&mut list, vec![f1.clone(), missing.clone(), f1.clone()]),
            1
        );
        assert_eq!(list, vec![f1.clone()]);
        assert_eq!(append_unique_paths(&mut list, vec![f1.clone(), f2.clone()]), 1);
        assert_eq!(list, vec![f1, f2]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_cli_action() {
        let args = |items: &[&str]| -> Vec<OsString> {
            items.iter().map(OsString::from).collect()
        };

        assert_eq!(parse_cli_action(&args(&["tinyarc.exe"])), CliAction::Normal);
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--register-context-menu"])),
            CliAction::RegisterContextMenu
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--unregister-context-menu"])),
            CliAction::UnregisterContextMenu
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--extract-folder", "C:\\a.zip"])),
            CliAction::ExtractToFolder(PathBuf::from("C:\\a.zip"))
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--extract-here", "C:\\a.tar.gz"])),
            CliAction::ExtractHere(PathBuf::from("C:\\a.tar.gz"))
        );
        assert_eq!(
            parse_cli_action(&args(&[
                "tinyarc.exe",
                "--open-entry",
                "C:\\a.zip",
                "docs/readme.txt"
            ])),
            CliAction::OpenEntry {
                archive_path: PathBuf::from("C:\\a.zip"),
                entry_path: "docs/readme.txt".to_string(),
            }
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "C:\\b.tgz"])),
            CliAction::OpenArchive(PathBuf::from("C:\\b.tgz"))
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--extract-here", "C:\\c.7z"])),
            CliAction::ExtractHere(PathBuf::from("C:\\c.7z"))
        );
        assert_eq!(
            parse_cli_action(&args(&[
                "tinyarc.exe",
                "--compress-zip",
                "C:\\a.txt",
                "C:\\folder"
            ])),
            CliAction::CompressQuickZip(vec![
                PathBuf::from("C:\\a.txt"),
                PathBuf::from("C:\\folder")
            ])
        );
        assert_eq!(
            parse_cli_action(&args(&["tinyarc.exe", "--compress", "C:\\folder"])),
            CliAction::CompressDialog(vec![PathBuf::from("C:\\folder")])
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let list_file = std::env::temp_dir().join(format!("tinyarc_cli_list_{}.txt", nanos));
        fs::write(&list_file, "C:\\one.txt\nC:\\two.txt\n").unwrap();
        assert_eq!(
            parse_cli_action(&args(&[
                "tinyarc.exe",
                "--compress-list",
                list_file.to_str().unwrap()
            ])),
            CliAction::CompressDialog(vec![
                PathBuf::from("C:\\one.txt"),
                PathBuf::from("C:\\two.txt")
            ])
        );
        assert!(!list_file.exists());
    }

    #[test]
    fn test_parse_split_size_bytes_and_quick_zip_name() {
        const MB: u64 = 1024 * 1024;
        assert_eq!(parse_split_size_bytes(0, ""), Ok(None));
        assert_eq!(parse_split_size_bytes(1, ""), Ok(Some(10 * MB)));
        assert_eq!(parse_split_size_bytes(2, ""), Ok(Some(100 * MB)));
        assert_eq!(parse_split_size_bytes(3, ""), Ok(Some(700 * MB)));
        assert_eq!(parse_split_size_bytes(4, ""), Ok(Some(4 * 1024 * MB)));
        assert_eq!(parse_split_size_bytes(5, "25"), Ok(Some(25 * MB)));
        assert!(parse_split_size_bytes(5, "").is_err());
        assert!(parse_split_size_bytes(5, "-5").is_err());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_qzip_test_{}", nanos));
        let proj = dir.join("my_project");
        fs::create_dir_all(&proj).unwrap();
        let doc = dir.join("notes.txt");
        fs::write(&doc, b"hi").unwrap();

        assert_eq!(
            suggest_quick_zip_output_path(&[doc.clone()]),
            Some(dir.join("notes.zip"))
        );
        fs::write(dir.join("notes.zip"), b"existing").unwrap();
        assert_eq!(
            suggest_quick_zip_output_path(&[doc.clone()]),
            Some(dir.join("notes (2).zip"))
        );
        assert_eq!(
            suggest_quick_zip_output_path(&[doc, proj]),
            Some(dir.join(format!("tinyarc_qzip_test_{}.zip", nanos)))
        );

        assert_eq!(resolve_manual_output_path("   ", 0), None);
        assert_eq!(
            resolve_manual_output_path("\"C:\\out\\custom.7z\"", 0),
            Some(PathBuf::from("C:\\out\\custom.7z"))
        );
        assert_eq!(
            resolve_manual_output_path("C:\\out\\my_pack", 3),
            Some(PathBuf::from("C:\\out\\my_pack.7z"))
        );
        assert_eq!(
            resolve_manual_output_path(&dir.display().to_string(), 0),
            Some(dir.join("archive.zip"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_compute_extract_destination() {
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\test.zip"), false),
            PathBuf::from("C:\\work")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\test.zip"), true),
            PathBuf::from("C:\\work\\test")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.tar.gz"), true),
            PathBuf::from("C:\\work\\pkg")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.tgz"), true),
            PathBuf::from("C:\\work\\pkg")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.tar"), true),
            PathBuf::from("C:\\work\\pkg")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.7z"), true),
            PathBuf::from("C:\\work\\pkg")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.zip.001"), true),
            PathBuf::from("C:\\work\\pkg")
        );
        assert_eq!(
            compute_extract_destination(Path::new("C:\\work\\pkg.tar.gz.001"), true),
            PathBuf::from("C:\\work\\pkg")
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_dest_conflict_{}", nanos));
        fs::create_dir_all(dir.join("pkg")).unwrap();
        assert_eq!(
            compute_extract_destination(&dir.join("pkg.zip"), true),
            dir.join("pkg (2)")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replace_archive_extension() {
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.zip"), 1),
            PathBuf::from("C:\\out\\test.tar.gz")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.tar.gz"), 2),
            PathBuf::from("C:\\out\\test.tar")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.tgz"), 0),
            PathBuf::from("C:\\out\\test.zip")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.tar"), 0),
            PathBuf::from("C:\\out\\test.zip")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\noext"), 1),
            PathBuf::from("C:\\out\\noext.tar.gz")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.zip"), 3),
            PathBuf::from("C:\\out\\test.7z")
        );
        assert_eq!(
            replace_archive_extension(Path::new("C:\\out\\test.7z"), 0),
            PathBuf::from("C:\\out\\test.zip")
        );
    }

    #[test]
    fn test_suggest_output_path() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_suggest_test_{}", nanos));
        let sub_dir = dir.join("my_folder");
        fs::create_dir_all(&sub_dir).unwrap();
        let file1 = dir.join("report.txt");
        let file2 = dir.join("notes.md");
        fs::write(&file1, b"1").unwrap();
        fs::write(&file2, b"2").unwrap();

        assert_eq!(suggest_output_path(&[], 0), None);
        assert_eq!(
            suggest_output_path(&[file1.clone()], 0),
            Some(dir.join("report.zip"))
        );
        assert_eq!(
            suggest_output_path(&[sub_dir.clone()], 1),
            Some(dir.join("my_folder.tar.gz"))
        );
        assert_eq!(
            suggest_output_path(&[file1.clone(), file2.clone()], 2),
            Some(dir.join("archive.tar"))
        );
        assert_eq!(
            suggest_output_path(&[file1, file2], 3),
            Some(dir.join("archive.7z"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_dropped_archive() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_drop_test_{}", nanos));
        let sub_dir = dir.join("folder.zip");
        fs::create_dir_all(&sub_dir).unwrap();

        let zip_file = dir.join("sample.zip");
        let tgz_file = dir.join("sample.tar.gz");
        let sz_file = dir.join("sample.7z");
        let txt_file = dir.join("notes.txt");
        fs::write(&zip_file, b"").unwrap();
        fs::write(&tgz_file, b"").unwrap();
        fs::write(&sz_file, b"").unwrap();
        fs::write(&txt_file, b"").unwrap();

        assert_eq!(validate_dropped_archive(&zip_file), Ok(zip_file.clone()));
        assert_eq!(validate_dropped_archive(&tgz_file), Ok(tgz_file.clone()));
        assert_eq!(validate_dropped_archive(&sz_file), Ok(sz_file.clone()));
        assert!(validate_dropped_archive(&txt_file).is_err());
        assert!(validate_dropped_archive(&sub_dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_navigation_history_back_forward_and_branching() {
        let mut history = NavHistory::default();
        history.reset(String::new());
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());

        // 동일 경로 재방문은 무시
        assert!(!history.visit(String::new()));

        assert!(history.visit("a".to_string()));
        assert!(history.visit("a/b".to_string()));
        assert!(history.can_go_back());
        assert!(!history.can_go_forward());

        assert_eq!(history.go_back(), Some("a"));
        assert!(history.can_go_back());
        assert!(history.can_go_forward());

        assert_eq!(history.go_back(), Some(""));
        assert!(!history.can_go_back());
        assert_eq!(history.go_back(), None);

        assert_eq!(history.go_forward(), Some("a"));
        assert_eq!(history.go_forward(), Some("a/b"));
        assert!(!history.can_go_forward());
        assert_eq!(history.go_forward(), None);

        // 뒤로 간 뒤 새 경로로 이동하면 기존 앞으로 히스토리 제거
        assert_eq!(history.go_back(), Some("a"));
        assert!(history.visit("a/c".to_string()));
        assert!(!history.can_go_forward());
        assert_eq!(history.go_back(), Some("a"));
        assert_eq!(history.go_forward(), Some("a/c"));
    }

    #[test]
    fn test_open_temp_dir_lifecycle() {
        assert!(super::is_direct_executable_file(Path::new("run.exe")));
        assert!(super::is_direct_executable_file(Path::new("script.BAT")));
        assert!(!super::is_direct_executable_file(Path::new("data.csv")));
        assert!(!super::is_direct_executable_file(Path::new("notes.txt")));

        let temp_dir = super::create_open_temp_dir().unwrap();
        assert!(temp_dir.is_dir());
        let name = temp_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let expected_prefix = format!("{}{}_", super::OPEN_TEMP_PREFIX, std::process::id());
        assert!(name.starts_with(&expected_prefix));

        let missing = temp_dir.join("definitely_missing_file_12345.txt");
        assert!(super::try_shell_execute(&missing).is_err());

        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{
                CO_E_APPNOTFOUND, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND,
                ERROR_NO_ASSOCIATION,
            };

            assert_eq!(
                super::classify_shell_execute_failure(
                    ERROR_NO_ASSOCIATION.to_hresult(),
                    31,
                    true,
                    false,
                    "",
                )
                .unwrap(),
                super::ShellOpenResult::NeedsOpenWith
            );
            assert_eq!(
                super::classify_shell_execute_failure(CO_E_APPNOTFOUND, 0, true, false, "")
                    .unwrap(),
                super::ShellOpenResult::NeedsOpenWith
            );
            assert_eq!(
                super::classify_shell_execute_failure(
                    ERROR_ACCESS_DENIED.to_hresult(),
                    5,
                    true,
                    false,
                    "",
                )
                .unwrap(),
                super::ShellOpenResult::NeedsOpenWith
            );
            assert_eq!(
                super::classify_shell_execute_failure(
                    ERROR_FILE_NOT_FOUND.to_hresult(),
                    2,
                    true,
                    false,
                    "",
                )
                .unwrap(),
                super::ShellOpenResult::NeedsOpenWith
            );
            assert!(super::classify_shell_execute_failure(
                ERROR_FILE_NOT_FOUND.to_hresult(),
                2,
                false,
                false,
                "",
            )
            .is_err());
            assert!(super::classify_shell_execute_failure(
                ERROR_ACCESS_DENIED.to_hresult(),
                5,
                true,
                true,
                "",
            )
            .is_err());
            assert_eq!(
                super::classify_shell_execute_failure(
                    ERROR_CANCELLED.to_hresult(),
                    0,
                    true,
                    false,
                    "",
                )
                .unwrap(),
                super::ShellOpenResult::Cancelled
            );
        }

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compress_conflict_and_unique_output_single_and_split() {
        let dir = env::temp_dir().join(format!("tinyarc_conflict_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let single = dir.join("pack.zip");
        assert_eq!(compress_conflict_path(&single, None), None);
        assert_eq!(unique_compress_output_path(&single, None), single);

        fs::write(&single, b"existing").unwrap();
        assert_eq!(compress_conflict_path(&single, None), Some(single.clone()));
        assert_eq!(
            unique_compress_output_path(&single, None),
            dir.join("pack (2).zip")
        );

        let tar_gz = dir.join("bundle.tar.gz");
        fs::write(&tar_gz, b"existing").unwrap();
        assert_eq!(
            unique_compress_output_path(&tar_gz, None),
            dir.join("bundle (2).tar.gz")
        );

        let split_base = dir.join("vol.7z");
        let split_part1 = dir.join("vol.7z.001");
        assert_eq!(compress_conflict_path(&split_base, Some(1024)), None);
        fs::write(&split_part1, b"part1").unwrap();
        assert_eq!(
            compress_conflict_path(&split_base, Some(1024)),
            Some(split_part1)
        );
        assert_eq!(
            unique_compress_output_path(&split_base, Some(1024)),
            dir.join("vol (2).7z")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
