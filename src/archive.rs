use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use sevenz_rust2::encoder_options::{EncoderOptions, Lzma2Options};
use sevenz_rust2::{
    Archive as SevenZArchive, ArchiveEntry as SevenZEntry, ArchiveReader as SevenZReader,
    ArchiveWriter as SevenZWriter, EncoderConfiguration, EncoderMethod, EntryDecision, NtTime,
    Password,
};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::encoding::{
    decode_entry_auto, detect_encoding_for_raw_names, normalize_nfc, FilenameEncoding,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    SevenZ,
}

impl ArchiveFormat {
    pub fn from_non_split_name(lower_name: &str) -> Option<Self> {
        if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if lower_name.ends_with(".tar") {
            Some(Self::Tar)
        } else if lower_name.ends_with(".zip") {
            Some(Self::Zip)
        } else if lower_name.ends_with(".7z") {
            Some(Self::SevenZ)
        } else {
            None
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_lowercase();
        if let Some(base) = name.strip_suffix(".001") {
            return Self::from_non_split_name(base);
        }
        Self::from_non_split_name(&name)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::Tar => "TAR",
            Self::TarGz => "TAR.GZ",
            Self::SevenZ => "7Z",
        }
    }
}

pub fn is_split_archive_path(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .and_then(|lower| {
            lower
                .strip_suffix(".001")
                .and_then(ArchiveFormat::from_non_split_name)
        })
        .is_some()
}

fn collect_split_parts(first_part: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
    let file_name = first_part
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "잘못된 분할 압축 파일 경로입니다.".to_string())?;
    let base_len = file_name
        .len()
        .checked_sub(4)
        .filter(|_| file_name.to_lowercase().ends_with(".001"))
        .ok_or_else(|| "분할 압축은 첫 번째 파일(.001)만 열 수 있습니다.".to_string())?;
    let base_name = &file_name[..base_len];
    let parent = first_part
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut parts = Vec::new();
    for idx in 1usize.. {
        let part_path = parent.join(format!("{}.{:03}", base_name, idx));
        if !part_path.is_file() {
            break;
        }
        let len = fs::metadata(&part_path)
            .map_err(|e| {
                format!(
                    "분할 파일 정보를 읽을 수 없습니다 ({}): {}",
                    part_path.display(),
                    e
                )
            })?
            .len();
        parts.push((part_path, len));
    }

    if parts.is_empty() {
        return Err(format!("분할 압축 파일을 찾을 수 없습니다: {}", first_part.display()));
    }
    Ok(parts)
}

struct SplitVolumeReader {
    parts: Vec<(PathBuf, u64)>,
    prefix_ends: Vec<u64>,
    total_len: u64,
    pos: u64,
    current_idx: Option<usize>,
    current_file: Option<File>,
}

impl SplitVolumeReader {
    fn open(first_part: &Path) -> Result<Self, String> {
        let parts = collect_split_parts(first_part)?;
        let mut prefix_ends = Vec::with_capacity(parts.len());
        let mut acc = 0u64;
        for (_, len) in &parts {
            acc = acc
                .checked_add(*len)
                .ok_or_else(|| "분할 압축 파일 전체 크기가 너무 큽니다.".to_string())?;
            prefix_ends.push(acc);
        }
        Ok(Self {
            parts,
            prefix_ends,
            total_len: acc,
            pos: 0,
            current_idx: None,
            current_file: None,
        })
    }

    fn locate_part(&self, offset: u64) -> Option<(usize, u64)> {
        if offset >= self.total_len {
            return None;
        }
        let idx = self.prefix_ends.partition_point(|&end| end <= offset);
        let start = if idx == 0 { 0 } else { self.prefix_ends[idx - 1] };
        Some((idx, offset - start))
    }

    fn ensure_part_file(&mut self, idx: usize, local_offset: u64) -> io::Result<&mut File> {
        if self.current_idx != Some(idx) || self.current_file.is_none() {
            let file = File::open(&self.parts[idx].0)?;
            self.current_file = Some(file);
            self.current_idx = Some(idx);
        }
        let file = self.current_file.as_mut().unwrap();
        file.seek(SeekFrom::Start(local_offset))?;
        Ok(file)
    }
}

impl Read for SplitVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }
        let Some((idx, local_offset)) = self.locate_part(self.pos) else {
            return Ok(0);
        };
        let part_len = self.parts[idx].1;
        let remain_in_part = (part_len - local_offset) as usize;
        let to_read = buf.len().min(remain_in_part);
        let file = self.ensure_part_file(idx, local_offset)?;
        let n = file.read(&mut buf[..to_read])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SplitVolumeReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let base: i128 = match style {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
            SeekFrom::End(n) => self.total_len as i128 + n as i128,
        };
        if base < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = base as u64;
        Ok(self.pos)
    }
}

enum ArchiveInputStream {
    Single(BufReader<File>),
    Split(BufReader<SplitVolumeReader>),
}

impl ArchiveInputStream {
    fn open(archive_path: &Path) -> Result<Self, String> {
        if is_split_archive_path(archive_path) {
            Ok(Self::Split(BufReader::new(SplitVolumeReader::open(
                archive_path,
            )?)))
        } else {
            let file = File::open(archive_path)
                .map_err(|e| format!("파일을 열 수 없습니다: {}", e))?;
            Ok(Self::Single(BufReader::new(file)))
        }
    }
}

impl Read for ArchiveInputStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Single(r) => r.read(buf),
            Self::Split(r) => r.read(buf),
        }
    }
}

impl Seek for ArchiveInputStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Single(r) => r.seek(pos),
            Self::Split(r) => r.seek(pos),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionLevel {
    Store,
    Fast,
    #[default]
    Normal,
    Best,
}

impl CompressionLevel {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Store,
            1 => Self::Fast,
            2 => Self::Normal,
            3 => Self::Best,
            _ => Self::Normal,
        }
    }

    fn zip_file_options(self) -> SimpleFileOptions {
        match self {
            Self::Store => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored),
            Self::Fast => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(1)),
            Self::Normal => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(6)),
            Self::Best => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(9)),
        }
    }

    fn gzip_compression(self) -> Compression {
        match self {
            Self::Store => Compression::none(),
            Self::Fast => Compression::fast(),
            Self::Normal => Compression::default(),
            Self::Best => Compression::best(),
        }
    }

    fn sevenz_content_methods(self) -> Vec<EncoderConfiguration> {
        match self {
            Self::Store => vec![EncoderConfiguration::new(EncoderMethod::COPY)],
            Self::Fast => vec![EncoderConfiguration::new(EncoderMethod::LZMA2)
                .with_options(EncoderOptions::Lzma2(Lzma2Options::from_level(1)))],
            Self::Normal => vec![EncoderConfiguration::new(EncoderMethod::LZMA2)
                .with_options(EncoderOptions::Lzma2(Lzma2Options::from_level(6)))],
            Self::Best => vec![EncoderConfiguration::new(EncoderMethod::LZMA2)
                .with_options(EncoderOptions::Lzma2(Lzma2Options::from_level(9)))],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub compressed_size: Option<u64>,
    pub modified: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleFolder {
    pub path: String,
    pub name: String,
    pub depth: i32,
    pub has_children: bool,
    pub expanded: bool,
    pub selected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Extension,
    Kind,
    Size,
    CompressedSize,
    Modified,
}

impl SortColumn {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Name,
            1 => Self::Extension,
            2 => Self::Kind,
            3 => Self::Size,
            4 => Self::CompressedSize,
            5 => Self::Modified,
            _ => Self::Name,
        }
    }

    pub fn as_index(self) -> i32 {
        match self {
            Self::Name => 0,
            Self::Extension => 1,
            Self::Kind => 2,
            Self::Size => 3,
            Self::CompressedSize => 4,
            Self::Modified => 5,
        }
    }
}

pub fn sort_folder_items(items: &mut [FileListItem], column: SortColumn, ascending: bool) {
    items.sort_by(|a, b| {
        let a_parent = a.display_name == "..";
        let b_parent = b.display_name == "..";
        if a_parent != b_parent {
            return if a_parent {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }

        let name_cmp = a
            .display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase());

        if column == SortColumn::Kind {
            let dir_ord = match (a.is_dir, b.is_dir) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => Ordering::Equal,
            };
            let ord = if ascending { dir_ord } else { dir_ord.reverse() };
            return ord.then(name_cmp);
        }

        // 그 외 열은 항상 폴더를 파일보다 먼저 배치
        if a.is_dir != b.is_dir {
            return if a.is_dir {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }

        let raw_ord = match column {
            SortColumn::Name => name_cmp.clone(),
            SortColumn::Extension => a.extension.cmp(&b.extension),
            SortColumn::Kind => unreachable!(),
            SortColumn::Size => a.size.cmp(&b.size),
            SortColumn::CompressedSize => {
                a.compressed_size.unwrap_or(0).cmp(&b.compressed_size.unwrap_or(0))
            }
            SortColumn::Modified => {
                let a_mod = if a.modified == "-" { "" } else { a.modified.as_str() };
                let b_mod = if b.modified == "-" { "" } else { b.modified.as_str() };
                a_mod.cmp(b_mod)
            }
        };

        let ord = if ascending { raw_ord } else { raw_ord.reverse() };
        ord.then(name_cmp)
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileListItem {
    pub display_name: String,
    pub archive_path: String,
    pub extension: String,
    pub target_folder: Option<String>,
    pub is_dir: bool,
    pub size: u64,
    pub compressed_size: Option<u64>,
    pub modified: String,
}

pub fn extract_extension(file_name: &str) -> String {
    Path::new(file_name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

pub fn is_archive_file_name(name: &str) -> bool {
    matches!(
        extract_extension(name).as_str(),
        "zip" | "tar" | "gz" | "tgz" | "7z" | "rar" | "bz2" | "xz" | "zst"
    )
}

pub struct ArchiveTree {
    root_name: String,
    dirs: BTreeMap<String, Vec<String>>,
    files: BTreeMap<String, Vec<ArchiveEntry>>,
    dir_modified: HashMap<String, String>,
}

fn normalize_entry_path(raw: &str) -> String {
    raw.replace('\\', "/")
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/")
}

pub fn parent_folder(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

fn ensure_dir_chain(dir_path: &str, dir_children: &mut BTreeMap<String, BTreeSet<String>>) {
    if dir_path.is_empty() {
        dir_children.entry(String::new()).or_default();
        return;
    }

    let mut current = String::new();
    for part in dir_path.split('/') {
        let next = if current.is_empty() {
            part.to_string()
        } else {
            format!("{}/{}", current, part)
        };
        dir_children
            .entry(current.clone())
            .or_default()
            .insert(next.clone());
        dir_children.entry(next.clone()).or_default();
        current = next;
    }
}

impl ArchiveTree {
    pub fn from_entries(root_name: String, entries: &[ArchiveEntry]) -> Self {
        let mut dir_children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        dir_children.insert(String::new(), BTreeSet::new());

        let mut files: BTreeMap<String, Vec<ArchiveEntry>> = BTreeMap::new();
        let mut dir_modified: HashMap<String, String> = HashMap::new();

        for entry in entries {
            let norm = normalize_entry_path(&entry.name);
            if norm.is_empty() {
                continue;
            }

            if entry.is_dir {
                ensure_dir_chain(&norm, &mut dir_children);
                dir_modified.insert(norm, entry.modified.clone());
            } else {
                let parent = parent_folder(&norm);
                let file_name = norm.rsplit('/').next().unwrap_or(&norm).to_string();
                if !parent.is_empty() {
                    ensure_dir_chain(&parent, &mut dir_children);
                }
                files.entry(parent).or_default().push(ArchiveEntry {
                    name: file_name,
                    is_dir: false,
                    size: entry.size,
                    compressed_size: entry.compressed_size,
                    modified: entry.modified.clone(),
                });
            }
        }

        let mut dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (parent, children) in dir_children {
            let mut list: Vec<String> = children.into_iter().collect();
            list.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
            dirs.insert(parent, list);
        }

        for list in files.values_mut() {
            list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        }

        Self {
            root_name,
            dirs,
            files,
            dir_modified,
        }
    }

    pub fn visible_folders(
        &self,
        expanded: &HashSet<String>,
        selected: &str,
    ) -> Vec<VisibleFolder> {
        let mut out = Vec::new();
        self.collect_visible("", &self.root_name, 0, expanded, selected, &mut out);
        out
    }

    fn collect_visible(
        &self,
        path: &str,
        name: &str,
        depth: i32,
        expanded: &HashSet<String>,
        selected: &str,
        out: &mut Vec<VisibleFolder>,
    ) {
        let children = self.dirs.get(path).map(Vec::as_slice).unwrap_or(&[]);
        let has_children = !children.is_empty();
        let is_expanded = expanded.contains(path);

        out.push(VisibleFolder {
            path: path.to_string(),
            name: name.to_string(),
            depth,
            has_children,
            expanded: is_expanded,
            selected: path == selected,
        });

        if is_expanded {
            for child_path in children {
                let child_name = child_path.rsplit('/').next().unwrap_or(child_path);
                self.collect_visible(child_path, child_name, depth + 1, expanded, selected, out);
            }
        }
    }

    pub fn list_folder_items(&self, folder_path: &str) -> Vec<FileListItem> {
        let mut items = Vec::new();

        if !folder_path.is_empty() {
            items.push(FileListItem {
                display_name: "..".to_string(),
                archive_path: String::new(),
                extension: String::new(),
                target_folder: Some(parent_folder(folder_path)),
                is_dir: true,
                size: 0,
                compressed_size: None,
                modified: "-".to_string(),
            });
        }

        if let Some(children) = self.dirs.get(folder_path) {
            for child_path in children {
                let name = child_path.rsplit('/').next().unwrap_or(child_path);
                let modified = self
                    .dir_modified
                    .get(child_path)
                    .cloned()
                    .unwrap_or_else(|| "-".to_string());
                items.push(FileListItem {
                    display_name: name.to_string(),
                    archive_path: child_path.clone(),
                    extension: String::new(),
                    target_folder: Some(child_path.clone()),
                    is_dir: true,
                    size: 0,
                    compressed_size: None,
                    modified,
                });
            }
        }

        if let Some(file_list) = self.files.get(folder_path) {
            for f in file_list {
                let full_path = if folder_path.is_empty() {
                    f.name.clone()
                } else {
                    format!("{}/{}", folder_path, f.name)
                };
                items.push(FileListItem {
                    display_name: f.name.clone(),
                    archive_path: full_path,
                    extension: extract_extension(&f.name),
                    target_folder: None,
                    is_dir: false,
                    size: f.size,
                    compressed_size: f.compressed_size,
                    modified: f.modified.clone(),
                });
            }
        }

        items
    }

    pub fn expand_ancestors(folder_path: &str, expanded: &mut HashSet<String>) {
        expanded.insert(String::new());
        let mut cur = parent_folder(folder_path);
        while !cur.is_empty() {
            expanded.insert(cur.clone());
            cur = parent_folder(&cur);
        }
    }

    pub fn folder_stats(&self, folder_path: &str) -> (usize, usize, u64) {
        let dir_count = self.dirs.get(folder_path).map(|v| v.len()).unwrap_or(0);
        let (file_count, total_size) = match self.files.get(folder_path) {
            Some(list) => (list.len(), list.iter().map(|f| f.size).sum()),
            None => (0, 0),
        };
        (dir_count, file_count, total_size)
    }

    pub fn contains_folder(&self, folder_path: &str) -> bool {
        folder_path.is_empty() || self.dirs.contains_key(folder_path)
    }
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    let mut value = bytes as f64;
    let mut unit_idx = 0;
    while value >= 1024.0 && unit_idx < UNITS.len() - 1 {
        value /= 1024.0;
        unit_idx += 1;
    }
    format!("{:.1} {}", value, UNITS[unit_idx])
}

/// Zip Slip / Tar Slip 방지를 위해 상대 경로만 허용하여 목적지 경로를 조합한다.
pub fn safe_join(dest_dir: &Path, entry_path: &Path) -> Result<PathBuf, String> {
    let mut out = dest_dir.to_path_buf();
    let mut has_normal = false;

    for comp in entry_path.components() {
        match comp {
            Component::Normal(part) => {
                out.push(part);
                has_normal = true;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("허용되지 않는 경로가 포함되어 있습니다: {}", entry_path.display()));
            }
        }
    }

    if !has_normal {
        return Err("빈 엔트리 경로입니다.".to_string());
    }

    Ok(out)
}

fn split_name_and_ext(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    let lower = name.to_lowercase();
    if lower.ends_with(".tar.gz") && name.len() > 7 {
        let split = name.len() - 7;
        return (&name[..split], &name[split..]);
    }
    if let Some(dot) = name.rfind('.') {
        if dot > 0 && dot + 1 < name.len() {
            return (&name[..dot], &name[dot..]);
        }
    }
    (name, "")
}

pub fn unique_dest_path(parent: &Path, name: &str, is_dir: bool) -> PathBuf {
    let candidate = parent.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = split_name_and_ext(name, is_dir);
    let mut n = 2usize;
    loop {
        let next_name = format!("{} ({}){}", stem, n, ext);
        let next_path = parent.join(next_name);
        if !next_path.exists() {
            return next_path;
        }
        n += 1;
    }
}

struct TopLevelRenamer {
    dest_dir: PathBuf,
    mapped: HashMap<String, String>,
}

impl TopLevelRenamer {
    fn new(dest_dir: &Path) -> Self {
        Self {
            dest_dir: dest_dir.to_path_buf(),
            mapped: HashMap::new(),
        }
    }

    fn resolve_path(&mut self, rel_path: &Path, entry_is_dir: bool) -> Result<PathBuf, String> {
        let mut normals = Vec::new();
        for comp in rel_path.components() {
            match comp {
                Component::Normal(part) => normals.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "허용되지 않는 경로가 포함되어 있습니다: {}",
                        rel_path.display()
                    ));
                }
            }
        }

        let Some((&first, rest)) = normals.split_first() else {
            return Err("빈 엔트리 경로입니다.".to_string());
        };

        let top_name = first.to_string_lossy();
        let key = top_name.to_lowercase();
        let chosen_top = if let Some(existing) = self.mapped.get(&key) {
            existing.clone()
        } else {
            let top_is_dir = entry_is_dir || !rest.is_empty();
            let unique_path = unique_dest_path(&self.dest_dir, &top_name, top_is_dir);
            let chosen = unique_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| top_name.into_owned());
            self.mapped.insert(key, chosen.clone());
            chosen
        };

        let mut out = self.dest_dir.join(chosen_top);
        for part in rest {
            out.push(part);
        }
        Ok(out)
    }
}

fn format_unix_timestamp(secs: u64) -> String {
    if secs == 0 {
        return "-".to_string();
    }
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;

    // Howard Hinnant civil-from-days algorithm (UTC)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };

    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, hour, minute)
}

fn format_zip_datetime(dt: Option<zip::DateTime>) -> String {
    match dt {
        Some(dt) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute()
        ),
        None => "-".to_string(),
    }
}

fn sort_entries(entries: &mut [ArchiveEntry]) {
    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });
}

fn zip_entry_is_utf8(name: &str, raw: &[u8]) -> bool {
    raw.is_ascii() || name.as_bytes() == raw
}

fn resolve_zip_encoding<R: io::Read + io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<FilenameEncoding, String> {
    let mut non_utf8_raws: Vec<Vec<u8>> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| format!("ZIP 항목 읽기 오류: {}", e))?;
        let raw = entry.name_raw();
        if !zip_entry_is_utf8(entry.name(), raw) {
            non_utf8_raws.push(raw.to_vec());
        }
    }

    Ok(detect_encoding_for_raw_names(
        non_utf8_raws.iter().map(Vec::as_slice),
    ))
}

fn decode_zip_entry_path(
    name: &str,
    raw: &[u8],
    archive_default: FilenameEncoding,
) -> (String, bool) {
    let is_utf8 = zip_entry_is_utf8(name, raw);
    let decoded = decode_entry_auto(raw, is_utf8, archive_default);
    let is_dir = decoded.ends_with('/') || decoded.ends_with('\\');
    let normalized = decoded.replace('\\', "/");
    (normalized, is_dir)
}

fn decode_tar_entry_path(raw: &[u8]) -> String {
    let archive_default = detect_encoding_for_raw_names(std::iter::once(raw));
    decode_entry_auto(raw, false, archive_default).replace('\\', "/")
}

fn has_safe_relative_path(path_str: &str) -> bool {
    let mut has_normal = false;
    for comp in Path::new(path_str).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

pub fn list_entries(archive_path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let format = ArchiveFormat::from_path(archive_path)
        .ok_or_else(|| "지원하지 않는 압축 형식입니다. (.zip, .7z, .tar, .tar.gz 지원)".to_string())?;

    let mut entries = match format {
        ArchiveFormat::Zip => {
            let stream = ArchiveInputStream::open(archive_path)?;
            let mut archive = ZipArchive::new(stream)
                .map_err(|e| format!("ZIP 파일을 읽을 수 없습니다: {}", e))?;
            let resolved = resolve_zip_encoding(&mut archive)?;
            let mut list = Vec::with_capacity(archive.len());
            for i in 0..archive.len() {
                let item = archive
                    .by_index_raw(i)
                    .map_err(|e| format!("ZIP 항목 읽기 오류: {}", e))?;
                let (decoded_name, is_dir) =
                    decode_zip_entry_path(item.name(), item.name_raw(), resolved);
                list.push(ArchiveEntry {
                    name: decoded_name,
                    is_dir,
                    size: item.size(),
                    compressed_size: Some(item.compressed_size()),
                    modified: format_zip_datetime(item.last_modified()),
                });
            }
            list
        }
        ArchiveFormat::Tar => list_tar_entries(ArchiveInputStream::open(archive_path)?)?,
        ArchiveFormat::TarGz => {
            list_tar_entries(GzDecoder::new(ArchiveInputStream::open(archive_path)?))?
        }
        ArchiveFormat::SevenZ => list_7z_entries(archive_path)?,
    };

    sort_entries(&mut entries);
    Ok(entries)
}

fn format_7z_timestamp(entry: &SevenZEntry) -> String {
    if !entry.has_last_modified_date {
        return "-".to_string();
    }
    let raw = u64::from(entry.last_modified_date());
    let unix_epoch_raw = u64::from(NtTime::UNIX_EPOCH);
    if raw <= unix_epoch_raw {
        return "-".to_string();
    }
    format_unix_timestamp((raw - unix_epoch_raw) / 10_000_000)
}

fn list_7z_entries(archive_path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let mut stream = ArchiveInputStream::open(archive_path)?;
    let archive = SevenZArchive::read(&mut stream, &Password::empty())
        .map_err(|e| format!("7Z 파일을 읽을 수 없습니다: {}", e))?;

    let mut list = Vec::with_capacity(archive.files.len());
    for item in &archive.files {
        if item.is_anti_item() {
            continue;
        }
        let mut name = normalize_nfc(&item.name().replace('\\', "/"));
        let is_dir = item.is_directory();
        if is_dir && !name.ends_with('/') {
            name.push('/');
        }
        let compressed_size = if is_dir {
            None
        } else if item.compressed_size > 0 || item.size() == 0 {
            Some(item.compressed_size)
        } else {
            None
        };
        list.push(ArchiveEntry {
            name,
            is_dir,
            size: item.size(),
            compressed_size,
            modified: format_7z_timestamp(item),
        });
    }
    Ok(list)
}

fn list_tar_entries<R: io::Read>(reader: R) -> Result<Vec<ArchiveEntry>, String> {
    let mut archive = tar::Archive::new(reader);
    struct RawTarEntry {
        path_bytes: Vec<u8>,
        is_dir: bool,
        size: u64,
        mtime: u64,
    }
    let mut raw_list = Vec::new();

    let iter = archive
        .entries()
        .map_err(|e| format!("TAR 아카이브를 읽을 수 없습니다: {}", e))?;

    for item in iter {
        let entry = item.map_err(|e| format!("TAR 항목 읽기 오류: {}", e))?;
        let path_bytes = entry.path_bytes().into_owned();
        let header = entry.header();
        let is_dir = header.entry_type().is_dir();
        let size = header.size().unwrap_or(0);
        let mtime = header.mtime().unwrap_or(0);

        raw_list.push(RawTarEntry {
            path_bytes,
            is_dir,
            size,
            mtime,
        });
    }

    let resolved = detect_encoding_for_raw_names(raw_list.iter().map(|e| e.path_bytes.as_slice()));

    let list = raw_list
        .into_iter()
        .map(|item| {
            let name = decode_entry_auto(&item.path_bytes, false, resolved).replace('\\', "/");
            ArchiveEntry {
                name,
                is_dir: item.is_dir,
                size: item.size,
                compressed_size: None,
                modified: format_unix_timestamp(item.mtime),
            }
        })
        .collect();

    Ok(list)
}

pub fn extract_archive<F>(
    archive_path: &Path,
    dest_dir: &Path,
    mut on_progress: F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let format = ArchiveFormat::from_path(archive_path)
        .ok_or_else(|| "지원하지 않는 압축 형식입니다.".to_string())?;

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("대상 폴더를 생성할 수 없습니다: {}", e))?;

    match format {
        ArchiveFormat::Zip => extract_zip(archive_path, dest_dir, &mut on_progress),
        ArchiveFormat::Tar => {
            let total = count_tar_entries(ArchiveInputStream::open(archive_path)?)?;
            extract_tar(
                ArchiveInputStream::open(archive_path)?,
                dest_dir,
                total,
                &mut on_progress,
            )
        }
        ArchiveFormat::TarGz => {
            // tar.gz는 2-pass 압축 해제 비용을 피하기 위해 1-pass 스트리밍 해제(total = 0)
            extract_tar(
                GzDecoder::new(ArchiveInputStream::open(archive_path)?),
                dest_dir,
                0,
                &mut on_progress,
            )
        }
        ArchiveFormat::SevenZ => extract_7z(archive_path, dest_dir, &mut on_progress),
    }
}

fn sevenz_other(msg: impl Into<String>) -> sevenz_rust2::Error {
    sevenz_rust2::Error::Other(std::borrow::Cow::Owned(msg.into()))
}

fn extract_7z<F>(
    archive_path: &Path,
    dest_dir: &Path,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let stream = ArchiveInputStream::open(archive_path)?;
    let mut reader = SevenZReader::new(stream, Password::empty())
        .map_err(|e| format!("7Z 파일을 읽을 수 없습니다: {}", e))?;

    let total = reader.archive().files.len();
    let mut count = 0usize;
    let mut renamer = TopLevelRenamer::new(dest_dir);

    reader
        .for_each_entries(|entry, r| {
            if entry.is_anti_item() {
                return Ok(true);
            }
            let display_name = normalize_nfc(&entry.name().replace('\\', "/"));
            if display_name.trim_matches('/').is_empty() {
                return Ok(true);
            }
            let is_dir = entry.is_directory();
            let out_path = renamer
                .resolve_path(Path::new(&display_name), is_dir)
                .map_err(sevenz_other)?;

            if is_dir {
                fs::create_dir_all(&out_path).map_err(|e| {
                    sevenz_other(format!("폴더 생성 오류 ({}): {}", out_path.display(), e))
                })?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| sevenz_other(format!("상위 폴더 생성 오류: {}", e)))?;
                }
                let out_file = File::create(&out_path).map_err(|e| {
                    sevenz_other(format!("파일 생성 오류 ({}): {}", out_path.display(), e))
                })?;
                let mut writer = BufWriter::new(out_file);
                io::copy(r, &mut writer)
                    .map_err(|e| sevenz_other(format!("파일 쓰기 오류 ({}): {}", display_name, e)))?;
            }

            count += 1;
            on_progress(count, total, &display_name);
            Ok(true)
        })
        .map_err(|e| format!("7Z 압축 해제 오류: {}", e))?;

    Ok(count)
}

fn extract_zip<F>(
    archive_path: &Path,
    dest_dir: &Path,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let stream = ArchiveInputStream::open(archive_path)?;
    let mut archive = ZipArchive::new(stream)
        .map_err(|e| format!("ZIP 파일을 읽을 수 없습니다: {}", e))?;

    let resolved = resolve_zip_encoding(&mut archive)?;
    let total = archive.len();
    let mut count = 0;
    let mut renamer = TopLevelRenamer::new(dest_dir);

    for i in 0..total {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("ZIP 항목 읽기 오류: {}", e))?;

        let (display_name, is_dir) =
            decode_zip_entry_path(entry.name(), entry.name_raw(), resolved);
        if display_name.trim_matches('/').is_empty() {
            continue;
        }
        let out_path = renamer.resolve_path(Path::new(&display_name), is_dir)?;

        if is_dir {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("폴더 생성 오류 ({}): {}", out_path.display(), e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("상위 폴더 생성 오류: {}", e))?;
            }
            let out_file = File::create(&out_path)
                .map_err(|e| format!("파일 생성 오류 ({}): {}", out_path.display(), e))?;
            let mut writer = BufWriter::new(out_file);
            io::copy(&mut entry, &mut writer)
                .map_err(|e| format!("파일 쓰기 오류 ({}): {}", display_name, e))?;
        }

        count += 1;
        on_progress(count, total, &display_name);
    }

    Ok(count)
}

pub fn extract_single_item(
    archive_path: &Path,
    item_archive_path: &str,
    is_dir: bool,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let format = ArchiveFormat::from_path(archive_path)
        .ok_or_else(|| "지원하지 않는 압축 형식입니다.".to_string())?;

    let target_norm = normalize_entry_path(item_archive_path);
    if target_norm.is_empty() {
        return Err("추출할 항목 경로가 비어 있습니다.".to_string());
    }

    let base_name = target_norm
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "유효하지 않은 항목 이름입니다.".to_string())?;

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("대상 폴더를 생성할 수 없습니다: {}", e))?;
    let dest_root = safe_join(dest_dir, Path::new(base_name))?;

    if is_dir {
        fs::create_dir_all(&dest_root)
            .map_err(|e| format!("폴더 생성 오류 ({}): {}", dest_root.display(), e))?;
    }

    let folder_prefix = format!("{}/", target_norm);
    let found = match format {
        ArchiveFormat::Zip => extract_single_zip(
            archive_path,
            &target_norm,
            &folder_prefix,
            is_dir,
            &dest_root,
        )?,
        ArchiveFormat::Tar => extract_single_tar(
            ArchiveInputStream::open(archive_path)?,
            &target_norm,
            &folder_prefix,
            is_dir,
            &dest_root,
        )?,
        ArchiveFormat::TarGz => extract_single_tar(
            GzDecoder::new(ArchiveInputStream::open(archive_path)?),
            &target_norm,
            &folder_prefix,
            is_dir,
            &dest_root,
        )?,
        ArchiveFormat::SevenZ => extract_single_7z(
            archive_path,
            &target_norm,
            &folder_prefix,
            is_dir,
            &dest_root,
        )?,
    };

    if !is_dir && !found {
        return Err(format!("압축 파일에서 항목을 찾을 수 없습니다: {}", target_norm));
    }

    Ok(dest_root)
}

fn write_matched_item<R: io::Read>(
    reader: &mut R,
    norm_entry: &str,
    entry_is_dir: bool,
    target_norm: &str,
    folder_prefix: &str,
    is_dir: bool,
    dest_root: &Path,
) -> Result<bool, String> {
    if !is_dir {
        if !entry_is_dir && norm_entry == target_norm {
            if let Some(parent) = dest_root.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("상위 폴더 생성 오류: {}", e))?;
            }
            let out_file = File::create(dest_root)
                .map_err(|e| format!("파일 생성 오류 ({}): {}", dest_root.display(), e))?;
            let mut writer = BufWriter::new(out_file);
            io::copy(reader, &mut writer)
                .map_err(|e| format!("파일 쓰기 오류 ({}): {}", norm_entry, e))?;
            return Ok(true);
        }
        return Ok(false);
    }

    if let Some(rel) = norm_entry.strip_prefix(folder_prefix) {
        if !rel.is_empty() {
            let out_path = safe_join(dest_root, Path::new(rel))?;
            if entry_is_dir {
                fs::create_dir_all(&out_path)
                    .map_err(|e| format!("폴더 생성 오류 ({}): {}", out_path.display(), e))?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("상위 폴더 생성 오류: {}", e))?;
                }
                let out_file = File::create(&out_path)
                    .map_err(|e| format!("파일 생성 오류 ({}): {}", out_path.display(), e))?;
                let mut writer = BufWriter::new(out_file);
                io::copy(reader, &mut writer)
                    .map_err(|e| format!("파일 쓰기 오류 ({}): {}", norm_entry, e))?;
            }
        }
        return Ok(true);
    }

    Ok(norm_entry == target_norm)
}

fn extract_single_zip(
    archive_path: &Path,
    target_norm: &str,
    folder_prefix: &str,
    is_dir: bool,
    dest_root: &Path,
) -> Result<bool, String> {
    let stream = ArchiveInputStream::open(archive_path)?;
    let mut archive = ZipArchive::new(stream)
        .map_err(|e| format!("ZIP 파일을 읽을 수 없습니다: {}", e))?;

    let resolved = resolve_zip_encoding(&mut archive)?;
    let mut matched = false;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("ZIP 항목 읽기 오류: {}", e))?;
        let (decoded_name, entry_is_dir) =
            decode_zip_entry_path(entry.name(), entry.name_raw(), resolved);
        let norm = normalize_entry_path(&decoded_name);
        if norm.is_empty() {
            continue;
        }
        if !has_safe_relative_path(&decoded_name) {
            return Err(format!(
                "안전하지 않은 경로가 포함되어 있습니다: {}",
                decoded_name
            ));
        }
        if write_matched_item(
            &mut entry,
            &norm,
            entry_is_dir,
            target_norm,
            folder_prefix,
            is_dir,
            dest_root,
        )? {
            matched = true;
            if !is_dir {
                break;
            }
        }
    }

    Ok(matched)
}

fn extract_single_tar<R: io::Read>(
    reader: R,
    target_norm: &str,
    folder_prefix: &str,
    is_dir: bool,
    dest_root: &Path,
) -> Result<bool, String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| format!("TAR 아카이브 읽기 오류: {}", e))?;

    let mut matched = false;
    for item in entries {
        let mut entry = item.map_err(|e| format!("TAR 항목 읽기 오류: {}", e))?;
        let decoded_name = decode_tar_entry_path(&entry.path_bytes());
        let norm = normalize_entry_path(&decoded_name);
        if norm.is_empty() {
            continue;
        }
        let entry_type = entry.header().entry_type();
        let entry_is_dir = entry_type.is_dir();
        if !entry_is_dir && !entry_type.is_file() {
            continue;
        }
        if write_matched_item(
            &mut entry,
            &norm,
            entry_is_dir,
            target_norm,
            folder_prefix,
            is_dir,
            dest_root,
        )? {
            matched = true;
            if !is_dir {
                break;
            }
        }
    }

    Ok(matched)
}

fn extract_single_7z(
    archive_path: &Path,
    target_norm: &str,
    folder_prefix: &str,
    is_dir: bool,
    dest_root: &Path,
) -> Result<bool, String> {
    let stream = ArchiveInputStream::open(archive_path)?;
    let mut reader = SevenZReader::new(stream, Password::empty())
        .map_err(|e| format!("7Z 파일을 읽을 수 없습니다: {}", e))?;

    let mut matched = false;
    reader
        .for_each_entries_with_decision(|entry, mut r| {
            if entry.is_anti_item() {
                return Ok(EntryDecision::Continue);
            }
            let decoded_name = normalize_nfc(&entry.name().replace('\\', "/"));
            let norm = normalize_entry_path(&decoded_name);
            if norm.is_empty() {
                return Ok(EntryDecision::Continue);
            }
            if !has_safe_relative_path(&decoded_name) {
                return Err(sevenz_other(format!(
                    "안전하지 않은 경로가 포함되어 있습니다: {}",
                    decoded_name
                )));
            }
            if write_matched_item(
                &mut r,
                &norm,
                entry.is_directory(),
                target_norm,
                folder_prefix,
                is_dir,
                dest_root,
            )
            .map_err(sevenz_other)?
            {
                matched = true;
                if !is_dir {
                    return Ok(EntryDecision::Stop);
                }
            }
            Ok(EntryDecision::Continue)
        })
        .map_err(|e| format!("7Z 항목 추출 오류: {}", e))?;

    Ok(matched)
}

fn count_tar_entries<R: io::Read>(reader: R) -> Result<usize, String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| format!("TAR 아카이브 읽기 오류: {}", e))?;
    Ok(entries.count())
}

fn extract_tar<R: io::Read, F>(
    reader: R,
    dest_dir: &Path,
    total: usize,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| format!("TAR 아카이브 읽기 오류: {}", e))?;

    let mut count = 0;
    let mut renamer = TopLevelRenamer::new(dest_dir);
    for item in entries {
        let mut entry = item.map_err(|e| format!("TAR 항목 읽기 오류: {}", e))?;
        let display_name = decode_tar_entry_path(&entry.path_bytes());
        let entry_type = entry.header().entry_type();
        let out_path = renamer.resolve_path(Path::new(&display_name), entry_type.is_dir())?;

        if entry_type.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("폴더 생성 오류 ({}): {}", out_path.display(), e))?;
        } else if entry_type.is_file() {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("상위 폴더 생성 오류: {}", e))?;
            }
            let out_file = File::create(&out_path)
                .map_err(|e| format!("파일 생성 오류 ({}): {}", out_path.display(), e))?;
            let mut writer = BufWriter::new(out_file);
            io::copy(&mut entry, &mut writer)
                .map_err(|e| format!("파일 쓰기 오류 ({}): {}", display_name, e))?;
        }

        count += 1;
        on_progress(count, total, &display_name);
    }

    Ok(count)
}

struct PendingItem {
    disk_path: PathBuf,
    archive_path: String,
    is_dir: bool,
}

fn normalize_archive_rel(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_pending_items(inputs: &[PathBuf]) -> Result<Vec<PendingItem>, String> {
    if inputs.is_empty() {
        return Err("압축할 파일이나 폴더가 선택되지 않았습니다.".to_string());
    }

    let mut items = Vec::new();
    for input in inputs {
        if !input.exists() {
            return Err(format!("경로를 찾을 수 없습니다: {}", input.display()));
        }

        if input.is_file() {
            let file_name = input
                .file_name()
                .ok_or_else(|| format!("잘못된 파일 경로입니다: {}", input.display()))?
                .to_string_lossy()
                .into_owned();
            items.push(PendingItem {
                disk_path: input.clone(),
                archive_path: file_name,
                is_dir: false,
            });
        } else if input.is_dir() {
            let parent = input.parent();
            for entry in WalkDir::new(input) {
                let entry = entry.map_err(|e| format!("폴더 탐색 오류: {}", e))?;
                let path = entry.path();
                let rel = match parent {
                    Some(p) if !p.as_os_str().is_empty() => path
                        .strip_prefix(p)
                        .map_err(|e| format!("상대 경로 계산 오류: {}", e))?,
                    _ => path,
                };
                let archive_rel = normalize_archive_rel(rel);
                if archive_rel.is_empty() {
                    continue;
                }
                items.push(PendingItem {
                    disk_path: path.to_path_buf(),
                    archive_path: archive_rel,
                    is_dir: entry.file_type().is_dir(),
                });
            }
        }
    }

    if items.is_empty() {
        return Err("압축할 항목이 없습니다.".to_string());
    }

    Ok(items)
}

fn collect_pending_items_in_folder(
    inputs: &[PathBuf],
    target_folder: &str,
) -> Result<Vec<PendingItem>, String> {
    let mut items = collect_pending_items(inputs)?;
    let prefix = normalize_entry_path(target_folder);
    if !prefix.is_empty() {
        for item in &mut items {
            item.archive_path = format!("{}/{}", prefix, item.archive_path);
        }
    }
    Ok(items)
}

fn make_sibling_temp_path(target_path: &Path, suffix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = target_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let temp_name = format!(".{}.{}.{}.tmp", file_name, std::process::id(), format!("{}_{}", suffix, nanos));
    match target_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

fn replace_file_atomically(tmp_path: &Path, target_path: &Path) -> Result<(), String> {
    if !target_path.exists() {
        return fs::rename(tmp_path, target_path)
            .map_err(|e| format!("파일 저장 오류: {}", e));
    }

    let backup_path = make_sibling_temp_path(target_path, "bak");
    fs::rename(target_path, &backup_path).map_err(|e| {
        let _ = fs::remove_file(tmp_path);
        format!("대상 파일을 교체할 수 없습니다(다른 프로그램에서 사용 중일 수 있음): {}", e)
    })?;

    if let Err(err) = fs::rename(tmp_path, target_path) {
        let _ = fs::rename(&backup_path, target_path);
        let _ = fs::remove_file(tmp_path);
        return Err(format!("임시 파일 이동 실패: {}", err));
    }

    let _ = fs::remove_file(&backup_path);
    Ok(())
}

fn reject_self_archive(archive_path: &Path, inputs: &[PathBuf]) -> Result<(), String> {
    let Ok(canon_archive) = fs::canonicalize(archive_path) else {
        return Ok(());
    };
    for input in inputs {
        if let Ok(canon_input) = fs::canonicalize(input) {
            if canon_archive == canon_input || canon_archive.starts_with(&canon_input) {
                return Err("열려 있는 압축 파일 자신이나 그 상위 폴더는 추가할 수 없습니다.".to_string());
            }
        }
    }
    Ok(())
}

fn append_zip_items<W: io::Write + io::Seek, F>(
    writer: &mut ZipWriter<W>,
    items: &[PendingItem],
    level: CompressionLevel,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(usize, usize, &str),
{
    let total = items.len();
    let options = level.zip_file_options();

    for (idx, item) in items.iter().enumerate() {
        if item.is_dir {
            let dir_name = if item.archive_path.ends_with('/') {
                item.archive_path.clone()
            } else {
                format!("{}/", item.archive_path)
            };
            writer
                .add_directory(dir_name, options)
                .map_err(|e| format!("ZIP 폴더 추가 오류 ({}): {}", item.archive_path, e))?;
        } else {
            writer
                .start_file(&item.archive_path, options)
                .map_err(|e| format!("ZIP 파일 시작 오류 ({}): {}", item.archive_path, e))?;
            let file = File::open(&item.disk_path)
                .map_err(|e| format!("원본 파일 열기 오류 ({}): {}", item.disk_path.display(), e))?;
            let mut reader = BufReader::new(file);
            io::copy(&mut reader, writer)
                .map_err(|e| format!("ZIP 쓰기 오류 ({}): {}", item.archive_path, e))?;
        }
        on_progress(idx + 1, total, &item.archive_path);
    }

    Ok(())
}

fn rewrite_archive<K, F>(
    archive_path: &Path,
    keep_entry: K,
    new_items: &[PendingItem],
    level: CompressionLevel,
    on_progress: &mut F,
) -> Result<usize, String>
where
    K: Fn(&str) -> bool,
    F: FnMut(usize, usize, &str),
{
    if is_split_archive_path(archive_path) {
        return Err("분할 압축 파일은 항목 추가/제거를 지원하지 않습니다.".to_string());
    }
    let format = ArchiveFormat::from_path(archive_path)
        .ok_or_else(|| "지원하지 않는 압축 형식입니다.".to_string())?;

    let tmp_path = make_sibling_temp_path(archive_path, "edit");
    let mut skipped_count = 0usize;

    let write_res: Result<(), String> = match format {
        ArchiveFormat::Zip => (|| {
            let src_file = File::open(archive_path)
                .map_err(|e| format!("압축 파일 열기 오류: {}", e))?;
            let mut src = ZipArchive::new(BufReader::new(src_file))
                .map_err(|e| format!("ZIP 파일을 읽을 수 없습니다: {}", e))?;

            let resolved = resolve_zip_encoding(&mut src)?;

            let dst_file = File::create(&tmp_path)
                .map_err(|e| format!("임시 파일 생성 오류: {}", e))?;
            let mut dst = ZipWriter::new(BufWriter::new(dst_file));

            for i in 0..src.len() {
                let entry = src
                    .by_index(i)
                    .map_err(|e| format!("ZIP 항목 읽기 오류: {}", e))?;
                let (decoded_name, _) =
                    decode_zip_entry_path(entry.name(), entry.name_raw(), resolved);
                let norm = normalize_entry_path(&decoded_name);
                if !norm.is_empty() && !keep_entry(&norm) {
                    skipped_count += 1;
                    continue;
                }
                dst.raw_copy_file(entry)
                    .map_err(|e| format!("ZIP 항목 복사 오류: {}", e))?;
            }

            if !new_items.is_empty() {
                append_zip_items(&mut dst, new_items, level, on_progress)?;
            }

            dst.finish()
                .map_err(|e| format!("ZIP 마무리 오류: {}", e))?;
            Ok(())
        })(),
        ArchiveFormat::Tar => (|| {
            let src_file = File::open(archive_path)
                .map_err(|e| format!("압축 파일 열기 오류: {}", e))?;
            let mut src = tar::Archive::new(BufReader::new(src_file));

            let dst_file = File::create(&tmp_path)
                .map_err(|e| format!("임시 파일 생성 오류: {}", e))?;
            let mut builder = tar::Builder::new(BufWriter::new(dst_file));

            copy_filtered_tar_entries(&mut src, &mut builder, &keep_entry, &mut skipped_count)?;

            if !new_items.is_empty() {
                compress_tar(&mut builder, new_items, new_items.len(), on_progress)?;
            }

            builder
                .finish()
                .map_err(|e| format!("TAR 마무리 오류: {}", e))?;
            Ok(())
        })(),
        ArchiveFormat::TarGz => (|| {
            let src_file = File::open(archive_path)
                .map_err(|e| format!("압축 파일 열기 오류: {}", e))?;
            let mut src = tar::Archive::new(GzDecoder::new(BufReader::new(src_file)));

            let dst_file = File::create(&tmp_path)
                .map_err(|e| format!("임시 파일 생성 오류: {}", e))?;
            let encoder = GzEncoder::new(BufWriter::new(dst_file), level.gzip_compression());
            let mut builder = tar::Builder::new(encoder);

            copy_filtered_tar_entries(&mut src, &mut builder, &keep_entry, &mut skipped_count)?;

            if !new_items.is_empty() {
                compress_tar(&mut builder, new_items, new_items.len(), on_progress)?;
            }

            let encoder = builder
                .into_inner()
                .map_err(|e| format!("TAR 스트림 종료 오류: {}", e))?;
            encoder
                .finish()
                .map_err(|e| format!("GZIP 마무리 오류: {}", e))?;
            Ok(())
        })(),
        ArchiveFormat::SevenZ => (|| {
            let mut src = SevenZReader::open(archive_path, Password::empty())
                .map_err(|e| format!("7Z 파일을 읽을 수 없습니다: {}", e))?;
            let dst_file = File::create(&tmp_path)
                .map_err(|e| format!("임시 파일 생성 오류: {}", e))?;
            let mut dst = SevenZWriter::new(BufWriter::new(dst_file))
                .map_err(|e| format!("7Z 작성기 생성 오류: {}", e))?;
            dst.set_content_methods(level.sevenz_content_methods());

            src.for_each_entries(|entry, reader| {
                if entry.is_anti_item() {
                    return Ok(true);
                }
                let decoded_name = normalize_nfc(&entry.name().replace('\\', "/"));
                let norm = normalize_entry_path(&decoded_name);
                if !norm.is_empty() && !keep_entry(&norm) {
                    skipped_count += 1;
                    return Ok(true);
                }
                let mut cloned = entry.clone();
                cloned.name = decoded_name;
                if entry.is_directory() || !entry.has_stream() {
                    dst.push_archive_entry(cloned, None::<io::Empty>)
                        .map_err(|e| sevenz_other(format!("7Z 항목 복사 오류: {}", e)))?;
                } else {
                    dst.push_archive_entry(cloned, Some(reader))
                        .map_err(|e| sevenz_other(format!("7Z 항목 복사 오류: {}", e)))?;
                }
                Ok(true)
            })
            .map_err(|e| format!("7Z 재작성 오류: {}", e))?;

            if !new_items.is_empty() {
                append_7z_items(&mut dst, new_items, on_progress)?;
            }

            dst.finish()
                .map_err(|e| format!("7Z 마무리 오류: {}", e))?;
            Ok(())
        })(),
    };

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    replace_file_atomically(&tmp_path, archive_path)?;
    Ok(skipped_count)
}

fn copy_filtered_tar_entries<R: io::Read, W: io::Write, K>(
    src: &mut tar::Archive<R>,
    builder: &mut tar::Builder<W>,
    keep_entry: &K,
    skipped_count: &mut usize,
) -> Result<(), String>
where
    K: Fn(&str) -> bool,
{
    let entries = src
        .entries()
        .map_err(|e| format!("TAR 아카이브 읽기 오류: {}", e))?;

    for item in entries {
        let mut entry = item.map_err(|e| format!("TAR 항목 읽기 오류: {}", e))?;
        let decoded_name = decode_tar_entry_path(&entry.path_bytes());
        let norm = normalize_entry_path(&decoded_name);
        if !norm.is_empty() && !keep_entry(&norm) {
            *skipped_count += 1;
            continue;
        }
        let mut header = entry.header().clone();
        builder
            .append_data(&mut header, Path::new(&decoded_name), &mut entry)
            .map_err(|e| format!("TAR 항목 복사 오류 ({}): {}", norm, e))?;
    }
    Ok(())
}

pub fn add_paths_to_archive<F>(
    archive_path: &Path,
    target_folder: &str,
    inputs: &[PathBuf],
    level: CompressionLevel,
    mut on_progress: F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    reject_self_archive(archive_path, inputs)?;
    let new_items = collect_pending_items_in_folder(inputs, target_folder)?;
    let replacing: HashSet<String> = new_items
        .iter()
        .map(|item| normalize_entry_path(&item.archive_path).to_lowercase())
        .collect();

    rewrite_archive(
        archive_path,
        |norm| !replacing.contains(&norm.to_lowercase()),
        &new_items,
        level,
        &mut on_progress,
    )?;

    Ok(new_items.len())
}

pub fn remove_entry_from_archive(
    archive_path: &Path,
    item_archive_path: &str,
    is_dir: bool,
) -> Result<usize, String> {
    let target_norm = normalize_entry_path(item_archive_path);
    if target_norm.is_empty() {
        return Err("제거할 항목 경로가 비어 있습니다.".to_string());
    }
    let folder_prefix = format!("{}/", target_norm);

    let removed = rewrite_archive(
        archive_path,
        |norm| {
            if is_dir {
                norm != target_norm && !norm.starts_with(&folder_prefix)
            } else {
                norm != target_norm
            }
        },
        &[],
        CompressionLevel::Normal,
        &mut |_, _, _| {},
    )?;

    if removed == 0 {
        return Err(format!("제거할 항목을 찾지 못했습니다: {}", target_norm));
    }

    Ok(removed)
}

#[derive(Debug, Clone)]
pub struct CompressReport {
    pub entry_count: usize,
    pub primary_output: PathBuf,
    pub part_count: usize,
}

fn write_single_archive<F>(
    items: &[PendingItem],
    format: ArchiveFormat,
    out_path: &Path,
    level: CompressionLevel,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let total = items.len();
    let out_file = File::create(out_path)
        .map_err(|e| format!("출력 파일을 생성할 수 없습니다: {}", e))?;

    match format {
        ArchiveFormat::Zip => compress_zip(items, out_file, total, level, on_progress),
        ArchiveFormat::Tar => {
            let mut builder = tar::Builder::new(BufWriter::new(out_file));
            compress_tar(&mut builder, items, total, on_progress)?;
            builder
                .finish()
                .map_err(|e| format!("TAR 마무리 오류: {}", e))?;
            Ok(total)
        }
        ArchiveFormat::TarGz => {
            let encoder = GzEncoder::new(BufWriter::new(out_file), level.gzip_compression());
            let mut builder = tar::Builder::new(encoder);
            compress_tar(&mut builder, items, total, on_progress)?;
            let encoder = builder
                .into_inner()
                .map_err(|e| format!("TAR 스트림 종료 오류: {}", e))?;
            encoder
                .finish()
                .map_err(|e| format!("GZIP 마무리 오류: {}", e))?;
            Ok(total)
        }
        ArchiveFormat::SevenZ => compress_7z(items, out_file, level, on_progress),
    }
}

fn remove_existing_split_parts(base_output_path: &Path) {
    let base_display = base_output_path.display().to_string();
    for idx in 1usize.. {
        let part_path = PathBuf::from(format!("{}.{:03}", base_display, idx));
        if !part_path.exists() {
            break;
        }
        let _ = fs::remove_file(&part_path);
    }
}

fn reject_self_output(inputs: &[PathBuf], output_path: &Path) -> Result<(), String> {
    let out_parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(canon_out_dir) = fs::canonicalize(out_parent) else {
        return Ok(());
    };
    let Some(file_name) = output_path.file_name() else {
        return Ok(());
    };
    let canon_out = canon_out_dir.join(file_name);

    for input in inputs {
        if let Ok(canon_in) = fs::canonicalize(input) {
            if canon_in == canon_out || canon_out.starts_with(&canon_in) {
                return Err("압축 대상 안에 저장할 파일 경로가 포함되어 있습니다.".to_string());
            }
        }
    }
    Ok(())
}

fn split_file_into_volumes(
    src_path: &Path,
    base_output_path: &Path,
    part_size: u64,
) -> Result<(PathBuf, usize), String> {
    let total_size = fs::metadata(src_path)
        .map_err(|e| format!("임시 압축 파일 크기를 읽을 수 없습니다: {}", e))?
        .len();

    if part_size == 0 || total_size <= part_size {
        replace_file_atomically(src_path, base_output_path)?;
        return Ok((base_output_path.to_path_buf(), 1));
    }

    remove_existing_split_parts(base_output_path);

    let mut reader = BufReader::new(
        File::open(src_path).map_err(|e| format!("임시 압축 파일 열기 오류: {}", e))?,
    );
    let base_display = base_output_path.display().to_string();
    let mut created_parts: Vec<PathBuf> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut part_idx = 1usize;

    let split_res: Result<(), String> = (|| {
        loop {
            let first_read = reader
                .read(&mut buf[..1])
                .map_err(|e| format!("분할 원본 읽기 오류: {}", e))?;
            if first_read == 0 {
                break;
            }

            let part_path = PathBuf::from(format!("{}.{:03}", base_display, part_idx));
            let part_file = File::create(&part_path)
                .map_err(|e| format!("분할 파일 생성 오류 ({}): {}", part_path.display(), e))?;
            created_parts.push(part_path.clone());
            let mut writer = BufWriter::new(part_file);
            writer
                .write_all(&buf[..first_read])
                .map_err(|e| format!("분할 파일 쓰기 오류: {}", e))?;

            let mut written_in_part = first_read as u64;
            while written_in_part < part_size {
                let max_chunk = (part_size - written_in_part).min(buf.len() as u64) as usize;
                let n = reader
                    .read(&mut buf[..max_chunk])
                    .map_err(|e| format!("분할 원본 읽기 오류: {}", e))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("분할 파일 쓰기 오류: {}", e))?;
                written_in_part += n as u64;
            }
            writer
                .flush()
                .map_err(|e| format!("분할 파일 저장 오류: {}", e))?;
            part_idx += 1;
        }
        Ok(())
    })();

    drop(reader);
    let _ = fs::remove_file(src_path);

    if let Err(err) = split_res {
        for p in created_parts {
            let _ = fs::remove_file(p);
        }
        return Err(err);
    }

    let first = created_parts
        .first()
        .cloned()
        .unwrap_or_else(|| base_output_path.to_path_buf());
    Ok((first, created_parts.len().max(1)))
}

pub fn compress_paths_with_split<F>(
    inputs: &[PathBuf],
    output_path: &Path,
    level: CompressionLevel,
    split_bytes: Option<u64>,
    mut on_progress: F,
) -> Result<CompressReport, String>
where
    F: FnMut(usize, usize, &str),
{
    if is_split_archive_path(output_path) {
        return Err("분할 번호(.001)를 제외한 기본 출력 파일 이름을 지정해 주세요.".to_string());
    }
    let format = ArchiveFormat::from_path(output_path)
        .ok_or_else(|| "출력 파일 확장자는 .zip, .7z, .tar, .tar.gz, .tgz 중 하나여야 합니다.".to_string())?;

    reject_self_output(inputs, output_path)?;
    let items = collect_pending_items(inputs)?;

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("출력 폴더 생성 오류: {}", e))?;
        }
    }

    let tmp_path = make_sibling_temp_path(output_path, "comp");
    let write_res = write_single_archive(&items, format, &tmp_path, level, &mut on_progress);
    let count = match write_res {
        Ok(c) => c,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    match split_bytes.filter(|&b| b > 0) {
        None => {
            replace_file_atomically(&tmp_path, output_path)?;
            Ok(CompressReport {
                entry_count: count,
                primary_output: output_path.to_path_buf(),
                part_count: 1,
            })
        }
        Some(part_size) => {
            let (primary_output, part_count) =
                split_file_into_volumes(&tmp_path, output_path, part_size)?;
            Ok(CompressReport {
                entry_count: count,
                primary_output,
                part_count,
            })
        }
    }
}

pub fn compress_paths<F>(
    inputs: &[PathBuf],
    output_path: &Path,
    level: CompressionLevel,
    on_progress: F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    Ok(compress_paths_with_split(inputs, output_path, level, None, on_progress)?.entry_count)
}

fn append_7z_items<W: io::Write + io::Seek, F>(
    writer: &mut SevenZWriter<W>,
    items: &[PendingItem],
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(usize, usize, &str),
{
    let total = items.len();
    for (idx, item) in items.iter().enumerate() {
        if item.is_dir {
            let mut entry = SevenZEntry::from_path(&item.disk_path, item.archive_path.clone());
            entry.is_directory = true;
            entry.has_stream = false;
            writer
                .push_archive_entry(entry, None::<io::Empty>)
                .map_err(|e| format!("7Z 폴더 추가 오류 ({}): {}", item.archive_path, e))?;
        } else {
            let file = File::open(&item.disk_path)
                .map_err(|e| format!("원본 파일 열기 오류 ({}): {}", item.disk_path.display(), e))?;
            let mut entry = SevenZEntry::from_path(&item.disk_path, item.archive_path.clone());
            entry.is_directory = false;
            entry.has_stream = true;
            writer
                .push_archive_entry(entry, Some(BufReader::new(file)))
                .map_err(|e| format!("7Z 파일 추가 오류 ({}): {}", item.archive_path, e))?;
        }
        on_progress(idx + 1, total, &item.archive_path);
    }
    Ok(())
}

fn compress_7z<F>(
    items: &[PendingItem],
    out_file: File,
    level: CompressionLevel,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let mut writer = SevenZWriter::new(BufWriter::new(out_file))
        .map_err(|e| format!("7Z 작성기 생성 오류: {}", e))?;
    writer.set_content_methods(level.sevenz_content_methods());
    append_7z_items(&mut writer, items, on_progress)?;
    writer
        .finish()
        .map_err(|e| format!("7Z 마무리 오류: {}", e))?;
    Ok(items.len())
}

fn compress_zip<F>(
    items: &[PendingItem],
    out_file: File,
    _total: usize,
    level: CompressionLevel,
    on_progress: &mut F,
) -> Result<usize, String>
where
    F: FnMut(usize, usize, &str),
{
    let mut writer = ZipWriter::new(BufWriter::new(out_file));
    append_zip_items(&mut writer, items, level, on_progress)?;
    writer
        .finish()
        .map_err(|e| format!("ZIP 마무리 오류: {}", e))?;
    Ok(items.len())
}

fn compress_tar<W: io::Write, F>(
    builder: &mut tar::Builder<W>,
    items: &[PendingItem],
    total: usize,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(usize, usize, &str),
{
    for (idx, item) in items.iter().enumerate() {
        if item.is_dir {
            builder
                .append_dir(&item.archive_path, &item.disk_path)
                .map_err(|e| format!("TAR 폴더 추가 오류 ({}): {}", item.archive_path, e))?;
        } else {
            let mut file = File::open(&item.disk_path)
                .map_err(|e| format!("원본 파일 열기 오류 ({}): {}", item.disk_path.display(), e))?;
            builder
                .append_file(&item.archive_path, &mut file)
                .map_err(|e| format!("TAR 파일 추가 오류 ({}): {}", item.archive_path, e))?;
        }
        on_progress(idx + 1, total, &item.archive_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_test_{}_{}", label, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_safe_join_rejects_traversal() {
        let dest = Path::new("C:\\dest");
        assert!(safe_join(dest, Path::new("../evil.txt")).is_err());
        assert!(safe_join(dest, Path::new("a/../../evil.txt")).is_err());
        assert!(safe_join(dest, Path::new("/abs/path.txt")).is_err());
        assert!(safe_join(dest, Path::new("ok/sub/file.txt")).is_ok());
    }

    #[test]
    fn test_roundtrip_all_formats() {
        let root = make_temp_dir("roundtrip");
        let src_dir = root.join("샘플폴더");
        let sub_dir = src_dir.join("하위");
        fs::create_dir_all(&sub_dir).unwrap();

        let file1 = src_dir.join("hello.txt");
        let file2 = sub_dir.join("한글파일.bin");
        let data1 = b"Hello TinyArc!\nLine 2\n".to_vec();
        let data2: Vec<u8> = (0..=255).cycle().take(4096).collect();
        fs::write(&file1, &data1).unwrap();
        fs::write(&file2, &data2).unwrap();

        for ext in ["zip", "tar", "tar.gz", "7z"] {
            let archive_path = root.join(format!("out.{}", ext));
            let compressed_count = compress_paths(
                &[src_dir.clone()],
                &archive_path,
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();
            assert!(compressed_count >= 4);

            let entries = list_entries(&archive_path).unwrap();
            assert!(entries.iter().any(|e| e.name.ends_with("hello.txt")));
            assert!(entries.iter().any(|e| e.name.ends_with("한글파일.bin")));

            let extract_dir = root.join(format!("extracted_{}", ext.replace('.', "_")));
            let extracted_count =
                extract_archive(&archive_path, &extract_dir, |_, _, _| {}).unwrap();
            assert!(extracted_count >= 4);

            let out1 = fs::read(extract_dir.join("샘플폴더").join("hello.txt")).unwrap();
            let out2 = fs::read(
                extract_dir
                    .join("샘플폴더")
                    .join("하위")
                    .join("한글파일.bin"),
            )
            .unwrap();
            assert_eq!(out1, data1);
            assert_eq!(out2, data2);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_archive_tree_implicit_dirs_and_navigation() {
        let entries = vec![
            ArchiveEntry {
                name: "a/b/c.txt".to_string(),
                is_dir: false,
                size: 100,
                compressed_size: Some(50),
                modified: "2026-11-27 10:00".to_string(),
            },
            ArchiveEntry {
                name: "a/d.txt".to_string(),
                is_dir: false,
                size: 200,
                compressed_size: Some(120),
                modified: "2026-11-27 10:01".to_string(),
            },
            ArchiveEntry {
                name: "root.txt".to_string(),
                is_dir: false,
                size: 30,
                compressed_size: Some(25),
                modified: "2026-11-27 10:02".to_string(),
            },
        ];

        let tree = ArchiveTree::from_entries("sample.zip".to_string(), &entries);

        let root_items = tree.list_folder_items("");
        assert_eq!(root_items.len(), 2);
        assert_eq!(root_items[0].display_name, "a");
        assert!(root_items[0].is_dir);
        assert_eq!(root_items[0].extension, "");
        assert_eq!(root_items[0].target_folder.as_deref(), Some("a"));
        assert_eq!(root_items[1].display_name, "root.txt");
        assert!(!root_items[1].is_dir);
        assert_eq!(root_items[1].extension, "txt");

        assert_eq!(extract_extension("archive.tar.gz"), "gz");
        assert_eq!(extract_extension("README"), "");
        assert_eq!(extract_extension(".gitignore"), "");

        let a_items = tree.list_folder_items("a");
        assert_eq!(a_items.len(), 3);
        assert_eq!(a_items[0].display_name, "..");
        assert_eq!(a_items[0].target_folder.as_deref(), Some(""));
        assert_eq!(a_items[1].display_name, "b");
        assert_eq!(a_items[1].target_folder.as_deref(), Some("a/b"));
        assert_eq!(a_items[2].display_name, "d.txt");
        assert!(!a_items[2].is_dir);

        let mut expanded = HashSet::new();
        expanded.insert(String::new());
        let visible_root_only = tree.visible_folders(&expanded, "");
        assert_eq!(
            visible_root_only
                .iter()
                .map(|f| (f.path.as_str(), f.depth))
                .collect::<Vec<_>>(),
            vec![("", 0), ("a", 1)]
        );

        expanded.insert("a".to_string());
        let visible_with_a = tree.visible_folders(&expanded, "a/b");
        assert_eq!(
            visible_with_a
                .iter()
                .map(|f| (f.path.as_str(), f.depth, f.selected))
                .collect::<Vec<_>>(),
            vec![("", 0, false), ("a", 1, false), ("a/b", 2, true)]
        );

        let mut anc_expanded = HashSet::new();
        ArchiveTree::expand_ancestors("a/b", &mut anc_expanded);
        assert!(anc_expanded.contains(""));
        assert!(anc_expanded.contains("a"));
        assert!(!anc_expanded.contains("a/b"));

        assert!(is_archive_file_name("pack.zip"));
        assert!(is_archive_file_name("a.tar.gz"));
        assert!(is_archive_file_name("data.7z"));
        assert!(!is_archive_file_name("notes.txt"));
        assert!(!is_archive_file_name("folder"));
    }

    #[test]
    fn test_sort_folder_items() {
        let make_item = |name: &str, ext: &str, is_dir: bool, size: u64, comp: Option<u64>, modified: &str| {
            FileListItem {
                display_name: name.to_string(),
                archive_path: if name == ".." { String::new() } else { name.to_string() },
                extension: ext.to_string(),
                target_folder: if is_dir { Some(name.to_string()) } else { None },
                is_dir,
                size,
                compressed_size: comp,
                modified: modified.to_string(),
            }
        };

        let base = vec![
            make_item("b.zip", "zip", false, 300, Some(100), "2026-12-02 10:00"),
            make_item("beta", "", true, 0, None, "2026-12-01 09:00"),
            make_item("..", "", true, 0, None, "-"),
            make_item("c.rs", "rs", false, 100, Some(90), "2026-12-03 12:00"),
            make_item("alpha", "", true, 0, None, "2026-12-03 08:00"),
            make_item("a.txt", "txt", false, 200, Some(50), "2026-12-01 11:00"),
        ];

        let names = |list: &[FileListItem]| -> Vec<String> {
            list.iter().map(|i| i.display_name.clone()).collect()
        };

        // 이름순 오름차순 / 내림차순 (.. 고정, 폴더 우선)
        let mut items = base.clone();
        sort_folder_items(&mut items, SortColumn::Name, true);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "a.txt", "b.zip", "c.rs"]);

        sort_folder_items(&mut items, SortColumn::Name, false);
        assert_eq!(names(&items), vec!["..", "beta", "alpha", "c.rs", "b.zip", "a.txt"]);

        // 확장자 오름차순
        sort_folder_items(&mut items, SortColumn::Extension, true);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "c.rs", "a.txt", "b.zip"]);

        // 종류 내림차순 (파일 먼저, .. 고정)
        sort_folder_items(&mut items, SortColumn::Kind, false);
        assert_eq!(names(&items), vec!["..", "a.txt", "b.zip", "c.rs", "alpha", "beta"]);

        // 원본 크기 오름차순 / 내림차순
        sort_folder_items(&mut items, SortColumn::Size, true);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "c.rs", "a.txt", "b.zip"]);
        sort_folder_items(&mut items, SortColumn::Size, false);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "b.zip", "a.txt", "c.rs"]);

        // 압축 크기 오름차순
        sort_folder_items(&mut items, SortColumn::CompressedSize, true);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "a.txt", "c.rs", "b.zip"]);

        // 수정 날짜 오름차순 / 내림차순
        sort_folder_items(&mut items, SortColumn::Modified, true);
        assert_eq!(names(&items), vec!["..", "beta", "alpha", "a.txt", "b.zip", "c.rs"]);
        sort_folder_items(&mut items, SortColumn::Modified, false);
        assert_eq!(names(&items), vec!["..", "alpha", "beta", "c.rs", "b.zip", "a.txt"]);
    }

    #[test]
    fn test_extract_single_item_file_and_folder() {
        let root = make_temp_dir("single_extract");
        let src_dir = root.join("샘플폴더");
        let sub_dir = src_dir.join("하위");
        fs::create_dir_all(&sub_dir).unwrap();

        let data1 = b"Hello TinyArc!\n".to_vec();
        let data2: Vec<u8> = (0..=255).cycle().take(2048).collect();
        fs::write(src_dir.join("hello.txt"), &data1).unwrap();
        fs::write(sub_dir.join("한글파일.bin"), &data2).unwrap();

        for ext in ["zip", "tar", "tar.gz", "7z"] {
            let archive_path = root.join(format!("single.{}", ext));
            compress_paths(
                &[src_dir.clone()],
                &archive_path,
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();

            // 1. 단일 파일만 추출
            let file_dest = root.join(format!("file_dest_{}", ext.replace('.', "_")));
            let extracted_file = extract_single_item(
                &archive_path,
                "샘플폴더/하위/한글파일.bin",
                false,
                &file_dest,
            )
            .unwrap();
            assert_eq!(extracted_file, file_dest.join("한글파일.bin"));
            assert_eq!(fs::read(&extracted_file).unwrap(), data2);
            assert!(!file_dest.join("샘플폴더").exists());

            // 2. 단일 폴더만 추출
            let dir_dest = root.join(format!("dir_dest_{}", ext.replace('.', "_")));
            let extracted_dir =
                extract_single_item(&archive_path, "샘플폴더/하위", true, &dir_dest).unwrap();
            assert_eq!(extracted_dir, dir_dest.join("하위"));
            assert_eq!(fs::read(extracted_dir.join("한글파일.bin")).unwrap(), data2);
            assert!(!dir_dest.join("hello.txt").exists());
            assert!(!extracted_dir.join("hello.txt").exists());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_unique_dest_path() {
        let root = make_temp_dir("unique_name");

        // 일반 파일: hello.txt -> hello (2).txt -> hello (3).txt
        fs::write(root.join("hello.txt"), b"1").unwrap();
        let second = unique_dest_path(&root, "hello.txt", false);
        assert_eq!(second, root.join("hello (2).txt"));
        fs::write(&second, b"2").unwrap();
        assert_eq!(
            unique_dest_path(&root, "hello.txt", false),
            root.join("hello (3).txt")
        );

        // 이중 확장자: data.tar.gz -> data (2).tar.gz
        fs::write(root.join("data.tar.gz"), b"tgz").unwrap();
        assert_eq!(
            unique_dest_path(&root, "data.tar.gz", false),
            root.join("data (2).tar.gz")
        );

        // dotfile: .env -> .env (2)
        fs::write(root.join(".env"), b"env").unwrap();
        assert_eq!(unique_dest_path(&root, ".env", false), root.join(".env (2)"));

        // 점 포함 폴더: v1.0 -> v1.0 (2)
        fs::create_dir_all(root.join("v1.0")).unwrap();
        assert_eq!(unique_dest_path(&root, "v1.0", true), root.join("v1.0 (2)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_extract_conflict_renaming() {
        let root = make_temp_dir("conflict_extract");
        let src_dir = root.join("src");
        let sample_dir = src_dir.join("샘플폴더");
        let sub_dir = sample_dir.join("하위");
        fs::create_dir_all(&sub_dir).unwrap();

        let data_hello = b"new hello".to_vec();
        let data_bin: Vec<u8> = (0..=255).cycle().take(512).collect();
        let data_root = b"new root".to_vec();
        fs::write(sample_dir.join("hello.txt"), &data_hello).unwrap();
        fs::write(sub_dir.join("한글파일.bin"), &data_bin).unwrap();
        let root_file = src_dir.join("root.txt");
        fs::write(&root_file, &data_root).unwrap();

        for ext in ["zip", "tar", "tar.gz", "7z"] {
            let archive_path = root.join(format!("conflict.{}", ext));
            compress_paths(
                &[sample_dir.clone(), root_file.clone()],
                &archive_path,
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();

            let dest_dir = root.join(format!("dest_{}", ext.replace('.', "_")));
            fs::create_dir_all(dest_dir.join("샘플폴더")).unwrap();
            fs::write(dest_dir.join("샘플폴더").join("keep.txt"), b"keep_dir").unwrap();
            fs::write(dest_dir.join("root.txt"), b"keep_root").unwrap();

            extract_archive(&archive_path, &dest_dir, |_, _, _| {}).unwrap();

            // 기존 파일/폴더 보존
            assert_eq!(
                fs::read(dest_dir.join("샘플폴더").join("keep.txt")).unwrap(),
                b"keep_dir"
            );
            assert_eq!(fs::read(dest_dir.join("root.txt")).unwrap(), b"keep_root");

            // 충돌한 최상위 항목은 (2)로 생성
            assert_eq!(
                fs::read(dest_dir.join("샘플폴더 (2)").join("hello.txt")).unwrap(),
                data_hello
            );
            assert_eq!(
                fs::read(
                    dest_dir
                        .join("샘플폴더 (2)")
                        .join("하위")
                        .join("한글파일.bin")
                )
                .unwrap(),
                data_bin
            );
            assert_eq!(
                fs::read(dest_dir.join("root (2).txt")).unwrap(),
                data_root
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_add_and_remove_entries_all_formats() {
        let root = make_temp_dir("edit_entries");
        let init_dir = root.join("init");
        let base_folder = init_dir.join("docs");
        fs::create_dir_all(&base_folder).unwrap();
        fs::write(base_folder.join("a.txt"), b"original_a").unwrap();

        let extra_file = root.join("extra.txt");
        fs::write(&extra_file, b"extra_v1").unwrap();

        let extra_sub = root.join("sub");
        fs::create_dir_all(&extra_sub).unwrap();
        fs::write(extra_sub.join("nested.bin"), b"nested_bytes").unwrap();

        for ext in ["zip", "tar", "tar.gz", "7z"] {
            let archive_path = root.join(format!("edit.{}", ext));
            compress_paths(
                &[base_folder.clone()],
                &archive_path,
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();

            // 1. 자기 자신 추가 방지
            assert!(add_paths_to_archive(
                &archive_path,
                "",
                &[archive_path.clone()],
                CompressionLevel::Normal,
                |_, _, _| {}
            )
            .is_err());

            // 2. 하위 폴더 docs에 파일 및 폴더 추가
            add_paths_to_archive(
                &archive_path,
                "docs",
                &[extra_file.clone(), extra_sub.clone()],
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();

            // 3. 동일 경로 파일 재추가 시 최신 내용으로 대체
            let extra_v2 = root.join("v2").join("extra.txt");
            fs::create_dir_all(extra_v2.parent().unwrap()).unwrap();
            fs::write(&extra_v2, b"extra_v2").unwrap();
            add_paths_to_archive(
                &archive_path,
                "docs",
                &[extra_v2],
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();

            let entries = list_entries(&archive_path).unwrap();
            assert_eq!(
                entries
                    .iter()
                    .filter(|e| normalize_entry_path(&e.name) == "docs/extra.txt")
                    .count(),
                1
            );
            assert!(entries
                .iter()
                .any(|e| normalize_entry_path(&e.name) == "docs/sub/nested.bin"));

            // 4. 단일 파일 제거 (docs/a.txt)
            let removed = remove_entry_from_archive(&archive_path, "docs/a.txt", false).unwrap();
            assert_eq!(removed, 1);

            // 5. 하위 폴더 전체 제거 (docs/sub)
            let removed_dir = remove_entry_from_archive(&archive_path, "docs/sub", true).unwrap();
            assert!(removed_dir >= 2);

            let out_dir = root.join(format!("out_{}", ext.replace('.', "_")));
            extract_archive(&archive_path, &out_dir, |_, _, _| {}).unwrap();
            assert!(!out_dir.join("docs").join("a.txt").exists());
            assert!(!out_dir.join("docs").join("sub").exists());
            assert_eq!(
                fs::read(out_dir.join("docs").join("extra.txt")).unwrap(),
                b"extra_v2"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_compression_levels() {
        assert_eq!(CompressionLevel::from_index(0), CompressionLevel::Store);
        assert_eq!(CompressionLevel::from_index(1), CompressionLevel::Fast);
        assert_eq!(CompressionLevel::from_index(2), CompressionLevel::Normal);
        assert_eq!(CompressionLevel::from_index(3), CompressionLevel::Best);
        assert_eq!(CompressionLevel::from_index(99), CompressionLevel::Normal);

        let root = make_temp_dir("comp_levels");
        let payload = b"TinyArc compression level test line.\n".repeat(400);
        let src_file = root.join("sample.txt");
        fs::write(&src_file, &payload).unwrap();

        let extra_payload = b"Appended file payload with repeated content!\n".repeat(300);
        let extra_file = root.join("extra.txt");
        fs::write(&extra_file, &extra_payload).unwrap();

        for ext in ["zip", "tar.gz", "7z"] {
            let mut sizes = Vec::new();
            for (idx, level) in [
                CompressionLevel::Store,
                CompressionLevel::Fast,
                CompressionLevel::Normal,
                CompressionLevel::Best,
            ]
            .into_iter()
            .enumerate()
            {
                let archive_path = root.join(format!("out_{}.{}", idx, ext));
                compress_paths(&[src_file.clone()], &archive_path, level, |_, _, _| {}).unwrap();
                sizes.push(fs::metadata(&archive_path).unwrap().len());

                let out_dir = root.join(format!("ext_{}_{}", idx, ext.replace('.', "_")));
                extract_archive(&archive_path, &out_dir, |_, _, _| {}).unwrap();
                assert_eq!(fs::read(out_dir.join("sample.txt")).unwrap(), payload);
            }

            // 압축 안 함(Store) 크기가 최대 압축(Best)보다 커야 함
            assert!(
                sizes[0] > sizes[3],
                "{}: expected Store ({}) > Best ({})",
                ext,
                sizes[0],
                sizes[3]
            );

            // add_paths_to_archive에도 압축률 적용 및 무결성 검증
            let add_target = root.join(format!("add_test.{}", ext));
            compress_paths(
                &[src_file.clone()],
                &add_target,
                CompressionLevel::Normal,
                |_, _, _| {},
            )
            .unwrap();
            add_paths_to_archive(
                &add_target,
                "",
                &[extra_file.clone()],
                CompressionLevel::Best,
                |_, _, _| {},
            )
            .unwrap();
            add_paths_to_archive(
                &add_target,
                "stored",
                &[extra_file.clone()],
                CompressionLevel::Store,
                |_, _, _| {},
            )
            .unwrap();

            let add_out = root.join(format!("add_out_{}", ext.replace('.', "_")));
            extract_archive(&add_target, &add_out, |_, _, _| {}).unwrap();
            assert_eq!(fs::read(add_out.join("sample.txt")).unwrap(), payload);
            assert_eq!(fs::read(add_out.join("extra.txt")).unwrap(), extra_payload);
            assert_eq!(
                fs::read(add_out.join("stored").join("extra.txt")).unwrap(),
                extra_payload
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn test_filename_encoding_detection_and_extraction() {
        use std::io::Write;

        fn build_legacy_zip(path: &Path, entries: &[(&[u8], &[u8])]) {
            let mut buf = io::Cursor::new(Vec::<u8>::new());
            {
                let mut writer = ZipWriter::new(&mut buf);
                let opts =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                for (idx, (raw_name, data)) in entries.iter().enumerate() {
                    let placeholder = format!(
                        "{}{}",
                        idx,
                        "a".repeat(raw_name.len().saturating_sub(1))
                    );
                    assert_eq!(placeholder.len(), raw_name.len());
                    writer.start_file(placeholder, opts).unwrap();
                    writer.write_all(data).unwrap();
                }
                writer.finish().unwrap();
            }

            let mut bytes = buf.into_inner();
            for (idx, (raw_name, _)) in entries.iter().enumerate() {
                let placeholder = format!(
                    "{}{}",
                    idx,
                    "a".repeat(raw_name.len().saturating_sub(1))
                );
                let needle = placeholder.as_bytes();
                let mut pos = 0;
                while pos + needle.len() <= bytes.len() {
                    if &bytes[pos..pos + needle.len()] == needle {
                        bytes[pos..pos + needle.len()].copy_from_slice(raw_name);
                        pos += needle.len();
                    } else {
                        pos += 1;
                    }
                }
            }
            fs::write(path, bytes).unwrap();
        }

        let root = make_temp_dir("encoding");

        // 1. 레거시 CP949 (Bit 11 = 0) ZIP: "보고서/최종.txt"
        let cp949_name: Vec<u8> = vec![
            0xBA, 0xB8, 0xB0, 0xED, 0xBC, 0xAD, b'/', 0xC3, 0xD6, 0xC1, 0xBE, b'.', b't', b'x',
            b't',
        ];
        let cp949_zip = root.join("legacy_cp949.zip");
        build_legacy_zip(&cp949_zip, &[(&cp949_name, b"cp949 body")]);

        let entries_cp949 = list_entries(&cp949_zip).unwrap();
        assert_eq!(entries_cp949.len(), 1);
        assert_eq!(entries_cp949[0].name, "보고서/최종.txt");

        let cp949_out = root.join("out_cp949");
        extract_archive(&cp949_zip, &cp949_out, |_, _, _| {}).unwrap();
        assert_eq!(
            fs::read(cp949_out.join("보고서").join("최종.txt")).unwrap(),
            b"cp949 body"
        );

        let single_out = root.join("single_cp949");
        let extracted_single = extract_single_item(
            &cp949_zip,
            "보고서/최종.txt",
            false,
            &single_out,
        )
        .unwrap();
        assert_eq!(extracted_single, single_out.join("최종.txt"));
        assert_eq!(fs::read(&extracted_single).unwrap(), b"cp949 body");

        // 2. 레거시 Shift-JIS (Bit 11 = 0, 0x5C 백슬래시 트레일 바이트 포함): "テスト/予定表"
        let sjis_name: Vec<u8> = vec![
            0x83, 0x65, 0x83, 0x58, 0x83, 0x67, b'/', 0x97, 0x5C, 0x92, 0xE8, 0x95, 0x5C,
        ];
        let sjis_zip = root.join("legacy_sjis.zip");
        build_legacy_zip(&sjis_zip, &[(&sjis_name, b"sjis body")]);

        let entries_sjis = list_entries(&sjis_zip).unwrap();
        assert_eq!(entries_sjis.len(), 1);
        assert_eq!(entries_sjis[0].name, "テスト/予定表");
        assert!(!entries_sjis[0].is_dir);

        let sjis_out = root.join("out_sjis");
        extract_archive(&sjis_zip, &sjis_out, |_, _, _| {}).unwrap();
        assert_eq!(
            fs::read(sjis_out.join("テスト").join("予定表")).unwrap(),
            b"sjis body"
        );

        // 3. macOS NFD UTF-8 ZIP -> NFC 정규화 ("한글.txt")
        let nfd_zip = root.join("macos_nfd.zip");
        {
            let file = File::create(&nfd_zip).unwrap();
            let mut writer = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer
                .start_file("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}.txt", opts)
                .unwrap();
            writer.write_all(b"nfd body").unwrap();
            writer.finish().unwrap();
        }
        let entries_nfd = list_entries(&nfd_zip).unwrap();
        assert_eq!(entries_nfd[0].name, "한글.txt");
        let nfd_out = root.join("out_nfd");
        extract_archive(&nfd_zip, &nfd_out, |_, _, _| {}).unwrap();
        assert_eq!(fs::read(nfd_out.join("한글.txt")).unwrap(), b"nfd body");

        // 4. 단일 ZIP 내에 서로 다른 인코딩 혼재 (CP949 + Shift-JIS + Bit11=0 UTF-8)
        let utf8_name = "유니코드_메모.txt".as_bytes();
        let mixed_zip = root.join("mixed_encodings.zip");
        build_legacy_zip(
            &mixed_zip,
            &[
                (&cp949_name, b"mixed cp949"),
                (&sjis_name, b"mixed sjis"),
                (utf8_name, b"mixed utf8"),
            ],
        );

        let mixed_entries = list_entries(&mixed_zip).unwrap();
        let mixed_names: Vec<&str> = mixed_entries.iter().map(|e| e.name.as_str()).collect();
        assert!(mixed_names.contains(&"보고서/최종.txt"));
        assert!(mixed_names.contains(&"テスト/予定表"));
        assert!(mixed_names.contains(&"유니코드_메모.txt"));

        let mixed_out = root.join("out_mixed");
        extract_archive(&mixed_zip, &mixed_out, |_, _, _| {}).unwrap();
        assert_eq!(
            fs::read(mixed_out.join("보고서").join("최종.txt")).unwrap(),
            b"mixed cp949"
        );
        assert_eq!(
            fs::read(mixed_out.join("テスト").join("予定表")).unwrap(),
            b"mixed sjis"
        );
        assert_eq!(
            fs::read(mixed_out.join("유니코드_메모.txt")).unwrap(),
            b"mixed utf8"
        );

        let mixed_single_out = root.join("single_mixed");
        let single_sjis = extract_single_item(
            &mixed_zip,
            "テスト/予定表",
            false,
            &mixed_single_out,
        )
        .unwrap();
        assert_eq!(fs::read(single_sjis).unwrap(), b"mixed sjis");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_split_volume_roundtrip() {
        let root = make_temp_dir("split_volumes");
        let src_dir = root.join("split_src");
        fs::create_dir_all(&src_dir).unwrap();

        let data_a: Vec<u8> = (0u8..=251).cycle().take(12_000).collect();
        let data_b = b"Second split file content.\n".repeat(150);
        fs::write(src_dir.join("alpha.bin"), &data_a).unwrap();
        fs::write(src_dir.join("beta.txt"), &data_b).unwrap();

        for ext in ["zip", "7z", "tar"] {
            let base_out = root.join(format!("vol_{}.{}", ext, ext));
            let report = compress_paths_with_split(
                &[src_dir.clone()],
                &base_out,
                CompressionLevel::Store,
                Some(4096),
                |_, _, _| {},
            )
            .unwrap();

            assert!(report.part_count >= 3, "expected multiple volumes for {}", ext);
            assert_eq!(
                report.primary_output,
                PathBuf::from(format!("{}.001", base_out.display()))
            );
            assert!(is_split_archive_path(&report.primary_output));

            let entries = list_entries(&report.primary_output).unwrap();
            assert!(entries.iter().any(|e| e.name.ends_with("alpha.bin")));
            assert!(entries.iter().any(|e| e.name.ends_with("beta.txt")));

            let out_dir = root.join(format!("ext_{}", ext));
            extract_archive(&report.primary_output, &out_dir, |_, _, _| {}).unwrap();
            assert_eq!(
                fs::read(out_dir.join("split_src").join("alpha.bin")).unwrap(),
                data_a
            );
            assert_eq!(
                fs::read(out_dir.join("split_src").join("beta.txt")).unwrap(),
                data_b
            );

            let single_dir = root.join(format!("single_{}", ext));
            let single_path = extract_single_item(
                &report.primary_output,
                "split_src/beta.txt",
                false,
                &single_dir,
            )
            .unwrap();
            assert_eq!(fs::read(single_path).unwrap(), data_b);

            assert!(remove_entry_from_archive(&report.primary_output, "split_src/beta.txt", false).is_err());
        }

        let _ = fs::remove_dir_all(&root);
    }
}
