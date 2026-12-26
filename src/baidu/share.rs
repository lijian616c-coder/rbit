//! 百度网盘分享链接：解析 / 提取码校验 / 列表 / 转存到自己的网盘

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use reqwest::header::SET_COOKIE;
use serde_json::Value;

use super::api::{
    APP_ID, BaiduClient, build_url, check_errno, form_body, format_baidu_error, parse_loose_json,
    parse_remote_entry, read_json, value_i64, value_str, value_u64,
};
use super::model::{RemoteEntry, SortField, normalize_remote_path, sort_entries};
use crate::http_dl::percent_decode_utf8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareLink {
    /// 短链标识（去掉 `/s/1xxx` 开头的 `1`）
    pub surl: String,
    pub pwd: Option<String>,
}

impl ShareLink {
    #[cfg(test)]
    pub fn shorturl(&self) -> String {
        format!("1{}", self.surl)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ShareSession {
    pub surl: String,
    pub shareid: u64,
    pub uk: u64,
    pub title: String,
    /// 提取码校验凭证（BDCLND Cookie 原值，可能为百分号编码）
    pub bdclnd: String,
}

impl ShareSession {
    pub fn referer(&self) -> String {
        format!("https://pan.baidu.com/s/1{}", self.surl)
    }

    fn extra_cookie(&self) -> Option<String> {
        (!self.bdclnd.is_empty()).then(|| format!("BDCLND={}", self.bdclnd))
    }

    fn sekey(&self) -> String {
        percent_decode_utf8(&self.bdclnd)
    }
}

/// 判断文本是否像百度网盘分享链接
pub fn is_baidu_share_url(text: &str) -> bool {
    parse_share_text(text).is_some()
}

/// 兼容 `https://pan.baidu.com/s/1AbC?pwd=x9y8`、`share/init?surl=AbC`、「链接: … 提取码: x9y8」整段文本
pub fn parse_share_text(text: &str) -> Option<ShareLink> {
    let lower = text.to_ascii_lowercase();
    let surl = if let Some(pos) = lower.find("pan.baidu.com/s/") {
        let token = take_token(&text[pos + "pan.baidu.com/s/".len()..]);
        let token = token.strip_prefix('1').unwrap_or(&token).to_string();
        (!token.is_empty()).then_some(token)?
    } else if lower.contains("pan.baidu.com/share/init")
        && let Some(pos) = lower.find("surl=")
    {
        let token = take_token(&text[pos + "surl=".len()..]);
        (!token.is_empty()).then_some(token)?
    } else {
        return None;
    };

    let pwd = find_pwd(text);
    Some(ShareLink { surl, pwd })
}

fn take_token(s: &str) -> String {
    s.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn find_pwd(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find("pwd=") {
        let code: String = text[pos + 4..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if code.len() == 4 {
            return Some(code);
        }
    }
    for marker in ["提取码", "密码", "访问码"] {
        if let Some(pos) = text.find(marker) {
            let rest = &text[pos + marker.len()..];
            let code: String = rest
                .chars()
                .skip_while(|c| matches!(c, ':' | '：' | ' ' | '\t' | '=' | '为' | '是'))
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if code.len() == 4 {
                return Some(code);
            }
        }
    }
    None
}

fn now_ms() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        .to_string()
}

impl BaiduClient {
    /// 校验提取码（若已带浏览器中的 BDCLND 则直接复用）并列出分享根目录
    pub async fn share_open(
        &self,
        link: &ShareLink,
        bdclnd_hint: Option<String>,
    ) -> anyhow::Result<(ShareSession, Vec<RemoteEntry>)> {
        let mut session = ShareSession {
            surl: link.surl.clone(),
            bdclnd: bdclnd_hint.unwrap_or_default(),
            ..Default::default()
        };

        if session.bdclnd.is_empty()
            && let Some(pwd) = link.pwd.as_deref().filter(|p| !p.trim().is_empty())
        {
            session.bdclnd = self.share_verify(&link.surl, pwd.trim()).await?;
        }

        match self.share_list_root(&mut session).await {
            Ok(list) => Ok((session, list)),
            Err(e) if !session.bdclnd.is_empty() && link.pwd.is_some() => {
                // 浏览器带来的 BDCLND 可能已过期：改用提取码重新校验一次
                tracing::info!("复用 BDCLND 列表失败，改用提取码重新校验: {e:#}");
                session.bdclnd = self
                    .share_verify(&link.surl, link.pwd.as_deref().unwrap_or_default())
                    .await?;
                let list = self.share_list_root(&mut session).await?;
                Ok((session, list))
            }
            Err(e) => Err(e),
        }
    }

    async fn share_verify(&self, surl: &str, pwd: &str) -> anyhow::Result<String> {
        let token = self.bdstoken();
        let t = now_ms();
        let url = build_url(
            "https://pan.baidu.com/share/verify",
            &[
                ("surl", surl),
                ("t", t.as_str()),
                ("channel", "chunlei"),
                ("web", "1"),
                ("app_id", APP_ID),
                ("bdstoken", token.as_str()),
                ("clienttype", "0"),
            ],
        );
        let referer = format!("https://pan.baidu.com/share/init?surl={surl}");
        let resp = self
            .web_request(reqwest::Method::POST, url, &referer, None)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(form_body(&[("pwd", pwd), ("vcode", ""), ("vcode_str", "")]))
            .send()
            .await
            .context("提交提取码失败")?;

        let mut from_cookie = String::new();
        for hv in resp.headers().get_all(SET_COOKIE) {
            if let Ok(raw) = hv.to_str()
                && let Some(first) = raw.split(';').next()
                && let Some((k, v)) = first.split_once('=')
                && k.trim() == "BDCLND"
                && !v.trim().is_empty()
            {
                from_cookie = v.trim().to_string();
            }
        }
        let val = read_json(resp).await?;
        check_errno(&val, "校验提取码")?;
        let randsk = value_str(&val, "randsk");
        let bdclnd = if !randsk.is_empty() { randsk } else { from_cookie };
        if bdclnd.is_empty() {
            bail!("提取码校验成功但未返回访问凭证，请稍后重试");
        }
        Ok(bdclnd)
    }

    async fn share_list_root(&self, session: &mut ShareSession) -> anyhow::Result<Vec<RemoteEntry>> {
        let val = self
            .share_get(
                session,
                &[
                    ("shorturl", session.surl.as_str()),
                    ("root", "1"),
                    ("page", "1"),
                    ("num", "1000"),
                    ("order", "name"),
                    ("desc", "0"),
                ],
            )
            .await?;
        check_errno(&val, "打开分享")?;

        session.shareid = first_u64(&val, &["share_id", "shareid"]);
        session.uk = first_u64(&val, &["uk", "share_uk"]);
        session.title = value_str(&val, "title");

        if session.shareid == 0 || session.uk == 0 {
            self.fill_share_ids(session).await;
        }
        if session.shareid == 0 || session.uk == 0 {
            bail!("未能获取分享 ID（分享可能已失效，或需要先在浏览器打开该分享页）");
        }

        let mut list = parse_list(&val);
        if session.title.is_empty() {
            session.title = list
                .first()
                .map(|e| e.name.clone())
                .unwrap_or_else(|| format!("分享 {}", session.surl));
        }
        sort_entries(&mut list, SortField::Name, false);
        Ok(list)
    }

    /// 列出分享内子目录
    pub async fn share_list_dir(
        &self,
        session: &ShareSession,
        dir: &str,
    ) -> anyhow::Result<Vec<RemoteEntry>> {
        let shareid = session.shareid.to_string();
        let uk = session.uk.to_string();
        let mut all = Vec::new();
        for page in 1..=10 {
            let page_s = page.to_string();
            let val = self
                .share_get(
                    session,
                    &[
                        ("uk", uk.as_str()),
                        ("shareid", shareid.as_str()),
                        ("shorturl", session.surl.as_str()),
                        ("dir", dir),
                        ("page", page_s.as_str()),
                        ("num", "1000"),
                        ("order", "name"),
                        ("desc", "0"),
                    ],
                )
                .await?;
            check_errno(&val, "列出分享目录")?;
            let list = parse_list(&val);
            let count = list.len();
            all.extend(list);
            if count < 1000 {
                break;
            }
        }
        sort_entries(&mut all, SortField::Name, false);
        Ok(all)
    }

    /// 转存到自己网盘的 `dest_dir`，返回转存后的云端路径（接口返回时）
    pub async fn share_transfer(
        &self,
        session: &ShareSession,
        fs_ids: &[u64],
        dest_dir: &str,
    ) -> anyhow::Result<Vec<String>> {
        if fs_ids.is_empty() {
            bail!("请先勾选要转存的文件");
        }
        if self.bdstoken().is_empty() {
            bail!("请先登录百度网盘账号后再转存");
        }
        let dest = normalize_remote_path(dest_dir);
        self.mkdir(&dest).await?;

        let token = self.bdstoken();
        let shareid = session.shareid.to_string();
        let uk = session.uk.to_string();
        let sekey = session.sekey();
        let url = build_url(
            "https://pan.baidu.com/share/transfer",
            &[
                ("shareid", shareid.as_str()),
                ("from", uk.as_str()),
                ("sekey", sekey.as_str()),
                ("ondup", "newcopy"),
                ("async", "1"),
                ("channel", "chunlei"),
                ("web", "1"),
                ("app_id", APP_ID),
                ("bdstoken", token.as_str()),
                ("clienttype", "0"),
            ],
        );
        let fsidlist = format!(
            "[{}]",
            fs_ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
        );
        let extra = session.extra_cookie();
        let val = self
            .post_form_value(
                url,
                &[("fsidlist", fsidlist.as_str()), ("path", dest.as_str())],
                &session.referer(),
                extra.as_deref(),
            )
            .await?;

        let errno = value_i64(&val, "errno").unwrap_or(0);
        if errno != 0 {
            // 批量部分失败时取第一条明细错误码给出更准确的提示
            let detail = val
                .get("info")
                .and_then(Value::as_array)
                .and_then(|arr| arr.iter().find_map(|i| value_i64(i, "errno").filter(|c| *c != 0)));
            let code = detail.unwrap_or(errno);
            return Err(anyhow!(format_baidu_error(
                "转存",
                code,
                &value_str(&val, "show_msg")
            )));
        }

        let mut to_paths = Vec::new();
        if let Some(arr) = val
            .pointer("/extra/list")
            .and_then(Value::as_array)
        {
            for item in arr {
                let to = value_str(item, "to");
                if !to.is_empty() {
                    to_paths.push(to);
                }
            }
        }
        Ok(to_paths)
    }

    async fn share_get(&self, session: &ShareSession, params: &[(&str, &str)]) -> anyhow::Result<Value> {
        let mut all: Vec<(&str, &str)> = params.to_vec();
        all.extend_from_slice(&[
            ("web", "1"),
            ("app_id", APP_ID),
            ("channel", "chunlei"),
            ("clienttype", "0"),
        ]);
        let url = build_url("https://pan.baidu.com/share/list", &all);
        let extra = session.extra_cookie();
        let resp = self
            .web_request(reqwest::Method::GET, url, &session.referer(), extra.as_deref())
            .send()
            .await
            .context("请求分享列表失败")?;
        read_json(resp).await
    }

    /// 兜底获取 shareid / uk：先查 shorturlinfo，再解析分享页 HTML
    async fn fill_share_ids(&self, session: &mut ShareSession) {
        let shorturl = format!("1{}", session.surl);
        let extra = session.extra_cookie();
        let info_url = build_url(
            "https://pan.baidu.com/api/shorturlinfo",
            &[
                ("web", "1"),
                ("app_id", APP_ID),
                ("clienttype", "0"),
                ("shorturl", shorturl.as_str()),
                ("root", "1"),
            ],
        );
        if let Ok(resp) = self
            .web_request(reqwest::Method::GET, info_url, &session.referer(), extra.as_deref())
            .send()
            .await
            && let Ok(val) = read_json(resp).await
        {
            if session.shareid == 0 {
                session.shareid = first_u64(&val, &["shareid", "share_id"]);
            }
            if session.uk == 0 {
                session.uk = first_u64(&val, &["share_uk", "uk"]);
            }
            if session.title.is_empty() {
                session.title = value_str(&val, "title");
            }
        }
        if session.shareid != 0 && session.uk != 0 {
            return;
        }

        let page_url = match url::Url::parse(&session.referer()) {
            Ok(u) => u,
            Err(_) => return,
        };
        if let Ok(resp) = self
            .web_request(reqwest::Method::GET, page_url, "https://pan.baidu.com/", extra.as_deref())
            .send()
            .await
            && let Ok(html) = resp.text().await
        {
            if session.shareid == 0 {
                session.shareid = scan_number_after(&html, &["\"shareid\":", "\"share_id\":"]);
            }
            if session.uk == 0 {
                session.uk = scan_number_after(&html, &["\"share_uk\":", "\"uk\":"]);
            }
            if session.title.is_empty()
                && let Some(v) = scan_locals_json(&html)
            {
                session.title = value_str(&v, "title");
            }
        }
    }
}

fn parse_list(val: &Value) -> Vec<RemoteEntry> {
    val.get("list")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(parse_remote_entry).collect())
        .unwrap_or_default()
}

fn first_u64(val: &Value, keys: &[&str]) -> u64 {
    keys.iter().map(|k| value_u64(val, k)).find(|v| *v > 0).unwrap_or(0)
}

/// 在 HTML 中查找 `"key":123` 或 `"key":"123"` 形式的数字
fn scan_number_after(html: &str, markers: &[&str]) -> u64 {
    for marker in markers {
        let mut search_from = 0usize;
        while let Some(rel) = html[search_from..].find(marker) {
            let start = search_from + rel + marker.len();
            let digits: String = html[start..]
                .chars()
                .skip_while(|c| *c == '"' || *c == ' ')
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<u64>()
                && n > 0
            {
                return n;
            }
            search_from = start;
        }
    }
    0
}

fn scan_locals_json(html: &str) -> Option<Value> {
    let pos = html.find("locals.mset(")?;
    let rest = &html[pos + "locals.mset(".len()..];
    let end = rest.find(");")?;
    parse_loose_json(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_share_text_variants() {
        let a = parse_share_text("https://pan.baidu.com/s/1AbC-dEf_9?pwd=x9y8").unwrap();
        assert_eq!(a.surl, "AbC-dEf_9");
        assert_eq!(a.pwd.as_deref(), Some("x9y8"));
        assert_eq!(a.shorturl(), "1AbC-dEf_9");

        let b = parse_share_text("https://pan.baidu.com/share/init?surl=QwErTy").unwrap();
        assert_eq!(b.surl, "QwErTy");
        assert!(b.pwd.is_none());

        let c = parse_share_text("链接: https://pan.baidu.com/s/1ZZZzzz 提取码: ab12 复制这段内容后打开百度网盘手机App").unwrap();
        assert_eq!(c.surl, "ZZZzzz");
        assert_eq!(c.pwd.as_deref(), Some("ab12"));

        assert!(parse_share_text("https://example.com/s/1abc").is_none());
        assert!(is_baidu_share_url("pan.baidu.com/s/1abc"));
    }

    #[test]
    fn test_scan_ids_from_html() {
        let html = r#"<script>locals.mset({"shareid":123456,"share_uk":"987654321","title":"资料合集"});</script>"#;
        assert_eq!(scan_number_after(html, &["\"shareid\":"]), 123456);
        assert_eq!(scan_number_after(html, &["\"share_uk\":"]), 987654321);
        let v = scan_locals_json(html).unwrap();
        assert_eq!(value_str(&v, "title"), "资料合集");
    }

    #[test]
    fn test_sekey_is_percent_decoded() {
        let s = ShareSession {
            bdclnd: "abc%2Bdef%3D".to_string(),
            ..Default::default()
        };
        assert_eq!(s.sekey(), "abc+def=");
        assert_eq!(s.extra_cookie().as_deref(), Some("BDCLND=abc%2Bdef%3D"));
    }
}
