//! 游戏崩溃日志自动诊断引擎。
//!
//! 在 Minecraft 进程非零退出时，对最近日志行进行模式分析，输出面向玩家的中文友好诊断标题、
//! 原因说明与可执行修复建议。

use serde::{Deserialize, Serialize};

/// 结构化崩溃诊断结论（供日志页与主页渲染中文友好提示卡片）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashDiagnosis {
    /// 简短诊断标题（如「Java 版本不兼容」「游戏分配内存不足」）
    pub title: String,
    /// 中文通俗原因说明
    pub summary: String,
    /// 可执行的修复建议列表
    pub suggestions: Vec<String>,
    /// 触发该诊断的原始日志关键行
    pub matched_line: Option<String>,
}

/// 根据退出码与最近日志行执行常见 Minecraft 崩溃模式诊断。
///
/// 正常退出（`exit_code == Some(0)`）时返回 `None`。
pub fn diagnose_crash(exit_code: Option<i32>, log_lines: &[String]) -> Option<CrashDiagnosis> {
    if exit_code == Some(0) {
        return None;
    }

    // 1. Java 版本不兼容（UnsupportedClassVersionError / class file version）
    if let Some(line) = find_matching_line(
        log_lines,
        &[
            "UnsupportedClassVersionError",
            "has been compiled by a more recent version of the Java Runtime",
            "class file version",
            "requires Java",
        ],
    ) {
        return Some(CrashDiagnosis {
            title: "Java 运行时版本不兼容".to_string(),
            summary: "当前选用的 Java 版本过低或与目标 Minecraft / 模组加载器不匹配，无法加载游戏核心类文件。".to_string(),
            suggestions: vec![
                "MC 1.20.5+ 需使用 Java 21，MC 1.18–1.20.4 需 Java 17，MC 1.16.5 及以下需 Java 8".to_string(),
                "前往「设置 → Java 运行时」切回自动匹配，或一键自动下载 Adoptium Java 21 / 17 / 8".to_string(),
            ],
            matched_line: Some(line),
        });
    }

    // 2. JVM 堆内存溢出（OutOfMemoryError）
    if let Some(line) = find_matching_line(
        log_lines,
        &[
            "java.lang.OutOfMemoryError",
            "Java heap space",
            "GC overhead limit exceeded",
        ],
    ) {
        return Some(CrashDiagnosis {
            title: "游戏分配内存不足（OutOfMemoryError）".to_string(),
            summary: "Java 虚拟机堆内存耗尽，通常发生在加载大型模组包、高清材质或光影时。".to_string(),
            suggestions: vec![
                "前往「设置 → 内存分配（-Xmx）」适当调高最大内存（原版推荐 2–4 GB，大型模组包推荐 6–8 GB）".to_string(),
                "关闭后台占用大量内存的其他程序后重试".to_string(),
            ],
            matched_line: Some(line),
        });
    }

    // 3. 缺少前置 Mod 或模组依赖不兼容（Fabric / Quilt / NeoForge / Forge）
    if let Some(line) = find_matching_line(
        log_lines,
        &[
            "Incompatible mods found",
            "Mod resolution failed",
            "Missing or unsupported mandatory dependencies",
            "Could not find required mod",
            "MissingLicenseException",
            "requires version",
        ],
    ) {
        return Some(CrashDiagnosis {
            title: "缺少前置模组或模组版本不兼容".to_string(),
            summary: "模组加载器检测到已安装的 Mod 缺少必需的前置依赖（如 Fabric API、Architectury 等），或 Mod 与当前 MC 版本不匹配。".to_string(),
            suggestions: vec![
                "查看下方高亮报错行确认缺少的前置 Mod 名称与版本要求".to_string(),
                "前往「下载中心 → Modrinth 模组」搜索对应前置并开启「递归下载前置模组」补齐".to_string(),
                "或在「实例管理 → 管理 → 模组管理」中先禁用冲突的 Mod 后重试".to_string(),
            ],
            matched_line: Some(line),
        });
    }

    // 4. Mixin 注入冲突
    if let Some(line) = find_matching_line(
        log_lines,
        &[
            "MixinApplyError",
            "MixinTransformerError",
            "Critical injection failure",
        ],
    ) {
        return Some(CrashDiagnosis {
            title: "模组 Mixin 代码注入冲突".to_string(),
            summary: "有两个或多个模组修改了同一处游戏底层代码，导致加载阶段发生 Mixin 注入失败。"
                .to_string(),
            suggestions: vec![
                "在日志中定位触发 MixinApplyError 的模组名称（通常在报错行末尾或紧邻堆栈中）"
                    .to_string(),
                "在版本的「模组管理」中尝试禁用疑似冲突的模组或更新至最新兼容版本".to_string(),
            ],
            matched_line: Some(line),
        });
    }

    // 5. 显卡驱动 / OpenGL / GLFW 初始化失败
    if let Some(line) = find_matching_line(
        log_lines,
        &[
            "GLFW error 65542",
            "WGL: The driver does not appear to support OpenGL",
            "Pixel format not accelerated",
            "nvoglv64.dll",
            "atio6axx.dll",
            "ig75icd64.dll",
        ],
    ) {
        return Some(CrashDiagnosis {
            title: "显卡驱动或 OpenGL 渲染异常".to_string(),
            summary: "游戏在创建 OpenGL 渲染窗口时失败，通常由显卡驱动版本过旧、远程桌面环境或双显卡切换异常引起。".to_string(),
            suggestions: vec![
                "前往 NVIDIA / AMD / Intel 官网更新显卡驱动程序".to_string(),
                "笔记本用户请在系统图形设置中为 javaw.exe / java.exe 指定高性能独立显卡".to_string(),
            ],
            matched_line: Some(line),
        });
    }

    // 6. 通用非零退出兜底诊断
    let fallback_line = log_lines
        .iter()
        .rev()
        .find(|l| {
            l.contains("/ERROR")
                || l.contains("[ERROR]")
                || l.contains("Exception")
                || l.contains("FATAL")
        })
        .cloned();

    Some(CrashDiagnosis {
        title: format!(
            "游戏进程异常退出（退出码：{}）",
            exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "未知".to_string())
        ),
        summary: "Minecraft 未能正常结束运行，请结合下方运行日志中的 ERROR / Exception 堆栈定位具体原因。".to_string(),
        suggestions: vec![
            "点击「运行日志」筛选 ERROR 级别日志并一键复制以便排查".to_string(),
            "若刚添加过新模组，可先在版本「模组管理」中禁用新增模组排查是否为模组引发崩溃".to_string(),
        ],
        matched_line: fallback_line,
    })
}

fn find_matching_line(log_lines: &[String], keywords: &[&str]) -> Option<String> {
    log_lines.iter().rev().find_map(|line| {
        if keywords.iter().any(|kw| line.contains(kw)) {
            Some(line.clone())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_normal_exit_returns_none() {
        assert!(diagnose_crash(Some(0), &[]).is_none());
    }

    #[test]
    fn diagnose_java_version_mismatch() {
        let logs = vec![
            "[main/INFO] Starting Minecraft".to_string(),
            "java.lang.UnsupportedClassVersionError: net/minecraft/client/main/Main has been compiled by a more recent version of the Java Runtime (class file version 65.0)".to_string(),
        ];
        let diag = diagnose_crash(Some(1), &logs).expect("应识别出 Java 版本不兼容");
        assert!(diag.title.contains("Java"));
        assert!(diag.matched_line.is_some());
    }

    #[test]
    fn diagnose_out_of_memory() {
        let logs = vec!["java.lang.OutOfMemoryError: Java heap space".to_string()];
        let diag = diagnose_crash(Some(-1), &logs).expect("应识别出内存不足");
        assert!(diag.title.contains("内存不足"));
    }

    #[test]
    fn diagnose_missing_mod_dependency() {
        let logs = vec![
            "[main/ERROR] Incompatible mods found! Mod 'Sodium' requires version 0.100 of fabric-api".to_string(),
        ];
        let diag = diagnose_crash(Some(1), &logs).expect("应识别出模组前置缺失");
        assert!(diag.title.contains("前置模组"));
    }
}
