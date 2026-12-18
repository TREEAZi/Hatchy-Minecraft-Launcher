//! MC 百科（mcmod.cn）开源模组/整合包中文译名与词条映射索引。
//!
//! 架构设计参考主流国产启动器（PCL2 / HMCL）：
//! - 不在每次打开详情页时实时爬取 MC 百科搜索页，而是基于社区维护的开源映射表
//!   （`mod.csv` / `modpack.csv`）构建内存 `HashMap` 索引，实现 O(1) 毫秒级精确查表；
//! - 首次启动时后台静默从多镜像源下载并原子缓存至 `.hatchy/mcmod/`，之后默认每 7 天自动刷新，
//!   也支持用户在「设置」中手动一键更新词库；
//! - 一套词库同时驱动「下载模组自动重命名为 `[中文名]原文件名`」与「详情页 MC 百科直达跳转」。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tracing::{debug, info};

use crate::download::{
    BytesDownloadRequest, DownloadEngine, SourceStrategy, TransferPolicy, write_file_atomic,
};
use crate::error::{CoreError, Result};

/// 默认本地缓存有效期：7 天。
pub const MCMOD_CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 3600;
/// MC 百科单份映射 CSV 的最大安全体积（16 MiB）。
const MAX_MCMOD_CSV_BYTES: usize = 16 * 1024 * 1024;

/// 开源映射表多镜像源地址（按国内直连速度与稳定性排序，依次回退）。
const MCMOD_CSV_MIRROR_BASES: &[&str] = &[
    "https://fastly.jsdelivr.net/gh/HMCL-dev/HMCL@main/HMCL/src/main/resources/assets/addon",
    "https://cdn.jsdelivr.net/gh/HMCL-dev/HMCL@main/HMCL/src/main/resources/assets/addon",
    "https://raw.githubusercontent.com/HMCL-dev/HMCL/main/HMCL/src/main/resources/assets/addon",
];

/// 单条 MC 百科词条元数据（模组或整合包）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McmodEntry {
    /// MC 百科数字词条 ID
    pub id: u64,
    /// `true` 表示整合包（`/modpack/{id}.html`），`false` 表示模组（`/class/{id}.html`）
    pub is_modpack: bool,
    /// MC 百科中文译名（部分未汉化条目可能为英文原名）
    pub zh_name: String,
    /// 英文原名（可为空）
    pub en_name: String,
    /// 常见缩写/简称（如 `JEI`、`IC2`）
    pub abbr: String,
    /// Modrinth 侧 slug（可能为空）
    pub modrinth_slug: String,
    /// CurseForge 侧 slug（可能为空）
    pub curseforge_slug: String,
}

impl McmodEntry {
    /// 返回该词条在 MC 百科的直达网页链接。
    pub fn page_url(&self) -> String {
        if self.is_modpack {
            format!("https://www.mcmod.cn/modpack/{}.html", self.id)
        } else {
            format!("https://www.mcmod.cn/class/{}.html", self.id)
        }
    }

    /// 仅当词条名称确实包含中文字符（CJK）时返回中文译名，避免为纯英文名重复拼接无意义前缀。
    pub fn localized_zh_name(&self) -> Option<&str> {
        let trimmed = self.zh_name.trim();
        if trimmed.is_empty() || !contains_cjk(trimmed) {
            return None;
        }
        Some(trimmed)
    }
}

/// 内存态 MC 百科 O(1) 映射数据库。
#[derive(Debug, Clone, Default)]
pub struct McmodDatabase {
    entries: Vec<McmodEntry>,
    mod_count: usize,
    modpack_count: usize,
    mod_by_modrinth_slug: HashMap<String, usize>,
    mod_by_curseforge_slug: HashMap<String, usize>,
    mod_by_modid: HashMap<String, usize>,
    mod_by_en_name: HashMap<String, usize>,
    modpack_by_modrinth_slug: HashMap<String, usize>,
    modpack_by_curseforge_slug: HashMap<String, usize>,
    modpack_by_en_name: HashMap<String, usize>,
}

impl McmodDatabase {
    /// 已收录模组词条数。
    pub fn mod_count(&self) -> usize {
        self.mod_count
    }

    /// 已收录整合包词条数。
    pub fn modpack_count(&self) -> usize {
        self.modpack_count
    }

    /// 数据库是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 从开源 `mod.csv` 与 `modpack.csv` 原文解析并构建内存映射索引。
    ///
    /// - `mod.csv` 格式：`mcmod_id,curseforge_slug,modrinth_slug,中文译名,英文原名,缩写,modids(分号分隔)`
    /// - `modpack.csv` 格式：`mcmod_id,curseforge_slug,modrinth_slug,中文译名,英文原名,缩写`
    pub fn parse_from_csv(mod_csv: &str, modpack_csv: &str) -> Self {
        let mut db = Self::default();
        db.ingest_csv(mod_csv, false);
        db.ingest_csv(modpack_csv, true);
        db
    }

    fn ingest_csv(&mut self, raw: &str, is_modpack: bool) {
        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() < 4 {
                continue;
            }
            let Ok(id) = cols[0].trim().parse::<u64>() else {
                continue;
            };
            if id == 0 {
                continue;
            }

            let cf_slug = clean_slug(cols[1]);
            let mr_slug = clean_slug(cols[2]);
            let zh_name = cols[3].trim().to_string();
            let en_name = cols
                .get(4)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let abbr = cols
                .get(5)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let modids_raw = if is_modpack {
                ""
            } else {
                cols.get(6).copied().unwrap_or("")
            };

            let idx = self.entries.len();
            self.entries.push(McmodEntry {
                id,
                is_modpack,
                zh_name: zh_name.clone(),
                en_name: en_name.clone(),
                abbr,
                modrinth_slug: mr_slug.clone(),
                curseforge_slug: cf_slug.clone(),
            });
            if is_modpack {
                self.modpack_count += 1;
            } else {
                self.mod_count += 1;
            }

            if is_modpack {
                if !mr_slug.is_empty() {
                    self.modpack_by_modrinth_slug.entry(mr_slug).or_insert(idx);
                }
                if !cf_slug.is_empty() {
                    self.modpack_by_curseforge_slug
                        .entry(cf_slug)
                        .or_insert(idx);
                }
                for key in name_lookup_keys(&en_name, &zh_name) {
                    self.modpack_by_en_name.entry(key).or_insert(idx);
                }
            } else {
                if !mr_slug.is_empty() {
                    self.mod_by_modrinth_slug.entry(mr_slug).or_insert(idx);
                }
                if !cf_slug.is_empty() {
                    self.mod_by_curseforge_slug.entry(cf_slug).or_insert(idx);
                }
                for raw_mid in modids_raw.split(';') {
                    let mid = clean_slug(raw_mid);
                    if !mid.is_empty() {
                        self.mod_by_modid.entry(mid).or_insert(idx);
                    }
                }
                for key in name_lookup_keys(&en_name, &zh_name) {
                    self.mod_by_en_name.entry(key).or_insert(idx);
                }
            }
        }
    }

    /// 查找 Modrinth 模组对应的 MC 百科词条（精确 slug 优先，标题兜底）。
    pub fn lookup_modrinth_mod(&self, slug: &str, title: &str) -> Option<&McmodEntry> {
        let slug_key = clean_slug(slug);
        if !slug_key.is_empty() {
            if let Some(&idx) = self.mod_by_modrinth_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_curseforge_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_modid.get(&slug_key) {
                return self.entries.get(idx);
            }
        }
        let title_key = normalize_name_key(title);
        if !title_key.is_empty()
            && let Some(&idx) = self.mod_by_en_name.get(&title_key)
        {
            return self.entries.get(idx);
        }
        None
    }

    /// 查找 Modrinth 整合包对应的 MC 百科词条。
    pub fn lookup_modrinth_modpack(&self, slug: &str, title: &str) -> Option<&McmodEntry> {
        let slug_key = clean_slug(slug);
        if !slug_key.is_empty() {
            if let Some(&idx) = self.modpack_by_modrinth_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.modpack_by_curseforge_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
        }
        let title_key = normalize_name_key(title);
        if !title_key.is_empty()
            && let Some(&idx) = self.modpack_by_en_name.get(&title_key)
        {
            return self.entries.get(idx);
        }
        None
    }

    /// 查找 CurseForge 模组对应的 MC 百科词条（精确 slug 优先，标题兜底）。
    pub fn lookup_curseforge_mod(&self, slug: &str, name: &str) -> Option<&McmodEntry> {
        let slug_key = clean_slug(slug);
        if !slug_key.is_empty() {
            if let Some(&idx) = self.mod_by_curseforge_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_modrinth_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_modid.get(&slug_key) {
                return self.entries.get(idx);
            }
        }
        let name_key = normalize_name_key(name);
        if !name_key.is_empty()
            && let Some(&idx) = self.mod_by_en_name.get(&name_key)
        {
            return self.entries.get(idx);
        }
        None
    }

    /// 按模组内置 `modid` 精确查找 MC 百科词条。
    pub fn lookup_by_modid(&self, modid: &str) -> Option<&McmodEntry> {
        let key = clean_slug(modid);
        if key.is_empty() {
            return None;
        }
        self.mod_by_modid
            .get(&key)
            .and_then(|&idx| self.entries.get(idx))
    }

    /// 综合匹配本地 Mod 文件对应的 MC 百科词条。
    ///
    /// 匹配优先级：
    /// 1. JAR 内解析出的 `mod_id`（精确查 `modid` / `modrinth_slug` / `curseforge_slug`）
    /// 2. Modrinth 反查到的 `slug` 与项目标题
    /// 3. JAR 内解析出的模组展示名 `mod_name`
    /// 4. 文件名信息兜底（识别 `[中文名]` 前缀并精确匹配词条中文译名，或剥离版本号后缀匹配 `modid`/`slug`/`en_name`）
    pub fn lookup_local_mod(
        &self,
        mod_id: Option<&str>,
        modrinth_slug: Option<&str>,
        mod_name: Option<&str>,
        file_stem: &str,
    ) -> Option<&McmodEntry> {
        // 1. 优先用 JAR 内真实 mod_id 精确匹配
        if let Some(mid) = mod_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(entry) = self.lookup_by_modid(mid) {
                return Some(entry);
            }
            let slug_key = clean_slug(mid);
            if let Some(&idx) = self.mod_by_modrinth_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_curseforge_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            let dashed = slug_key.replace('_', "-");
            if let Some(&idx) = self.mod_by_modrinth_slug.get(&dashed) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_curseforge_slug.get(&dashed) {
                return self.entries.get(idx);
            }
        }

        // 2. 用 Modrinth 反查到的 slug / 项目名匹配
        if let Some(slug) = modrinth_slug.map(str::trim).filter(|s| !s.is_empty())
            && let Some(entry) = self.lookup_modrinth_mod(slug, mod_name.unwrap_or(""))
        {
            return Some(entry);
        }

        // 3. 用 JAR 元数据声明的模组名称匹配
        if let Some(name) = mod_name.map(str::trim).filter(|s| !s.is_empty()) {
            let name_key = normalize_name_key(name);
            if !name_key.is_empty()
                && let Some(&idx) = self.mod_by_en_name.get(&name_key)
            {
                return self.entries.get(idx);
            }
            if let Some(entry) = self.lookup_by_modid(name) {
                return Some(entry);
            }
        }

        // 4. 文件名兜底：若存在 `[中文译名]` 前缀，按中文译名精确匹配
        if let Some(zh_prefix) = extract_zh_prefix(file_stem)
            && contains_cjk(zh_prefix)
        {
            let target_zh = normalize_name_key(zh_prefix);
            if !target_zh.is_empty()
                && let Some(entry) = self
                    .entries
                    .iter()
                    .find(|e| !e.is_modpack && normalize_name_key(&e.zh_name) == target_zh)
            {
                return Some(entry);
            }
        }

        // 5. 剥离 `[前缀]` 与版本号片段后的主干名称兜底匹配
        let base_token = strip_mod_filename_to_slug_guess(file_stem);
        if base_token.len() >= 2 {
            if let Some(entry) = self.lookup_by_modid(&base_token) {
                return Some(entry);
            }
            let slug_key = clean_slug(&base_token);
            if let Some(&idx) = self.mod_by_modrinth_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            if let Some(&idx) = self.mod_by_curseforge_slug.get(&slug_key) {
                return self.entries.get(idx);
            }
            let norm = normalize_name_key(&base_token);
            if norm.len() >= 3
                && let Some(&idx) = self.mod_by_en_name.get(&norm)
            {
                return self.entries.get(idx);
            }
        }

        None
    }

    /// 中文关键词转英文 `slug` / 英文原名前置匹配（纯英文或未命中时原样透传）。
    ///
    /// 匹配优先级：
    /// 1. 中文译名精确匹配（如 `"钠"` → `"sodium"`、`"机械动力"` → `"create"`）
    /// 2. 中文译名前缀匹配（如 `"JEI物品"` → `"jei"`）
    /// 3. 中文译名子串包含匹配（优先较短的词条标题，减少长译名误匹配）
    pub fn resolve_search_query(
        &self,
        raw_query: &str,
        prefer_curseforge: bool,
        is_modpack: bool,
    ) -> String {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() || !contains_cjk(trimmed) || self.entries.is_empty() {
            return trimmed.to_string();
        }
        let needle = normalize_name_key(trimmed);
        if needle.is_empty() {
            return trimmed.to_string();
        }

        let mut best: Option<(u8, usize, &McmodEntry)> = None;
        for entry in &self.entries {
            if entry.is_modpack != is_modpack {
                continue;
            }
            let target_key = if prefer_curseforge {
                pick_entry_search_term(
                    &entry.curseforge_slug,
                    &entry.modrinth_slug,
                    &entry.en_name,
                    &entry.abbr,
                )
            } else {
                pick_entry_search_term(
                    &entry.modrinth_slug,
                    &entry.curseforge_slug,
                    &entry.en_name,
                    &entry.abbr,
                )
            };
            if target_key.is_none() {
                continue;
            }

            let zh_key = normalize_name_key(&entry.zh_name);
            if zh_key.is_empty() {
                continue;
            }

            let rank = if zh_key == needle {
                0u8
            } else if zh_key.starts_with(&needle) {
                1u8
            } else if zh_key.contains(&needle) {
                2u8
            } else {
                continue;
            };
            let len_penalty = zh_key.len();

            let is_better = match best {
                None => true,
                Some((best_rank, best_len, _)) => {
                    rank < best_rank || (rank == best_rank && len_penalty < best_len)
                }
            };
            if is_better {
                best = Some((rank, len_penalty, entry));
                if rank == 0 {
                    break;
                }
            }
        }

        best.and_then(|(_, _, entry)| {
            if prefer_curseforge {
                pick_entry_search_term(
                    &entry.curseforge_slug,
                    &entry.modrinth_slug,
                    &entry.en_name,
                    &entry.abbr,
                )
            } else {
                pick_entry_search_term(
                    &entry.modrinth_slug,
                    &entry.curseforge_slug,
                    &entry.en_name,
                    &entry.abbr,
                )
            }
        })
        .unwrap_or_else(|| trimmed.to_string())
    }
}

fn pick_entry_search_term(
    primary_slug: &str,
    secondary_slug: &str,
    en_name: &str,
    abbr: &str,
) -> Option<String> {
    let en = en_name.trim();
    if !en.is_empty() && !contains_cjk(en) {
        return Some(en.to_string());
    }
    let p_slug = primary_slug.trim();
    if !p_slug.is_empty() {
        return Some(p_slug.to_string());
    }
    let s_slug = secondary_slug.trim();
    if !s_slug.is_empty() {
        return Some(s_slug.to_string());
    }
    let ab = abbr.trim();
    if !ab.is_empty() && !contains_cjk(ab) {
        return Some(ab.to_string());
    }
    None
}

/// 将模组原文件名按 `"[中文名]原文件名"` 规则重命名（自动过滤非法路径字符并避免重复前缀）。
///
/// - 若 `zh_name` 为 `None` 或清洗后为空，返回原文件名；
/// - 若原文件名已以 `[...]` 开头（已有标签前缀）或已包含该中文译名，保持原文件名不变；
/// - 仅返回安全文件名段（防止路径穿越字符污染目标目录）。
pub fn format_mod_filename_with_zh(zh_name: Option<&str>, original_filename: &str) -> String {
    let base_name = Path::new(original_filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(original_filename)
        .trim();
    if base_name.is_empty() {
        return original_filename.to_string();
    }

    let Some(raw_zh) = zh_name else {
        return base_name.to_string();
    };
    let clean_zh = sanitize_filename_prefix(raw_zh);
    if clean_zh.is_empty() {
        return base_name.to_string();
    }

    // 避免重复叠加前缀（如原文件名本身已经带 `[中文名]` 或包含该中文译名）
    if extract_zh_prefix(base_name).is_some() || base_name.contains(&clean_zh) {
        return base_name.to_string();
    }

    format!("[{clean_zh}]{base_name}")
}

/// 若文件名以 `[前缀]...` 开头且前缀非空，则提取方括号内的标签文本（供模组更新复用原中文前缀）。
pub fn extract_zh_prefix(filename: &str) -> Option<&str> {
    let base = Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(filename);
    let rest = base.strip_prefix('[')?;
    let end = rest.find(']')?;
    let inner = rest[..end].trim();
    if inner.is_empty() || inner.len() > 96 {
        return None;
    }
    Some(inner)
}

/// 返回本地缓存目录中 `mod.csv` 与 `modpack.csv` 的标准路径。
pub fn mcmod_cache_paths(cache_dir: &Path) -> (PathBuf, PathBuf) {
    (cache_dir.join("mod.csv"), cache_dir.join("modpack.csv"))
}

/// 同步从本地缓存目录读取 MC 百科映射数据库（若尚未缓存或文件为空则返回 `None`）。
pub fn load_cached_mcmod_database(cache_dir: &Path) -> Option<McmodDatabase> {
    let (mod_path, modpack_path) = mcmod_cache_paths(cache_dir);
    let mod_csv = std::fs::read_to_string(&mod_path).ok()?;
    if mod_csv.trim().is_empty() {
        return None;
    }
    let modpack_csv = std::fs::read_to_string(&modpack_path).unwrap_or_default();
    let db = McmodDatabase::parse_from_csv(&mod_csv, &modpack_csv);
    if db.is_empty() { None } else { Some(db) }
}

/// 判断本地 MC 百科映射缓存是否缺失或已超过指定有效期。
pub fn is_mcmod_cache_stale(cache_dir: &Path, max_age_secs: u64) -> bool {
    let (mod_path, modpack_path) = mcmod_cache_paths(cache_dir);
    let check_file = |p: &Path| -> bool {
        let Ok(meta) = std::fs::metadata(p) else {
            return true;
        };
        if !meta.is_file() || meta.len() < 128 {
            return true;
        }
        let Ok(modified) = meta.modified() else {
            return true;
        };
        let Ok(elapsed) = SystemTime::now().duration_since(modified) else {
            return false;
        };
        elapsed.as_secs() >= max_age_secs
    };
    check_file(&mod_path) || check_file(&modpack_path)
}

/// 从多镜像源刷新并原子缓存 MC 百科开源映射表，返回最新构建的内存索引。
pub async fn refresh_mcmod_database(
    client: &reqwest::Client,
    cache_dir: &Path,
) -> Result<McmodDatabase> {
    tokio::fs::create_dir_all(cache_dir).await?;
    let (mod_path, modpack_path) = mcmod_cache_paths(cache_dir);

    let (mod_csv, modpack_csv) = tokio::try_join!(
        fetch_csv_from_mirrors(client, "mod.csv"),
        fetch_csv_from_mirrors(client, "modpack.csv"),
    )?;

    let db = McmodDatabase::parse_from_csv(&mod_csv, &modpack_csv);
    if db.is_empty() {
        return Err(CoreError::Loader(
            "下载到的 MC 百科映射表内容为空或格式无效".into(),
        ));
    }

    write_file_atomic(&mod_path, mod_csv.as_bytes()).await?;
    write_file_atomic(&modpack_path, modpack_csv.as_bytes()).await?;

    info!(
        mods = db.mod_count(),
        modpacks = db.modpack_count(),
        cache_dir = %cache_dir.display(),
        "MC 百科映射词库已刷新"
    );
    Ok(db)
}

async fn fetch_csv_from_mirrors(client: &reqwest::Client, file_name: &str) -> Result<String> {
    let urls: Vec<String> = MCMOD_CSV_MIRROR_BASES
        .iter()
        .map(|base| format!("{base}/{file_name}"))
        .collect();
    debug!(
        file = file_name,
        mirrors = urls.len(),
        "经统一引擎多源拉取 MC 百科映射表"
    );

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        format!("mcmod/{file_name}"),
        SourceStrategy::sequential(urls, 0),
        MAX_MCMOD_CSV_BYTES,
    )
    .with_policy(
        TransferPolicy::default()
            .without_resume()
            .with_timeouts(Duration::from_secs(20), Duration::from_secs(20)),
    );

    let bytes = engine.download_bytes(&req, None).await.map_err(|err| {
        CoreError::Loader(format!(
            "所有镜像均无法拉取 MC 百科映射表 {file_name}: {err}"
        ))
    })?;
    let text = String::from_utf8(bytes)
        .map_err(|err| CoreError::Loader(format!("MC 百科映射表 {file_name} 编码无效: {err}")))?;
    if text.len() < 128 {
        return Err(CoreError::Loader(format!(
            "MC 百科映射表 {file_name} 返回内容过短"
        )));
    }
    Ok(text)
}

/// 构造 MC 百科站内搜索页链接（用于词库暂未精确收录的小众 Mod 兜底跳转）。
pub fn mcmod_search_url(keyword: &str) -> String {
    let trimmed = keyword.trim();
    let encoded = percent_encode_query_component(trimmed);
    format!("https://search.mcmod.cn/s?key={encoded}")
}

fn percent_encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 从本地 Mod 文件名中剥离 `[中文前缀]`、常见加载器词段与版本号，猜测核心 slug/modid。
fn strip_mod_filename_to_slug_guess(file_stem: &str) -> String {
    let mut s = file_stem.trim();
    if let Some(rest) = s.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        s = rest[end + 1..].trim();
    }
    // 按 `-` / `_` / `+` 分段，遇到首个以数字开头的版本段或加载器标识即截断
    let mut kept = Vec::new();
    for seg in s.split(['-', '_', '+']) {
        let seg_trim = seg.trim();
        if seg_trim.is_empty() {
            continue;
        }
        let lower = seg_trim.to_ascii_lowercase();
        let starts_with_ver = seg_trim.chars().next().is_some_and(|c| c.is_ascii_digit())
            || (lower.starts_with('v')
                && seg_trim.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
            || (lower.starts_with("mc")
                && seg_trim.chars().nth(2).is_some_and(|c| c.is_ascii_digit()));
        let is_loader_tag = matches!(
            lower.as_str(),
            "fabric" | "forge" | "neoforge" | "quilt" | "mc" | "mod" | "client" | "universal"
        );
        if !kept.is_empty() && (starts_with_ver || is_loader_tag) {
            break;
        }
        kept.push(seg_trim);
    }
    kept.join("-")
}

/// 清洗 CSV 中的 slug/modid 字段（去空白、去尾部误录引号并统一转小写）。
fn clean_slug(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_ascii_lowercase()
}

/// 将模组标题规范化为宽松匹配键（去除空格和标点，仅保留字母、数字与汉字并转小写）。
fn normalize_name_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || is_cjk(*c))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn name_lookup_keys(en_name: &str, zh_name: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let en_key = normalize_name_key(en_name);
    if en_key.len() >= 3 {
        keys.push(en_key);
    }
    // 若英文原名列为空而主名称列本身为纯英文（如 `Fabric API` / `Iris Shaders`），同样建立英文键
    if en_name.trim().is_empty() && !contains_cjk(zh_name) {
        let zh_as_en = normalize_name_key(zh_name);
        if zh_as_en.len() >= 3 && !keys.contains(&zh_as_en) {
            keys.push(zh_as_en);
        }
    }
    keys
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
    )
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk)
}

/// 清洗中文译名中的非法文件名字符（Windows/macOS/Linux 通用安全字符集）。
fn sanitize_filename_prefix(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '[' | ']'
            )
        {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    cleaned.trim().trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MOD_CSV: &str = r#"
# Header comment
459,jei,jei,JEI物品管理器,Just Enough Items,JEI,jei;JEI
2021,create,create,机械动力,Create,,create
2785,sodium,sodium,钠,Sodium,,sodium
3124,fabric-api,fabric-api,Fabric API,,,fabric;fabric-api
3697,irisshaders,iris,Iris Shaders,,,iris
11979,bedrock-edition-features,,"基岩"特性,Bedrock Editon Features,BEF,bedrock_edition_features
"#;

    const SAMPLE_MODPACK_CSV: &str = r#"
# Modpack comment
248,fabulously-optimized,fabulously-optimized,难以置信的优化,Fabulously Optimized,FO
"#;

    #[test]
    fn parse_and_lookup_mcmod_database_works() {
        let db = McmodDatabase::parse_from_csv(SAMPLE_MOD_CSV, SAMPLE_MODPACK_CSV);
        assert_eq!(db.mod_count(), 6);
        assert_eq!(db.modpack_count(), 1);

        let sodium = db
            .lookup_modrinth_mod("sodium", "Sodium")
            .expect("应命中 Sodium");
        assert_eq!(sodium.id, 2785);
        assert_eq!(sodium.page_url(), "https://www.mcmod.cn/class/2785.html");
        assert_eq!(sodium.localized_zh_name(), Some("钠"));

        let iris_cf = db
            .lookup_curseforge_mod("irisshaders", "Iris Shaders")
            .expect("应命中 CurseForge Iris");
        assert_eq!(iris_cf.id, 3697);
        assert_eq!(iris_cf.localized_zh_name(), None);

        let iris_mr = db
            .lookup_modrinth_mod("iris", "Iris Shaders")
            .expect("应命中 Modrinth Iris");
        assert_eq!(iris_mr.id, 3697);

        let fo = db
            .lookup_modrinth_modpack("fabulously-optimized", "Fabulously Optimized")
            .expect("应命中整合包");
        assert_eq!(fo.page_url(), "https://www.mcmod.cn/modpack/248.html");
        assert_eq!(fo.localized_zh_name(), Some("难以置信的优化"));
    }

    #[test]
    fn format_mod_filename_with_zh_sanitizes_and_prevents_duplicate_prefix() {
        assert_eq!(
            format_mod_filename_with_zh(Some("钠"), "sodium-fabric-0.6.0.jar"),
            "[钠]sodium-fabric-0.6.0.jar"
        );
        assert_eq!(
            format_mod_filename_with_zh(Some("机械动力: 工业/扩展*"), "create-1.21.jar"),
            "[机械动力 工业 扩展]create-1.21.jar"
        );
        assert_eq!(
            format_mod_filename_with_zh(Some("钠"), "[钠]sodium-fabric-0.6.0.jar"),
            "[钠]sodium-fabric-0.6.0.jar"
        );
        assert_eq!(
            format_mod_filename_with_zh(None, "fabric-api-0.100.jar"),
            "fabric-api-0.100.jar"
        );
        assert_eq!(
            extract_zh_prefix("[机械动力]create-1.21.jar.disabled"),
            Some("机械动力")
        );
    }

    #[test]
    fn resolve_search_query_maps_chinese_to_english_or_slug_and_keeps_english() {
        let db = McmodDatabase::parse_from_csv(SAMPLE_MOD_CSV, SAMPLE_MODPACK_CSV);
        assert_eq!(db.resolve_search_query("钠", false, false), "Sodium");
        assert_eq!(db.resolve_search_query("机械动力", true, false), "Create");
        assert_eq!(
            db.resolve_search_query("JEI物品", false, false),
            "Just Enough Items"
        );
        assert_eq!(
            db.resolve_search_query("难以置信的优化", false, true),
            "Fabulously Optimized"
        );
        // 纯英文与未命中词条保持原样透传
        assert_eq!(db.resolve_search_query("sodium", false, false), "sodium");
        assert_eq!(
            db.resolve_search_query("未收录的模组名", false, false),
            "未收录的模组名"
        );
    }

    #[test]
    fn lookup_local_mod_matches_by_modid_name_zh_prefix_and_filename() {
        let db = McmodDatabase::parse_from_csv(SAMPLE_MOD_CSV, SAMPLE_MODPACK_CSV);
        // 1. 通过 JAR modid 精准命中
        assert_eq!(
            db.lookup_local_mod(Some("sodium"), None, None, "unknown-file")
                .map(|e| e.id),
            Some(2785)
        );
        // 2. 通过 JAR displayName 命中
        assert_eq!(
            db.lookup_local_mod(None, None, Some("Just Enough Items"), "jei-1.21.4")
                .map(|e| e.id),
            Some(459)
        );
        // 3. 通过文件名 [中文前缀] 命中
        assert_eq!(
            db.lookup_local_mod(None, None, None, "[机械动力]custom-pack-1.20.1")
                .map(|e| e.id),
            Some(2021)
        );
        // 4. 通过文件名剥离版本与加载器后缀命中
        assert_eq!(
            db.lookup_local_mod(None, None, None, "fabric-api-0.115.0+1.21.4")
                .map(|e| e.id),
            Some(3124)
        );
        // 5. MC 百科搜索链接编码正确
        assert_eq!(
            mcmod_search_url("Create Mod"),
            "https://search.mcmod.cn/s?key=Create+Mod"
        );
    }
}
