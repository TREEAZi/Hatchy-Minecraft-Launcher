//! 皮肤与披风长期存活业务状态管理器 `WardrobeManager`。
//!
//! 职责边界：
//! - 持有微软正版云端档案拉取、皮肤上传、披风切换等异步后台任务态与纹理缓存；
//! - 持有本地 `.hatchy/skins/` 皮肤收藏库列表；
//! - 3D 交互舞台相机姿态/缩放/动画/外层开关与右侧滚动句柄留在 `WardrobePage` 中随切页重置。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::Context;
use hatchy_core::auth::{CapeTextureData, MinecraftProfile, SkinTextureData};
use hatchy_storage::{SavedSkinEntry, SkinLibraryRepository, SkinModelVariant};

use crate::state::{PendingWardrobeAction, WardrobeState};

/// 皮肤与披风长期业务状态管理器。
pub struct WardrobeManager {
    pub state: WardrobeState,
    /// 等待微软静默续期完成后自动执行的挂起衣柜操作
    pub pending_action: Option<PendingWardrobeAction>,
    /// 当前正在网络执行中的衣柜操作（用于 401 令牌提前失效时自动续期并重放一次）
    pub inflight_action: Option<PendingWardrobeAction>,
    /// 衣柜异步请求递增序号（丢弃乱序或过期的旧回调，防止覆盖新状态）
    pub active_request_id: u64,
    pub saved_skins: Vec<SavedSkinEntry>,
}

impl WardrobeManager {
    pub fn new(initial_state: WardrobeState, saved_skins: Vec<SavedSkinEntry>) -> Self {
        Self {
            state: initial_state,
            pending_action: None,
            inflight_action: None,
            active_request_id: 0,
            saved_skins,
        }
    }

    /// 为新派发的衣柜云端请求分配递增序号。
    pub fn next_request_id(&mut self) -> u64 {
        self.active_request_id = self.active_request_id.wrapping_add(1).max(1);
        self.active_request_id
    }

    /// 是否存在进行中的云端档案拉取或皮肤/披风上传同步任务。
    pub fn is_busy(&self) -> bool {
        self.state.loading || self.state.busy
    }

    /// 当前 3D 预览状态相比已加载的云端档案是否存在尚未同步的皮肤或手臂模型变更。
    pub fn has_unsynced_changes(&self) -> bool {
        self.state.previewing_local_skin_id.is_some()
            || self
                .state
                .cloud_skin_variant
                .is_some_and(|cloud_var| cloud_var != self.state.selected_variant)
    }

    /// 在将新皮肤同步覆盖到云端前，检查本地皮肤库是否已存有“当前云端皮肤”；
    /// 若本地库中尚无该皮肤，则自动备份一张到 `.hatchy/skins/` 并刷新内存列表，防止旧云端皮肤丢失。
    pub fn backup_cloud_skin_if_missing(
        &mut self,
        repo: &SkinLibraryRepository,
        account_username: &str,
        uploading_png: &[u8],
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, String> {
        let Some(cloud_png) = self.state.cloud_skin_png.as_deref() else {
            return Ok(None);
        };
        let cloud_variant = self
            .state
            .cloud_skin_variant
            .unwrap_or(SkinModelVariant::Classic);
        let backed_up = backup_cloud_skin_to_repo_if_missing(
            repo,
            cloud_png,
            cloud_variant,
            uploading_png,
            account_username,
        )?;
        if backed_up.is_some() {
            if let Ok(list) = repo.list_all() {
                self.saved_skins = list;
            }
            cx.notify();
        }
        Ok(backed_up)
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.state.error = None;
        cx.notify();
    }

    /// 切换当前 3D 预览手臂模型；若当前正预览本地自定义皮肤，则同步持久化到 `library.toml` 与内存列表。
    pub fn set_variant(
        &mut self,
        repo: &SkinLibraryRepository,
        variant: SkinModelVariant,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.state.selected_variant = variant;
        let mut persist_err = None;
        if let Some(local_id) = self.state.previewing_local_skin_id.clone()
            && !local_id.starts_with("default:")
        {
            match repo.update_skin_variant(&local_id, variant) {
                Ok(true) => {
                    if let Some(entry) = self.saved_skins.iter_mut().find(|s| s.id == local_id) {
                        entry.variant = variant;
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    persist_err = Some(format!("保存本地皮肤手臂模型失败：{err}"));
                }
            }
        }
        cx.notify();
        if let Some(err) = persist_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// 重新扫描 `.hatchy/skins/` 文件夹刷新本地皮肤列表。
    pub fn reload_local_skins(
        &mut self,
        repo: &SkinLibraryRepository,
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        let list = repo.list_all().map_err(|e| e.to_string())?;
        let count = list.len();
        self.saved_skins = list;
        if let Some(preview_id) = &self.state.previewing_local_skin_id
            && !self.saved_skins.iter().any(|s| &s.id == preview_id)
        {
            self.state.previewing_local_skin_id = None;
        }
        cx.notify();
        Ok(count)
    }

    /// 在 3D 舞台中预览本地皮肤库中的某款皮肤（写入当前纹理与 PNG 字节以便随时同步到云端）。
    pub fn preview_saved_skin(
        &mut self,
        skin_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let Some(entry) = self.saved_skins.iter().find(|s| s.id == skin_id).cloned() else {
            return Err("未找到对应的本地皮肤条目".to_string());
        };
        let bytes =
            std::fs::read(&entry.file_path).map_err(|e| format!("读取皮肤文件失败：{e}"))?;
        let tex = SkinTextureData::from_png_bytes(&bytes)
            .map_err(|e| format!("解析皮肤 PNG 失败：{e}"))?;
        self.state.skin_texture = Arc::new(tex);
        self.state.current_skin_png = Some(bytes);
        self.state.current_skin_label = entry.name.clone();
        self.state.selected_variant = entry.variant;
        self.state.previewing_local_skin_id = Some(entry.id);
        self.state.texture_epoch = self.state.texture_epoch.wrapping_add(1);
        cx.notify();
        Ok(entry.name)
    }

    /// 从本地皮肤库删除自定义皮肤文件。
    pub fn delete_saved_skin(
        &mut self,
        repo: &SkinLibraryRepository,
        skin_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if skin_id.starts_with("default:") {
            return Err("官方默认皮肤受保护，无法删除".to_string());
        }
        let Some(entry) = self.saved_skins.iter().find(|s| s.id == skin_id).cloned() else {
            return Err("未找到目标皮肤".to_string());
        };
        repo.delete_skin(skin_id).map_err(|e| e.to_string())?;
        if self.state.previewing_local_skin_id.as_deref() == Some(skin_id) {
            self.state.previewing_local_skin_id = None;
        }
        if let Ok(list) = repo.list_all() {
            self.saved_skins = list;
        }
        cx.notify();
        Ok(entry.name)
    }

    /// 切换账号时清理旧微软账号的云端档案缓存并递增请求序号使旧回调自动失效，恢复默认预览皮肤。
    pub fn reset_for_account_switch(&mut self, cx: &mut Context<Self>) {
        self.active_request_id = self.active_request_id.wrapping_add(1).max(1);
        self.pending_action = None;
        self.inflight_action = None;
        self.state.account_uuid = None;
        self.state.profile_complete = false;
        self.state.profile = None;
        self.state.loading = false;
        self.state.busy = false;
        self.state.cape_texture = None;
        self.state.cape_previews.clear();
        self.state.error = None;
        self.state.previewing_local_skin_id = None;
        self.state.cloud_skin_png = None;
        self.state.cloud_skin_variant = None;
        let fallback = SkinTextureData::default_hatchy_skin();
        self.state.current_skin_png = fallback.to_png_bytes().ok();
        self.state.current_skin_label = "Steve".to_string();
        self.state.skin_texture = Arc::new(fallback);
        self.state.texture_epoch = self.state.texture_epoch.wrapping_add(1);
        cx.notify();
    }

    // ========================================================================
    // CoreEvent 响应处理
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub fn on_profile_loaded(
        &mut self,
        request_id: u64,
        uuid: String,
        profile: MinecraftProfile,
        skin_texture: Option<Arc<SkinTextureData>>,
        skin_png_bytes: Option<Vec<u8>>,
        cape_texture: Option<Arc<CapeTextureData>>,
        cape_previews: HashMap<String, PathBuf>,
        texture_warning: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if request_id != self.active_request_id {
            return false;
        }
        self.inflight_action = None;

        if let Some(active_skin) = profile.active_skin() {
            let cloud_var = SkinModelVariant::from_str_lossy(&active_skin.variant);
            self.state.selected_variant = cloud_var;
            self.state.cloud_skin_variant = Some(cloud_var);
        } else {
            self.state.cloud_skin_variant = None;
        }
        if let Some(tex) = skin_texture {
            let png_bytes = skin_png_bytes.or_else(|| tex.to_png_bytes().ok());
            self.state.cloud_skin_png = png_bytes.clone();
            self.state.current_skin_png = png_bytes;
            self.state.skin_texture = tex;
            self.state.current_skin_label = "当前云端皮肤".to_string();
        } else {
            let fallback = SkinTextureData::default_hatchy_skin();
            self.state.cloud_skin_png = None;
            self.state.current_skin_png = fallback.to_png_bytes().ok();
            self.state.skin_texture = Arc::new(fallback);
            self.state.current_skin_label = "默认预览皮肤".to_string();
        }
        self.state.cape_texture = cape_texture;
        self.state.cape_previews = cape_previews;
        self.state.texture_epoch = self.state.texture_epoch.wrapping_add(1);
        self.state.account_uuid = Some(uuid);
        self.state.profile_complete = texture_warning.is_none();
        self.state.profile = Some(profile);
        self.state.loading = false;
        self.state.busy = false;
        self.state.error = texture_warning;
        self.state.previewing_local_skin_id = None;
        cx.notify();
        true
    }

    /// 阶段二后台并发补齐的披风卡片预览图增量合并（仅在 `request_id` 与当前账号匹配时生效）。
    pub fn on_cape_previews_updated(
        &mut self,
        request_id: u64,
        uuid: &str,
        cape_previews: HashMap<String, PathBuf>,
        failed_count: usize,
        cx: &mut Context<Self>,
    ) {
        if request_id != self.active_request_id
            || self.state.account_uuid.as_deref() != Some(uuid)
        {
            return;
        }
        self.state.cape_previews.extend(cape_previews);
        if failed_count > 0 && self.state.error.is_none() {
            self.state.profile_complete = false;
            self.state.error = Some(format!(
                "有 {failed_count} 款披风预览图暂未拉取成功，可点击右上角刷新重试"
            ));
        }
        cx.notify();
    }

    pub fn on_action_failed(
        &mut self,
        request_id: u64,
        ui_err: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if request_id != self.active_request_id {
            return false;
        }
        self.inflight_action = None;
        self.state.loading = false;
        self.state.busy = false;
        self.state.error = Some(ui_err);
        cx.notify();
        true
    }

    pub fn on_silent_refresh_failed(
        &mut self,
        failed_uuid: Option<&str>,
        ui_err: String,
        cx: &mut Context<Self>,
    ) {
        let should_fail = match (&self.pending_action, failed_uuid) {
            (Some(pending), Some(u)) => pending.uuid() == u,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_fail {
            self.pending_action = None;
            self.inflight_action = None;
            self.state.loading = false;
            self.state.busy = false;
            self.state.error = Some(ui_err);
            cx.notify();
        }
    }
}

/// 同步新皮肤到云端前的纯存储层保护逻辑：
/// - 若待上传皮肤与当前云端皮肤像素完全一致（如仅调整手臂模型），则无需额外备份；
/// - 若本地皮肤库（含用户自定义皮肤与官方 9 款默认皮肤）中已存在逐像素一致的皮肤，则不重复保存；
/// - 否则将当前云端皮肤连同其原手臂模型保存到本地皮肤库，返回保存后的皮肤名称。
fn backup_cloud_skin_to_repo_if_missing(
    repo: &SkinLibraryRepository,
    cloud_png: &[u8],
    cloud_variant: SkinModelVariant,
    uploading_png: &[u8],
    account_username: &str,
) -> Result<Option<String>, String> {
    if cloud_png == uploading_png {
        return Ok(None);
    }
    let Ok(cloud_tex) = SkinTextureData::from_png_bytes(cloud_png) else {
        return Ok(None);
    };
    if let Ok(upload_tex) = SkinTextureData::from_png_bytes(uploading_png)
        && cloud_tex.pixels_equal(&upload_tex)
    {
        return Ok(None);
    }

    let existing_entries = repo
        .list_all()
        .map_err(|e| format!("检查本地皮肤库失败：{e}"))?;
    for entry in &existing_entries {
        let Ok(file_bytes) = std::fs::read(&entry.file_path) else {
            continue;
        };
        if file_bytes == cloud_png {
            return Ok(None);
        }
        if let Ok(existing_tex) = SkinTextureData::from_png_bytes(&file_bytes)
            && cloud_tex.pixels_equal(&existing_tex)
        {
            return Ok(None);
        }
    }

    let trimmed_user = account_username.trim();
    let backup_name = if trimmed_user.is_empty() {
        "云端皮肤备份".to_string()
    } else {
        format!("云端备份_{trimmed_user}")
    };
    let saved = repo
        .add_skin_bytes(&backup_name, cloud_variant, cloud_png)
        .map_err(|e| format!("备份旧云端皮肤到本地皮肤库失败：{e}"))?;
    Ok(Some(saved.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hatchy_core::auth::generate_official_default_skin_png;

    #[test]
    fn backup_cloud_skin_saves_once_and_skips_when_already_in_library_or_unchanged() {
        let dir = std::env::temp_dir().join(format!(
            "hatchy_cloud_backup_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = SkinLibraryRepository::new(dir.clone());

        let cloud_png = generate_official_default_skin_png("alex").unwrap();
        let new_local_png = generate_official_default_skin_png("steve").unwrap();

        // 1. 待上传与云端皮肤一致（如仅切换手臂模型）时不重复备份
        let skipped_same = backup_cloud_skin_to_repo_if_missing(
            &repo,
            &cloud_png,
            SkinModelVariant::Slim,
            &cloud_png,
            "PlayerA",
        )
        .unwrap();
        assert_eq!(skipped_same, None);

        // 2. 本地皮肤库为空时，同步不同皮肤会自动备份旧云端皮肤并保留原手臂模型
        let backed = backup_cloud_skin_to_repo_if_missing(
            &repo,
            &cloud_png,
            SkinModelVariant::Slim,
            &new_local_png,
            "PlayerA",
        )
        .unwrap();
        assert_eq!(backed.as_deref(), Some("云端备份_PlayerA"));

        let list = repo.list_all().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "云端备份_PlayerA");
        assert_eq!(list[0].variant, SkinModelVariant::Slim);

        // 3. 再次同步时本地库已存在该云端皮肤（含重编码后像素一致场景），不再重复备份
        let reencoded_cloud = SkinTextureData::from_png_bytes(&cloud_png)
            .unwrap()
            .to_png_bytes()
            .unwrap();
        let skipped_dup = backup_cloud_skin_to_repo_if_missing(
            &repo,
            &reencoded_cloud,
            SkinModelVariant::Slim,
            &new_local_png,
            "PlayerA",
        )
        .unwrap();
        assert_eq!(skipped_dup, None);
        assert_eq!(repo.list_all().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
