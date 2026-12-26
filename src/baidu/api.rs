//! 百度网盘网页端接口封装（使用用户自己浏览器登录态的 BDUSS / STOKEN）

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use reqwest::header::{COOKIE, REFERER, USER_AGENT};
use serde_json::Value;
use url::Url;

use super::model::{AccountInfo, QuotaInfo, RemoteEntry, SortField, normalize_remote_path, sort_entries};
use crate::http_dl::HttpRequestHeaders;

pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const APP_ID: &str = "250528";
pub const PAN_REFERER: &str = "https://pan.baidu.com/disk/main";

/// 递归展开目录时的最大文件数，防止误点超大目录
pub const MAX_RECURSIVE_FILES: usize = 20_000;

#[derive(Default)]
struct Creds {
    cookie: String,
    bdstoken: String,
}

#[derive(Clone)]
pub struct BaiduClient {
    http: reqwest::Client,
    creds: Arc<RwLock<Creds>>,
}

impl Default for BaiduClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BaiduClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(40))
            .build()
            .unwrap_or_default();
        Self {
            http,
            creds: Arc::new(RwLock::new(Creds::default())),
        }
    }

    pub fn set_cookie(&self, cookie: String) {
        if let Ok(mut g) = self.creds.write() {
            g.cookie = cookie;
            g.bdstoken.clear();
        }
    }

    pub fn clear(&self) {
        self.set_cookie(String::new());
    }

    pub fn cookie(&self) -> String {
        self.creds.read().map(|g| g.cookie.clone()).unwrap_or_default()
    }

    pub fn bdstoken(&self) -> String {
        self.creds
            .read()
            .map(|g| g.bdstoken.clone())
            .unwrap_or_default()
    }

    pub fn has_cookie(&self) -> bool {
        self.creds.read().is_ok_and(|g| !g.cookie.is_empty())
    }

    /// 带网页 UA / Referer / Cookie 的请求（`extra_cookie` 追加分享页 BDCLND 等临时 Cookie）
    pub(super) fn web_request(
        &self,
        method: reqwest::Method,
        url: Url,
        referer: &str,
        extra_cookie: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut cookie = self.cookie();
        if let Some(extra) = extra_cookie.filter(|s| !s.trim().is_empty()) {
            if !cookie.is_empty() {
                cookie.push_str("; ");
            }
            cookie.push_str(extra.trim());
        }
        let mut req = self
            .http
            .request(method, url)
            .header(USER_AGENT, WEB_UA)
            .header(REFERER, referer);
        if !cookie.is_empty() {
            req = req.header(COOKIE, cookie);
        }
        req
    }

    pub(super) async fn get_value(&self, url: Url) -> anyhow::Result<Value> {
        let resp = self
            .web_request(reqwest::Method::GET, url, PAN_REFERER, None)
            .send()
            .await
            .context("网络请求失败")?;
        read_json(resp).await
    }

    pub(super) async fn post_form_value(
        &self,
        url: Url,
        pairs: &[(&str, &str)],
        referer: &str,
        extra_cookie: Option<&str>,
    ) -> anyhow::Result<Value> {
        let resp = self
            .web_request(reqwest::Method::POST, url, referer, extra_cookie)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(form_body(pairs))
            .send()
            .await
            .context("网络请求失败")?;
        read_json(resp).await
    }

    /// 校验登录态，获取用户名 / 会员等级 / bdstoken / 容量
    pub async fn verify_and_init(&self) -> anyhow::Result<(AccountInfo, QuotaInfo)> {
        if !self.has_cookie() {
            bail!("尚未登录百度网盘");
        }
        let status = self
            .get_value(build_url(
                "https://pan.baidu.com/api/loginStatus",
                &[("clienttype", "0"), ("app_id", APP_ID), ("web", "1")],
            ))
            .await?;
        check_errno(&status, "验证登录状态")?;

        let info = status.get("login_info").cloned().unwrap_or(Value::Null);
        let mut username = value_str(&info, "username");
        let uk = value_u64(&info, "uk");
        let vip_type = value_i64(&info, "vip_type")
            .or_else(|| value_i64(&info, "vip_level"))
            .unwrap_or(0) as i32;
        let mut bdstoken = value_str(&info, "bdstoken");

        if (bdstoken.is_empty() || username.is_empty())
            && let Ok(tpl) = self
                .get_value(build_url(
                    "https://pan.baidu.com/api/gettemplatevariable",
                    &[
                        ("clienttype", "0"),
                        ("app_id", APP_ID),
                        ("web", "1"),
                        ("fields", r#"["bdstoken","username"]"#),
                    ],
                ))
                .await
            && value_i64(&tpl, "errno") == Some(0)
            && let Some(res) = tpl.get("result")
        {
            if bdstoken.is_empty() {
                bdstoken = value_str(res, "bdstoken");
            }
            if username.is_empty() {
                username = value_str(res, "username");
            }
        }

        if username.is_empty() && uk == 0 {
            bail!("登录态无效，未获取到账号信息（BDUSS 可能已过期，请在浏览器重新登录 pan.baidu.com）");
        }
        if username.is_empty() {
            username = format!("UID-{uk}");
        }
        if let Ok(mut g) = self.creds.write() {
            g.bdstoken = bdstoken;
        }
        let quota = self.get_quota().await.unwrap_or_default();
        Ok((
            AccountInfo {
                username,
                uk,
                vip_type,
            },
            quota,
        ))
    }

    pub async fn get_quota(&self) -> anyhow::Result<QuotaInfo> {
        let val = self
            .get_value(build_url(
                "https://pan.baidu.com/api/quota",
                &[
                    ("checkfree", "1"),
                    ("checkexpire", "1"),
                    ("channel", "chunlei"),
                    ("web", "1"),
                    ("app_id", APP_ID),
                    ("clienttype", "0"),
                ],
            ))
            .await?;
        check_errno(&val, "获取容量")?;
        Ok(QuotaInfo {
            total: value_u64(&val, "total"),
            used: value_u64(&val, "used"),
        })
    }

    /// 列出目录（自动分页，最多 10000 项）
    pub async fn list_dir(
        &self,
        dir: &str,
        sort: SortField,
        desc: bool,
    ) -> anyhow::Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(dir);
        let page_size = 1000usize;
        let mut all = Vec::new();
        for page in 1..=10 {
            let page_s = page.to_string();
            let num_s = page_size.to_string();
            let val = self
                .get_value(build_url(
                    "https://pan.baidu.com/api/list",
                    &[
                        ("dir", norm.as_str()),
                        ("order", sort.api_order()),
                        ("desc", if desc { "1" } else { "0" }),
                        ("page", page_s.as_str()),
                        ("num", num_s.as_str()),
                        ("web", "1"),
                        ("channel", "chunlei"),
                        ("clienttype", "0"),
                        ("app_id", APP_ID),
                    ],
                ))
                .await?;
            check_errno(&val, "列出目录")?;
            let list = val
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = list.len();
            all.extend(list.iter().map(parse_remote_entry));
            if count < page_size {
                break;
            }
        }
        sort_entries(&mut all, sort, desc);
        Ok(all)
    }

    /// 递归展开目录下全部文件，返回 `(文件, 相对于 root 的本地子目录)`
    pub async fn list_files_recursive(
        &self,
        root: &RemoteEntry,
    ) -> anyhow::Result<Vec<(RemoteEntry, String)>> {
        let mut out = Vec::new();
        let mut stack = vec![(root.path.clone(), root.name.clone())];
        while let Some((remote_dir, rel)) = stack.pop() {
            let items = self.list_dir(&remote_dir, SortField::Name, false).await?;
            for item in items {
                if item.is_dir {
                    let child_rel = format!("{rel}/{}", item.name);
                    stack.push((item.path.clone(), child_rel));
                } else {
                    out.push((item, rel.clone()));
                    if out.len() >= MAX_RECURSIVE_FILES {
                        bail!("目录内文件超过 {MAX_RECURSIVE_FILES} 个，请进入子目录分批下载");
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        Ok(out)
    }

    pub async fn search(&self, keyword: &str, dir: &str) -> anyhow::Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(dir);
        let val = self
            .get_value(build_url(
                "https://pan.baidu.com/api/search",
                &[
                    ("key", keyword),
                    ("dir", norm.as_str()),
                    ("recursion", "1"),
                    ("page", "1"),
                    ("num", "500"),
                    ("web", "1"),
                    ("channel", "chunlei"),
                    ("clienttype", "0"),
                    ("app_id", APP_ID),
                ],
            ))
            .await?;
        check_errno(&val, "搜索文件")?;
        let mut entries: Vec<RemoteEntry> = val
            .get("list")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(parse_remote_entry).collect())
            .unwrap_or_default();
        sort_entries(&mut entries, SortField::Time, true);
        Ok(entries)
    }

    /// 新建目录（已存在视为成功）
    pub async fn mkdir(&self, remote_path: &str) -> anyhow::Result<()> {
        let norm = normalize_remote_path(remote_path);
        if norm == "/" {
            return Ok(());
        }
        let token = self.bdstoken();
        let val = self
            .post_form_value(
                build_url(
                    "https://pan.baidu.com/api/create",
                    &[
                        ("a", "commit"),
                        ("channel", "chunlei"),
                        ("web", "1"),
                        ("app_id", APP_ID),
                        ("bdstoken", token.as_str()),
                        ("clienttype", "0"),
                    ],
                ),
                &[("path", norm.as_str()), ("isdir", "1"), ("block_list", "[]"), ("rtype", "0")],
                PAN_REFERER,
                None,
            )
            .await?;
        match value_i64(&val, "errno") {
            Some(0) | Some(-8) | None => Ok(()),
            Some(code) => Err(anyhow!(format_baidu_error("新建目录", code, &value_str(&val, "errmsg")))),
        }
    }

    /// 多策略解析下载直链候选：locatedownload → filemetas dlink → PCS download
    pub async fn resolve_download_urls(
        &self,
        remote_path: &str,
        fs_id: u64,
        download_ua: &str,
    ) -> anyhow::Result<Vec<String>> {
        let norm = normalize_remote_path(remote_path);
        let mut candidates: Vec<String> = Vec::new();

        let locate_url = build_url(
            "https://d.pcs.baidu.com/rest/2.0/pcs/file",
            &[
                ("method", "locatedownload"),
                ("app_id", APP_ID),
                ("ver", "4.0"),
                ("path", norm.as_str()),
            ],
        );
        let mut req = self
            .http
            .get(locate_url)
            .header(USER_AGENT, download_ua)
            .header(REFERER, PAN_REFERER);
        let cookie = self.cookie();
        if !cookie.is_empty() {
            req = req.header(COOKIE, cookie);
        }
        match req.send().await {
            Ok(resp) => match read_json(resp).await {
                Ok(val) => candidates.extend(extract_locate_urls(&val)),
                Err(e) => tracing::debug!("locatedownload 解析失败: {e:#}"),
            },
            Err(e) => tracing::debug!("locatedownload 请求失败: {e:#}"),
        }

        if fs_id > 0 {
            let fsids = format!("[{fs_id}]");
            match self
                .get_value(build_url(
                    "https://pan.baidu.com/api/filemetas",
                    &[
                        ("dlink", "1"),
                        ("blocks", "0"),
                        ("fsids", fsids.as_str()),
                        ("web", "1"),
                        ("app_id", APP_ID),
                        ("channel", "chunlei"),
                        ("clienttype", "0"),
                    ],
                ))
                .await
            {
                Ok(val) => {
                    for key in ["info", "list"] {
                        if let Some(arr) = val.get(key).and_then(Value::as_array) {
                            for item in arr {
                                let dlink = value_str(item, "dlink");
                                if !dlink.is_empty() {
                                    candidates.push(dlink);
                                }
                            }
                        }
                    }
                }
                Err(e) => tracing::debug!("filemetas 获取 dlink 失败: {e:#}"),
            }
        }

        candidates.push(
            build_url(
                "https://pcs.baidu.com/rest/2.0/pcs/file",
                &[("method", "download"), ("app_id", APP_ID), ("path", norm.as_str())],
            )
            .to_string(),
        );

        let mut seen = HashSet::new();
        candidates.retain(|u| seen.insert(u.clone()));
        if candidates.is_empty() {
            bail!("无法解析文件下载链接");
        }
        Ok(candidates)
    }

    /// 交给 RBIT HTTP 引擎下载网盘文件时使用的请求头
    pub fn download_headers(&self, download_ua: &str) -> HttpRequestHeaders {
        let cookie = self.cookie();
        HttpRequestHeaders {
            referer: Some("https://pan.baidu.com/".to_string()),
            user_agent: Some(download_ua.to_string()),
            cookie: (!cookie.is_empty()).then_some(cookie),
        }
    }
}

pub(super) async fn read_json(resp: reqwest::Response) -> anyhow::Result<Value> {
    let status = resp.status();
    let text = resp.text().await.context("读取响应失败")?;
    parse_loose_json(&text).ok_or_else(|| {
        let preview: String = text.chars().take(120).collect();
        anyhow!("百度接口返回了无法解析的内容（HTTP {status}）：{preview}")
    })
}

pub fn build_url(base: &str, params: &[(&str, &str)]) -> Url {
    Url::parse_with_params(base, params).unwrap_or_else(|_| Url::parse(base).expect("static url"))
}

pub fn form_body(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

/// 兼容普通 JSON 与 JSONP `callback({...})`
pub fn parse_loose_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start)
        .then(|| serde_json::from_str::<Value>(&trimmed[start..=end]).ok())
        .flatten()
}

pub fn check_errno(val: &Value, action: &str) -> anyhow::Result<()> {
    if let Some(code) = value_i64(val, "errno")
        && code != 0
    {
        let msg = value_str(val, "errmsg");
        let msg = if msg.is_empty() { value_str(val, "show_msg") } else { msg };
        bail!(format_baidu_error(action, code, &msg));
    }
    if let Some(code) = value_i64(val, "error_code")
        && code != 0
    {
        bail!(format_baidu_error(action, code, &value_str(val, "error_msg")));
    }
    Ok(())
}

pub fn format_baidu_error(action: &str, code: i64, errmsg: &str) -> String {
    let hint = match code {
        -6 | 111 | 31045 => "登录状态已失效，请在浏览器重新登录 pan.baidu.com（装有扩展会自动同步）",
        -7 => "文件名不合法或分享已失效",
        -8 => "目标位置已存在同名文件",
        -9 => "提取码错误或文件不存在",
        -10 => "网盘剩余空间不足",
        -12 => "提取码错误",
        -62 => "需要输入验证码，请先在浏览器打开该分享页手动输入一次提取码",
        -33 => "超出转存文件数量上限（非会员单次最多 500 个）",
        -30 | 4 => "目标目录中已存在同名文件",
        2 => "请求参数错误或需要验证",
        12 => "批量操作部分失败（可能有同名文件或超出数量限制）",
        105 => "分享链接格式错误",
        115 | 145 => "该分享已失效或被取消",
        31034 => "请求过于频繁，触发风控，请稍后再试",
        31326 => "下载请求被风控拦截，可在设置中切换下载 UA 或降低线程数",
        _ => "",
    };
    if !hint.is_empty() {
        format!("{action}失败 ({code})：{hint}")
    } else if !errmsg.is_empty() {
        format!("{action}失败 ({code})：{errmsg}")
    } else {
        format!("{action}失败，错误码 {code}")
    }
}

pub fn value_str(val: &Value, key: &str) -> String {
    match val.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn value_i64(val: &Value, key: &str) -> Option<i64> {
    match val.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn value_u64(val: &Value, key: &str) -> u64 {
    match val.get(key) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

pub fn parse_remote_entry(item: &Value) -> RemoteEntry {
    let path = value_str(item, "path");
    let mut name = value_str(item, "server_filename");
    if name.is_empty() {
        name = path.rsplit('/').next().unwrap_or("").to_string();
    }
    RemoteEntry {
        fs_id: value_u64(item, "fs_id"),
        path,
        name,
        size: value_u64(item, "size"),
        is_dir: value_i64(item, "isdir").unwrap_or(0) != 0,
        mtime: value_i64(item, "server_mtime")
            .or_else(|| value_i64(item, "local_mtime"))
            .unwrap_or(0),
        category: value_i64(item, "category").unwrap_or(6) as i32,
    }
}

/// 兼容 `locatedownload` 的 `urls[].url` 与 `server[] + path` 两种返回格式（https 优先）
pub fn extract_locate_urls(val: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(arr) = val.get("urls").and_then(Value::as_array) {
        for item in arr {
            let u = value_str(item, "url");
            if !u.is_empty() {
                urls.push(u);
            }
        }
    }
    let path = value_str(val, "path");
    if !path.is_empty()
        && let Some(servers) = val.get("server").and_then(Value::as_array)
    {
        for host in servers.iter().filter_map(Value::as_str) {
            let host = host.trim();
            if host.is_empty() {
                continue;
            }
            let url = if host.starts_with("http://") || host.starts_with("https://") {
                format!("{host}{path}")
            } else {
                format!("https://{host}{path}")
            };
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    urls.sort_by_key(|u| if u.starts_with("https://") { 0 } else { 1 });
    urls
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_extract_locate_urls_both_formats() {
        let v1 = json!({"urls": [{"url": "http://d1.example.com/f"}, {"url": "https://d2.example.com/f"}]});
        let u1 = extract_locate_urls(&v1);
        assert_eq!(u1.len(), 2);
        assert!(u1[0].starts_with("https://"));

        let v2 = json!({"server": ["119.1.2.3", "d.pcs.baidu.com"], "path": "/file/abc?sign=1"});
        let u2 = extract_locate_urls(&v2);
        assert_eq!(u2[0], "https://119.1.2.3/file/abc?sign=1");
    }

    #[test]
    fn test_parse_remote_entry_mixed_types() {
        let raw = json!({"fs_id": "99887766", "path": "/视频/demo.mp4", "server_filename": "demo.mp4",
            "size": 1048576, "isdir": 0, "server_mtime": 1735000000, "category": 1});
        let e = parse_remote_entry(&raw);
        assert_eq!(e.fs_id, 99887766);
        assert_eq!(e.name, "demo.mp4");
        assert!(!e.is_dir);
    }

    #[test]
    fn test_parse_loose_json_jsonp_and_errno_hint() {
        let v = parse_loose_json(r#"cb({"errno":-6})"#).unwrap();
        let err = check_errno(&v, "列出目录").unwrap_err().to_string();
        assert!(err.contains("-6"));
        assert!(err.contains("重新登录"));
        assert!(check_errno(&json!({"errno": 0}), "x").is_ok());
    }

    #[test]
    fn test_form_body_encoding() {
        assert_eq!(
            form_body(&[("path", "/清流 转存"), ("a", "1")]),
            "path=%2F%E6%B8%85%E6%B5%81+%E8%BD%AC%E5%AD%98&a=1"
        );
    }
}
