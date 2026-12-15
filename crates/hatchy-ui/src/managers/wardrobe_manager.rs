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

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.state.error = None;
        cx.notify();
    }

    pub fn set_variant(&mut self, variant: SkinModelVariant, cx: &mut Context<Self>) {
        self.state.selected_variant = variant;
        cx.notify();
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
            self.state.selected_variant = SkinModelVariant::from_str_lossy(&active_skin.variant);
        }
        if let Some(tex) = skin_texture {
            self.state.current_skin_png = skin_png_bytes.or_else(|| tex.to_png_bytes().ok());
            self.state.skin_texture = tex;
            self.state.current_skin_label = "当前云端皮肤".to_string();
        } else {
            let fallback = SkinTextureData::default_hatchy_skin();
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
