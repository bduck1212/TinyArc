use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use zip::ZipArchive;

use crate::encoding::{decode_entry_auto, detect_encoding_for_raw_names, FilenameEncoding};

const MAX_ZIP_PREVIEW_ENTRIES: usize = 2000;
const MAX_TAR_PREVIEW_ENTRIES: usize = 2000;
const MAX_7Z_PREVIEW_ENTRIES: usize = 2000;
const MAX_TAR_GZ_PREVIEW_BYTES: u64 = 30 * 1024 * 1024;
const MAX_TAR_GZ_PREVIEW_ENTRIES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    SevenZ,
}

impl ArchiveFormat {
    fn from_non_split_name(name: &str) -> Option<Self> {
        if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if name.ends_with(".tar") {
            Some(Self::Tar)
        } else if name.ends_with(".zip") {
            Some(Self::Zip)
        } else if name.ends_with(".7z") {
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
}

fn is_split_archive_path(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .and_then(|n| n.strip_suffix(".001").and_then(ArchiveFormat::from_non_split_name))
        .is_some()
}

struct SplitPreviewReader {
    parts: Vec<(PathBuf, u64)>,
    prefix_ends: Vec<u64>,
    total_len: u64,
    pos: u64,
    current_idx: Option<usize>,
    current_file: Option<File>,
}

impl SplitPreviewReader {
    fn open(first_part: &Path) -> Result<Self, String> {
        let file_name = first_part
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "잘못된 경로".to_string())?;
        let base_len = file_name
            .len()
            .checked_sub(4)
            .filter(|_| file_name.to_lowercase().ends_with(".001"))
            .ok_or_else(|| "분할 파일 아님".to_string())?;
        let base = &file_name[..base_len];
        let parent = first_part
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let mut parts = Vec::new();
        let mut prefix_ends = Vec::new();
        let mut total_len = 0u64;
        for idx in 1usize.. {
            let p = parent.join(format!("{}.{:03}", base, idx));
            if !p.is_file() {
                break;
            }
            let len = fs::metadata(&p).map_err(|e| e.to_string())?.len();
            total_len = total_len.saturating_add(len);
            parts.push((p, len));
            prefix_ends.push(total_len);
        }
        if parts.is_empty() {
            return Err("분할 파일 없음".to_string());
        }
        Ok(Self {
            parts,
            prefix_ends,
            total_len,
            pos: 0,
            current_idx: None,
            current_file: None,
        })
    }

    fn total_len(&self) -> u64 {
        self.total_len
    }
}

impl Read for SplitPreviewReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }
        let idx = self.prefix_ends.partition_point(|&end| end <= self.pos);
        if idx >= self.parts.len() {
            return Ok(0);
        }
        let start = if idx == 0 { 0 } else { self.prefix_ends[idx - 1] };
        let local_offset = self.pos - start;
        let remain = (self.parts[idx].1 - local_offset) as usize;
        let to_read = buf.len().min(remain);
        if self.current_idx != Some(idx) || self.current_file.is_none() {
            self.current_file = Some(File::open(&self.parts[idx].0)?);
            self.current_idx = Some(idx);
        }
        let file = self.current_file.as_mut().unwrap();
        file.seek(SeekFrom::Start(local_offset))?;
        let n = file.read(&mut buf[..to_read])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SplitPreviewReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let base: i128 = match style {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
            SeekFrom::End(n) => self.total_len as i128 + n as i128,
        };
        if base < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = base as u64;
        Ok(self.pos)
    }
}

enum PreviewInputStream {
    Single(BufReader<File>),
    Split(BufReader<SplitPreviewReader>),
}

impl PreviewInputStream {
    fn open(path: &Path) -> Result<Self, String> {
        if is_split_archive_path(path) {
            Ok(Self::Split(BufReader::new(SplitPreviewReader::open(path)?)))
        } else {
            let file = File::open(path).map_err(|e| format!("열기 오류: {}", e))?;
            Ok(Self::Single(BufReader::new(file)))
        }
    }

    fn total_len(&self, path: &Path) -> u64 {
        match self {
            Self::Split(r) => r.get_ref().total_len(),
            Self::Single(_) => fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        }
    }
}

impl Read for PreviewInputStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Single(r) => r.read(buf),
            Self::Split(r) => r.read(buf),
        }
    }
}

impl Seek for PreviewInputStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Single(r) => r.seek(pos),
            Self::Split(r) => r.seek(pos),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreviewFile {
    pub name: String,
    pub archive_path: String,
    pub size: u64,
}

#[derive(Debug, Default)]
pub struct PreviewFolder {
    pub name: String,
    pub subdirs: BTreeMap<String, PreviewFolder>,
    pub files: Vec<PreviewFile>,
}

pub struct ArchivePreview {
    pub root: PreviewFolder,
    pub folder_count: usize,
    pub file_count: usize,
    pub total_size: u64,
    pub truncated: bool,
    pub too_large: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLine {
    /// 0 = root item (rendered at indent 1 under the header),
    /// 1+ = nested folder/file depth inside the archive.
    pub depth: u8,
    pub name: String,
    pub is_dir: bool,
    pub is_muted: bool,
}

pub fn flatten_inline_preview(preview: &ArchivePreview, max_items: usize) -> Vec<PreviewLine> {
    if preview.too_large {
        return vec![PreviewLine {
            depth: 0,
            name: "용량이 커서 미리보기를 생략했습니다".to_string(),
            is_dir: false,
            is_muted: true,
        }];
    }
    if preview.root.subdirs.is_empty() && preview.root.files.is_empty() {
        return vec![PreviewLine {
            depth: 0,
            name: "(비어 있는 압축 파일)".to_string(),
            is_dir: false,
            is_muted: true,
        }];
    }

    if max_items == 0 {
        return Vec::new();
    }

    struct SelectedNode {
        depth: u8,
        name: String,
        is_dir: bool,
        children: Vec<usize>,
    }

    fn append_child(
        nodes: &mut Vec<SelectedNode>,
        root_children: &mut Vec<usize>,
        parent: Option<usize>,
        node: SelectedNode,
    ) -> usize {
        let idx = nodes.len();
        nodes.push(node);
        match parent {
            Some(p) => nodes[p].children.push(idx),
            None => root_children.push(idx),
        }
        idx
    }

    fn emit_tree(nodes: &[SelectedNode], indices: &[usize], out: &mut Vec<PreviewLine>) {
        for &idx in indices {
            let node = &nodes[idx];
            out.push(PreviewLine {
                depth: node.depth,
                name: node.name.clone(),
                is_dir: node.is_dir,
                is_muted: false,
            });
            if !node.children.is_empty() {
                emit_tree(nodes, &node.children, out);
            }
        }
    }

    // 상위 레벨(얕은 깊이)의 폴더·파일을 우선적으로 max_items개 선택하고,
    // 같은 디렉토리 내에서는 폴더 우선 + 이름순 순서를 유지한다.
    let mut nodes: Vec<SelectedNode> = Vec::with_capacity(max_items);
    let mut root_children: Vec<usize> = Vec::new();
    let mut queue: VecDeque<(&PreviewFolder, Option<usize>, u8)> = VecDeque::new();
    queue.push_back((&preview.root, None, 0));

    while let Some((folder, parent_idx, depth)) = queue.pop_front() {
        if nodes.len() >= max_items {
            break;
        }
        for sub in folder.subdirs.values() {
            if nodes.len() >= max_items {
                break;
            }
            let idx = append_child(
                &mut nodes,
                &mut root_children,
                parent_idx,
                SelectedNode {
                    depth,
                    name: sub.name.clone(),
                    is_dir: true,
                    children: Vec::new(),
                },
            );
            queue.push_back((sub, Some(idx), depth.saturating_add(1)));
        }
        if nodes.len() >= max_items {
            break;
        }
        for file in &folder.files {
            if nodes.len() >= max_items {
                break;
            }
            append_child(
                &mut nodes,
                &mut root_children,
                parent_idx,
                SelectedNode {
                    depth,
                    name: file.name.clone(),
                    is_dir: false,
                    children: Vec::new(),
                },
            );
        }
    }

    let mut out = Vec::with_capacity(nodes.len());
    emit_tree(&nodes, &root_children, &mut out);
    out
}

#[allow(dead_code)]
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

#[allow(dead_code)]
pub fn escape_menu_text(text: &str) -> String {
    text.replace('&', "&&")
}

struct RawEntry {
    path: String,
    is_dir: bool,
    size: u64,
}

fn zip_entry_is_utf8(name: &str, raw: &[u8]) -> bool {
    raw.is_ascii() || name.as_bytes() == raw
}

fn load_zip_preview(path: &Path) -> Result<(Vec<RawEntry>, bool), String> {
    let stream = PreviewInputStream::open(path)?;
    let mut archive = ZipArchive::new(stream).map_err(|e| format!("ZIP 오류: {}", e))?;

    let total = archive.len();
    let truncated = total > MAX_ZIP_PREVIEW_ENTRIES;
    let limit = total.min(MAX_ZIP_PREVIEW_ENTRIES);

    let mut non_utf8_raws: Vec<Vec<u8>> = Vec::new();
    for i in 0..limit {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| format!("ZIP 항목 오류: {}", e))?;
        let raw = entry.name_raw();
        if !zip_entry_is_utf8(entry.name(), raw) {
            non_utf8_raws.push(raw.to_vec());
        }
    }
    let archive_default = detect_encoding_for_raw_names(non_utf8_raws.iter().map(Vec::as_slice));

    let mut out = Vec::with_capacity(limit);
    for i in 0..limit {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| format!("ZIP 항목 오류: {}", e))?;
        let raw = entry.name_raw();
        let is_utf8 = zip_entry_is_utf8(entry.name(), raw);
        let decoded = decode_entry_auto(raw, is_utf8, archive_default);
        let is_dir = decoded.ends_with('/') || decoded.ends_with('\\');
        let normalized = decoded.replace('\\', "/");
        out.push(RawEntry {
            path: normalized,
            is_dir,
            size: entry.size(),
        });
    }

    Ok((out, truncated))
}

fn load_tar_preview<R: io::Read>(
    reader: R,
    max_entries: usize,
) -> Result<(Vec<RawEntry>, bool), String> {
    struct TarRaw {
        path_bytes: Vec<u8>,
        is_dir: bool,
        size: u64,
    }

    let mut archive = tar::Archive::new(reader);
    let iter = archive
        .entries()
        .map_err(|e| format!("TAR 오류: {}", e))?;

    let mut raw_list = Vec::new();
    let mut truncated = false;
    for item in iter {
        if raw_list.len() >= max_entries {
            truncated = true;
            break;
        }
        let entry = item.map_err(|e| format!("TAR 항목 오류: {}", e))?;
        let path_bytes = entry.path_bytes().into_owned();
        let header = entry.header();
        let is_dir = header.entry_type().is_dir();
        let size = header.size().unwrap_or(0);
        raw_list.push(TarRaw {
            path_bytes,
            is_dir,
            size,
        });
    }

    let archive_default: FilenameEncoding =
        detect_encoding_for_raw_names(raw_list.iter().map(|e| e.path_bytes.as_slice()));

    let out = raw_list
        .into_iter()
        .map(|item| RawEntry {
            path: decode_entry_auto(&item.path_bytes, false, archive_default).replace('\\', "/"),
            is_dir: item.is_dir,
            size: item.size,
        })
        .collect();

    Ok((out, truncated))
}

fn build_tree(entries: Vec<RawEntry>, truncated: bool) -> ArchivePreview {
    let mut root = PreviewFolder::default();
    let mut folder_count = 0usize;
    let mut file_count = 0usize;
    let mut total_size = 0u64;

    for raw in entries {
        let parts: Vec<&str> = raw
            .path
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if parts.is_empty() || parts.contains(&"..") {
            continue;
        }
        let norm_path = parts.join("/");

        if raw.is_dir {
            let mut cur = &mut root;
            for part in parts {
                let key = part.to_lowercase();
                if !cur.subdirs.contains_key(&key) {
                    folder_count += 1;
                    cur.subdirs.insert(
                        key.clone(),
                        PreviewFolder {
                            name: part.to_string(),
                            ..Default::default()
                        },
                    );
                }
                cur = cur.subdirs.get_mut(&key).unwrap();
            }
        } else {
            let (parents, file_name) = parts.split_at(parts.len() - 1);
            let file_name = file_name[0];
            let mut cur = &mut root;
            for part in parents {
                let key = part.to_lowercase();
                if !cur.subdirs.contains_key(&key) {
                    folder_count += 1;
                    cur.subdirs.insert(
                        key.clone(),
                        PreviewFolder {
                            name: part.to_string(),
                            ..Default::default()
                        },
                    );
                }
                cur = cur.subdirs.get_mut(&key).unwrap();
            }
            if !cur
                .files
                .iter()
                .any(|f| f.name.eq_ignore_ascii_case(file_name))
            {
                file_count += 1;
                total_size = total_size.saturating_add(raw.size);
                cur.files.push(PreviewFile {
                    name: file_name.to_string(),
                    archive_path: norm_path,
                    size: raw.size,
                });
            }
        }
    }

    sort_folder_recursive(&mut root);

    ArchivePreview {
        root,
        folder_count,
        file_count,
        total_size,
        truncated,
        too_large: false,
    }
}

fn sort_folder_recursive(folder: &mut PreviewFolder) {
    folder
        .files
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    for sub in folder.subdirs.values_mut() {
        sort_folder_recursive(sub);
    }
}

fn load_7z_preview(path: &Path) -> Result<(Vec<RawEntry>, bool), String> {
    let mut stream = PreviewInputStream::open(path)?;
    let archive = sevenz_rust2::Archive::read(&mut stream, &sevenz_rust2::Password::empty())
        .map_err(|e| format!("7Z 오류: {}", e))?;
    let total = archive.files.len();
    let truncated = total > MAX_7Z_PREVIEW_ENTRIES;
    let mut out = Vec::with_capacity(total.min(MAX_7Z_PREVIEW_ENTRIES));

    for entry in archive.files.iter() {
        if entry.is_anti_item() {
            continue;
        }
        if out.len() >= MAX_7Z_PREVIEW_ENTRIES {
            break;
        }
        let normalized = crate::encoding::normalize_nfc(&entry.name().replace('\\', "/"));
        out.push(RawEntry {
            path: normalized,
            is_dir: entry.is_directory(),
            size: entry.size(),
        });
    }

    Ok((out, truncated))
}

pub fn load_preview(path: &Path) -> Result<ArchivePreview, String> {
    let format = ArchiveFormat::from_path(path)
        .ok_or_else(|| "지원하지 않는 압축 형식입니다.".to_string())?;

    match format {
        ArchiveFormat::Zip => {
            let (entries, truncated) = load_zip_preview(path)?;
            Ok(build_tree(entries, truncated))
        }
        ArchiveFormat::Tar => {
            let stream = PreviewInputStream::open(path)?;
            let (entries, truncated) = load_tar_preview(stream, MAX_TAR_PREVIEW_ENTRIES)?;
            Ok(build_tree(entries, truncated))
        }
        ArchiveFormat::TarGz => {
            let stream = PreviewInputStream::open(path)?;
            let meta_len = stream.total_len(path);
            if meta_len > MAX_TAR_GZ_PREVIEW_BYTES {
                return Ok(ArchivePreview {
                    root: PreviewFolder::default(),
                    folder_count: 0,
                    file_count: 0,
                    total_size: 0,
                    truncated: false,
                    too_large: true,
                });
            }
            let (entries, truncated) =
                load_tar_preview(GzDecoder::new(stream), MAX_TAR_GZ_PREVIEW_ENTRIES)?;
            Ok(build_tree(entries, truncated))
        }
        ArchiveFormat::SevenZ => {
            let (entries, truncated) = load_7z_preview(path)?;
            Ok(build_tree(entries, truncated))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tinyarc_preview_test_{}_{}", label, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_escape_menu_text_and_preview_tree() {
        assert_eq!(escape_menu_text("A&B Report.txt"), "A&&B Report.txt");

        let root = make_temp_dir("zip_tgz");
        let zip_path = root.join("sample.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("문서/안내.txt", opts).unwrap();
            writer.write_all(b"hello").unwrap();
            writer.start_file("문서/하위/b.csv", opts).unwrap();
            writer.write_all(b"1,2\n").unwrap();
            writer.start_file("A&B.log", opts).unwrap();
            writer.write_all(b"logdata").unwrap();
            writer.finish().unwrap();
        }

        let preview = load_preview(&zip_path).unwrap();
        assert!(!preview.too_large);
        assert!(!preview.truncated);
        assert_eq!(preview.folder_count, 2);
        assert_eq!(preview.file_count, 3);
        assert_eq!(preview.total_size, 16);
        assert!(preview.root.subdirs.contains_key("문서"));
        assert_eq!(preview.root.files.len(), 1);
        assert_eq!(preview.root.files[0].name, "A&B.log");

        // tar.gz 미리보기 검증
        let tgz_path = root.join("sample.tar.gz");
        {
            let file = File::create(&tgz_path).unwrap();
            let encoder = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"tgz content";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, "dir/hello.txt", &payload[..])
                .unwrap();
            let encoder = builder.into_inner().unwrap();
            encoder.finish().unwrap();
        }

        let tgz_preview = load_preview(&tgz_path).unwrap();
        assert_eq!(tgz_preview.folder_count, 1);
        assert_eq!(tgz_preview.file_count, 1);
        assert!(tgz_preview.root.subdirs.contains_key("dir"));

        // 7z 미리보기 검증
        let sz_path = root.join("sample.7z");
        {
            let mut writer = sevenz_rust2::ArchiveWriter::create(&sz_path).unwrap();
            let dir_entry = sevenz_rust2::ArchiveEntry::new_directory("문서7z");
            writer.push_archive_entry(dir_entry, None::<std::io::Empty>).unwrap();
            let file_entry = sevenz_rust2::ArchiveEntry::new_file("문서7z/안내.txt");
            writer
                .push_archive_entry(file_entry, Some(std::io::Cursor::new(b"hello 7z")))
                .unwrap();
            writer.finish().unwrap();
        }
        let sz_preview = load_preview(&sz_path).unwrap();
        assert_eq!(sz_preview.folder_count, 1);
        assert_eq!(sz_preview.file_count, 1);
        assert!(sz_preview.root.subdirs.contains_key("문서7z"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_flatten_inline_preview_bfs_max_6_unlimited_depth() {
        let root = make_temp_dir("inline_bfs6");

        // 1) 루트 파일들이 깊은 하위 파일보다 우선 선택되며, 전체 6개로 제한됨
        let zip_path = root.join("inline.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer
                .start_file("asdsd/dddd/deep_hidden.txt", opts)
                .unwrap();
            writer.write_all(b"deep").unwrap();
            writer
                .start_file("asdsd/dddd/deep_dir/x.txt", opts)
                .unwrap();
            writer.write_all(b"x").unwrap();
            writer
                .start_file("asdsd/(양식) SW코딩페스티벌 기말보고서.docx", opts)
                .unwrap();
            writer.write_all(b"doc").unwrap();
            writer.start_file("asdsd/dddd.zip", opts).unwrap();
            writer.write_all(b"zip").unwrap();
            writer
                .start_file("CT_CharacterAttributes.csv", opts)
                .unwrap();
            writer.write_all(b"a,b").unwrap();
            writer.start_file("GP.txt", opts).unwrap();
            writer.write_all(b"gp").unwrap();
            writer.start_file("Model.bat", opts).unwrap();
            writer.write_all(b"@echo off").unwrap();
            writer.finish().unwrap();
        }

        let preview = load_preview(&zip_path).unwrap();
        let lines = flatten_inline_preview(&preview, 6);
        assert_eq!(
            lines,
            vec![
                PreviewLine {
                    depth: 0,
                    name: "asdsd".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 1,
                    name: "dddd".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 1,
                    name: "(양식) SW코딩페스티벌 기말보고서.docx".to_string(),
                    is_dir: false,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 0,
                    name: "CT_CharacterAttributes.csv".to_string(),
                    is_dir: false,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 0,
                    name: "GP.txt".to_string(),
                    is_dir: false,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 0,
                    name: "Model.bat".to_string(),
                    is_dir: false,
                    is_muted: false,
                },
            ]
        );

        // 2) 깊이 제한이 없으므로 단일 깊은 체인(6단계)은 끝까지 표시됨
        let deep_zip = root.join("deep.zip");
        {
            let file = File::create(&deep_zip).unwrap();
            let mut writer = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("a/b/c/d/e/leaf.txt", opts).unwrap();
            writer.write_all(b"ok").unwrap();
            writer.finish().unwrap();
        }

        let deep_preview = load_preview(&deep_zip).unwrap();
        let deep_lines = flatten_inline_preview(&deep_preview, 6);
        assert_eq!(
            deep_lines,
            vec![
                PreviewLine {
                    depth: 0,
                    name: "a".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 1,
                    name: "b".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 2,
                    name: "c".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 3,
                    name: "d".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 4,
                    name: "e".to_string(),
                    is_dir: true,
                    is_muted: false,
                },
                PreviewLine {
                    depth: 5,
                    name: "leaf.txt".to_string(),
                    is_dir: false,
                    is_muted: false,
                },
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }
}
