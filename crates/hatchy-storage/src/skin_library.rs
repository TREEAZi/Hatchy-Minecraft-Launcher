//! 基于本地文件夹的皮肤库管理（`.hatchy/skins/` 与 `.hatchy/skins/defaults/`，不存入 SQLite）。
//!
//! 特点：
//! - 用户自定义皮肤直接以 `.png` 文件保存在 `.hatchy/skins/`，支持手动拖入文件夹自动发现；
//! - 官方 9 款默认皮肤（Steve / Alex / Noor / Sunny / Ari / Zuri / Makena / Kai / Efe）存放在
//!   `.hatchy/skins/defaults/` 并自动打上专属角色标签；
//! - 仅使用轻量 `library.toml` 记录用户皮肤的自定义名称与首选臂型（Classic / Slim）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::{Result, unix_now_secs};

/// Minecraft 皮肤手臂模型类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkinModelVariant {
    /// 经典宽臂（4px，Steve）
    #[default]
    Classic,
    /// 纤细手臂（3px，Alex）
    Slim,
}

impl SkinModelVariant {
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Slim => "slim",
        }
    }

    pub const fn display_zh(self) -> &'static str {
        match self {
            Self::Classic => "经典 (Steve · 4px)",
            Self::Slim => "纤细 (Alex · 3px)",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("slim") {
            Self::Slim
        } else {
            Self::Classic
        }
    }
}

/// Mojang 官方 9 款默认角色皮肤定义（key、官方显示名、推荐手臂模型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfficialDefaultSkinSpec {
    pub key: &'static str,
    pub display_name: &'static str,
    pub default_variant: SkinModelVariant,
}

/// Minecraft 1.19.3+ 官方全套 9 款默认皮肤列表。
pub const OFFICIAL_DEFAULT_SKINS: &[OfficialDefaultSkinSpec] = &[
    OfficialDefaultSkinSpec {
        key: "steve",
        display_name: "Steve",
        default_variant: SkinModelVariant::Classic,
    },
    OfficialDefaultSkinSpec {
        key: "alex",
        display_name: "Alex",
        default_variant: SkinModelVariant::Slim,
    },
    OfficialDefaultSkinSpec {
        key: "noor",
        display_name: "Noor",
        default_variant: SkinModelVariant::Slim,
    },
    OfficialDefaultSkinSpec {
        key: "sunny",
        display_name: "Sunny",
        default_variant: SkinModelVariant::Classic,
    },
    OfficialDefaultSkinSpec {
        key: "ari",
        display_name: "Ari",
        default_variant: SkinModelVariant::Classic,
    },
    OfficialDefaultSkinSpec {
        key: "zuri",
        display_name: "Zuri",
        default_variant: SkinModelVariant::Classic,
    },
    OfficialDefaultSkinSpec {
        key: "makena",
        display_name: "Makena",
        default_variant: SkinModelVariant::Slim,
    },
    OfficialDefaultSkinSpec {
        key: "kai",
        display_name: "Kai",
        default_variant: SkinModelVariant::Classic,
    },
    OfficialDefaultSkinSpec {
        key: "efe",
        display_name: "Efe",
        default_variant: SkinModelVariant::Slim,
    },
];

/// 本地皮肤库条目（覆盖用户自定义皮肤与官方 9 款默认皮肤）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSkinEntry {
    /// 稳定标识：官方默认皮肤为 `"default:<key>"`，用户皮肤为文件名（如 `"my_skin.png"`）
    pub id: String,
    pub name: String,
    pub variant: SkinModelVariant,
    pub file_path: PathBuf,
    /// 是否属于 Mojang 官方内置默认皮肤（受保护不可删除）
    pub is_default: bool,
    /// 醒目标签（例如 `"Steve"`、`"Alex"` 等官方角色标签）
    pub tag: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SkinFolderMetadataFile {
    #[serde(default)]
    entries: BTreeMap<String, SkinMetaRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SkinMetaRecord {
    name: String,
    variant: SkinModelVariant,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    created_at: i64,
}

/// 纯文件夹本地皮肤库管理器（`.hatchy/skins/`）。
#[derive(Debug, Clone)]
pub struct SkinLibraryRepository {
    skins_dir: PathBuf,
}

impl SkinLibraryRepository {
    pub fn new(skins_dir: PathBuf) -> Self {
        Self { skins_dir }
    }

    pub fn skins_dir(&self) -> &Path {
        &self.skins_dir
    }

    /// 存放官方 9 款默认皮肤的子文件夹（`.hatchy/skins/defaults/`）。
    pub fn defaults_dir(&self) -> PathBuf {
        self.skins_dir.join("defaults")
    }

    fn metadata_path(&self) -> PathBuf {
        self.skins_dir.join("library.toml")
    }

    fn load_metadata(&self) -> SkinFolderMetadataFile {
        let path = self.metadata_path();
        if !path.is_file() {
            return SkinFolderMetadataFile::default();
        }
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| toml::from_str::<SkinFolderMetadataFile>(&raw).ok())
            .unwrap_or_default()
    }

    fn save_metadata(&self, meta: &SkinFolderMetadataFile) -> Result<()> {
        std::fs::create_dir_all(&self.skins_dir)?;
        let raw = toml::to_string_pretty(meta)?;
        let path = self.metadata_path();
        let tmp = self.skins_dir.join("library.toml.tmp");
        std::fs::write(&tmp, raw.as_bytes())?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(&path, raw.as_bytes())?;
        }
        Ok(())
    }

    /// 扫描文件夹并返回全部本地皮肤：用户自定义皮肤在前（按最新时间倒序），官方 9 款默认皮肤紧随其后。
    pub fn list_all(&self) -> Result<Vec<SavedSkinEntry>> {
        let meta = self.load_metadata();
        let mut user_entries = Vec::new();

        if self.skins_dir.is_dir() {
            for entry in std::fs::read_dir(&self.skins_dir)?.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let is_png = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
                if !is_png {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("自定义皮肤")
                    .to_string();
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);

                let (name, variant, created_at) = if let Some(rec) = meta.entries.get(file_name) {
                    (
                        if rec.name.trim().is_empty() {
                            stem
                        } else {
                            rec.name.clone()
                        },
                        rec.variant,
                        if rec.created_at > 0 {
                            rec.created_at
                        } else {
                            mtime
                        },
                    )
                } else {
                    (stem, SkinModelVariant::Classic, mtime)
                };

                user_entries.push(SavedSkinEntry {
                    id: file_name.to_string(),
                    name,
                    variant,
                    file_path: path,
                    is_default: false,
                    tag: None,
                    created_at,
                });
            }
        }

        user_entries.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.name.cmp(&b.name)));

        // 追加官方 9 款默认皮肤（存于 `.hatchy/skins/defaults/`，附带角色名标签）
        let defaults_dir = self.defaults_dir();
        for spec in OFFICIAL_DEFAULT_SKINS {
            let path = defaults_dir.join(format!("{}.png", spec.key));
            if path.is_file() {
                user_entries.push(SavedSkinEntry {
                    id: format!("default:{}", spec.key),
                    name: spec.display_name.to_string(),
                    variant: spec.default_variant,
                    file_path: path,
                    is_default: true,
                    tag: Some(spec.display_name.to_string()),
                    created_at: 0,
                });
            }
        }

        Ok(user_entries)
    }

    /// 将用户皮肤 PNG 字节按内容 SHA1 去重保存到 `.hatchy/skins/` 文件夹并更新轻量元数据。
    pub fn add_skin_bytes(
        &self,
        name: &str,
        variant: SkinModelVariant,
        png_bytes: &[u8],
    ) -> Result<SavedSkinEntry> {
        std::fs::create_dir_all(&self.skins_dir)?;
        let sha1 = compute_sha1_hex(png_bytes);
        let clean_name = {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                "自定义皮肤".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let now = unix_now_secs();
        let mut meta = self.load_metadata();

        // 若文件夹中已存在相同 SHA1 的用户皮肤，直接复用该文件并更新名称与臂型
        let existing_file = meta.entries.iter().find_map(|(fname, rec)| {
            if rec.sha1 == sha1 && self.skins_dir.join(fname).is_file() {
                Some(fname.clone())
            } else {
                None
            }
        });

        let file_name = if let Some(fname) = existing_file {
            fname
        } else {
            let safe_stem = sanitize_file_stem(&clean_name);
            let short_hash = &sha1[..8.min(sha1.len())];
            let candidate = format!("{safe_stem}.png");
            let chosen = if !self.skins_dir.join(&candidate).exists() {
                candidate
            } else {
                format!("{safe_stem}_{short_hash}.png")
            };
            let dest = self.skins_dir.join(&chosen);
            let tmp = self.skins_dir.join(format!("{chosen}.tmp"));
            std::fs::write(&tmp, png_bytes)?;
            if std::fs::rename(&tmp, &dest).is_err() {
                let _ = std::fs::remove_file(&tmp);
                std::fs::write(&dest, png_bytes)?;
            }
            chosen
        };

        meta.entries.insert(
            file_name.clone(),
            SkinMetaRecord {
                name: clean_name.clone(),
                variant,
                sha1,
                created_at: now,
            },
        );
        self.save_metadata(&meta)?;

        Ok(SavedSkinEntry {
            id: file_name.clone(),
            name: clean_name,
            variant,
            file_path: self.skins_dir.join(&file_name),
            is_default: false,
            tag: None,
            created_at: now,
        })
    }

    /// 更新本地自定义皮肤的首选臂型（Classic / Slim）并持久化至 `library.toml`。
    ///
    /// 若该皮肤为直接放入 `.hatchy/skins/` 文件夹且尚未在 `library.toml` 建档的 PNG，
    /// 会自动补建一条元数据记录；官方默认皮肤（`default:*`）受保护，返回 `Ok(false)`。
    pub fn update_skin_variant(&self, id: &str, variant: SkinModelVariant) -> Result<bool> {
        if id.starts_with("default:") {
            return Ok(false);
        }
        // 仅允许单段文件名，防止路径穿越
        if id.contains('/') || id.contains('\\') || id.contains("..") {
            return Ok(false);
        }
        let path = self.skins_dir.join(id);
        if !path.is_file() {
            return Ok(false);
        }

        let mut meta = self.load_metadata();
        if let Some(rec) = meta.entries.get_mut(id) {
            if rec.variant == variant {
                return Ok(true);
            }
            rec.variant = variant;
        } else {
            let bytes = std::fs::read(&path)?;
            let sha1 = compute_sha1_hex(&bytes);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("自定义皮肤")
                .to_string();
            let mtime = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .filter(|&ts| ts > 0)
                .unwrap_or_else(unix_now_secs);
            meta.entries.insert(
                id.to_string(),
                SkinMetaRecord {
                    name: stem,
                    variant,
                    sha1,
                    created_at: mtime,
                },
            );
        }

        self.save_metadata(&meta)?;
        Ok(true)
    }

    /// 删除用户自定义皮肤（官方默认皮肤受保护，不会删除）。
    pub fn delete_skin(&self, id: &str) -> Result<()> {
        if id.starts_with("default:") {
            return Ok(());
        }
        // 仅允许单段文件名，防止路径穿越
        if id.contains('/') || id.contains('\\') || id.contains("..") {
            return Ok(());
        }
        let path = self.skins_dir.join(id);
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
        let mut meta = self.load_metadata();
        if meta.entries.remove(id).is_some() {
            let _ = self.save_metadata(&meta);
        }
        Ok(())
    }
}

fn compute_sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sanitize_file_stem(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "skin".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skin_library_folder_crud_dedup_and_direct_drop_work() {
        let dir = std::env::temp_dir().join(format!(
            "hatchy_skin_folder_test_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = SkinLibraryRepository::new(dir.clone());

        // 1. 添加并去重
        let e1 = repo
            .add_skin_bytes("小鸡骑士", SkinModelVariant::Slim, b"png-data-A")
            .unwrap();
        let e2 = repo
            .add_skin_bytes("小鸡骑士V2", SkinModelVariant::Classic, b"png-data-A")
            .unwrap();
        assert_eq!(e1.id, e2.id);
        assert!(e1.file_path.is_file());

        // 2. 模拟用户直接把 PNG 文件丢进文件夹，也能自动扫描发现
        std::fs::write(dir.join("manual_drop.png"), b"png-data-B").unwrap();

        // 3. 模拟官方默认皮肤存在，验证其自动带角色标签且受保护不可删除
        std::fs::create_dir_all(repo.defaults_dir()).unwrap();
        std::fs::write(repo.defaults_dir().join("steve.png"), b"steve-png").unwrap();
        std::fs::write(repo.defaults_dir().join("alex.png"), b"alex-png").unwrap();

        let list = repo.list_all().unwrap();
        assert_eq!(list.len(), 4);
        assert!(
            list.iter()
                .any(|s| s.id == "manual_drop.png" && !s.is_default)
        );
        assert!(
            list.iter().any(|s| s.id == "default:steve"
                && s.is_default
                && s.tag.as_deref() == Some("Steve"))
        );
        assert!(
            list.iter().any(|s| s.id == "default:alex"
                && s.is_default
                && s.tag.as_deref() == Some("Alex"))
        );

        // 4. 更新自定义皮肤（含手动拖入未建档皮肤）的手臂模型并持久化生效，官方默认皮肤受保护
        assert!(
            repo.update_skin_variant(&e1.id, SkinModelVariant::Slim)
                .unwrap()
        );
        assert!(
            repo.update_skin_variant("manual_drop.png", SkinModelVariant::Slim)
                .unwrap()
        );
        assert!(
            !repo
                .update_skin_variant("default:steve", SkinModelVariant::Slim)
                .unwrap()
        );

        let updated_list = repo.list_all().unwrap();
        assert!(
            updated_list
                .iter()
                .any(|s| s.id == e1.id && s.variant == SkinModelVariant::Slim)
        );
        assert!(
            updated_list
                .iter()
                .any(|s| s.id == "manual_drop.png" && s.variant == SkinModelVariant::Slim)
        );
        assert!(
            updated_list
                .iter()
                .any(|s| s.id == "default:steve" && s.variant == SkinModelVariant::Classic)
        );

        // 5. 删除官方默认皮肤应被保护，删除用户皮肤生效
        repo.delete_skin("default:steve").unwrap();
        assert!(repo.defaults_dir().join("steve.png").is_file());
        repo.delete_skin(&e1.id).unwrap();
        assert!(!e1.file_path.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
