//! 文件完整性校验兼容导出（底层已统一至 [`crate::download::checksum`]）。

use std::path::Path;

use crate::download::checksum::{Checksum, verify_file_integrity};
use crate::error::Result;

pub use crate::download::checksum::{
    compute_file_sha1, compute_file_sha256, hex_lower, verify_file_sha256,
};

/// 检查本地文件是否已完整存在（同时验证字节大小与 SHA1，缺失期望值时按已有条件放行）。
pub async fn is_file_valid(
    path: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
) -> Result<bool> {
    let checksums: Vec<Checksum> = expected_sha1
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![Checksum::Sha1(s.to_string())])
        .unwrap_or_default();
    verify_file_integrity(path, expected_size, &checksums).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};

    #[test]
    fn sha1_hex_matches_known_vector() {
        let mut hasher = Sha1::new();
        hasher.update(b"hello hatchy");
        let digest = hex_lower(&hasher.finalize());
        assert_eq!(digest.len(), 40);
        let mut empty = Sha1::new();
        empty.update(b"");
        assert_eq!(
            hex_lower(&empty.finalize()),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
    }
}
