//! 文件完整性校验工具（文件大小 + SHA1 哈希校验）。

use std::io::Read;
use std::path::Path;

use sha1::{Digest, Sha1};

use crate::error::Result;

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

/// 将字节切片格式化为小写十六进制字符串。
pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 检查本地文件是否已完整存在（同时验证字节大小与 SHA1，缺失期望值时按已有条件放行）。
pub async fn is_file_valid(
    path: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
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

    if let Some(sha1) = expected_sha1 {
        let path_owned = path.to_path_buf();
        let actual = tokio::task::spawn_blocking(move || compute_file_sha1(&path_owned))
            .await
            .map_err(|e| crate::error::CoreError::Download(format!("SHA1 校验任务异常: {e}")))??;
        return Ok(actual.eq_ignore_ascii_case(sha1));
    }

    // 未声明 SHA1 且文件非空时认为完整
    Ok(meta.len() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_hex_matches_known_vector() {
        let mut hasher = Sha1::new();
        hasher.update(b"hello hatchy");
        let digest = hex_lower(&hasher.finalize());
        assert_eq!(digest.len(), 40);
        // 固定测试向量校验
        let mut empty = Sha1::new();
        empty.update(b"");
        assert_eq!(
            hex_lower(&empty.finalize()),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
    }
}
