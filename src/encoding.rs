#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilenameEncoding {
    Utf8,
    Cp949,
    ShiftJis,
    Gbk,
    Big5,
    Cp1252,
    Cp437,
}

impl FilenameEncoding {
    pub fn codepage(self) -> Option<u32> {
        match self {
            Self::Utf8 => Some(65001),
            Self::Cp949 => Some(949),
            Self::ShiftJis => Some(932),
            Self::Gbk => Some(936),
            Self::Big5 => Some(950),
            Self::Cp1252 => Some(1252),
            Self::Cp437 => Some(437),
        }
    }
}

#[cfg(windows)]
pub fn normalize_nfc(s: &str) -> String {
    use windows::Win32::Globalization::{NormalizationC, NormalizeString};

    if s.is_empty() || s.is_ascii() {
        return s.to_string();
    }

    let wide: Vec<u16> = s.encode_utf16().collect();
    if wide.is_empty() {
        return String::new();
    }

    let est = unsafe { NormalizeString(NormalizationC, &wide, None) };
    if est <= 0 {
        return s.to_string();
    }

    let mut cap = est as usize + 4;
    for _ in 0..3 {
        let mut buf = vec![0u16; cap];
        let written = unsafe { NormalizeString(NormalizationC, &wide, Some(&mut buf)) };
        if written > 0 {
            return String::from_utf16_lossy(&buf[..written as usize]);
        }
        if written < 0 {
            cap = written.unsigned_abs() as usize + 8;
        } else {
            cap = cap.saturating_mul(2);
        }
    }

    s.to_string()
}

#[cfg(not(windows))]
pub fn normalize_nfc(s: &str) -> String {
    s.to_string()
}

#[cfg(windows)]
fn decode_with_codepage_strict(raw: &[u8], codepage: u32) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};

    if raw.is_empty() {
        return Some(String::new());
    }

    let len = unsafe { MultiByteToWideChar(codepage, MB_ERR_INVALID_CHARS, raw, None) };
    if len <= 0 {
        return None;
    }

    let mut wide = vec![0u16; len as usize];
    let written =
        unsafe { MultiByteToWideChar(codepage, MB_ERR_INVALID_CHARS, raw, Some(&mut wide)) };
    if written <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&wide[..written as usize]))
}

#[cfg(windows)]
fn decode_with_codepage_lossy(raw: &[u8], codepage: u32) -> String {
    use windows::Win32::Globalization::{MultiByteToWideChar, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};

    if raw.is_empty() {
        return String::new();
    }
    if raw.is_ascii() {
        return String::from_utf8_lossy(raw).into_owned();
    }

    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let len = unsafe { MultiByteToWideChar(codepage, flags, raw, None) };
    if len <= 0 {
        return String::from_utf8_lossy(raw).into_owned();
    }

    let mut wide = vec![0u16; len as usize];
    let written = unsafe { MultiByteToWideChar(codepage, flags, raw, Some(&mut wide)) };
    if written <= 0 {
        return String::from_utf8_lossy(raw).into_owned();
    }
    String::from_utf16_lossy(&wide[..written as usize])
}

#[cfg(not(windows))]
fn decode_with_codepage_strict(raw: &[u8], codepage: u32) -> Option<String> {
    if codepage == 65001 {
        std::str::from_utf8(raw).ok().map(str::to_string)
    } else if raw.is_ascii() {
        Some(String::from_utf8_lossy(raw).into_owned())
    } else {
        None
    }
}

#[cfg(not(windows))]
fn decode_with_codepage_lossy(raw: &[u8], _codepage: u32) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

#[cfg(windows)]
fn system_acp_encoding() -> Option<FilenameEncoding> {
    use windows::Win32::Globalization::GetACP;
    match unsafe { GetACP() } {
        949 => Some(FilenameEncoding::Cp949),
        932 => Some(FilenameEncoding::ShiftJis),
        936 => Some(FilenameEncoding::Gbk),
        950 => Some(FilenameEncoding::Big5),
        1252 => Some(FilenameEncoding::Cp1252),
        437 => Some(FilenameEncoding::Cp437),
        65001 => Some(FilenameEncoding::Utf8),
        _ => None,
    }
}

#[cfg(not(windows))]
fn system_acp_encoding() -> Option<FilenameEncoding> {
    None
}

fn score_decoded_text(candidate: FilenameEncoding, text: &str) -> i64 {
    let mut score = 0i64;
    for ch in text.chars() {
        let cp = ch as u32;
        if ch == '\u{FFFD}' || ch.is_control() {
            score -= 20;
            continue;
        }
        if (0xE000..=0xF8FF).contains(&cp) {
            score -= 8;
            continue;
        }
        if ch.is_ascii_graphic() || ch == ' ' {
            score += 1;
            continue;
        }

        match candidate {
            FilenameEncoding::Cp949 => {
                if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
                    score += 10;
                } else if ('\u{3131}'..='\u{318E}').contains(&ch) {
                    score += 3;
                } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
                    score += 2;
                } else if ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
                    score -= 8;
                } else {
                    score += 1;
                }
            }
            FilenameEncoding::ShiftJis => {
                if ('\u{3040}'..='\u{309F}').contains(&ch)
                    || ('\u{30A0}'..='\u{30FF}').contains(&ch)
                {
                    score += 12;
                } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
                    score += 5;
                } else if ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
                    // CP949 등 비-일본어 바이트가 반각 가타카나로 잘못 디코딩되는 경우 감점
                    score -= 4;
                } else {
                    score -= 2;
                }
            }
            FilenameEncoding::Gbk | FilenameEncoding::Big5 => {
                if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
                    score += 6;
                } else if ('\u{FF61}'..='\u{FF9F}').contains(&ch) {
                    score -= 8;
                } else {
                    score -= 1;
                }
            }
            FilenameEncoding::Cp1252 => {
                if ('\u{00C0}'..='\u{00FF}').contains(&ch) {
                    score += 3;
                } else {
                    score += 1;
                }
            }
            FilenameEncoding::Cp437 => {
                if ('\u{00C0}'..='\u{00FF}').contains(&ch) {
                    score += 2;
                } else {
                    score += 1;
                }
            }
            FilenameEncoding::Utf8 => {}
        }
    }
    score
}

const LEGACY_CANDIDATES: [FilenameEncoding; 6] = [
    FilenameEncoding::Cp949,
    FilenameEncoding::ShiftJis,
    FilenameEncoding::Gbk,
    FilenameEncoding::Big5,
    FilenameEncoding::Cp1252,
    FilenameEncoding::Cp437,
];

fn is_multibyte_cjk(enc: FilenameEncoding) -> bool {
    matches!(
        enc,
        FilenameEncoding::Cp949
            | FilenameEncoding::ShiftJis
            | FilenameEncoding::Gbk
            | FilenameEncoding::Big5
    )
}

pub fn detect_encoding_for_raw_names<'a, I>(raw_names: I) -> FilenameEncoding
where
    I: IntoIterator<Item = &'a [u8]>,
{
    let samples: Vec<&[u8]> = raw_names
        .into_iter()
        .map(|raw| raw.split(|&b| b == 0).next().unwrap_or(raw))
        .filter(|s| !s.is_empty() && !s.is_ascii() && std::str::from_utf8(s).is_err())
        .collect();

    if samples.is_empty() {
        return FilenameEncoding::Utf8;
    }

    let acp = system_acp_encoding();
    let mut best_candidate = acp.unwrap_or(FilenameEncoding::Cp949);
    let mut best_rank: Option<(bool, usize, i64)> = None;

    for candidate in LEGACY_CANDIDATES {
        let Some(cp) = candidate.codepage() else {
            continue;
        };
        let mut valid_count = 0usize;
        let mut score = 0i64;
        for sample in &samples {
            if let Some(decoded) = decode_with_codepage_strict(sample, cp) {
                valid_count += 1;
                score += score_decoded_text(candidate, &decoded);
            }
        }
        if acp == Some(candidate) {
            score += 3;
        }

        let all_valid_cjk = is_multibyte_cjk(candidate) && valid_count == samples.len();
        let rank = (all_valid_cjk, valid_count, score);

        if best_rank.map_or(true, |cur| rank > cur) {
            best_rank = Some(rank);
            best_candidate = candidate;
        }
    }

    best_candidate
}

pub fn decode_entry_auto(
    raw: &[u8],
    entry_is_utf8: bool,
    archive_default: FilenameEncoding,
) -> String {
    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.is_ascii() {
        return String::from_utf8_lossy(trimmed).into_owned();
    }

    if entry_is_utf8 || std::str::from_utf8(trimmed).is_ok() {
        return normalize_nfc(&String::from_utf8_lossy(trimmed));
    }

    let acp = system_acp_encoding();

    let default_decoded = archive_default.codepage().and_then(|cp| {
        decode_with_codepage_strict(trimmed, cp).map(|text| {
            let mut score = score_decoded_text(archive_default, &text);
            if acp == Some(archive_default) {
                score += 3;
            }
            (score, text)
        })
    });

    let mut best_cjk: Option<(i64, String)> = None;
    let mut best_any: Option<(bool, i64, String)> = None;

    for candidate in LEGACY_CANDIDATES {
        let Some(cp) = candidate.codepage() else {
            continue;
        };
        let Some(text) = decode_with_codepage_strict(trimmed, cp) else {
            continue;
        };
        let mut score = score_decoded_text(candidate, &text);
        if acp == Some(candidate) {
            score += 3;
        }
        let cjk = is_multibyte_cjk(candidate);

        if cjk
            && candidate != archive_default
            && best_cjk.as_ref().map_or(true, |(cur, _)| score > *cur)
        {
            best_cjk = Some((score, text.clone()));
        }

        let rank = (cjk, score);
        if best_any
            .as_ref()
            .map_or(true, |(cur_cjk, cur_score, _)| rank > (*cur_cjk, *cur_score))
        {
            best_any = Some((cjk, score, text));
        }
    }

    let chosen = match default_decoded {
        Some((def_score, def_text)) => {
            if let Some((other_score, other_text)) = best_cjk {
                if other_score >= def_score + 8 {
                    other_text
                } else {
                    def_text
                }
            } else {
                def_text
            }
        }
        None => {
            if let Some((_, _, any_text)) = best_any {
                any_text
            } else if let Some(cp) = archive_default.codepage() {
                decode_with_codepage_lossy(trimmed, cp)
            } else {
                String::from_utf8_lossy(trimmed).into_owned()
            }
        }
    };

    normalize_nfc(&chosen)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_nfc_hangul_nfd() {
        let nfd = "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}.txt";
        assert_eq!(normalize_nfc(nfd), "한글.txt");
    }

    #[test]
    fn test_detect_encoding_cp949_shift_jis_gbk_utf8() {
        // UTF-8 (비-ASCII, Bit 11 없이도 유효한 UTF-8이면 UTF-8 우선)
        let utf8_name = "한글파일_테스트.txt".as_bytes();
        assert_eq!(
            detect_encoding_for_raw_names(std::iter::once(utf8_name)),
            FilenameEncoding::Utf8
        );

        // CP949: "보고서/최종.txt"
        let cp949_bytes: Vec<u8> = vec![
            0xBA, 0xB8, 0xB0, 0xED, 0xBC, 0xAD, b'/', 0xC3, 0xD6, 0xC1, 0xBE, b'.', b't', b'x',
            b't',
        ];
        assert_eq!(
            detect_encoding_for_raw_names(std::iter::once(cp949_bytes.as_slice())),
            FilenameEncoding::Cp949
        );
        assert_eq!(
            decode_entry_auto(&cp949_bytes, false, FilenameEncoding::Cp949),
            "보고서/최종.txt"
        );

        // Shift-JIS: "テスト/予定表" (予=97 5C, 表=95 5C — 0x5C 백슬래시 트레일 바이트 포함)
        let sjis_bytes: Vec<u8> = vec![
            0x83, 0x65, 0x83, 0x58, 0x83, 0x67, b'/', 0x97, 0x5C, 0x92, 0xE8, 0x95, 0x5C,
        ];
        assert_eq!(
            detect_encoding_for_raw_names(std::iter::once(sjis_bytes.as_slice())),
            FilenameEncoding::ShiftJis
        );
        assert_eq!(
            decode_entry_auto(&sjis_bytes, false, FilenameEncoding::ShiftJis),
            "テスト/予定表"
        );

        // GBK: "中文/测试.txt" (中=D6 D0, 文=CE C4, 测=B2 E2, 试=CA D4)
        let gbk_bytes: Vec<u8> = vec![
            0xD6, 0xD0, 0xCE, 0xC4, b'/', 0xB2, 0xE2, 0xCA, 0xD4, b'.', b't', b'x', b't',
        ];
        assert_eq!(
            detect_encoding_for_raw_names(std::iter::once(gbk_bytes.as_slice())),
            FilenameEncoding::Gbk
        );
        assert_eq!(
            decode_entry_auto(&gbk_bytes, false, FilenameEncoding::Gbk),
            "中文/测试.txt"
        );
    }

    #[test]
    fn test_mixed_encodings_per_entry_auto() {
        let cp949_bytes: Vec<u8> = vec![
            0xBA, 0xB8, 0xB0, 0xED, 0xBC, 0xAD, b'/', 0xC3, 0xD6, 0xC1, 0xBE, b'.', b't', b'x',
            b't',
        ];
        let sjis_bytes: Vec<u8> = vec![
            0x83, 0x65, 0x83, 0x58, 0x83, 0x67, b'/', 0x97, 0x5C, 0x92, 0xE8, 0x95, 0x5C,
        ];
        let utf8_bytes = "유니코드_메모.txt".as_bytes();

        // 아카이브 기본 코드페이지가 CP949로 판정되더라도
        // Bit 11=0인 UTF-8 항목과 Shift-JIS 항목까지 각 항목별로 올바르게 디코딩해야 함
        assert_eq!(
            decode_entry_auto(&cp949_bytes, false, FilenameEncoding::Cp949),
            "보고서/최종.txt"
        );
        assert_eq!(
            decode_entry_auto(utf8_bytes, false, FilenameEncoding::Cp949),
            "유니코드_메모.txt"
        );
        assert_eq!(
            decode_entry_auto(&sjis_bytes, false, FilenameEncoding::Cp949),
            "テスト/予定表"
        );
    }
}
