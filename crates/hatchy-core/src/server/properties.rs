//! Minecraft `server.properties` 动态元数据 Schema、四层加载热更新、无损解析与原子写回。
//!
//! 架构分层：
//! 1. **内嵌基准 Schema**：编译期嵌入仓库 `assets/server-properties-schema.json`，离线 0ms 秒开；
//! 2. **远程热更新缓存**：定期从 `https://dl.cdn.hatchy.top/server-properties-schema.json`
//!    与 `https://dl.hatchy.top/server-properties-schema.json` 拉取最新配置元数据至 `.hatchy/schemas/`；
//! 3. **用户本地自定义覆盖**：读取 `.hatchy/schemas/server-properties-override.json` 按 `key` 增量覆盖/追加；
//! 4. **未知/自定义键兜底**：文件内存在但未在任何 Schema 中声明的键，自动归入「高级 / 其他」以文本编辑并无损保留。

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::download::{
    BytesDownloadRequest, DownloadEngine, SourceStrategy, TransferPolicy, build_http_client,
    write_file_atomic,
};

/// 新建服务器时初始化的精简默认 `server.properties` 内容。
pub const DEFAULTS: &str = "server-port=25565\nonline-mode=true\nwhite-list=false\n";

/// 编译期内嵌的基准 Schema JSON（离线兜底，维护时直接编辑该 JSON 文件即可）。
pub const EMBEDDED_SCHEMA_JSON: &str =
    include_str!("../../../../assets/server-properties-schema.json");

/// 远程热更新 Schema 版本清单地址（CDN 优先，R2 直连回退）。
pub const DEFAULT_SCHEMA_META_URLS: &[&str] = &[
    "https://dl.cdn.hatchy.top/server-properties-schema.meta.json",
    "https://dl.hatchy.top/server-properties-schema.meta.json",
];

/// 远程热更新 Schema 完整 JSON 地址（CDN 优先，R2 直连回退）。
pub const DEFAULT_SCHEMA_URLS: &[&str] = &[
    "https://dl.cdn.hatchy.top/server-properties-schema.json",
    "https://dl.hatchy.top/server-properties-schema.json",
];

/// 本地远程缓存文件名。
pub const REMOTE_SCHEMA_FILENAME: &str = "server-properties-schema.json";
/// 用户自定义本地覆盖文件名（可自由增改中文说明、分组或自定义字段类型）。
pub const USER_OVERRIDE_SCHEMA_FILENAME: &str = "server-properties-override.json";
/// 版本清单文件安全体积上限（16 KiB）。
const MAX_SCHEMA_META_BYTES: usize = 16 * 1024;
/// 单份 Schema JSON 安全体积上限（2 MiB）。
const MAX_SCHEMA_JSON_BYTES: usize = 2 * 1024 * 1024;
/// 未知/自定义字段默认归属的分组 ID。
pub const ADVANCED_CATEGORY_ID: &str = "advanced_other";

/// 向后兼容的旧版 7 字段索引列表。
pub const FIELDS: [(&str, &str, &str); 7] = [
    ("server-port", "监听端口", "25565"),
    ("max-players", "最大人数", "20"),
    ("online-mode", "正版验证", "true"),
    ("gamemode", "游戏模式", "survival"),
    ("difficulty", "难度", "easy"),
    ("motd", "服务器标语", "A Minecraft Server"),
    ("white-list", "白名单", "false"),
];

fn default_int_step() -> i64 {
    1
}

/// 分组元数据定义（从 JSON 动态加载）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryMeta {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// 单个枚举选项元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumOptionMeta {
    pub value: String,
    pub label: String,
}

/// 配置值类型与 UI 控件定义（JSON `type` 标签驱动）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PropertyValueKind {
    /// 布尔开关（`true` / `false`）
    Bool,
    /// 下拉枚举选择
    Enum {
        options: Vec<EnumOptionMeta>,
        #[serde(default)]
        allow_custom: bool,
    },
    /// 整数输入与步进器
    Int {
        min: i64,
        max: i64,
        #[serde(default = "default_int_step")]
        step: i64,
    },
    /// 单行文本输入（支持 `secret: true` 掩码敏感密钥/密码）
    String {
        #[serde(default)]
        secret: bool,
    },
}

/// 单个 `server.properties` 字段的完整元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertySchemaEntry {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub category: String,
    #[serde(flatten)]
    pub value_type: PropertyValueKind,
    #[serde(default)]
    pub default: String,
    /// 引入该配置项的起始 MC 版本（如 `"1.21.2"`），`None` 表示早期版本即存在
    #[serde(default)]
    pub since: Option<String>,
    /// 移除/迁移该配置项的 MC 版本（如 `"1.21.9"`）
    #[serde(default)]
    pub removed_in: Option<String>,
    /// 废弃或迁移后的操作提示（如改用 `/gamerule`）
    #[serde(default)]
    pub deprecation_note: Option<String>,
}

/// 动态维护的 `server.properties` 元数据目录总表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerPropertiesCatalog {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub mc_version_range: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub categories: Vec<CategoryMeta>,
    #[serde(default)]
    pub properties: Vec<PropertySchemaEntry>,
}

fn default_schema_version() -> u32 {
    1
}

/// 远端 `server-properties-schema.meta.json` 微型版本清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaRemoteMeta {
    pub schema_version: u32,
    #[serde(default)]
    pub mc_version_range: String,
    #[serde(default)]
    pub updated_at: String,
    /// 完整 `server-properties-schema.json` 原始字节的小写 SHA-256 十六进制摘要
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

/// 启动时按版本检查远端 Schema 更新的结果。
#[derive(Debug, Clone)]
pub enum SchemaUpdateCheckOutcome {
    /// 本地（内嵌或已缓存）已是最新版本，沿用当前 Schema JSON
    UpToDate,
    /// 检测到远端新版本，已完成校验与原子落盘，返回最新合并目录
    Updated(ServerPropertiesCatalog),
}

/// 用户本地覆盖层格式（允许省略 `schema_version` / `categories`，仅提供局部 `properties`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerPropertiesOverride {
    #[serde(default)]
    pub categories: Vec<CategoryMeta>,
    #[serde(default)]
    pub properties: Vec<PropertySchemaEntry>,
}

/// 字段相对于当前服务器 MC 版本的生命周期状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyVersionState<'a> {
    /// 当前版本正常生效
    Active,
    /// 当前服务器版本低于该字段引入版本
    NotYetIntroduced(&'a str),
    /// 当前服务器版本已移除或迁移该字段
    Deprecated {
        removed_in: &'a str,
        note: Option<&'a str>,
    },
}

impl PropertySchemaEntry {
    /// 判断该字段是否应以密码掩码方式输入（如 `rcon.password`、`management-server-secret`）。
    pub fn is_secret(&self) -> bool {
        matches!(self.value_type, PropertyValueKind::String { secret: true })
    }

    /// 评估该字段在指定 Minecraft 版本下的生效状态。
    pub fn version_state(&self, server_mc_version: &str) -> PropertyVersionState<'_> {
        if let Some(removed) = self.removed_in.as_deref()
            && let Some(ord) = compare_mc_version(server_mc_version, removed)
            && ord != Ordering::Less
        {
            return PropertyVersionState::Deprecated {
                removed_in: removed,
                note: self.deprecation_note.as_deref(),
            };
        }
        if let Some(since) = self.since.as_deref()
            && let Some(ord) = compare_mc_version(server_mc_version, since)
            && ord == Ordering::Less
        {
            return PropertyVersionState::NotYetIntroduced(since);
        }
        PropertyVersionState::Active
    }
}

impl ServerPropertiesCatalog {
    /// 按键名查询字段元数据。
    pub fn find(&self, key: &str) -> Option<&PropertySchemaEntry> {
        self.properties.iter().find(|p| p.key == key)
    }

    /// 校验单个配置项的键与值是否合法，返回可读中文提示。
    pub fn validate_value(&self, key: &str, value: &str) -> std::result::Result<(), String> {
        if value.contains(['\n', '\r']) {
            return Err("配置值必须为单行，不能包含换行符".to_string());
        }
        let Some(schema) = self.find(key) else {
            return Ok(());
        };
        match &schema.value_type {
            PropertyValueKind::Bool => {
                if matches!(value.trim(), "true" | "false") {
                    Ok(())
                } else {
                    Err(format!("「{}」必须为 true 或 false", schema.label))
                }
            }
            PropertyValueKind::Enum {
                options,
                allow_custom,
            } => {
                let trimmed = value.trim();
                if *allow_custom {
                    if trimmed.is_empty() {
                        Err(format!("「{}」不能为空", schema.label))
                    } else {
                        Ok(())
                    }
                } else {
                    let normalized = normalize_legacy_enum_value(key, trimmed);
                    if options.iter().any(|opt| opt.value == normalized) {
                        Ok(())
                    } else {
                        let allowed = options
                            .iter()
                            .map(|opt| opt.value.as_str())
                            .collect::<Vec<_>>()
                            .join(" / ");
                        Err(format!("「{}」无效，可选值：{allowed}", schema.label))
                    }
                }
            }
            PropertyValueKind::Int { min, max, .. } => {
                let trimmed = value.trim();
                match trimmed.parse::<i64>() {
                    Ok(n) if n >= *min && n <= *max => Ok(()),
                    Ok(_) => Err(format!("「{}」必须在 {min} ~ {max} 之间", schema.label)),
                    Err(_) => Err(format!(
                        "「{}」必须为整数（范围 {min} ~ {max}）",
                        schema.label
                    )),
                }
            }
            PropertyValueKind::String { .. } => Ok(()),
        }
    }

    /// 校验整份 Schema 目录自身结构与每条默认值的完整性（加载远程/本地文件前强制拦截坏数据）。
    pub fn validate_self(&self) -> Result<()> {
        ensure!(self.schema_version >= 1, "schema_version 必须为正整数");
        ensure!(!self.categories.is_empty(), "categories 不能为空");
        ensure!(!self.properties.is_empty(), "properties 不能为空");

        let mut cat_ids = HashSet::new();
        for cat in &self.categories {
            ensure!(!cat.id.trim().is_empty(), "存在空的分组 ID");
            ensure!(
                cat_ids.insert(cat.id.as_str()),
                "存在重复分组 ID: {}",
                cat.id
            );
            ensure!(!cat.label.trim().is_empty(), "分组 {} 缺少中文名称", cat.id);
        }

        let mut keys = HashSet::new();
        for prop in &self.properties {
            ensure!(!prop.key.trim().is_empty(), "存在空的配置键名");
            ensure!(
                keys.insert(prop.key.as_str()),
                "Schema 中存在重复键名: {}",
                prop.key
            );
            ensure!(
                !prop.label.trim().is_empty(),
                "配置项 {} 缺少中文名称",
                prop.key
            );
            ensure!(
                cat_ids.contains(prop.category.as_str()),
                "配置项 {} 引用了不存在的分组 {}",
                prop.key,
                prop.category
            );
            match &prop.value_type {
                PropertyValueKind::Int { min, max, step } => {
                    ensure!(min <= max, "配置项 {} 的整数范围无效", prop.key);
                    ensure!(*step > 0, "配置项 {} 的步进值必须为正数", prop.key);
                }
                PropertyValueKind::Enum { options, .. } => {
                    ensure!(!options.is_empty(), "配置项 {} 缺少枚举选项", prop.key);
                }
                PropertyValueKind::Bool | PropertyValueKind::String { .. } => {}
            }
            if let Err(err) = self.validate_value(&prop.key, &prop.default) {
                anyhow::bail!("配置项 {} 默认值不合法: {err}", prop.key);
            }
        }
        Ok(())
    }

    /// 将高优先级覆盖层按 `category.id` 和 `property.key` 合并到当前 Catalog 中。
    pub fn merge_overlay(
        &mut self,
        categories: Vec<CategoryMeta>,
        properties: Vec<PropertySchemaEntry>,
        updated_at: Option<String>,
        mc_version_range: Option<String>,
    ) {
        for cat in categories {
            if cat.id.trim().is_empty() || cat.label.trim().is_empty() {
                continue;
            }
            if let Some(existing) = self.categories.iter_mut().find(|c| c.id == cat.id) {
                *existing = cat;
            } else {
                self.categories.push(cat);
            }
        }
        let valid_cats: HashSet<String> = self.categories.iter().map(|c| c.id.clone()).collect();
        for mut prop in properties {
            if prop.key.trim().is_empty() || prop.label.trim().is_empty() {
                continue;
            }
            if !valid_cats.contains(&prop.category) {
                prop.category = ADVANCED_CATEGORY_ID.to_string();
            }
            if let Some(existing) = self.properties.iter_mut().find(|p| p.key == prop.key) {
                *existing = prop;
            } else {
                self.properties.push(prop);
            }
        }
        if let Some(ts) = updated_at
            && !ts.trim().is_empty()
        {
            self.updated_at = ts;
        }
        if let Some(range) = mc_version_range
            && !range.trim().is_empty()
        {
            self.mc_version_range = range;
        }
    }

    /// 按文件原顺序提取所有不在当前 Catalog 中的未知/自定义键名。
    pub fn extract_unknown_keys(&self, raw: &str) -> Vec<String> {
        let known: HashSet<&str> = self.properties.iter().map(|s| s.key.as_str()).collect();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for line in logical_lines(raw) {
            if let Some((k, _)) = entry(&line) {
                let key = decoded(k);
                if !known.contains(key.as_str()) && seen.insert(key.clone()) {
                    out.push(key);
                }
            }
        }
        out
    }

    /// 按当前 Catalog 校验并无损应用一组键值变更（原地替换已有键，保留注释、空行及未知字段）。
    pub fn apply_changes(&self, raw: &str, changes: &BTreeMap<String, String>) -> Result<String> {
        for (k, v) in changes {
            if let Err(msg) = self.validate_value(k, v) {
                anyhow::bail!("{msg}");
            }
        }
        apply_changes_unchecked(raw, changes)
    }
}

/// 解析内置基准 `server-properties-schema.json`（缓存一次，零重复解析开销）。
pub fn embedded_catalog() -> &'static ServerPropertiesCatalog {
    static EMBEDDED: OnceLock<ServerPropertiesCatalog> = OnceLock::new();
    EMBEDDED.get_or_init(|| {
        let cat: ServerPropertiesCatalog = serde_json::from_str(EMBEDDED_SCHEMA_JSON)
            .expect("内置 assets/server-properties-schema.json 必须为合法 JSON");
        cat.validate_self()
            .expect("内置 assets/server-properties-schema.json 必须通过完整性校验");
        cat
    })
}

/// 解析并校验一份 JSON 字符串形式的 Schema 目录。
pub fn parse_and_validate_catalog(json_str: &str) -> Result<ServerPropertiesCatalog> {
    let cat: ServerPropertiesCatalog =
        serde_json::from_str(json_str).context("解析 server-properties-schema.json 失败")?;
    cat.validate_self()?;
    Ok(cat)
}

/// 返回远程缓存文件路径与用户本地覆盖文件路径。
pub fn schema_file_paths(schemas_dir: &Path) -> (PathBuf, PathBuf) {
    (
        schemas_dir.join(REMOTE_SCHEMA_FILENAME),
        schemas_dir.join(USER_OVERRIDE_SCHEMA_FILENAME),
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// 读取当前本地生效基准（内嵌基准 vs 本地缓存）的 `(schema_version, sha256)`。
/// 遵循防版本倒挂规则：仅当本地缓存合法且版本号 `>=` 内嵌基准时，才以本地缓存作为当前基准。
pub fn current_base_schema_identity(schemas_dir: &Path) -> (u32, String) {
    let embedded = embedded_catalog();
    let (remote_cache_path, _) = schema_file_paths(schemas_dir);
    if let Ok(bytes) = std::fs::read(&remote_cache_path)
        && let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(remote) = parse_and_validate_catalog(text)
        && remote.schema_version >= embedded.schema_version
    {
        return (remote.schema_version, sha256_hex(&bytes));
    }
    (
        embedded.schema_version,
        sha256_hex(EMBEDDED_SCHEMA_JSON.as_bytes()),
    )
}

/// 判断远端清单是否需要触发 Schema 更新：
/// - 远端 `schema_version` 更大 → 需要更新；
/// - 远端 `schema_version` 相同但 `sha256` 发生变化 → 需要更新（便于内容微调热更）；
/// - 远端版本号更小或同版本且哈希一致 → 无需更新。
pub fn should_update_schema(
    local_version: u32,
    local_sha256: &str,
    remote: &SchemaRemoteMeta,
) -> bool {
    if remote.schema_version > local_version {
        return true;
    }
    if remote.schema_version == local_version {
        let remote_hash = remote.sha256.trim();
        if !remote_hash.is_empty() && !remote_hash.eq_ignore_ascii_case(local_sha256.trim()) {
            return true;
        }
    }
    false
}

/// 四层合并加载当前生效的 Schema Catalog：
/// 内嵌基准 → 远程热更新本地缓存（防版本倒挂：仅 `schema_version >=` 内嵌基准时生效）→ 用户本地自定义覆盖。
pub fn load_effective_catalog(schemas_dir: &Path) -> ServerPropertiesCatalog {
    let mut catalog = embedded_catalog().clone();
    let (remote_cache_path, user_override_path) = schema_file_paths(schemas_dir);

    if let Ok(text) = std::fs::read_to_string(&remote_cache_path) {
        match parse_and_validate_catalog(&text) {
            Ok(remote) => {
                if remote.schema_version >= catalog.schema_version {
                    catalog.schema_version = remote.schema_version;
                    catalog.merge_overlay(
                        remote.categories,
                        remote.properties,
                        Some(remote.updated_at),
                        Some(remote.mc_version_range),
                    );
                } else {
                    debug!(
                        cached_version = remote.schema_version,
                        embedded_version = catalog.schema_version,
                        "本地缓存 Schema 版本低于当前内置基准，已忽略旧缓存"
                    );
                }
            }
            Err(e) => {
                warn!(
                    path = %remote_cache_path.display(),
                    error = %e,
                    "本地缓存的远程 server-properties-schema.json 校验失败，已回退内置基准"
                );
            }
        }
    }

    if let Ok(text) = std::fs::read_to_string(&user_override_path) {
        match serde_json::from_str::<ServerPropertiesOverride>(&text) {
            Ok(ovr) => {
                catalog.merge_overlay(ovr.categories, ovr.properties, None, None);
            }
            Err(e) => {
                warn!(
                    path = %user_override_path.display(),
                    error = %e,
                    "解析用户自定义 server-properties-override.json 失败，已忽略"
                );
            }
        }
    }

    catalog
}

/// 启动时向 `dl.cdn.hatchy.top` / `dl.hatchy.top` 检查 `server-properties-schema.meta.json`：
/// - 若远端无更新（版本号更低，或同版本且 `sha256` 一致），不下载正文也不写盘，返回 [`SchemaUpdateCheckOutcome::UpToDate`]；
/// - 若远端存在更新，拼接 `?v=<sha256前8位>` 缓存穿透拉取完整 JSON，校验 `SHA-256` 与结构合法性后原子写入本地缓存，
///   返回 [`SchemaUpdateCheckOutcome::Updated`]。
pub async fn check_and_update_remote_schema(
    schemas_dir: &Path,
) -> Result<SchemaUpdateCheckOutcome> {
    let (local_version, local_sha256) = current_base_schema_identity(schemas_dir);

    let client = build_http_client().map_err(|e| anyhow::anyhow!("创建 HTTP 客户端失败: {e}"))?;
    let engine = DownloadEngine::with_client(client);

    // 1. 拉取极轻量的 .meta.json 版本清单（~200 字节）
    let meta_urls: Vec<String> = DEFAULT_SCHEMA_META_URLS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let meta_req = BytesDownloadRequest::new(
        "schema/server-properties-schema.meta.json",
        SourceStrategy::sequential(meta_urls, 0),
        MAX_SCHEMA_META_BYTES,
    )
    .with_policy(
        TransferPolicy::default()
            .without_resume()
            .with_timeouts(Duration::from_secs(6), Duration::from_secs(6)),
    );
    let meta_bytes = engine
        .download_bytes(&meta_req, None)
        .await
        .map_err(|e| anyhow::anyhow!("拉取远程 Schema 版本清单失败: {e}"))?;
    let meta: SchemaRemoteMeta = serde_json::from_slice(&meta_bytes)
        .context("解析 server-properties-schema.meta.json 失败")?;
    ensure!(
        meta.schema_version >= 1,
        "远程 Schema 清单 schema_version 非法: {}",
        meta.schema_version
    );

    if !should_update_schema(local_version, &local_sha256, &meta) {
        debug!(
            local_version,
            remote_version = meta.schema_version,
            "server.properties Schema 已是最新版本，沿用本地配置"
        );
        return Ok(SchemaUpdateCheckOutcome::UpToDate);
    }

    // 2. 检测到新版本，携带短哈希查询参数避免 CDN 命中旧本体缓存
    let cache_bust = meta.sha256.trim().get(..8).unwrap_or("");
    let schema_urls: Vec<String> = DEFAULT_SCHEMA_URLS
        .iter()
        .map(|base| {
            if cache_bust.is_empty() {
                (*base).to_string()
            } else {
                format!("{base}?v={cache_bust}")
            }
        })
        .collect();
    let body_req = BytesDownloadRequest::new(
        "schema/server-properties-schema.json",
        SourceStrategy::sequential(schema_urls, 0),
        MAX_SCHEMA_JSON_BYTES,
    )
    .with_policy(
        TransferPolicy::default()
            .without_resume()
            .with_timeouts(Duration::from_secs(12), Duration::from_secs(12)),
    );
    let bytes = engine
        .download_bytes(&body_req, None)
        .await
        .map_err(|e| anyhow::anyhow!("拉取远程 server-properties-schema.json 失败: {e}"))?;

    // 3. 严格校验 SHA-256（若清单提供）与 JSON Schema 完整性
    let expected_sha = meta.sha256.trim();
    if !expected_sha.is_empty() {
        let actual_sha = sha256_hex(&bytes);
        ensure!(
            actual_sha.eq_ignore_ascii_case(expected_sha),
            "远程 Schema SHA-256 校验不匹配（预期 {expected_sha}，实际 {actual_sha}）"
        );
    }
    let text = String::from_utf8(bytes).context("远程 Schema 文件不是合法 UTF-8 编码")?;
    let parsed = parse_and_validate_catalog(&text)?;
    ensure!(
        parsed.schema_version >= local_version,
        "远程 Schema 实际版本({})低于本地版本({})，拒绝覆盖",
        parsed.schema_version,
        local_version
    );

    let (remote_cache_path, _) = schema_file_paths(schemas_dir);
    write_file_atomic(&remote_cache_path, text.as_bytes())
        .await
        .map_err(|e| anyhow::anyhow!("写入远程 Schema 缓存失败: {e}"))?;

    info!(
        from_version = local_version,
        to_version = parsed.schema_version,
        updated_at = %parsed.updated_at,
        count = parsed.properties.len(),
        path = %remote_cache_path.display(),
        "server.properties 元数据 Schema 已按版本检查完成热更新"
    );
    Ok(SchemaUpdateCheckOutcome::Updated(load_effective_catalog(
        schemas_dir,
    )))
}

/// 比较两个 Minecraft 版本号（如 `"1.21.9"` 与 `"1.21.2"`、`"26.1"` 与 `"1.21.11"`）。
/// 仅提取主/次/修订数字段；遇到无法解析的自定义字符串（如 `"custom"`）返回 `None`。
pub fn compare_mc_version(a: &str, b: &str) -> Option<Ordering> {
    let pa = parse_mc_numeric_version(a)?;
    let pb = parse_mc_numeric_version(b)?;
    let max_len = pa.len().max(pb.len());
    for i in 0..max_len {
        let va = pa.get(i).copied().unwrap_or(0);
        let vb = pb.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => continue,
            other => return Some(other),
        }
    }
    Some(Ordering::Equal)
}

fn parse_mc_numeric_version(raw: &str) -> Option<Vec<u32>> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    // 截取首个非版本数字/点号分隔符前的主体（兼容 1.21.4-pre1、1.21.9-rc1）
    let core = trimmed
        .split(['-', '_', ' ', '+'])
        .next()
        .unwrap_or(trimmed);
    let mut parts = Vec::new();
    for seg in core.split('.') {
        if seg.is_empty() || !seg.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u32>().ok()?);
    }
    if parts.len() >= 2 { Some(parts) } else { None }
}

/// 读取实例目录下的 `server.properties` 原文；若文件不存在返回空字符串。
pub fn read(dir: &Path) -> Result<String> {
    let path = dir.join("server.properties");
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        other => other.with_context(|| format!("无法读取 {}", path.display())),
    }
}

/// 通过同目录临时文件 + 原子替换写回 `server.properties`。
pub fn save_atomic(dir: &Path, text: &str) -> Result<()> {
    crate::server::atomic_write(&dir.join("server.properties"), text)
}

/// 将旧版数字 `gamemode` / `difficulty` 规范化为标准名称，其余值原样返回。
pub fn normalize_legacy_enum_value(key: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    match key {
        "gamemode" => match trimmed {
            "0" => "survival".to_string(),
            "1" => "creative".to_string(),
            "2" => "adventure".to_string(),
            "3" => "spectator".to_string(),
            other => other.to_string(),
        },
        "difficulty" => match trimmed {
            "0" => "peaceful".to_string(),
            "1" => "easy".to_string(),
            "2" => "normal".to_string(),
            "3" => "hard".to_string(),
            other => other.to_string(),
        },
        _ => raw.to_string(),
    }
}

/// 使用内置基准 Schema 校验单个字段值（便捷入口）。
pub fn validate_property_value(key: &str, value: &str) -> std::result::Result<(), String> {
    embedded_catalog().validate_value(key, value)
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with(['#', '!']) {
        return None;
    }
    let mut escaped = false;
    let end = trimmed
        .char_indices()
        .find_map(|(i, c)| {
            if escaped {
                escaped = false;
                return None;
            }
            if c == '\\' {
                escaped = true;
                return None;
            }
            (c == '=' || c == ':' || c.is_ascii_whitespace()).then_some(i)
        })
        .unwrap_or(trimmed.len());
    let key_part = &trimmed[..end];
    if key_part.is_empty() {
        return None;
    }
    let rest = trimmed[end..].trim_start();
    Some((
        key_part,
        rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start(),
    ))
}

fn logical_lines(raw: &str) -> impl Iterator<Item = String> + '_ {
    let mut lines = raw.lines();
    std::iter::from_fn(move || {
        let mut line = lines.next()?.to_owned();
        if line.trim_start().starts_with(['#', '!']) {
            return Some(line);
        }
        while line.chars().rev().take_while(|&c| c == '\\').count() % 2 == 1 {
            let Some(next) = lines.next() else { break };
            line.push('\n');
            line.push_str(next);
        }
        Some(line)
    })
}

fn decoded(raw: &str) -> String {
    let mut units = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(mut c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {
                    while chars
                        .next_if(|c| matches!(c, ' ' | '\t' | '\x0c'))
                        .is_some()
                    {}
                    continue;
                }
                Some('u') => {
                    let mut digits = chars.clone();
                    let hex: String = digits.by_ref().take(4).collect();
                    if hex.len() == 4
                        && let Ok(unit) = u16::from_str_radix(&hex, 16)
                    {
                        units.push(unit);
                        chars = digits;
                        continue;
                    }
                    c = 'u';
                }
                Some(next) => {
                    c = match next {
                        't' => '\t',
                        'n' => '\n',
                        'r' => '\r',
                        'f' => '\x0c',
                        other => other,
                    }
                }
                None => break,
            }
        }
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16_lossy(&units)
}

fn encode_key(key: &str) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for unit in key.encode_utf16() {
        match unit {
            92 => text.push_str("\\\\"),
            61 => text.push_str("\\="),
            58 => text.push_str("\\:"),
            32 => text.push_str("\\ "),
            33..=126 => text.push(unit as u8 as char),
            _ => write!(text, "\\u{unit:04x}").expect("writing to String"),
        }
    }
    text
}

fn encoded(value: &str) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for (i, unit) in value.encode_utf16().enumerate() {
        match unit {
            92 => text.push_str("\\\\"),
            32 if i == 0 => text.push_str("\\ "),
            32..=126 => text.push(unit as u8 as char),
            _ => write!(text, "\\u{unit:04x}").expect("writing to String"),
        }
    }
    text
}

/// 读取单个键对应的解码值（同名键以最后一次出现为准）。
pub fn value(raw: &str, key: &str) -> Option<String> {
    logical_lines(raw)
        .filter_map(|line| {
            let (k, v) = entry(&line)?;
            (decoded(k) == key).then(|| decoded(v))
        })
        .last()
}

/// 解析文件内全部键值对（同名键以最后一次出现为准）。
pub fn parse_all(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in logical_lines(raw) {
        if let Some((k, v)) = entry(&line) {
            map.insert(decoded(k), decoded(v));
        }
    }
    map
}

/// 使用内置基准 Schema 提取文件中未知/自定义键名。
pub fn extract_unknown_keys(raw: &str) -> Vec<String> {
    embedded_catalog().extract_unknown_keys(raw)
}

/// 使用内置基准 Schema 校验并无损应用一组键值变更。
pub fn apply_changes(raw: &str, changes: &BTreeMap<String, String>) -> Result<String> {
    embedded_catalog().apply_changes(raw, changes)
}

fn apply_changes_unchecked(raw: &str, changes: &BTreeMap<String, String>) -> Result<String> {
    if changes.is_empty() {
        return Ok(raw.to_string());
    }

    let lines: Vec<String> = logical_lines(raw).collect();
    let mut last_line_for_key: BTreeMap<String, usize> = BTreeMap::new();
    let mut existing_values: BTreeMap<String, String> = BTreeMap::new();
    let mut line_keys: Vec<Option<String>> = Vec::with_capacity(lines.len());

    for (idx, line) in lines.iter().enumerate() {
        if let Some((k, v)) = entry(line) {
            let dk = decoded(k);
            existing_values.insert(dk.clone(), decoded(v));
            last_line_for_key.insert(dk.clone(), idx);
            line_keys.push(Some(dk));
        } else {
            line_keys.push(None);
        }
    }

    let mut handled_keys: HashSet<&str> = HashSet::new();
    let mut result = String::with_capacity(raw.len() + changes.len() * 24);

    for (idx, line) in lines.iter().enumerate() {
        if let Some(ref key) = line_keys[idx]
            && let Some(new_val) = changes.get(key)
        {
            let old_val = existing_values.get(key).map(String::as_str);
            if old_val == Some(new_val.as_str()) {
                result.push_str(line);
                result.push('\n');
                handled_keys.insert(key.as_str());
                continue;
            }
            if last_line_for_key.get(key).copied() == Some(idx) {
                result.push_str(&format!("{}={}\n", encode_key(key), encoded(new_val)));
                handled_keys.insert(key.as_str());
            }
            continue;
        }
        result.push_str(line);
        result.push('\n');
    }

    for (k, v) in changes {
        if !handled_keys.contains(k.as_str()) {
            result.push_str(&format!("{}={}\n", encode_key(k), encoded(v)));
        }
    }

    Ok(result)
}

/// 向后兼容：按 [`FIELDS`] 顺序读取 7 个常用字段值。
pub fn values(raw: &str) -> Vec<String> {
    let parsed = parse_all(raw);
    FIELDS
        .iter()
        .map(|(k, _, default)| {
            parsed
                .get(*k)
                .cloned()
                .unwrap_or_else(|| (*default).to_string())
        })
        .collect()
}

/// 向后兼容：按 [`FIELDS`] 顺序批量更新 7 个常用字段。
pub fn update(raw: &str, values: &[String]) -> Result<String> {
    ensure!(values.len() == FIELDS.len(), "配置项数量错误");
    let old = self::values(raw);
    let mut changes = BTreeMap::new();
    for (i, (k, _, _)) in FIELDS.iter().enumerate() {
        if old[i] != values[i] {
            changes.insert((*k).to_string(), values[i].clone());
        } else if let Err(msg) = validate_property_value(k, &values[i]) {
            anyhow::bail!("{msg}");
        }
    }
    apply_changes(raw, &changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_schema_is_valid_and_covers_latest_mc_keys() {
        let cat = embedded_catalog();
        assert!(cat.validate_self().is_ok());
        assert!(cat.find("pause-when-empty-seconds").is_some());
        assert!(cat.find("management-server-enabled").is_some());
        assert!(cat.find("management-server-secret").unwrap().is_secret());
        assert!(cat.find("rcon.password").unwrap().is_secret());
        assert!(cat.find("bug-report-link").is_some());
        assert!(cat.find("enable-code-of-conduct").is_some());
        assert!(cat.find("status-heartbeat-interval").is_some());
        // MC 26.2+ / 26.4 新增配置项校验
        assert!(cat.find("chat-spam-threshold-seconds").is_some());
        assert!(cat.find("command-spam-threshold-seconds").is_some());
        assert!(cat.find("allowed-connection-ids").is_some());
        assert!(cat.find("status-contact-details").is_some());
        assert!(cat.find("enable-legacy-status").is_some());
        assert!(cat.find("key-rotation-period-seconds").is_some());
        assert!(
            cat.validate_value("key-rotation-period-seconds", "0")
                .is_ok()
        );
        assert!(
            cat.validate_value("chat-spam-threshold-seconds", "0")
                .is_ok()
        );
        assert!(
            cat.validate_value("command-spam-threshold-seconds", "10")
                .is_ok()
        );
    }

    #[test]
    fn mc_version_filtering_and_deprecation_states() {
        let cat = embedded_catalog();
        let pvp = cat.find("pvp").unwrap();
        assert_eq!(pvp.version_state("1.21.4"), PropertyVersionState::Active);
        assert!(matches!(
            pvp.version_state("1.21.9"),
            PropertyVersionState::Deprecated {
                removed_in: "1.21.9",
                ..
            }
        ));
        assert!(matches!(
            pvp.version_state("26.1"),
            PropertyVersionState::Deprecated { .. }
        ));

        let msmp = cat.find("management-server-enabled").unwrap();
        assert_eq!(
            msmp.version_state("1.21.4"),
            PropertyVersionState::NotYetIntroduced("1.21.9")
        );
        assert_eq!(msmp.version_state("1.21.9"), PropertyVersionState::Active);
        assert_eq!(msmp.version_state("26.1"), PropertyVersionState::Active);
        // 无法解析的自定义版本号宽松放行
        assert_eq!(
            msmp.version_state("custom-jar"),
            PropertyVersionState::Active
        );
    }

    #[test]
    fn layered_catalog_merges_remote_and_user_override() {
        let dir = tempfile::tempdir().unwrap();
        let (remote_path, override_path) = schema_file_paths(dir.path());

        // 模拟用户本地覆盖文件：覆盖 motd 文案并新增一个 Purpur 自定义开关项
        let user_override = r#"{
          "properties": [
            {
              "key": "motd",
              "label": "自定义标语标题",
              "description": "用户覆盖说明",
              "category": "basic",
              "type": "string",
              "default": "My Custom Server"
            },
            {
              "key": "purpur-custom-flag",
              "label": "Purpur 自定义开关",
              "description": "测试动态新增布尔项",
              "category": "advanced_other",
              "type": "bool",
              "default": "true"
            }
          ]
        }"#;
        std::fs::write(&override_path, user_override).unwrap();
        // 放入一个损坏的远程缓存，应自动忽略并回退内置基准而不影响用户覆盖
        std::fs::write(&remote_path, "{broken json").unwrap();

        let effective = load_effective_catalog(dir.path());
        assert_eq!(effective.find("motd").unwrap().label, "自定义标语标题");
        assert!(matches!(
            effective.find("purpur-custom-flag").unwrap().value_type,
            PropertyValueKind::Bool
        ));
        assert!(
            effective
                .validate_value("purpur-custom-flag", "true")
                .is_ok()
        );
        assert!(
            effective
                .validate_value("purpur-custom-flag", "bad")
                .is_err()
        );
    }

    #[test]
    fn schema_version_and_sha256_update_policy() {
        let local_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let same_ver_same_hash = SchemaRemoteMeta {
            schema_version: 2,
            mc_version_range: "1.12 - 26.x".into(),
            updated_at: "2026-12-19".into(),
            sha256: local_hash.to_uppercase(),
            size: 1024,
        };
        assert!(!should_update_schema(2, local_hash, &same_ver_same_hash));

        let same_ver_new_hash = SchemaRemoteMeta {
            sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            ..same_ver_same_hash.clone()
        };
        assert!(should_update_schema(2, local_hash, &same_ver_new_hash));

        let newer_ver = SchemaRemoteMeta {
            schema_version: 3,
            ..same_ver_same_hash.clone()
        };
        assert!(should_update_schema(2, local_hash, &newer_ver));

        let older_ver = SchemaRemoteMeta {
            schema_version: 1,
            sha256: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".into(),
            ..same_ver_same_hash
        };
        assert!(!should_update_schema(2, local_hash, &older_ver));
    }

    #[test]
    fn remote_cache_does_not_downgrade_embedded_schema() {
        let dir = tempfile::tempdir().unwrap();
        let (remote_path, _) = schema_file_paths(dir.path());

        // 构造一份更高版本号的合法缓存，应覆盖内嵌基准并提升 current_base_schema_identity
        let mut newer = embedded_catalog().clone();
        newer.schema_version = embedded_catalog().schema_version + 1;
        if let Some(motd) = newer.properties.iter_mut().find(|p| p.key == "motd") {
            motd.label = "远端新版标语".into();
        }
        let newer_json = serde_json::to_string(&newer).unwrap();
        std::fs::write(&remote_path, &newer_json).unwrap();

        let (ver, sha) = current_base_schema_identity(dir.path());
        assert_eq!(ver, newer.schema_version);
        assert_eq!(sha, sha256_hex(newer_json.as_bytes()));
        let effective = load_effective_catalog(dir.path());
        assert_eq!(effective.schema_version, newer.schema_version);
        assert_eq!(effective.find("motd").unwrap().label, "远端新版标语");
    }

    #[test]
    fn unicode_and_backslashes_roundtrip() {
        let raw = "# comment\\\nserver-port=25566\nmotd=\\u6d4b\\u8bd5\\\\path\n";
        let mut fields = values(raw);
        assert_eq!(fields[0], "25566");
        assert_eq!(fields[5], "测试\\path");
        fields[5] = " 服务器🐣\\".into();
        assert_eq!(values(&update(raw, &fields).unwrap()), fields);
    }

    #[test]
    fn preserve_unknown_multiline_and_comments() {
        let raw =
            "# keep\n\ncustom=abc\\\nserver-port=part-of-custom\nserver-port: 25565\n# tail\n";
        let mut edits = BTreeMap::new();
        edits.insert("server-port".into(), "25566".into());
        let saved = apply_changes(raw, &edits).unwrap();
        assert_eq!(
            saved,
            raw.replace("server-port: 25565", "server-port=25566")
        );
        assert_eq!(value(&saved, "server-port").as_deref(), Some("25566"));
        assert_eq!(
            value(&saved, "custom").as_deref(),
            Some("abcserver-port=part-of-custom")
        );
    }

    #[test]
    fn handles_equals_in_values_and_extracts_unknown_keys() {
        let raw = "\
# Minecraft server properties
server-port=25565
resource-pack=https://cdn.example.com/pack.zip?a=1&b=2=3
motd=Welcome = Friends = All
custom-plugin.flag=enabled
purpur.tnt.power=4.5
";
        let parsed = parse_all(raw);
        assert_eq!(
            parsed.get("resource-pack").map(String::as_str),
            Some("https://cdn.example.com/pack.zip?a=1&b=2=3")
        );
        assert_eq!(
            parsed.get("motd").map(String::as_str),
            Some("Welcome = Friends = All")
        );

        let unknowns = extract_unknown_keys(raw);
        assert_eq!(unknowns, vec!["custom-plugin.flag", "purpur.tnt.power"]);

        let mut changes = BTreeMap::new();
        changes.insert("purpur.tnt.power".into(), "6.0".into());
        changes.insert("pvp".into(), "false".into());
        let saved = apply_changes(raw, &changes).unwrap();
        assert!(saved.contains("# Minecraft server properties\n"));
        assert!(saved.contains("resource-pack=https://cdn.example.com/pack.zip?a=1&b=2=3\n"));
        assert!(saved.contains("custom-plugin.flag=enabled\n"));
        assert!(saved.contains("purpur.tnt.power=6.0\n"));
        assert!(saved.ends_with("pvp=false\n"));
    }

    #[test]
    fn rejects_invalid_values_without_mutating_file() {
        let raw = "server-port=25565\nview-distance=10\npvp=true\n";

        assert!(validate_property_value("server-port", "0").is_err());
        assert!(validate_property_value("server-port", "70000").is_err());
        assert!(validate_property_value("server-port", "abc").is_err());
        assert!(validate_property_value("server-port", "25565").is_ok());
        assert!(validate_property_value("view-distance", "2").is_err());
        assert!(validate_property_value("view-distance", "64").is_err());
        assert!(validate_property_value("view-distance", "12").is_ok());
        assert!(validate_property_value("pvp", "yes").is_err());
        assert!(validate_property_value("gamemode", "godmode").is_err());
        assert!(validate_property_value("gamemode", "0").is_ok());
        assert!(validate_property_value("difficulty", "extreme").is_err());
        assert!(validate_property_value("motd", "line1\nline2").is_err());

        let mut bad = BTreeMap::new();
        bad.insert("server-port".into(), "99999".into());
        assert!(apply_changes(raw, &bad).is_err());
    }

    #[test]
    fn atomic_save_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let initial = "# header\nserver-port=25565\n";
        save_atomic(dir.path(), initial).unwrap();
        let read_back = read(dir.path()).unwrap();
        assert_eq!(read_back, initial);

        let mut changes = BTreeMap::new();
        changes.insert("server-port".into(), "25570".into());
        changes.insert("max-players".into(), "50".into());
        let next = apply_changes(&read_back, &changes).unwrap();
        save_atomic(dir.path(), &next).unwrap();

        let reloaded = read(dir.path()).unwrap();
        assert_eq!(value(&reloaded, "server-port").as_deref(), Some("25570"));
        assert_eq!(value(&reloaded, "max-players").as_deref(), Some("50"));
        assert!(reloaded.starts_with("# header\n"));
    }
}
