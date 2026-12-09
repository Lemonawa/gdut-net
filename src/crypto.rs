//! DPAPI 密码保护：`GDUT1:<entropy_hex>:<base64>` blob 与 Windows DPAPI 胶水。
//!
//! 纯逻辑（blob 编解码）跨平台 TDD；DPAPI/注册表仅 Windows 上编译，
//! 以 `cargo check --target x86_64-pc-windows-msvc` 验证。

const BLOB_PREFIX: &str = "GDUT1:";
#[cfg(windows)]
const ENTROPY_LEN: usize = 32;
#[cfg(windows)]
const LEGACY_REG_SUBKEY: &str = r"SOFTWARE\gdut-net";

/// 编码 blob：`GDUT1:<entropy_hex>:<base64(protected)>`。
pub fn wrap_blob(entropy_hex: &str, protected: &[u8]) -> String {
    use base64::Engine as _;
    format!(
        "{BLOB_PREFIX}{entropy_hex}:{}",
        base64::engine::general_purpose::STANDARD.encode(protected)
    )
}

/// 解码 blob：前缀 `GDUT1:`，entropy 十六进制（偶数位），密文 base64；任一环节非法返回 None。
pub fn unwrap_blob(s: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine as _;
    let rest = s.strip_prefix(BLOB_PREFIX)?;
    let (entropy_hex, protected_b64) = rest.split_once(':')?;
    if entropy_hex.is_empty()
        || entropy_hex.len() % 2 != 0
        || !entropy_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let protected = base64::engine::general_purpose::STANDARD
        .decode(protected_b64)
        .ok()?;
    if protected.is_empty() {
        return None;
    }
    Some((entropy_hex.to_ascii_lowercase(), protected))
}

#[cfg(windows)]
mod win {
    use anyhow::{anyhow, Context, Result};
    use rand::RngExt as _;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        LocalFree, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HLOCAL, WIN32_ERROR,
    };
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE, CRYPT_INTEGER_BLOB,
    };
    use windows::Win32::System::Registry::{RegDeleteTreeW, HKEY_LOCAL_MACHINE};

    use super::{unwrap_blob, wrap_blob, ENTROPY_LEN, LEGACY_REG_SUBKEY};
    use crate::win32::wide;

    fn win32_err(step: &str, code: WIN32_ERROR) -> anyhow::Error {
        anyhow!("{step} failed: error {}", code.0)
    }

    /// 清理旧版残留的 HKLM\SOFTWARE\gdut-net 键（uninstall 用）；键不存在视为已删除。
    pub fn delete_entropy() -> Result<()> {
        let subkey = wide(LEGACY_REG_SUBKEY);
        let ret = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(subkey.as_ptr())) };
        if ret != ERROR_SUCCESS && ret != ERROR_FILE_NOT_FOUND {
            return Err(win32_err("RegDeleteTreeW", ret));
        }
        Ok(())
    }

    /// DPAPI 机器级加密：每次生成随机 32B salt + CryptProtectData，产 `GDUT1:<hex>:<b64>`。
    pub fn protect(plain: &str) -> Result<String> {
        let mut entropy = [0u8; ENTROPY_LEN];
        rand::rng().fill(&mut entropy);

        let mut out = CRYPT_INTEGER_BLOB::default();
        let ret = unsafe {
            CryptProtectData(
                &CRYPT_INTEGER_BLOB {
                    cbData: plain.len() as u32,
                    pbData: plain.as_ptr().cast_mut(),
                },
                PCWSTR::null(),
                Some(&CRYPT_INTEGER_BLOB {
                    cbData: entropy.len() as u32,
                    pbData: entropy.as_ptr().cast_mut(),
                }),
                None,
                None,
                CRYPTPROTECT_LOCAL_MACHINE,
                &mut out,
            )
        };
        if let Err(e) = ret {
            return Err(anyhow!("CryptProtectData failed: {e}"));
        }
        // SAFETY：cbData/pbData 由 DPAPI 填充；拷贝必须在 LocalFree 之前完成。
        let protected = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
        let blob = wrap_blob(&hex_encode(&entropy), protected);
        unsafe { LocalFree(Some(HLOCAL(out.pbData.cast()))) };
        Ok(blob)
    }

    /// 解 blob 并 DPAPI 解密；entropy 不匹配或密文损坏均报错。
    pub fn unprotect(blob: &str) -> Result<String> {
        let (entropy_hex, protected) =
            unwrap_blob(blob).context("Invalid blob format (expected GDUT1:<hex>:<base64>)")?;
        let entropy = hex_decode(&entropy_hex)?;

        let mut out = CRYPT_INTEGER_BLOB::default();
        let ret = unsafe {
            CryptUnprotectData(
                &CRYPT_INTEGER_BLOB {
                    cbData: protected.len() as u32,
                    pbData: protected.as_ptr().cast_mut(),
                },
                None,
                Some(&CRYPT_INTEGER_BLOB {
                    cbData: entropy.len() as u32,
                    pbData: entropy.as_ptr().cast_mut(),
                }),
                None,
                None,
                0,
                &mut out,
            )
        };
        if let Err(e) = ret {
            return Err(anyhow!("CryptUnprotectData failed: {e}"));
        }
        // SAFETY：同 protect；拷贝必须在 LocalFree 之前完成。
        let plain_bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
        let plain = String::from_utf8(plain_bytes.to_vec())
            .context("Decrypted result is not valid UTF-8 (blob corrupted or entropy mismatch)");
        unsafe { LocalFree(Some(HLOCAL(out.pbData.cast()))) };
        plain
    }

    fn hex_encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn hex_decode(s: &str) -> Result<Vec<u8>> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(Into::into))
            .collect()
    }
}

#[cfg(windows)]
pub use win::{delete_entropy, protect, unprotect};

#[cfg(test)]
mod tests {
    use super::{unwrap_blob, wrap_blob};

    #[test]
    fn blob_roundtrip_preserves_hex_normalization() {
        let b = wrap_blob("AaBb01Ff", &[0xde, 0xad]);
        let (e, p) = unwrap_blob(&b).unwrap();
        assert_eq!(e, "aabb01ff");
        assert_eq!(p, vec![0xde, 0xad]);
    }

    #[test]
    fn blob_rejects_bad_hex_and_base64() {
        assert!(unwrap_blob("GDUT1:zz:x").is_none());
        assert!(unwrap_blob("GDUT1:abc").is_none());
        assert!(unwrap_blob("GDUT1:aa:!!!").is_none());
        assert!(unwrap_blob("GDUT1:aa:").is_none());
    }
}
