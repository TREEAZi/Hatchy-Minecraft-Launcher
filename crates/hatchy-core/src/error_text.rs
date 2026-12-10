//! UI 层统一简短友好错误文案映射。
//!
//! 规范：
//! - 完整原始错误（HTTP 状态、JSON 响应体、接口路径、系统错误栈）仅记录在后台日志中；
//! - UI 层（错误提示条、Toast 轻提示、弹窗错误）一律经 [`brief_ui_error`] 收敛为单句简短中文提示，
//!   绝不向用户界面直接暴露后台原始日志或 JSON。

/// 将底层原始错误文案转换为适合 UI 展示的简短中文提示。
///
/// - 命中已知网络 / 限流 / 鉴权 / 皮肤校验 / 文件权限等特征时，返回对应的精准简短中文提示；
/// - 若 `raw` 本身就是不含技术细节的简短纯中文提示（≤ 34 字），原样保留；
/// - 其余情况一律返回调用方提供的 `fallback`，杜绝原始日志或 JSON 泄露至界面。
pub fn brief_ui_error(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. 频率限制 / 429
    if lower.contains("too_many_requests")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
        return "请求过于频繁，请稍等几分钟后再试".to_string();
    }

    // 1.5 浏览器 OAuth 回调交互类提示（需优先于通用网络超时 / 令牌失效规则保留精准语义）
    if trimmed.contains("浏览器授权超时") {
        return "浏览器授权超时，请重新发起登录".to_string();
    }
    if trimmed.contains("已取消微软账号授权") {
        return "已取消微软账号授权".to_string();
    }
    if trimmed.contains("state 校验失败") {
        return "授权安全校验失败，请重新登录".to_string();
    }

    // 2. 登录态 / 令牌 / 钥匙串失效
    if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("invalid_grant")
        || lower.contains("expired")
        || lower.contains("access token")
        || trimmed.contains("令牌")
        || trimmed.contains("钥匙串")
        || trimmed.contains("重新登录")
    {
        return "正版登录状态已过期，请重新登录账号".to_string();
    }

    // 3. 权限 / 403 / 无游戏所有权
    if trimmed.contains("尚未购买") || trimmed.contains("未拥有") || lower.contains("entitlement")
    {
        return "当前微软账号未拥有 Minecraft Java 版".to_string();
    }
    if lower.contains("403") || lower.contains("forbidden") {
        return "权限校验未通过，请重新登录或检查账号状态".to_string();
    }

    // 4. 服务端临时故障
    if lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("bad gateway")
        || lower.contains("service unavailable")
        || lower.contains("internal server error")
    {
        return "官方服务暂时不可用，请稍后再试".to_string();
    }

    // 5. 网络超时 / 连接 / 代理故障
    if lower.contains("timed out") || lower.contains("timeout") || trimmed.contains("超时") {
        return "网络连接超时，请检查网络或代理设置".to_string();
    }
    if lower.contains("error sending request")
        || lower.contains("connection")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("network")
        || lower.contains("proxy")
        || trimmed.contains("代理")
    {
        return "网络连接失败，请检查网络或代理设置".to_string();
    }

    // 6. 官方皮肤文件规范错误
    if trimmed.contains("64×64") || trimmed.contains("64×32") {
        return "仅支持 64×64 或 64×32 像素的 PNG 皮肤".to_string();
    }
    if trimmed.contains("24 KB") || trimmed.contains("24 KiB") || trimmed.contains("体积") {
        return "皮肤 PNG 超过官方 24 KB 体积限制".to_string();
    }
    if trimmed.contains("PNG") && (trimmed.contains("解码") || trimmed.contains("合法")) {
        return "请选择有效的 PNG 格式皮肤图片".to_string();
    }

    // 7. 文件系统 / 权限 / 磁盘空间错误
    if lower.contains("permission denied")
        || lower.contains("os error 5")
        || trimmed.contains("拒绝访问")
        || trimmed.contains("被占用")
    {
        return "文件权限不足或正被其他程序占用".to_string();
    }
    if lower.contains("no space") || trimmed.contains("空间不足") {
        return "磁盘空间不足，请清理后重试".to_string();
    }
    if lower.contains("os error 2") || lower.contains("no such file") {
        return "目标文件或目录不存在".to_string();
    }

    // 8. 自动更新完整性 / 清单异常
    if trimmed.contains("SHA-256") || trimmed.contains("校验不一致") {
        return "更新包完整性校验失败，请重新下载".to_string();
    }
    if trimmed.contains("路径条目")
        || trimmed.contains("越界路径")
        || trimmed.contains("安装包结构无效")
    {
        return "更新安装包校验异常，请稍后重试".to_string();
    }
    if trimmed.contains("所有更新源均不可达") {
        return "无法连接更新服务器，请检查网络或代理设置".to_string();
    }

    // 9. 404 资源不存在
    if lower.contains("404") || lower.contains("not found") {
        return "未找到目标资源，请稍后重试".to_string();
    }

    // 10. 若本身是简短且不含技术细节的中文提示，则直接保留，否则回退为 fallback
    let looks_technical = trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.contains('"')
        || trimmed.contains("http://")
        || trimmed.contains("https://")
        || trimmed.contains("HTTP ")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || lower.contains("os error")
        || lower.contains("error:")
        || lower.contains("status:");

    if !looks_technical && trimmed.chars().count() <= 34 {
        trimmed.to_string()
    } else {
        fallback.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_ui_error_hides_raw_json_and_maps_rate_limit() {
        let raw = "正版令牌续期失败，请重新登录微软账号：账号认证失败: 换取 Minecraft Access Token 失败 (HTTP 429): {\n  \"path\" : \"/authentication/login_with_xbox\",\n  \"error\" : \"TOO_MANY_REQUESTS\"\n}";
        let brief = brief_ui_error(raw, "登录失败，请稍后重试");
        assert_eq!(brief, "请求过于频繁，请稍等几分钟后再试");
        assert!(!brief.contains('{'));
        assert!(!brief.contains("login_with_xbox"));
    }

    #[test]
    fn brief_ui_error_falls_back_on_unknown_technical_dump() {
        let raw = "reqwest::Error { kind: Decode, url: \"https://api.example.com/v1/x\" }";
        let brief = brief_ui_error(raw, "拉取数据失败，请稍后重试");
        assert_eq!(brief, "拉取数据失败，请稍后重试");
    }

    #[test]
    fn brief_ui_error_keeps_clean_short_chinese_message() {
        let brief = brief_ui_error("至少需要保留一个账号", "操作失败");
        assert_eq!(brief, "至少需要保留一个账号");
    }
}
