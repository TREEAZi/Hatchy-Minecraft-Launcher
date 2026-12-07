//! Minecraft 版本 JSON `rules` 规则判定引擎。
//!
//! 支持按操作系统名称、CPU 架构、系统版本提示以及特性标志（`features`）求值。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// 规则动作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Allow,
    Disallow,
}

/// 操作系统匹配条件。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRule {
    /// 目标操作系统名称（`windows` / `osx` / `linux`）
    #[serde(default)]
    pub name: Option<String>,
    /// 目标系统版本正则/表达式（如 `^10\.`）
    #[serde(default)]
    pub version: Option<String>,
    /// 目标 CPU 架构（如 `x86` / `x86_64` / `arm64`）
    #[serde(default)]
    pub arch: Option<String>,
}

/// 单条 Mojang 规则定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// 命中后的动作
    pub action: RuleAction,
    /// 可选操作系统匹配条件
    #[serde(default)]
    pub os: Option<OsRule>,
    /// 可选特性开关条件（例如 `has_custom_resolution`、`is_demo_user`）
    #[serde(default)]
    pub features: HashMap<String, bool>,
}

/// 规则求值上下文（描述当前运行环境与启用特性）。
#[derive(Debug, Clone)]
pub struct RuleContext {
    /// 当前操作系统标准名（`windows` / `osx` / `linux`）
    pub os_name: String,
    /// 当前系统架构（`x86_64` / `x86` / `aarch64`）
    pub os_arch: String,
    /// 当前系统主版本字符串（如 Windows 10/11 为 `"10.0"`）
    pub os_version: String,
    /// 启用的特性标志表
    pub features: HashMap<String, bool>,
}

impl RuleContext {
    /// 按当前编译与运行宿主环境构造默认规则上下文。
    pub fn current_host() -> Self {
        let os_name = match std::env::consts::OS {
            "windows" => "windows",
            "macos" => "osx",
            other => other,
        }
        .to_string();

        let os_version = if cfg!(target_os = "windows") {
            // Windows 10/11 内核版本均为 10.0
            "10.0".to_string()
        } else {
            String::new()
        };

        Self {
            os_name,
            os_arch: std::env::consts::ARCH.to_string(),
            os_version,
            features: HashMap::new(),
        }
    }

    /// 启用或设置某项特性标志（链式调用）。
    pub fn with_feature(mut self, key: impl Into<String>, value: bool) -> Self {
        self.features.insert(key.into(), value);
        self
    }

    /// 返回当前架构对应的位数字符串（`"64"` 或 `"32"`），用于替换 `${arch}`。
    pub fn arch_bits(&self) -> &'static str {
        match self.os_arch.as_str() {
            "x86" | "i386" | "i686" => "32",
            _ => "64",
        }
    }

    /// 判断一组规则在当前上下文下是否允许生效。
    ///
    /// - 规则列表为空时默认允许（返回 `true`）。
    /// - 非空时初始为拒绝，依次遍历每条规则：若条件匹配则覆盖为对应动作。
    pub fn evaluates_to_allow(&self, rules: &[Rule]) -> bool {
        if rules.is_empty() {
            return true;
        }

        let mut allowed = false;
        for rule in rules {
            if self.matches_rule(rule) {
                allowed = matches!(rule.action, RuleAction::Allow);
            }
        }
        allowed
    }

    /// 判断单条规则的所有限定条件是否全部匹配。
    fn matches_rule(&self, rule: &Rule) -> bool {
        if let Some(os) = &rule.os {
            if let Some(name) = &os.name
                && !os_name_matches(&self.os_name, name)
            {
                return false;
            }
            if let Some(arch) = &os.arch
                && !arch_matches(&self.os_arch, arch)
            {
                return false;
            }
            if let Some(version_expr) = &os.version
                && !os_version_matches(&self.os_version, version_expr)
            {
                return false;
            }
        }

        for (feat_key, expected) in &rule.features {
            let actual = self.features.get(feat_key).copied().unwrap_or(false);
            if actual != *expected {
                return false;
            }
        }

        true
    }
}

/// 操作系统名称等价匹配（兼容 `osx` / `macos`）。
fn os_name_matches(current: &str, expected: &str) -> bool {
    let norm_cur = normalize_os(current);
    let norm_exp = normalize_os(expected);
    norm_cur == norm_exp
}

fn normalize_os(name: &str) -> &str {
    match name.to_ascii_lowercase().as_str() {
        "macos" | "osx" | "darwin" => "osx",
        "windows" | "win32" | "win" => "windows",
        "linux" => "linux",
        _ => name,
    }
}

/// CPU 架构等价匹配（兼容 `x86_64`/`amd64`、`aarch64`/`arm64`、`x86`/`i386`）。
fn arch_matches(current: &str, expected: &str) -> bool {
    normalize_arch(current) == normalize_arch(expected)
}

fn normalize_arch(arch: &str) -> &str {
    match arch.to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" => "x86_64",
        "x86" | "i386" | "i686" => "x86",
        "aarch64" | "arm64" => "aarch64",
        _ => arch,
    }
}

/// 系统版本轻量匹配（兼容 Mojang 清单中常见的 `^10\.` 等简单模式）。
fn os_version_matches(current: &str, expr: &str) -> bool {
    if current.is_empty() {
        return false;
    }
    let cleaned = expr.trim_start_matches('^').replace("\\.", ".");
    current.starts_with(&cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_rules_default_allow() {
        let ctx = RuleContext::current_host();
        assert!(ctx.evaluates_to_allow(&[]));
    }

    #[test]
    fn windows_only_rule_matches_windows_and_rejects_linux() {
        let rules = vec![Rule {
            action: RuleAction::Allow,
            os: Some(OsRule {
                name: Some("windows".into()),
                version: None,
                arch: None,
            }),
            features: HashMap::new(),
        }];

        let win_ctx = RuleContext {
            os_name: "windows".into(),
            os_arch: "x86_64".into(),
            os_version: "10.0".into(),
            features: HashMap::new(),
        };
        let linux_ctx = RuleContext {
            os_name: "linux".into(),
            os_arch: "x86_64".into(),
            os_version: String::new(),
            features: HashMap::new(),
        };

        assert!(win_ctx.evaluates_to_allow(&rules));
        assert!(!linux_ctx.evaluates_to_allow(&rules));
    }

    #[test]
    fn allow_all_except_osx_works() {
        let rules = vec![
            Rule {
                action: RuleAction::Allow,
                os: None,
                features: HashMap::new(),
            },
            Rule {
                action: RuleAction::Disallow,
                os: Some(OsRule {
                    name: Some("osx".into()),
                    version: None,
                    arch: None,
                }),
                features: HashMap::new(),
            },
        ];

        let win_ctx = RuleContext {
            os_name: "windows".into(),
            os_arch: "x86_64".into(),
            os_version: "10.0".into(),
            features: HashMap::new(),
        };
        let mac_ctx = RuleContext {
            os_name: "osx".into(),
            os_arch: "aarch64".into(),
            os_version: String::new(),
            features: HashMap::new(),
        };

        assert!(win_ctx.evaluates_to_allow(&rules));
        assert!(!mac_ctx.evaluates_to_allow(&rules));
    }

    #[test]
    fn feature_rule_evaluation() {
        let mut features = HashMap::new();
        features.insert("has_custom_resolution".to_string(), true);

        let rules = vec![Rule {
            action: RuleAction::Allow,
            os: None,
            features,
        }];

        let without_feat = RuleContext::current_host();
        let with_feat = RuleContext::current_host().with_feature("has_custom_resolution", true);

        assert!(!without_feat.evaluates_to_allow(&rules));
        assert!(with_feat.evaluates_to_allow(&rules));
    }
}
