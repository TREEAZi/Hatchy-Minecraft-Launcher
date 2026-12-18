//! 账号认证模块。
//!
//! - Phase 1：离线模式（遵循 Minecraft 标准 UUID v3 规范生成 Offline UUID）
//! - 微软正版 OAuth 2.0 授权码 + PKCE（经自建 Cloudflare Worker 中转）与本机直连 `XBL → XSTS → MC Token → Profile` 全链路

pub mod microsoft;
pub mod skin_3d;
pub mod yggdrasil;

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

pub use microsoft::{
    AUTH_CALLBACK_TIMEOUT, AUTH_WORKER_BASE_URL, MicrosoftAuthSession, MicrosoftLocalAuthSession,
    MicrosoftOAuthStartInfo, MicrosoftOAuthToken, MinecraftCapeInfo, MinecraftProfile,
    MinecraftSkinInfo, begin_microsoft_oauth, build_skin_multipart_body, complete_minecraft_auth,
    complete_minecraft_auth_for_refresh, download_mojang_texture_bytes, exchange_microsoft_code,
    explain_xsts_error, fetch_minecraft_profile, fetch_player_avatar_png, format_dashed_uuid,
    hide_active_minecraft_cape, is_http_unauthorized_error, is_valid_png_bytes, is_valid_png_file,
    refresh_microsoft_token, render_avatar_from_skin_png, reset_minecraft_skin,
    save_avatar_from_skin_bytes, set_active_minecraft_cape, texture_url_cache_key,
    upload_minecraft_skin, write_file_atomic,
};
pub use skin_3d::{
    BackEquipmentMode, CapeTextureData, MOJANG_MAX_SKIN_BYTES, Skin3dAnimMode, Skin3dCamera,
    SkinTextureData, SkinVariant3d, convert_rgba_to_bgra_in_place, ensure_official_default_skins,
    generate_official_default_skin_png, normalize_mojang_upload_skin_png,
    render_cape_card_preview_png, render_skin_3d_rgba, validate_mojang_upload_skin_png,
};
pub use yggdrasil::{
    StoredYggdrasilSecret, YggdrasilAuthSession, YggdrasilProfile, YggdrasilServerMeta,
    authenticate_yggdrasil, build_authlib_jvm_args, ensure_authlib_injector_jar,
    ensure_authlib_injector_jar_with_mirror, normalize_yggdrasil_url, resolve_yggdrasil_api_root,
    validate_or_refresh_yggdrasil,
};

/// 账号类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountType {
    /// 离线本地账号
    Offline,
    /// 微软正版账号
    Microsoft,
    /// Authlib-Injector（Yggdrasil 外置皮肤站账号）
    AuthlibInjector,
}

impl AccountType {
    /// 返回传入 Minecraft `--userType` 参数的标准标识。
    pub const fn mc_user_type(self) -> &'static str {
        match self {
            Self::Offline => "legacy",
            Self::Microsoft => "msa",
            Self::AuthlibInjector => "mojang",
        }
    }
}

/// 用于启动 Minecraft 的统一账号凭据模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// 玩家游戏名
    pub username: String,
    /// 标准带连字符 UUID（例如 `xxxxxxxx-xxxx-3xxx-yxxx-xxxxxxxxxxxx`）
    pub uuid: String,
    /// 访问令牌（离线模式固定为 `"0"`，微软正版为 MC JWT Access Token）
    pub access_token: String,
    /// 账号类型
    pub account_type: AccountType,
}

impl Account {
    /// 构造一个符合 Minecraft 标准的离线账号。
    pub fn offline(username: impl Into<String>) -> Self {
        let username = username.into();
        let uuid = offline_uuid(&username);
        Self {
            username,
            uuid,
            access_token: "0".to_string(),
            account_type: AccountType::Offline,
        }
    }

    /// 返回不带连字符的 32 位十六进制 UUID（适配 `--uuid` 参数）。
    pub fn uuid_undashed(&self) -> String {
        self.uuid.replace('-', "")
    }
}

/// 根据玩家名称按 Minecraft 标准规则计算离线 UUID（RFC 4122 UUID v3）。
///
/// 算法等价于 Java `UUID.nameUUIDFromBytes(("OfflinePlayer:" + username).getBytes(UTF_8))`。
pub fn offline_uuid(username: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(b"OfflinePlayer:");
    hasher.update(username.as_bytes());
    let mut bytes: [u8; 16] = hasher.finalize().into();

    // 设置版本号为 3（基于 MD5 的命名空间 UUID）
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    // 设置变体为 RFC 4122 (10xxxxxx)
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_matches_mojang_java_spec() {
        // 与 Java UUID.nameUUIDFromBytes("OfflinePlayer:Notch".getBytes(UTF_8)) 对齐
        assert_eq!(
            offline_uuid("Notch"),
            "b50ad385-829d-3141-a216-7e7d7539ba7f"
        );
        // 与 Java UUID.nameUUIDFromBytes("OfflinePlayer:Player".getBytes(UTF_8)) 对齐
        assert_eq!(
            offline_uuid("Player"),
            "a01e3843-e521-3998-958a-f459800e4d11"
        );
    }

    #[test]
    fn offline_account_undashed_uuid_has_32_hex_chars() {
        let acc = Account::offline("Player");
        assert_eq!(acc.uuid_undashed().len(), 32);
        assert_eq!(acc.account_type, AccountType::Offline);
        assert_eq!(acc.access_token, "0");
    }
}
