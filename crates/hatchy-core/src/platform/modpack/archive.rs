//! 整合包 ZIP 安全读写层：
//! - 中文文件名 GBK / GB18030 自动回退解码（兼容国内 Windows 打包工具）
//! - 严格防 Zip Slip 路径穿越校验（拦截 `..`、绝对路径、Windows 盘符前缀与空字符）
//! - 单层顶层外框目录自动探测与剥离

use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use encoding_rs::GB18030;

use crate::error::Result;

/// Minecraft / 整合包本身的标准顶级目录名（绝不能被误当成“单层外框目录”剥离）。
const RESERVED_ROOT_DIRS: &[&str] = &[
    "overrides",
    "client-overrides",
    "server-overrides",
    ".minecraft",
    "minecraft",
    "mods",
    "config",
    "defaultconfigs",
    "resourcepacks",
    "shaderpacks",
    "saves",
    "versions",
    "libraries",
    "assets",
    "datapacks",
    "kubejs",
    "scripts",
    "screenshots",
    "logs",
];

/// 解码 ZIP 条目的原始文件名（UTF-8 优先，非 UTF-8 或解码失败时自动回退 GB18030/GBK）。
pub fn decode_zip_entry_name(raw: &[u8]) -> String {
    if raw.is_ascii() {
        return String::from_utf8_lossy(raw).into_owned();
    }

    match std::str::from_utf8(raw) {
        Ok(utf8_str) => {
            // 极少数 GBK 字节序列可能碰巧符合合法 UTF-8 规则（如“联通”），
            // 若 UTF-8 解码结果不含任何 CJK 却含拉丁扩展/组合音标乱码，且 GB18030 无错解出 CJK，则采用 GB18030。
            if !contains_cjk(utf8_str) && looks_like_gbk_as_utf8_mojibake(utf8_str) {
                let (decoded, had_errors) = GB18030.decode_without_bom_handling(raw);
                if !had_errors && contains_cjk(&decoded) {
                    return decoded.into_owned();
                }
            }
            utf8_str.to_string()
        }
        Err(_) => {
            let (decoded, _) = GB18030.decode_without_bom_handling(raw);
            decoded.into_owned()
        }
    }
}

/// 解码 ZIP 内部文本文件字节（UTF-8 优先，失败时回退 GB18030，并自动剥离 UTF-8 BOM）。
pub fn decode_text_bytes(raw: &[u8]) -> String {
    let text = match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (decoded, _) = GB18030.decode_without_bom_handling(raw);
            decoded.into_owned()
        }
    };
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    })
}

fn looks_like_gbk_as_utf8_mojibake(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c as u32, 0x0080..=0x00FF | 0x0300..=0x036F | 0x0100..=0x024F))
}

/// 严格校验并规范化相对路径，防止 Zip Slip 路径穿越。
///
/// 拒绝：
/// - 空路径或包含 `\0` 空字符
/// - 前导 `/` 或 `\`（绝对路径）
/// - 任何含 `..` 的路径段
/// - Windows 盘符前缀（例如 `C:\foo`、`D:/bar`、`C:evil.txt`）或冒号非法段
pub fn sanitize_zip_rel_path(rel: &str) -> Option<String> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        return None;
    }

    let unified = rel.replace('\\', "/");
    let mut segments: Vec<&str> = Vec::new();
    for (idx, seg) in unified.split('/').enumerate() {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        // 拦截 Windows 盘符（如 `C:`、`C:foo`）与 NTFS 备用数据流冒号
        if idx == 0 && has_windows_drive_prefix(seg) {
            return None;
        }
        if seg.contains(':') {
            return None;
        }
        segments.push(seg);
    }

    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn has_windows_drive_prefix(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// 安全将相对路径拼接至基准目录，严格防御 Zip Slip 路径穿越。
pub fn safe_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let clean = sanitize_zip_rel_path(rel)?;
    let mut out = base.to_path_buf();
    let mut added_any = false;
    for comp in Path::new(&clean).components() {
        match comp {
            Component::Normal(seg) => {
                out.push(seg);
                added_any = true;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if !added_any {
        return None;
    }
    Some(out)
}

/// 压缩包单个条目的安全索引项。
#[derive(Debug, Clone)]
pub struct ZipEntryInfo {
    /// 条目在 `ZipArchive` 中的原始下标
    pub index: usize,
    /// 解码并统一为 `/` 分隔的原始规范路径（不含前导 `/`）
    pub raw_path: String,
    /// 剥离单层顶层外框目录后的逻辑路径（用于统一格式探测与解析）
    pub logical_path: String,
    /// 是否为目录条目
    pub is_dir: bool,
    /// 未压缩字节大小
    pub size: u64,
}

/// 压缩包结构索引（已完成 GBK 回退解码、安全校验与单层顶层目录剥离）。
#[derive(Debug, Clone)]
pub struct ZipLayout {
    pub entries: Vec<ZipEntryInfo>,
    /// 若检测到单层外框包裹目录并已自动剥离，记录其目录名（不含 `/`）
    pub stripped_top_dir: Option<String>,
    /// 被安全护栏跳过的恶意路径穿越条目数
    pub rejected_unsafe_entries: usize,
}

impl ZipLayout {
    /// 扫描打开的 `ZipArchive`，构建安全索引并自动剥离单层顶层外框目录。
    pub fn scan<R: Read + std::io::Seek>(archive: &mut zip::ZipArchive<R>) -> Result<Self> {
        let mut raw_entries: Vec<(usize, String, bool, u64)> = Vec::with_capacity(archive.len());
        let mut rejected_unsafe_entries = 0usize;

        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            let decoded = decode_zip_entry_name(entry.name_raw());
            let is_dir = entry.is_dir() || decoded.ends_with('/') || decoded.ends_with('\\');
            let trimmed_dir = decoded.trim_end_matches(['/', '\\']);
            if trimmed_dir.is_empty() {
                continue;
            }

            let Some(clean_path) = sanitize_zip_rel_path(trimmed_dir) else {
                rejected_unsafe_entries += 1;
                continue;
            };

            if is_macos_junk(&clean_path) {
                continue;
            }

            raw_entries.push((i, clean_path, is_dir, entry.size()));
        }

        let stripped_top_dir = detect_single_top_wrapper(&raw_entries);
        let strip_prefix = stripped_top_dir.as_ref().map(|top| format!("{top}/"));

        let mut entries = Vec::with_capacity(raw_entries.len());
        for (index, raw_path, is_dir, size) in raw_entries {
            let logical_path = if let Some(prefix) = &strip_prefix {
                if let Some(rest) = raw_path.strip_prefix(prefix) {
                    if rest.is_empty() {
                        continue;
                    }
                    rest.to_string()
                } else {
                    // 顶层外框目录本身条目（非子文件）无需保留为逻辑路径
                    if is_dir && stripped_top_dir.as_deref() == Some(raw_path.as_str()) {
                        continue;
                    }
                    raw_path.clone()
                }
            } else {
                raw_path.clone()
            };

            entries.push(ZipEntryInfo {
                index,
                raw_path,
                logical_path,
                is_dir,
                size,
            });
        }

        Ok(Self {
            entries,
            stripped_top_dir,
            rejected_unsafe_entries,
        })
    }

    /// 查找指定逻辑路径对应的文件条目下标（优先精确匹配，其次大小写不敏感匹配）。
    pub fn find_file_index(&self, target_logical_path: &str) -> Option<usize> {
        let target = target_logical_path.trim_matches('/');
        if let Some(e) = self
            .entries
            .iter()
            .find(|e| !e.is_dir && e.logical_path == target)
        {
            return Some(e.index);
        }
        self.entries
            .iter()
            .find(|e| !e.is_dir && e.logical_path.eq_ignore_ascii_case(target))
            .map(|e| e.index)
    }

    /// 判断是否存在指定逻辑路径的文件。
    pub fn has_file(&self, target_logical_path: &str) -> bool {
        self.find_file_index(target_logical_path).is_some()
    }

    /// 判断是否存在以指定目录前缀开头的任意文件（大小写不敏感）。
    pub fn has_any_file_under(&self, dir_prefix: &str) -> bool {
        let norm = normalize_dir_prefix(dir_prefix);
        self.entries
            .iter()
            .any(|e| !e.is_dir && strip_prefix_ci(&e.logical_path, &norm).is_some())
    }

    /// 统计以指定目录前缀开头的文件数量。
    pub fn count_files_under(&self, dir_prefix: &str) -> usize {
        let norm = normalize_dir_prefix(dir_prefix);
        self.entries
            .iter()
            .filter(|e| !e.is_dir && strip_prefix_ci(&e.logical_path, &norm).is_some())
            .count()
    }

    /// 读取指定逻辑路径文件的 UTF-8 / GB18030 解码文本内容。
    pub fn read_text_file<R: Read + std::io::Seek>(
        &self,
        archive: &mut zip::ZipArchive<R>,
        target_logical_path: &str,
    ) -> Result<Option<String>> {
        let Some(idx) = self.find_file_index(target_logical_path) else {
            return Ok(None);
        };
        let mut entry = archive.by_index(idx)?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        Ok(Some(decode_text_bytes(&bytes)))
    }
}

fn is_macos_junk(clean_path: &str) -> bool {
    clean_path == "__MACOSX"
        || clean_path.starts_with("__MACOSX/")
        || clean_path == ".DS_Store"
        || clean_path.ends_with("/.DS_Store")
}

/// 探测压缩包是否被单个顶层外框目录包裹（例如 `XXX整合包/manifest.json`）。
fn detect_single_top_wrapper(entries: &[(usize, String, bool, u64)]) -> Option<String> {
    let mut top_dirs: HashSet<&str> = HashSet::new();
    let mut has_nested_file = false;

    for (_, path, is_dir, _) in entries {
        if let Some((first, rest)) = path.split_once('/') {
            top_dirs.insert(first);
            if !*is_dir && !rest.is_empty() {
                has_nested_file = true;
            }
        } else if !*is_dir {
            // 根目录存在直接文件，说明没有被单层文件夹包裹
            return None;
        } else {
            top_dirs.insert(path.as_str());
        }
    }

    if !has_nested_file || top_dirs.len() != 1 {
        return None;
    }

    let only_top = *top_dirs.iter().next()?;
    let lower = only_top.to_ascii_lowercase();
    if RESERVED_ROOT_DIRS.iter().any(|r| *r == lower) {
        return None;
    }

    Some(only_top.to_string())
}

/// 将目录前缀规范化为以单个 `/` 结尾的格式（空字符串返回空）。
pub fn normalize_dir_prefix(prefix: &str) -> String {
    let trimmed = prefix.replace('\\', "/");
    let trimmed = trimmed.trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}/")
    }
}

/// 大小写不敏感地剥离路径前缀，并返回原始大小写的剩余部分。
pub fn strip_prefix_ci<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return Some(path);
    }
    let prefix_len = prefix.len();
    if path.len() < prefix_len || !path.is_char_boundary(prefix_len) {
        return None;
    }
    if path[..prefix_len].eq_ignore_ascii_case(prefix) {
        Some(&path[prefix_len..])
    } else {
        None
    }
}
