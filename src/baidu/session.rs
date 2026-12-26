//! 百度网盘登录会话：Cookie 解析、请求头组装、DPAPI 加密落盘

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// 不应随登录会话持久化的 Cookie（分享页一次性提取码凭证等，需按分享单独传入）
const EPHEMERAL_COOKIES: &[&str] = &["BDCLND"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SessionSource {
    #[default]
    Manual,
    Extension,
    QrCode,
}

impl SessionSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动 Cookie",
            Self::Extension => "浏览器扩展同步",
            Self::QrCode => "手机扫码",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaiduSession {
    pub bduss: String,
    pub stoken: String,
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
    #[serde(default)]
    pub source: SessionSource,
}

impl BaiduSession {
    /// 解析整段 Cookie / Request Headers / cURL 命令 / 裸 BDUSS
    pub fn from_cookie_text(raw: &str, source: SessionSource) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("请输入 Cookie 或 BDUSS".to_string());
        }
        let payload = extract_cookie_payload(trimmed).unwrap_or_else(|| trimmed.to_string());
        let cleaned = payload
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .replace('\r', " ")
            .replace('\n', "; ");
        let stripped = cleaned
            .strip_prefix("Cookie:")
            .or_else(|| cleaned.strip_prefix("cookie:"))
            .unwrap_or(&cleaned)
            .trim()
            .to_string();
        if stripped.is_empty() {
            return Err("请输入 Cookie 或 BDUSS".to_string());
        }

        if !stripped.contains('=') {
            return Ok(Self {
                bduss: stripped,
                source,
                ..Default::default()
            });
        }

        let mut session = Self {
            source,
            ..Default::default()
        };
        for (k, v) in parse_cookie_pairs(&stripped) {
            if k.eq_ignore_ascii_case("BDUSS") {
                session.bduss = v;
            } else if k.eq_ignore_ascii_case("STOKEN") {
                session.stoken = v;
            } else if !v.is_empty() && !EPHEMERAL_COOKIES.contains(&k.as_str()) {
                session.extra.insert(k, v);
            }
        }
        if session.bduss.is_empty() {
            return Err("未找到 BDUSS 字段，请确认复制的是 pan.baidu.com 的完整 Cookie".to_string());
        }
        Ok(session)
    }

    pub fn is_plausible(&self) -> bool {
        self.bduss.len() >= 20
    }

    /// 组装请求所需的 Cookie 头（BDUSS / STOKEN 优先覆盖同名字段）
    pub fn cookie_header(&self) -> String {
        let mut map = self.extra.clone();
        if !self.bduss.is_empty() {
            map.insert("BDUSS".to_string(), self.bduss.clone());
        }
        if !self.stoken.is_empty() {
            map.insert("STOKEN".to_string(), self.stoken.clone());
        }
        map.into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn save_encrypted(&self, path: &Path) -> anyhow::Result<()> {
        let json = serde_json::to_vec(self)?;
        let blob = protect(&json)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, blob).context("写入百度会话文件失败")?;
        std::fs::rename(&tmp, path).context("保存百度会话文件失败")?;
        Ok(())
    }

    pub fn load_encrypted(path: &Path) -> Option<Self> {
        let blob = std::fs::read(path).ok()?;
        match unprotect(&blob) {
            Ok(json) => serde_json::from_slice::<Self>(&json).ok(),
            Err(e) => {
                tracing::warn!("读取百度会话失败（可能来自其他 Windows 用户或已损坏）: {e:#}");
                None
            }
        }
    }

    pub fn delete_file(path: &Path) {
        let _ = std::fs::remove_file(path);
    }
}

/// 从 cURL / PowerShell / Request Headers 等多行文本中提取包含 BDUSS 的 Cookie 片段
fn extract_cookie_payload(raw: &str) -> Option<String> {
    for marker in ["-b '", "-b \"", "--cookie '", "--cookie \""] {
        if let Some(pos) = raw.find(marker) {
            let quote = marker.chars().last().unwrap_or('\'');
            let rest = &raw[pos + marker.len()..];
            if let Some(end) = rest.find(quote) {
                let candidate = &rest[..end];
                if candidate.to_ascii_lowercase().contains("bduss=") {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    for line in raw.lines() {
        let unescaped = line.trim().replace('^', "");
        let lower = unescaped.to_ascii_lowercase();
        if !lower.contains("bduss=") {
            continue;
        }
        if let Some(idx) = lower.find("cookie:") {
            let val = unescaped[idx + "cookie:".len()..]
                .trim()
                .trim_end_matches('\\')
                .trim()
                .trim_matches('\'')
                .trim_matches('"')
                .trim_end_matches(',');
            return Some(val.to_string());
        }
        if let Some(idx) = lower.find("bduss=") {
            let start = unescaped[..idx]
                .rfind(['\'', '"'])
                .map(|i| i + 1)
                .unwrap_or(0);
            let tail = &unescaped[start..];
            let end = tail.find(['\'', '"']).unwrap_or(tail.len());
            return Some(tail[..end].trim().to_string());
        }
    }
    None
}

fn parse_cookie_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            let key = k.trim().trim_matches('\'').trim_matches('"');
            let val = v
                .trim()
                .trim_matches('\'')
                .trim_matches('"')
                .trim_end_matches(',');
            if key.is_empty() || key.contains(' ') {
                None
            } else {
                Some((key.to_string(), val.to_string()))
            }
        })
        .collect()
}

/// 从 Cookie 头中取出指定字段值
#[cfg(test)]
pub fn cookie_value(header: &str, name: &str) -> Option<String> {
    parse_cookie_pairs(header)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

const MAGIC_DPAPI: &[u8] = b"RBDP1";
#[cfg(not(windows))]
const MAGIC_PLAIN: &[u8] = b"RBPL1";

#[cfg(windows)]
fn protect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = MAGIC_DPAPI.to_vec();
    out.extend(dpapi::protect(data)?);
    Ok(out)
}

#[cfg(windows)]
fn unprotect(blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    let Some(rest) = blob.strip_prefix(MAGIC_DPAPI) else {
        bail!("会话文件格式无法识别");
    };
    dpapi::unprotect(rest)
}

#[cfg(not(windows))]
fn protect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    tracing::warn!("当前平台不支持 DPAPI，百度会话将以明文保存在本地数据目录");
    let mut out = MAGIC_PLAIN.to_vec();
    out.extend_from_slice(data);
    Ok(out)
}

#[cfg(not(windows))]
fn unprotect(blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    if let Some(rest) = blob.strip_prefix(MAGIC_PLAIN) {
        return Ok(rest.to_vec());
    }
    if blob.starts_with(MAGIC_DPAPI) {
        bail!("该会话文件由 Windows DPAPI 加密，无法在当前平台解密");
    }
    bail!("会话文件格式无法识别");
}

#[cfg(windows)]
mod dpapi {
    use anyhow::bail;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };

    /// CRYPTPROTECT_UI_FORBIDDEN：禁止弹出任何交互提示
    const UI_FORBIDDEN: u32 = 0x1;

    pub fn protect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: 输入缓冲区在调用期间保持有效；输出缓冲区由系统分配并在拷贝后立即 LocalFree
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            bail!("DPAPI 加密失败: {}", std::io::Error::last_os_error());
        }
        Ok(take_blob(output))
    }

    pub fn unprotect(data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: 同上
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            bail!("DPAPI 解密失败: {}", std::io::Error::last_os_error());
        }
        Ok(take_blob(output))
    }

    fn take_blob(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if blob.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: pbData/cbData 由 DPAPI 成功调用返回，指向 cbData 字节的有效内存
        let bytes =
            unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec() };
        // SAFETY: 该内存由系统通过 LocalAlloc 分配，必须使用 LocalFree 释放
        unsafe {
            LocalFree(blob.pbData as _);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_full_cookie_header_and_skip_bdclnd() {
        let raw = "Cookie: BAIDUID=ABC:FG=1; BDUSS=xyz123==~abcdefghijklmnop; STOKEN=tok456; BDCLND=share_tmp";
        let s = BaiduSession::from_cookie_text(raw, SessionSource::Extension).unwrap();
        assert_eq!(s.bduss, "xyz123==~abcdefghijklmnop");
        assert_eq!(s.stoken, "tok456");
        assert_eq!(s.extra.get("BAIDUID").map(String::as_str), Some("ABC:FG=1"));
        assert!(!s.extra.contains_key("BDCLND"));
        let header = s.cookie_header();
        assert!(header.contains("BDUSS=xyz123==~abcdefghijklmnop"));
        assert!(header.contains("STOKEN=tok456"));
        assert!(!header.contains("BDCLND"));
    }

    #[test]
    fn test_parse_curl_and_raw_bduss() {
        let curl = "curl 'https://pan.baidu.com/api/list' \\\n  -H 'accept: */*' \\\n  -b 'BAIDUID=AAA; BDUSS=LongValidBdussToken1234567890; STOKEN=S9'";
        let s = BaiduSession::from_cookie_text(curl, SessionSource::Manual).unwrap();
        assert_eq!(s.bduss, "LongValidBdussToken1234567890");
        assert_eq!(s.stoken, "S9");

        let raw = BaiduSession::from_cookie_text("  rawBdussValueOnly  ", SessionSource::Manual).unwrap();
        assert_eq!(raw.bduss, "rawBdussValueOnly");
        assert!(BaiduSession::from_cookie_text("BAIDUID=1; STOKEN=2", SessionSource::Manual).is_err());
    }

    #[test]
    fn test_cookie_value_lookup() {
        assert_eq!(
            cookie_value("a=1; BDCLND=xyz%2B; b=2", "bdclnd").as_deref(),
            Some("xyz%2B")
        );
        assert!(cookie_value("a=1", "BDCLND").is_none());
    }

    #[test]
    fn test_encrypted_roundtrip() {
        let path = std::env::temp_dir().join(format!("rbit_baidu_session_{}.bin", std::process::id()));
        let s = BaiduSession {
            bduss: "B".repeat(40),
            stoken: "S".repeat(10),
            extra: BTreeMap::from([("BAIDUID".to_string(), "X:FG=1".to_string())]),
            source: SessionSource::QrCode,
        };
        s.save_encrypted(&path).unwrap();
        let raw = std::fs::read(&path).unwrap();
        // 落盘内容不得包含明文 BDUSS
        assert!(!String::from_utf8_lossy(&raw).contains(&s.bduss) || cfg!(not(windows)));
        let loaded = BaiduSession::load_encrypted(&path).unwrap();
        assert_eq!(loaded, s);
        BaiduSession::delete_file(&path);
    }
}
