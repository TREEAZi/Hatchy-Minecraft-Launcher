//! 本地 Mod `.jar` 元数据解析与内置图标提取缓存模块。
//!
//! 兼容主流 Minecraft 模组加载器元数据格式：
//! - Fabric：`fabric.mod.json`（含字符串与多分辨率映射 `icon`）
//! - Quilt：`quilt.mod.json`
//! - NeoForge / Forge 1.13+：`META-INF/neoforge.mods.toml`、`META-INF/mods.toml`（含 `logoFile`）
//! - 老版 Forge 1.12.2 及以下：`mcmod.info`
//!
//! 性能与覆盖率优化：
//! - 严格解析失败时自动启用宽松行级回退解析（兼容注释、尾逗号与非标准 TOML/JSON）；
//! - 固定路径未命中时零解压扫描 ZIP 中心目录表智能发现图标（自动屏蔽游戏贴图目录）；
//! - 提取图片时先查内容 SHA1 缓存再仅校验图片头尺寸（免去全量像素解压，提速数十倍）；
//! - 支持持久化磁盘元数据索引（`meta-index.json`）与多线程并发分批流式扫描。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::download::compute_bytes_sha1;

/// 单个内嵌模组图标读取上限（2 MiB，防止异常资源包/大图占用内存）。
const MAX_EMBEDDED_ICON_BYTES: usize = 2 * 1024 * 1024;
/// 单个元数据描述文件读取上限（512 KiB）。
const MAX_META_TEXT_BYTES: usize = 512 * 1024;
/// 持久化磁盘元数据索引文件名（位于 `icon_cache_dir` 下）。
const META_INDEX_FILE_NAME: &str = "meta-index.json";
/// 持久化索引结构版本号（结构或扫描策略升级时递增以自动刷新旧缓存）。
const META_INDEX_SCHEMA_VERSION: u32 = 2;
/// 磁盘索引最大保留条目数，避免长期使用无限增长。
const META_INDEX_MAX_ENTRIES: usize = 4096;
/// 并发扫描工作线程数上限（兼顾多核速度与磁盘 I/O 友好性）。
const STREAMING_MAX_WORKERS: usize = 6;
/// 流式推送批次大小：每完成 6 个立即回传一批给 UI。
const STREAMING_BATCH_SIZE: usize = 6;
/// 流式推送最大刷新间隔，避免慢速大 JAR 阻塞前序已完成条目的展示。
const STREAMING_FLUSH_INTERVAL: Duration = Duration::from_millis(40);

/// 从本地 Mod `.jar` 中提取出的元数据与缓存图标路径。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModMetadata {
    /// 模组标准 `modid`（如 `sodium`、`create`、`jei`）
    pub mod_id: Option<String>,
    /// 模组声明的可读名称（如 `Sodium`、`Create`）
    pub display_name: Option<String>,
    /// 模组声明的版本号（自动过滤未替换的 `${file.jarVersion}` 模板占位符）
    pub version: Option<String>,
    /// 从 `.jar` 内提取并缓存到本地磁盘的图标路径（PNG / JPEG / WebP）
    pub icon_path: Option<PathBuf>,
    /// 后台 Modrinth SHA1 反查到的远程图标 URL（本地 JAR 无内置图标时兜底展示）
    #[serde(default)]
    pub remote_icon_url: Option<String>,
    /// 后台 Modrinth SHA1 反查到的项目 slug（用于精准匹配 MC 百科词条）
    #[serde(default)]
    pub modrinth_slug: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskMetaIndex {
    version: u32,
    entries: HashMap<String, LocalModMetadata>,
}

/// 返回本地 Mod 内置图标磁盘缓存目录：`./.hatchy/cache/mod-icons/`。
pub fn default_mod_icon_cache_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hatchy")
        .join("cache")
        .join("mod-icons")
}

/// 为本地 Mod 文件生成稳定的磁盘索引指纹（忽略 `.disabled` 启停后缀，使禁用/启用零重复解析）。
pub fn mod_file_fingerprint(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let file_name = path.file_name()?.to_str()?;
    let lower = file_name.to_ascii_lowercase();
    let base_name = if lower.ends_with(".jar.disabled") {
        &file_name[..file_name.len() - ".disabled".len()]
    } else {
        file_name
    };
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some(format!("{base_name}:{}:{mtime_secs}", meta.len()))
}

/// 读取持久化的本地 Mod 元数据索引缓存（不存在或版本不匹配时静默返回空表）。
pub fn load_mod_meta_disk_cache(icon_cache_dir: &Path) -> HashMap<String, LocalModMetadata> {
    let index_path = icon_cache_dir.join(META_INDEX_FILE_NAME);
    let Ok(raw) = std::fs::read_to_string(&index_path) else {
        return HashMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<DiskMetaIndex>(&raw) else {
        return HashMap::new();
    };
    if parsed.version != META_INDEX_SCHEMA_VERSION {
        return HashMap::new();
    }
    parsed.entries
}

/// 将本地 Mod 元数据索引原子写入磁盘缓存目录。
pub fn save_mod_meta_disk_cache(
    icon_cache_dir: &Path,
    entries: &HashMap<String, LocalModMetadata>,
) {
    if std::fs::create_dir_all(icon_cache_dir).is_err() {
        return;
    }
    let trimmed: HashMap<String, LocalModMetadata> = if entries.len() > META_INDEX_MAX_ENTRIES {
        entries
            .iter()
            .take(META_INDEX_MAX_ENTRIES)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    } else {
        entries.clone()
    };
    let payload = DiskMetaIndex {
        version: META_INDEX_SCHEMA_VERSION,
        entries: trimmed,
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let dest = icon_cache_dir.join(META_INDEX_FILE_NAME);
    let _ = write_bytes_atomic_sync(&dest, &bytes);
}

/// 将后台增量补全（如 Modrinth 远程图标与 slug）合并写回持久化磁盘索引。
pub fn merge_mod_meta_disk_cache(
    icon_cache_dir: &Path,
    updates: &HashMap<PathBuf, LocalModMetadata>,
) {
    if updates.is_empty() {
        return;
    }
    let mut disk_cache = load_mod_meta_disk_cache(icon_cache_dir);
    let mut changed = false;
    for (path, meta) in updates {
        let Some(fp) = mod_file_fingerprint(path) else {
            continue;
        };
        if disk_cache.get(&fp) != Some(meta) {
            disk_cache.insert(fp, meta.clone());
            changed = true;
        }
    }
    if changed {
        save_mod_meta_disk_cache(icon_cache_dir, &disk_cache);
    }
}

/// 并发分批解析本地 Mod 元数据并流式推送给调用方：
/// 1. 优先命中磁盘索引缓存的条目立刻作为首批推送（毫秒级首屏呈现）；
/// 2. 未命中条目在多线程作用域内并发扫描，每完成若干个即增量回调推送；
/// 3. 全部完成后将新增条目原子写回 `meta-index.json` 供后续复用。
pub fn inspect_local_mod_jars_streaming<F>(
    paths: &[PathBuf],
    icon_cache_dir: &Path,
    mut on_batch: F,
) -> HashMap<PathBuf, LocalModMetadata>
where
    F: FnMut(HashMap<PathBuf, LocalModMetadata>),
{
    if paths.is_empty() {
        return HashMap::new();
    }

    let mut disk_cache = load_mod_meta_disk_cache(icon_cache_dir);
    let mut all_results = HashMap::with_capacity(paths.len());
    let mut cached_batch = HashMap::new();
    let mut uncached: Vec<(PathBuf, Option<String>)> = Vec::new();

    for path in paths {
        let fp = mod_file_fingerprint(path);
        if let Some(ref key) = fp
            && let Some(cached) = disk_cache.get(key)
        {
            // 若缓存记录了本地图标路径，确认该缓存文件仍然存在于磁盘；否则重新提取
            let icon_valid = cached
                .icon_path
                .as_ref()
                .is_none_or(|icon_file| icon_file.is_file());
            if icon_valid {
                cached_batch.insert(path.clone(), cached.clone());
                all_results.insert(path.clone(), cached.clone());
                continue;
            }
        }
        uncached.push((path.clone(), fp));
    }

    // 命中磁盘索引的条目第一时间回调，实现二次打开秒出图
    if !cached_batch.is_empty() {
        on_batch(cached_batch);
    }

    if uncached.is_empty() {
        return all_results;
    }

    let worker_count = uncached.len().min(STREAMING_MAX_WORKERS).max(1);
    let next_idx = AtomicUsize::new(0);
    let mut disk_dirty = false;

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<(PathBuf, Option<String>, LocalModMetadata)>();
        for _ in 0..worker_count {
            let tx = tx.clone();
            let uncached_ref = &uncached;
            let next_idx_ref = &next_idx;
            scope.spawn(move || {
                loop {
                    let i = next_idx_ref.fetch_add(1, Ordering::Relaxed);
                    let Some((path, fp)) = uncached_ref.get(i) else {
                        break;
                    };
                    let meta = inspect_local_mod_jar(path, icon_cache_dir);
                    if tx.send((path.clone(), fp.clone(), meta)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut pending_batch = HashMap::with_capacity(STREAMING_BATCH_SIZE);
        let mut last_flush = Instant::now();
        loop {
            match rx.recv_timeout(STREAMING_FLUSH_INTERVAL) {
                Ok((path, fp, meta)) => {
                    if let Some(key) = fp {
                        disk_cache.insert(key, meta.clone());
                        disk_dirty = true;
                    }
                    all_results.insert(path.clone(), meta.clone());
                    pending_batch.insert(path, meta);

                    if pending_batch.len() >= STREAMING_BATCH_SIZE
                        || last_flush.elapsed() >= STREAMING_FLUSH_INTERVAL
                    {
                        let batch = std::mem::take(&mut pending_batch);
                        on_batch(batch);
                        last_flush = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !pending_batch.is_empty() {
                        let batch = std::mem::take(&mut pending_batch);
                        on_batch(batch);
                        last_flush = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if !pending_batch.is_empty() {
                        let batch = std::mem::take(&mut pending_batch);
                        on_batch(batch);
                    }
                    break;
                }
            }
        }
    });

    if disk_dirty {
        save_mod_meta_disk_cache(icon_cache_dir, &disk_cache);
    }

    all_results
}

/// 批量解析多个本地 Mod `.jar` 文件的元数据并提取内嵌图标（适合在 `spawn_blocking` 中调用）。
pub fn inspect_local_mod_jars_batch(
    paths: &[PathBuf],
    icon_cache_dir: &Path,
) -> HashMap<PathBuf, LocalModMetadata> {
    inspect_local_mod_jars_streaming(paths, icon_cache_dir, |_| {})
}

/// 解析单个本地 Mod `.jar`（或 `.jar.disabled`）的元数据与内嵌图标。
pub fn inspect_local_mod_jar(jar_path: &Path, icon_cache_dir: &Path) -> LocalModMetadata {
    let Ok(file) = std::fs::File::open(jar_path) else {
        return LocalModMetadata::default();
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return LocalModMetadata::default();
    };

    let mut parsed = parse_fabric_mod_json(&mut archive)
        .or_else(|| parse_quilt_mod_json(&mut archive))
        .or_else(|| parse_forge_mods_toml(&mut archive, "META-INF/neoforge.mods.toml"))
        .or_else(|| parse_forge_mods_toml(&mut archive, "META-INF/mods.toml"))
        .or_else(|| parse_legacy_mcmod_info(&mut archive))
        .unwrap_or_default();

    // 过滤未替换的 Gradle/Maven 构建模板占位符（如 `${file.jarVersion}`）
    if parsed
        .version
        .as_deref()
        .is_some_and(|v| v.contains("${") || v.trim().is_empty())
    {
        parsed.version = None;
    }

    // 1. 按优先级组装显式与常规图标候选路径
    let mut icon_candidates: Vec<String> = Vec::new();
    let mut seen_lower: HashSet<String> = HashSet::new();
    let mut push_candidate = |raw: String| {
        let norm = normalize_zip_entry_path(&raw);
        if !norm.is_empty() && seen_lower.insert(norm.to_ascii_lowercase()) {
            icon_candidates.push(norm);
        }
    };

    if let Some(ref declared) = parsed.icon_entry {
        push_candidate(declared.clone());
        // 部分 NeoForge/Forge Mod 在 logoFile 中仅写文件名（如 `icon.png`），实际位于 `assets/<modid>/` 下
        let norm_decl = normalize_zip_entry_path(declared);
        if !norm_decl.contains('/')
            && !norm_decl.is_empty()
            && let Some(ref mid) = parsed.mod_id
        {
            let clean = mid.trim();
            if !clean.is_empty() {
                push_candidate(format!("assets/{clean}/{norm_decl}"));
            }
        }
    }
    if let Some(ref mid) = parsed.mod_id {
        let clean = mid.trim();
        if !clean.is_empty() {
            push_candidate(format!("assets/{clean}/icon.png"));
            push_candidate(format!("assets/{clean}/logo.png"));
            push_candidate(format!("{clean}.png"));
        }
    }
    push_candidate("icon.png".to_string());
    push_candidate("logo.png".to_string());
    push_candidate("pack.png".to_string());

    let mut icon_path = None;
    for candidate in &icon_candidates {
        if let Some(cached) = extract_and_cache_icon_entry(&mut archive, candidate, icon_cache_dir)
        {
            icon_path = Some(cached);
            break;
        }
    }

    // 2. 常规路径未命中时，零解压遍历 ZIP 目录表智能探测图标（屏蔽游戏内贴图目录）
    if icon_path.is_none() {
        let discovered = discover_fallback_icon_entries(&archive, parsed.mod_id.as_deref());
        for candidate in discovered {
            if !seen_lower.insert(candidate.to_ascii_lowercase()) {
                continue;
            }
            if let Some(cached) =
                extract_and_cache_icon_entry(&mut archive, &candidate, icon_cache_dir)
            {
                icon_path = Some(cached);
                break;
            }
        }
    }

    LocalModMetadata {
        mod_id: parsed.mod_id,
        display_name: parsed.display_name,
        version: parsed.version,
        icon_path,
        remote_icon_url: None,
        modrinth_slug: None,
    }
}

#[derive(Default)]
struct ParsedJarMeta {
    mod_id: Option<String>,
    display_name: Option<String>,
    version: Option<String>,
    icon_entry: Option<String>,
}

fn normalize_zip_entry_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn read_zip_text_limited(
    archive: &mut zip::ZipArchive<std::fs::File>,
    entry_name: &str,
) -> Option<String> {
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut buf = Vec::new();
    entry
        .by_ref()
        .take(MAX_META_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_META_TEXT_BYTES {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    Some(text.trim_start_matches('\u{feff}').to_string())
}

fn clean_opt_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 从 Fabric / Quilt 的 `icon` JSON 字段中选出最合适的一条图标路径（支持字符串与分辨率映射对象）。
fn pick_json_icon_path(val: &serde_json::Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return clean_opt_str(Some(s));
    }
    let obj = val.as_object()?;
    let mut candidates: Vec<(u32, String)> = obj
        .iter()
        .filter_map(|(k, v)| {
            let path = clean_opt_str(v.as_str())?;
            let size = k.trim().parse::<u32>().unwrap_or(64);
            Some((size, path))
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    // 优先选择 >= 64px 中最接近 64/128 的高清清晰图标，否则选最大尺寸
    candidates.sort_by_key(|(sz, _)| {
        if *sz >= 64 {
            (0u8, sz.saturating_sub(64))
        } else {
            (1u8, 64u32.saturating_sub(*sz))
        }
    });
    candidates.into_iter().next().map(|(_, p)| p)
}

fn parse_fabric_mod_json(archive: &mut zip::ZipArchive<std::fs::File>) -> Option<ParsedJarMeta> {
    let text = read_zip_text_limited(archive, "fabric.mod.json")?;
    if let Some(val) = parse_json_lenient(&text) {
        let mod_id = clean_opt_str(val.get("id").and_then(|v| v.as_str()));
        let display_name = clean_opt_str(val.get("name").and_then(|v| v.as_str()));
        let version = clean_opt_str(val.get("version").and_then(|v| v.as_str()));
        let icon_entry = val.get("icon").and_then(pick_json_icon_path);
        if mod_id.is_some() || display_name.is_some() || icon_entry.is_some() {
            return Some(ParsedJarMeta {
                mod_id,
                display_name,
                version,
                icon_entry,
            });
        }
    }
    parse_json_line_fallback(&text, &["id"], &["name"], &["version"], &["icon"])
}

fn parse_quilt_mod_json(archive: &mut zip::ZipArchive<std::fs::File>) -> Option<ParsedJarMeta> {
    let text = read_zip_text_limited(archive, "quilt.mod.json")?;
    if let Some(val) = parse_json_lenient(&text)
        && let Some(ql) = val.get("quilt_loader")
    {
        let mod_id = clean_opt_str(ql.get("id").and_then(|v| v.as_str()));
        let version = clean_opt_str(ql.get("version").and_then(|v| v.as_str()));
        let meta = ql.get("metadata");
        let display_name = clean_opt_str(meta.and_then(|m| m.get("name")).and_then(|v| v.as_str()));
        let icon_entry = meta
            .and_then(|m| m.get("icon"))
            .and_then(pick_json_icon_path);
        if mod_id.is_some() || display_name.is_some() || icon_entry.is_some() {
            return Some(ParsedJarMeta {
                mod_id,
                display_name,
                version,
                icon_entry,
            });
        }
    }
    parse_json_line_fallback(&text, &["id"], &["name"], &["version"], &["icon"])
}

fn parse_forge_mods_toml(
    archive: &mut zip::ZipArchive<std::fs::File>,
    toml_path: &str,
) -> Option<ParsedJarMeta> {
    let text = read_zip_text_limited(archive, toml_path)?;
    if let Ok(val) = toml::from_str::<toml::Value>(&text) {
        let first_mod = val
            .get("mods")
            .and_then(|m| m.as_array())
            .and_then(|arr| arr.first());

        let mod_id = clean_opt_str(
            first_mod
                .and_then(|m| m.get("modId"))
                .and_then(|v| v.as_str()),
        );
        let display_name = clean_opt_str(
            first_mod
                .and_then(|m| m.get("displayName"))
                .and_then(|v| v.as_str()),
        );
        let version = clean_opt_str(
            first_mod
                .and_then(|m| m.get("version"))
                .and_then(|v| v.as_str()),
        );
        let icon_entry = clean_opt_str(
            first_mod
                .and_then(|m| m.get("logoFile"))
                .and_then(|v| v.as_str()),
        )
        .or_else(|| clean_opt_str(val.get("logoFile").and_then(|v| v.as_str())));

        if mod_id.is_some() || display_name.is_some() || icon_entry.is_some() {
            return Some(ParsedJarMeta {
                mod_id,
                display_name,
                version,
                icon_entry,
            });
        }
    }
    // 严格 TOML 解析失败（如非标准转义、未闭合多行描述等）时启用宽松区块行级解析
    parse_forge_toml_fallback(&text)
}

fn parse_legacy_mcmod_info(archive: &mut zip::ZipArchive<std::fs::File>) -> Option<ParsedJarMeta> {
    let text = read_zip_text_limited(archive, "mcmod.info")?;
    if let Some(val) = parse_json_lenient(&text) {
        let first = if let Some(arr) = val.as_array() {
            arr.first()
        } else {
            val.get("modList")
                .and_then(|m| m.as_array())
                .and_then(|arr| arr.first())
        };
        if let Some(first) = first {
            let mod_id = clean_opt_str(first.get("modid").and_then(|v| v.as_str()));
            let display_name = clean_opt_str(first.get("name").and_then(|v| v.as_str()));
            let version = clean_opt_str(first.get("version").and_then(|v| v.as_str()));
            let icon_entry = clean_opt_str(first.get("logoFile").and_then(|v| v.as_str()));
            if mod_id.is_some() || display_name.is_some() || icon_entry.is_some() {
                return Some(ParsedJarMeta {
                    mod_id,
                    display_name,
                    version,
                    icon_entry,
                });
            }
        }
    }
    parse_json_line_fallback(&text, &["modid"], &["name"], &["version"], &["logoFile"])
}

/// 宽松 JSON 解析：先直接反序列化，失败时清理 `//` 注释、尾逗号与字符串内裸控制字符后再解析。
fn parse_json_lenient(raw: &str) -> Option<serde_json::Value> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        return Some(v);
    }
    let cleaned = sanitize_relaxed_json(raw);
    serde_json::from_str::<serde_json::Value>(&cleaned).ok()
}

fn sanitize_relaxed_json(raw: &str) -> String {
    // 第一步：去除字符串外的 `//` 行注释与 `/* ... */` 块注释，并将字符串内裸换行/制表符转义
    let bytes = raw.as_bytes();
    let mut no_comments = String::with_capacity(raw.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let ch = raw[i..].chars().next().unwrap_or('\0');
        let clen = ch.len_utf8();
        if in_string {
            if escaped {
                no_comments.push(ch);
                escaped = false;
            } else if ch == '\\' {
                no_comments.push(ch);
                escaped = true;
            } else if ch == '"' {
                no_comments.push(ch);
                in_string = false;
            } else if ch == '\n' {
                no_comments.push_str("\\n");
            } else if ch == '\r' {
                no_comments.push_str("\\r");
            } else if ch == '\t' {
                no_comments.push_str("\\t");
            } else {
                no_comments.push(ch);
            }
            i += clen;
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += clen;
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if next == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        no_comments.push(ch);
        i += clen;
    }

    // 第二步：移除对象/数组闭合前的尾逗号（`,}` / `,]`）
    let mut out = String::with_capacity(no_comments.len());
    let chars: Vec<char> = no_comments.chars().collect();
    let mut idx = 0;
    in_string = false;
    escaped = false;
    while idx < chars.len() {
        let ch = chars[idx];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            idx += 1;
            continue;
        }
        if ch == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && matches!(chars[look], '}' | ']') {
                idx += 1;
                continue;
            }
        }
        out.push(ch);
        idx += 1;
    }
    out
}

/// 兜底行级 JSON 字符串键值提取（应对严重损坏的 `fabric.mod.json` / `mcmod.info`）。
fn parse_json_line_fallback(
    text: &str,
    id_keys: &[&str],
    name_keys: &[&str],
    ver_keys: &[&str],
    icon_keys: &[&str],
) -> Option<ParsedJarMeta> {
    let mut meta = ParsedJarMeta::default();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if meta.mod_id.is_none() {
            for k in id_keys {
                if let Some(v) = extract_json_kv_str(trimmed, k) {
                    meta.mod_id = Some(v);
                    break;
                }
            }
        }
        if meta.display_name.is_none() {
            for k in name_keys {
                if let Some(v) = extract_json_kv_str(trimmed, k) {
                    meta.display_name = Some(v);
                    break;
                }
            }
        }
        if meta.version.is_none() {
            for k in ver_keys {
                if let Some(v) = extract_json_kv_str(trimmed, k) {
                    meta.version = Some(v);
                    break;
                }
            }
        }
        if meta.icon_entry.is_none() {
            for k in icon_keys {
                if let Some(v) = extract_json_kv_str(trimmed, k) {
                    meta.icon_entry = Some(v);
                    break;
                }
            }
        }
    }
    if meta.mod_id.is_none() && meta.display_name.is_none() && meta.icon_entry.is_none() {
        None
    } else {
        Some(meta)
    }
}

fn extract_json_kv_str(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = line.find(&needle)?;
    let rest = line[pos + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    extract_quoted_value(rest, '"')
}

/// 兜底区块级 TOML 解析（仅读取顶层与首个 `[[mods]]` 区块，严格跳过 `[[dependencies...]]`）。
fn parse_forge_toml_fallback(text: &str) -> Option<ParsedJarMeta> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Top,
        FirstMod,
        Other,
    }

    let mut section = Section::Top;
    let mut seen_mods_block = false;
    let mut meta = ParsedJarMeta::default();
    let mut top_logo: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = line
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(|c| c == '[' || c == ']')
                .trim();
            if header == "mods" {
                if !seen_mods_block {
                    seen_mods_block = true;
                    section = Section::FirstMod;
                } else {
                    section = Section::Other;
                }
            } else {
                section = Section::Other;
            }
            continue;
        }
        if section == Section::Other {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let rhs = rhs.trim();
        let val = extract_quoted_value(rhs, '"').or_else(|| extract_quoted_value(rhs, '\''));
        let Some(val) = val.filter(|s| !s.is_empty()) else {
            continue;
        };

        match section {
            Section::Top => {
                if key == "logoFile" && top_logo.is_none() {
                    top_logo = Some(val);
                }
            }
            Section::FirstMod => match key {
                "modId" if meta.mod_id.is_none() => meta.mod_id = Some(val),
                "displayName" if meta.display_name.is_none() => meta.display_name = Some(val),
                "version" if meta.version.is_none() => meta.version = Some(val),
                "logoFile" if meta.icon_entry.is_none() => meta.icon_entry = Some(val),
                _ => {}
            },
            Section::Other => {}
        }
    }

    if meta.icon_entry.is_none() {
        meta.icon_entry = top_logo;
    }

    if meta.mod_id.is_none() && meta.display_name.is_none() && meta.icon_entry.is_none() {
        None
    } else {
        Some(meta)
    }
}

fn extract_quoted_value(rest: &str, quote: char) -> Option<String> {
    let inner = rest.strip_prefix(quote)?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                other => out.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return clean_opt_str(Some(&out));
        }
        out.push(ch);
    }
    None
}

/// 零解压遍历 ZIP 中心目录表，按相关性评分自动发现潜在 Mod 图标（自动屏蔽游戏内贴图目录）。
fn discover_fallback_icon_entries(
    archive: &zip::ZipArchive<std::fs::File>,
    mod_id: Option<&str>,
) -> Vec<String> {
    const EXCLUDED_PATH_FRAGMENTS: &[&str] = &[
        "/textures/block/",
        "/textures/blocks/",
        "/textures/item/",
        "/textures/items/",
        "/textures/gui/",
        "/textures/entity/",
        "/textures/mob_effect/",
        "/textures/particle/",
        "/textures/models/",
        "/textures/misc/",
        "/textures/font/",
        "/textures/painting/",
        "/textures/environment/",
        "/textures/colormap/",
        "/textures/effect/",
        "/textures/trims/",
        "/textures/atlas/",
        "/textures/map/",
        "/textures/mob/",
    ];

    let mod_id_lower = mod_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut scored: Vec<(u8, usize, String)> = Vec::new();
    for name in archive.file_names() {
        if name.ends_with('/') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let is_img = lower.ends_with(".png")
            || lower.ends_with(".webp")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg");
        if !is_img {
            continue;
        }
        if lower.starts_with("meta-inf/jars/")
            || EXCLUDED_PATH_FRAGMENTS
                .iter()
                .any(|frag| lower.contains(frag))
        {
            continue;
        }

        let file_stem = lower
            .rsplit('/')
            .next()
            .and_then(|f| f.rsplit_once('.').map(|(stem, _)| stem))
            .unwrap_or("");
        let has_icon_kw = file_stem.contains("icon") || file_stem.contains("logo");
        let is_root = !lower.contains('/');
        let depth = lower.matches('/').count();

        let priority: Option<u8> = if let Some(ref mid) = mod_id_lower
            && (lower.starts_with(&format!("assets/{mid}/"))
                && (file_stem == "icon" || file_stem == "logo"))
        {
            Some(0)
        } else if is_root && (file_stem == "icon" || file_stem == "logo" || file_stem == "pack") {
            Some(1)
        } else if let Some(ref mid) = mod_id_lower
            && lower.starts_with(&format!("assets/{mid}/"))
            && depth <= 2
            && has_icon_kw
        {
            Some(2)
        } else if lower.starts_with("assets/")
            && depth == 2
            && (file_stem == "icon" || file_stem == "logo")
        {
            Some(3)
        } else if (is_root || lower.starts_with("meta-inf/")) && has_icon_kw {
            Some(4)
        } else if lower.starts_with("assets/") && depth <= 2 && has_icon_kw {
            Some(5)
        } else if is_root
            && lower.ends_with(".png")
            && !file_stem.contains("banner")
            && !file_stem.contains("background")
            && !file_stem.contains("screenshot")
            && !file_stem.contains("preview")
        {
            Some(6)
        } else {
            None
        };

        if let Some(prio) = priority {
            scored.push((prio, name.len(), name.to_string()));
        }
    }

    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(3).map(|(_, _, p)| p).collect()
}

/// 从 ZIP 中定位指定图标条目（兼容前导 `/` 与大小写差异），先查 SHA1 磁盘缓存，未命中时仅校验图片头尺寸并原子落盘。
fn extract_and_cache_icon_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    raw_entry_path: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    let normalized = normalize_zip_entry_path(raw_entry_path);
    if normalized.is_empty() {
        return None;
    }

    // 精确查找优先；缺失时零解压遍历 `file_names()` 做大小写不敏感匹配
    let resolved_name = if archive.by_name(&normalized).is_ok() {
        normalized
    } else {
        let lower = normalized.to_ascii_lowercase();
        archive
            .file_names()
            .find(|name| !name.ends_with('/') && name.to_ascii_lowercase() == lower)
            .map(str::to_string)?
    };

    let mut entry = archive.by_name(&resolved_name).ok()?;
    if entry.is_dir() {
        return None;
    }
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(MAX_EMBEDDED_ICON_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_EMBEDDED_ICON_BYTES {
        return None;
    }

    // 1. 通过魔数识别 PNG / JPEG / WebP（微秒级，零像素解压）
    let format = image::guess_format(&bytes).ok()?;
    let ext = match format {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpg",
        image::ImageFormat::WebP => "webp",
        _ => return None,
    };

    // 2. 先按内容 SHA1 检查磁盘缓存：命中直接返回，免去图片解析与磁盘写入
    let hash = compute_bytes_sha1(&bytes);
    let dest = cache_dir.join(format!("{hash}.{ext}"));
    if dest.is_file()
        && std::fs::metadata(&dest)
            .map(|m| m.len() == bytes.len() as u64)
            .unwrap_or(false)
    {
        return Some(dest);
    }

    // 3. 仅校验图像文件头宽高合法性（不解压整图像素，提速数十倍），防坏图或异常超大尺寸
    let (width, height) = image::ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }

    std::fs::create_dir_all(cache_dir).ok()?;
    if write_bytes_atomic_sync(&dest, &bytes).is_err() && !dest.is_file() {
        return None;
    }
    Some(dest)
}

fn write_bytes_atomic_sync(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let mut rand_buf = [0u8; 4];
    let _ = getrandom::fill(&mut rand_buf);
    let suffix = crate::download::hex_lower(&rand_buf);
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("cache");
    let tmp = parent.join(format!(".{file_name}.{suffix}.tmp"));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, dest) {
        // Windows 下目标已存在时 `std::fs::rename` 可能因并发覆盖失败，尝试删除后重试
        if dest.is_file() {
            let _ = std::fs::remove_file(dest);
            if std::fs::rename(&tmp, dest).is_ok() {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use image::{ImageFormat, Rgba, RgbaImage};
    use zip::write::SimpleFileOptions;

    use super::*;

    fn sample_png_bytes() -> Vec<u8> {
        let img = RgbaImage::from_pixel(16, 16, Rgba([80, 180, 120, 255]));
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn build_mock_jar(path: &Path, files: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = SimpleFileOptions::default();
        for (name, data) in files {
            zip.start_file(*name, opt).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn inspects_fabric_and_extracts_embedded_icon() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("sodium-fabric-0.6.0.jar");
        let cache = dir.path().join("icon-cache");
        let png = sample_png_bytes();

        build_mock_jar(
            &jar,
            &[
                (
                    "fabric.mod.json",
                    br#"{"schemaVersion":1,"id":"sodium","version":"0.6.0","name":"Sodium","icon":"assets/sodium/icon.png"}"#,
                ),
                ("assets/sodium/icon.png", &png),
            ],
        );

        let meta = inspect_local_mod_jar(&jar, &cache);
        assert_eq!(meta.mod_id.as_deref(), Some("sodium"));
        assert_eq!(meta.display_name.as_deref(), Some("Sodium"));
        assert_eq!(meta.version.as_deref(), Some("0.6.0"));
        let icon = meta.icon_path.expect("应成功提取并缓存 Fabric 内置图标");
        assert!(icon.is_file());
        assert_eq!(std::fs::read(&icon).unwrap(), png);
    }

    #[test]
    fn inspects_neoforge_mods_toml_and_filters_placeholder_version() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("create-neoforge.jar");
        let cache = dir.path().join("icon-cache");
        let png = sample_png_bytes();

        let toml_text = br#"
modLoader="javafml"
[[mods]]
modId="create"
version="${file.jarVersion}"
displayName="Create"
logoFile="/logo.png"
"#;
        build_mock_jar(
            &jar,
            &[
                ("META-INF/neoforge.mods.toml", toml_text),
                ("logo.png", &png),
            ],
        );

        let meta = inspect_local_mod_jar(&jar, &cache);
        assert_eq!(meta.mod_id.as_deref(), Some("create"));
        assert_eq!(meta.display_name.as_deref(), Some("Create"));
        assert_eq!(meta.version, None, "模板占位符版本号应被过滤");
        assert!(meta.icon_path.is_some_and(|p| p.is_file()));
    }

    #[test]
    fn fallback_parses_malformed_fabric_json_and_neoforge_toml() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("icon-cache");
        let png = sample_png_bytes();

        // 含注释、尾逗号与裸换行的非标准 fabric.mod.json
        let bad_json_jar = dir.path().join("relaxed-fabric.jar");
        build_mock_jar(
            &bad_json_jar,
            &[
                (
                    "fabric.mod.json",
                    b"{\n  // comment\n  \"id\": \"lithium\",\n  \"name\": \"Lithium\",\n  \"description\": \"line1\nline2\",\n  \"icon\": \"assets/lithium/icon.png\",\n}",
                ),
                ("assets/lithium/icon.png", &png),
            ],
        );
        let m1 = inspect_local_mod_jar(&bad_json_jar, &cache);
        assert_eq!(m1.mod_id.as_deref(), Some("lithium"));
        assert_eq!(m1.display_name.as_deref(), Some("Lithium"));
        assert!(m1.icon_path.is_some_and(|p| p.is_file()));

        // 含非法转义导致标准 toml 解析失败且带有 [[dependencies]] 区块的 neoforge.mods.toml
        let bad_toml_jar = dir.path().join("relaxed-neoforge.jar");
        build_mock_jar(
            &bad_toml_jar,
            &[
                (
                    "META-INF/neoforge.mods.toml",
                    b"modLoader=\"javafml\"\n[[mods]]\nmodId=\"mekanism\"\ndisplayName=\"Mekanism\"\nlogoFile=\"mek_logo.png\"\ndescription=\"broken \\q escape\"\n[[dependencies.mekanism]]\nmodId=\"neoforge\"\n",
                ),
                ("assets/mekanism/mek_logo.png", &png),
            ],
        );
        let m2 = inspect_local_mod_jar(&bad_toml_jar, &cache);
        assert_eq!(m2.mod_id.as_deref(), Some("mekanism"));
        assert_eq!(m2.display_name.as_deref(), Some("Mekanism"));
        assert!(m2.icon_path.is_some_and(|p| p.is_file()));
    }

    #[test]
    fn discovers_icon_via_zip_directory_scan_and_ignores_game_textures() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("custom-icon-mod.jar");
        let cache = dir.path().join("icon-cache");
        let png = sample_png_bytes();

        build_mock_jar(
            &jar,
            &[
                (
                    "META-INF/neoforge.mods.toml",
                    b"[[mods]]\nmodId=\"mycoolmod\"\ndisplayName=\"My Cool Mod\"\n",
                ),
                ("assets/mycoolmod/textures/item/sword.png", &png),
                ("META-INF/mycoolmod_logo.png", &png),
            ],
        );

        let meta = inspect_local_mod_jar(&jar, &cache);
        assert_eq!(meta.mod_id.as_deref(), Some("mycoolmod"));
        assert!(
            meta.icon_path.is_some_and(|p| p.is_file()),
            "应通过目录表扫描自动命中 META-INF/mycoolmod_logo.png"
        );

        // 仅有游戏内物品贴图时不应误抓为 Mod 图标
        let texture_only_jar = dir.path().join("textures-only.jar");
        build_mock_jar(
            &texture_only_jar,
            &[
                (
                    "META-INF/neoforge.mods.toml",
                    b"[[mods]]\nmodId=\"onlytex\"\ndisplayName=\"Only Tex\"\n",
                ),
                ("assets/onlytex/textures/item/icon.png", &png),
                ("assets/onlytex/textures/block/logo.png", &png),
            ],
        );
        let meta_tex = inspect_local_mod_jar(&texture_only_jar, &cache);
        assert_eq!(
            meta_tex.icon_path, None,
            "游戏内 item/block 贴图不应被误抓为 Mod 图标"
        );
    }

    #[test]
    fn streaming_scan_persists_disk_cache_and_reuses_across_disable_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("jei-1.21.1.jar");
        let cache = dir.path().join("icon-cache");
        let png = sample_png_bytes();

        build_mock_jar(
            &jar,
            &[
                (
                    "META-INF/neoforge.mods.toml",
                    b"[[mods]]\nmodId=\"jei\"\ndisplayName=\"JEI\"\nlogoFile=\"logo.png\"\n",
                ),
                ("logo.png", &png),
            ],
        );

        let mut batches = 0usize;
        let first = inspect_local_mod_jars_streaming(std::slice::from_ref(&jar), &cache, |b| {
            assert!(!b.is_empty());
            batches += 1;
        });
        assert_eq!(batches, 1);
        assert_eq!(
            first.get(&jar).and_then(|m| m.mod_id.as_deref()),
            Some("jei")
        );

        // 重命名为 .jar.disabled 后指纹仍一致，应直接命中持久化磁盘缓存
        let disabled = dir.path().join("jei-1.21.1.jar.disabled");
        std::fs::rename(&jar, &disabled).unwrap();
        let second =
            inspect_local_mod_jars_streaming(std::slice::from_ref(&disabled), &cache, |_| {});
        assert_eq!(
            second.get(&disabled).and_then(|m| m.mod_id.as_deref()),
            Some("jei")
        );
        assert!(
            second
                .get(&disabled)
                .and_then(|m| m.icon_path.as_ref())
                .is_some_and(|p| p.is_file())
        );
    }
}
