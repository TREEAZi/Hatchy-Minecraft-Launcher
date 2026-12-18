//! 统一文件完整性校验与多算法流式摘要模块（支持 SHA1 / SHA256 / SHA512 / MD5）。

use std::io::Read;
use std::path::Path;

use md5::Md5;
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};

use crate::error::{CoreError, Result};

/// 统一文件摘要校验规范。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksum {
    Sha1(String),
    Sha256(String),
    Sha512(String),
    Md5(String),
}

impl Checksum {
    /// 返回算法展示名（用于日志与错误提示）。
    pub const fn algorithm_name(&self) -> &'static str {
        match self {
            Self::Sha1(_) => "SHA1",
            Self::Sha256(_) => "SHA-256",
            Self::Sha512(_) => "SHA-512",
            Self::Md5(_) => "MD5",
        }
    }

    /// 返回去除空白后的期望十六进制摘要字符串。
    pub fn expected_hex(&self) -> &str {
        match self {
            Self::Sha1(s) | Self::Sha256(s) | Self::Sha512(s) | Self::Md5(s) => s.trim(),
        }
    }

    /// 从常见哈希键值（如 Modrinth 的 `hashes` Map）构建摘要列表。
    pub fn from_hash_map(map: &std::collections::HashMap<String, String>) -> Vec<Self> {
        let mut list = Vec::new();
        if let Some(sha1) = map.get("sha1").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            list.push(Self::Sha1(sha1.to_string()));
        }
        if let Some(sha512) = map
            .get("sha512")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            list.push(Self::Sha512(sha512.to_string()));
        }
        if let Some(sha256) = map
            .get("sha256")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            list.push(Self::Sha256(sha256.to_string()));
        }
        list
    }
}

/// 按需初始化的多算法流式哈希计算器（一次遍历同时计算所需摘要，零多余开销）。
pub struct MultiHasher {
    sha1: Option<Sha1>,
    sha256: Option<Sha256>,
    sha512: Option<Sha512>,
    md5: Option<Md5>,
}

impl MultiHasher {
    /// 仅初始化 `checksums` 中实际使用到的哈希算法。
    pub fn for_checksums(checksums: &[Checksum]) -> Self {
        let mut need_sha1 = false;
        let mut need_sha256 = false;
        let mut need_sha512 = false;
        let mut need_md5 = false;

        for cs in checksums {
            match cs {
                Checksum::Sha1(_) => need_sha1 = true,
                Checksum::Sha256(_) => need_sha256 = true,
                Checksum::Sha512(_) => need_sha512 = true,
                Checksum::Md5(_) => need_md5 = true,
            }
        }

        Self {
            sha1: need_sha1.then(Sha1::new),
            sha256: need_sha256.then(Sha256::new),
            sha512: need_sha512.then(Sha512::new),
            md5: need_md5.then(Md5::new),
        }
    }

    /// 是否需要计算任意哈希算法。
    pub fn is_active(&self) -> bool {
        self.sha1.is_some()
            || self.sha256.is_some()
            || self.sha512.is_some()
            || self.md5.is_some()
    }

    /// 喂入一段数据块。
    pub fn update(&mut self, bytes: &[u8]) {
        if let Some(h) = self.sha1.as_mut() {
            h.update(bytes);
        }
        if let Some(h) = self.sha256.as_mut() {
            h.update(bytes);
        }
        if let Some(h) = self.sha512.as_mut() {
            h.update(bytes);
        }
        if let Some(h) = self.md5.as_mut() {
            h.update(bytes);
        }
    }

    /// 完成计算并逐项校验全部期望摘要；任意不匹配返回明确错误。
    pub fn verify_all(self, checksums: &[Checksum]) -> Result<()> {
        let actual_sha1 = self.sha1.map(|h| hex_lower(&h.finalize()));
        let actual_sha256 = self.sha256.map(|h| hex_lower(&h.finalize()));
        let actual_sha512 = self.sha512.map(|h| hex_lower(&h.finalize()));
        let actual_md5 = self.md5.map(|h| hex_lower(&h.finalize()));

        for cs in checksums {
            let expected = cs.expected_hex();
            if expected.is_empty() {
                continue;
            }
            let actual = match cs {
                Checksum::Sha1(_) => actual_sha1.as_deref(),
                Checksum::Sha256(_) => actual_sha256.as_deref(),
                Checksum::Sha512(_) => actual_sha512.as_deref(),
                Checksum::Md5(_) => actual_md5.as_deref(),
            };
            let Some(actual_hex) = actual else {
                continue;
            };
            if !actual_hex.eq_ignore_ascii_case(expected) {
                return Err(CoreError::Download(format!(
                    "{} 校验失败（期望 {}，实际 {}）",
                    cs.algorithm_name(),
                    expected,
                    actual_hex
                )));
            }
        }
        Ok(())
    }
}

/// 将字节切片格式化为小写十六进制字符串。
pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 计算内存字节切片的 SHA1 小写十六进制摘要。
pub fn compute_bytes_sha1(bytes: &[u8]) -> String {
    hex_lower(&Sha1::digest(bytes))
}

/// 计算内存字节切片的 SHA-256 小写十六进制摘要。
pub fn compute_bytes_sha256(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// 流式计算指定文件的 SHA1 十六进制小写字符串。
pub fn compute_file_sha1(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buffer = [0u8; 64 * 1024];

    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }

    Ok(hex_lower(&hasher.finalize()))
}

/// 流式计算指定文件的 SHA-256 十六进制小写字符串。
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];

    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }

    Ok(hex_lower(&hasher.finalize()))
}

/// 校验文件 SHA-256 是否与预期摘要一致（忽略大小写）。
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<bool> {
    let actual = compute_file_sha256(path)?;
    Ok(actual.eq_ignore_ascii_case(expected_hex.trim()))
}

/// 在阻塞线程池中单次顺序读取文件并校验所有要求的摘要（不阻塞 Tokio 异步工作线程）。
pub async fn verify_file_checksums(path: &Path, checksums: &[Checksum]) -> Result<()> {
    if checksums.is_empty() {
        return Ok(());
    }
    let path_owned = path.to_path_buf();
    let list = checksums.to_vec();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = std::fs::File::open(&path_owned)?;
        let mut hasher = MultiHasher::for_checksums(&list);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.verify_all(&list)
    })
    .await
    .map_err(|e| CoreError::Download(format!("文件哈希校验任务异常: {e}")))?
}

/// 检查本地文件是否已完整存在（同时验证字节大小与全部指定摘要；未提供摘要且文件非空时认为有效）。
pub async fn verify_file_integrity(
    path: &Path,
    expected_size: Option<u64>,
    checksums: &[Checksum],
) -> Result<bool> {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() => m,
        _ => return Ok(false),
    };

    if let Some(size) = expected_size
        && meta.len() != size
    {
        return Ok(false);
    }

    if !checksums.is_empty() {
        return match verify_file_checksums(path, checksums).await {
            Ok(()) => Ok(true),
            Err(CoreError::Download(_)) => Ok(false),
            Err(err) => Err(err),
        };
    }

    Ok(meta.len() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_hasher_verifies_sha1_sha256_sha512_and_md5() {
        let payload = b"hatchy-unified-checksum";
        let sha1 = hex_lower(&Sha1::digest(payload));
        let sha256 = hex_lower(&Sha256::digest(payload));
        let sha512 = hex_lower(&Sha512::digest(payload));
        let md5 = hex_lower(&Md5::digest(payload));

        let checks = vec![
            Checksum::Sha1(sha1.to_ascii_uppercase()),
            Checksum::Sha256(sha256),
            Checksum::Sha512(sha512),
            Checksum::Md5(md5),
        ];

        let mut hasher = MultiHasher::for_checksums(&checks);
        assert!(hasher.is_active());
        hasher.update(&payload[..6]);
        hasher.update(&payload[6..]);
        assert!(hasher.verify_all(&checks).is_ok());

        let bad_checks = vec![Checksum::Sha256("0".repeat(64))];
        let mut bad_hasher = MultiHasher::for_checksums(&bad_checks);
        bad_hasher.update(payload);
        let err = bad_hasher.verify_all(&bad_checks).unwrap_err().to_string();
        assert!(err.contains("SHA-256"), "错误信息应包含算法名称: {err}");
    }

    #[tokio::test]
    async fn verify_file_integrity_checks_size_and_multiple_checksums() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        let payload = b"minecraft-asset-bytes";
        tokio::fs::write(&path, payload).await.unwrap();

        let checks = vec![
            Checksum::Sha1(compute_bytes_sha1(payload)),
            Checksum::Sha256(compute_bytes_sha256(payload)),
        ];

        assert!(
            verify_file_integrity(&path, Some(payload.len() as u64), &checks)
                .await
                .unwrap()
        );
        assert!(
            !verify_file_integrity(&path, Some(payload.len() as u64 + 1), &checks)
                .await
                .unwrap()
        );
        assert!(
            !verify_file_integrity(&path, None, &[Checksum::Sha256("f".repeat(64))])
                .await
                .unwrap()
        );
    }
}
