//! 本机硬件与实时物理内存探测模块（基于 `sysinfo`，纯安全零 `unsafe` 跨平台实现）。

use sysinfo::{MemoryRefreshKind, RefreshKind, System};

/// 本机物理内存快照（单位：MB）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemoryInfo {
    /// 设备物理总内存（MB）
    pub total_mb: u32,
    /// 设备当前已使用内存（MB）
    pub used_mb: u32,
}

impl Default for SystemMemoryInfo {
    fn default() -> Self {
        Self {
            total_mb: 16384,
            used_mb: 4096,
        }
    }
}

impl SystemMemoryInfo {
    /// 设备剩余可用内存（`设备总上限 - 设备已使用内存`，MB）。
    pub fn available_mb(&self) -> u32 {
        self.total_mb.saturating_sub(self.used_mb)
    }

    /// 供游戏内存滑条使用的最大可分配上限（MB，按 256 MB 步进向下取整，最低保底 1024 MB）。
    pub fn allocatable_max_mb(&self) -> u32 {
        let raw = self.available_mb();
        let aligned = (raw / 256) * 256;
        aligned.max(1024)
    }
}

/// 实时探测当前设备的物理总内存与已使用内存（仅刷新内存，毫秒级返回）。
pub fn query_system_memory() -> SystemMemoryInfo {
    let sys =
        System::new_with_specifics(RefreshKind::new().with_memory(MemoryRefreshKind::everything()));
    let total_mb = (sys.total_memory() / (1024 * 1024)) as u32;
    let used_mb = (sys.used_memory() / (1024 * 1024)) as u32;
    if total_mb == 0 {
        return SystemMemoryInfo::default();
    }
    SystemMemoryInfo {
        total_mb,
        used_mb: used_mb.min(total_mb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_memory_allocatable_max_subtracts_used() {
        let info = SystemMemoryInfo {
            total_mb: 16384,
            used_mb: 6144,
        };
        assert_eq!(info.available_mb(), 10240);
        assert_eq!(info.allocatable_max_mb(), 10240);

        // 极端高占用时滑块上限保底 1024 MB，防止 min > max
        let tight = SystemMemoryInfo {
            total_mb: 8192,
            used_mb: 7900,
        };
        assert_eq!(tight.allocatable_max_mb(), 1024);

        // 本机实测探测应返回非零物理内存
        let live = query_system_memory();
        assert!(live.total_mb >= 512);
        assert!(live.used_mb <= live.total_mb);
    }
}
