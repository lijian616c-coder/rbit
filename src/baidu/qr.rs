//! 百度通行证手机扫码登录（无浏览器扩展时的备用登录方式）

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use reqwest::header::{COOKIE, LOCATION, REFERER, SET_COOKIE, USER_AGENT};

use super::api::{WEB_UA, build_url, check_errno, parse_loose_json, read_json, value_i64, value_str};
use super::session::{BaiduSession, SessionSource};

#[derive(Debug, Clone)]
pub struct QrCode {
    pub sign: String,
    pub image_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrPoll {
    Waiting,
    Scanned,
    Confirmed(String),
    Expired(String),
}

fn now_ms() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        .to_string()
}

fn client(timeout_secs: u64, follow_redirects: bool) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs));
    if !follow_redirects {
        b = b.redirect(reqwest::redirect::Policy::none());
    }
    b.build().unwrap_or_default()
}

pub async fn fetch_qr_code() -> anyhow::Result<QrCode> {
    let http = client(20, true);
    let t = now_ms();
    let resp = http
        .get(build_url(
            "https://passport.baidu.com/v2/api/getqrcode",
            &[
                ("lp", "pc"),
                ("qrloginfrom", "pc"),
                ("apiver", "v3"),
                ("tpl", "netdisk"),
                ("tt", t.as_str()),
            ],
        ))
        .header(USER_AGENT, WEB_UA)
        .header(REFERER, "https://pan.baidu.com/")
        .send()
        .await
        .context("获取二维码失败")?;
    let val = read_json(resp).await?;
    check_errno(&val, "获取二维码")?;
    let sign = value_str(&val, "sign");
    let raw_img = value_str(&val, "imgurl");
    if sign.is_empty() || raw_img.is_empty() {
        bail!("百度接口未返回有效的二维码");
    }
    let img_url = if raw_img.starts_with("http") {
        raw_img
    } else if let Some(rest) = raw_img.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        format!("https://{raw_img}")
    };
    let image_bytes = http
        .get(&img_url)
        .header(USER_AGENT, WEB_UA)
        .header(REFERER, "https://passport.baidu.com/")
        .send()
        .await
        .context("下载二维码图片失败")?
        .bytes()
        .await
        .context("读取二维码图片失败")?
        .to_vec();
    Ok(QrCode { sign, image_bytes })
}

/// 长轮询扫码状态（服务端约 30s 无事件返回 Waiting）
pub async fn poll_qr(sign: &str) -> anyhow::Result<QrPoll> {
    let http = client(40, true);
    let t = now_ms();
    let resp = match http
        .get(build_url(
            "https://passport.baidu.com/channel/unicast",
            &[
                ("channel_id", sign),
                ("tpl", "netdisk"),
                ("apiver", "v3"),
                ("tt", t.as_str()),
                ("_", t.as_str()),
            ],
        ))
        .header(USER_AGENT, WEB_UA)
        .header(REFERER, "https://pan.baidu.com/")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return Ok(QrPoll::Waiting),
        Err(e) => return Err(e).context("轮询扫码状态失败"),
    };
    let text = resp.text().await.context("读取扫码状态失败")?;
    let Some(val) = parse_loose_json(&text) else {
        return Ok(QrPoll::Waiting);
    };
    match value_i64(&val, "errno").unwrap_or(-1) {
        0 => {}
        1 => return Ok(QrPoll::Waiting),
        2 => return Ok(QrPoll::Expired("二维码已过期，请刷新".to_string())),
        _ => return Ok(QrPoll::Waiting),
    }
    let inner = parse_loose_json(&value_str(&val, "channel_v")).unwrap_or_default();
    let temp = value_str(&inner, "v");
    if !temp.is_empty() {
        return Ok(QrPoll::Confirmed(temp));
    }
    Ok(match value_i64(&inner, "status").unwrap_or(-1) {
        1 => QrPoll::Scanned,
        2 => QrPoll::Expired("手机端已取消登录，请刷新二维码".to_string()),
        _ => QrPoll::Waiting,
    })
}

/// 用扫码确认后的临时凭证换取 BDUSS，再访问网盘首页换取 STOKEN
pub async fn exchange_for_session(temp: &str) -> anyhow::Result<BaiduSession> {
    let http = client(25, false);
    let t = now_ms();
    let mut jar: BTreeMap<String, String> = BTreeMap::new();
    let login_url = build_url(
        "https://passport.baidu.com/v3/login/main/qrbdusslogin",
        &[
            ("v", t.as_str()),
            ("bduss", temp),
            ("u", "https://pan.baidu.com/disk/main"),
            ("loginVersion", "v4"),
            ("qrcode", "1"),
            ("tpl", "netdisk"),
            ("apiver", "v3"),
            ("tt", t.as_str()),
        ],
    );
    follow_collect(&http, login_url, &mut jar, 6).await?;
    if !jar.contains_key("BDUSS") {
        bail!("扫码兑换未获取到 BDUSS（可能触发了百度风控），请改用浏览器扩展同步或手动 Cookie 登录");
    }
    if let Ok(pan) = url::Url::parse("https://pan.baidu.com/disk/main") {
        let _ = follow_collect(&http, pan, &mut jar, 8).await;
    }

    let mut session = BaiduSession {
        bduss: jar.remove("BDUSS").unwrap_or_default(),
        stoken: jar.remove("STOKEN").unwrap_or_default(),
        source: SessionSource::QrCode,
        ..Default::default()
    };
    jar.remove("BDCLND");
    session.extra = jar;
    Ok(session)
}

async fn follow_collect(
    http: &reqwest::Client,
    start: url::Url,
    jar: &mut BTreeMap<String, String>,
    max_hops: usize,
) -> anyhow::Result<()> {
    let mut current = start;
    for _ in 0..max_hops {
        let mut req = http
            .get(current.clone())
            .header(USER_AGENT, WEB_UA)
            .header(REFERER, "https://pan.baidu.com/");
        if !jar.is_empty() {
            let cookie = jar
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req = req.header(COOKIE, cookie);
        }
        let resp = req.send().await.context("登录跳转请求失败")?;
        for hv in resp.headers().get_all(SET_COOKIE) {
            if let Ok(raw) = hv.to_str()
                && let Some(first) = raw.split(';').next()
                && let Some((k, v)) = first.split_once('=')
            {
                let (k, v) = (k.trim(), v.trim());
                if !k.is_empty() && !v.is_empty() && !v.eq_ignore_ascii_case("deleted") {
                    jar.insert(k.to_string(), v.to_string());
                }
            }
        }
        let next = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        if resp.status().is_success() {
            if let Ok(body) = resp.text().await
                && let Some(val) = parse_loose_json(&body)
            {
                for (key, ptr) in [("BDUSS", "/data/bduss"), ("STOKEN", "/data/stoken")] {
                    if let Some(v) = val.pointer(ptr).and_then(|v| v.as_str())
                        && !v.is_empty()
                    {
                        jar.entry(key.to_string()).or_insert_with(|| v.to_string());
                    }
                }
            }
            break;
        }
        match next.and_then(|loc| current.join(&loc).ok()) {
            Some(u) => current = u,
            None => break,
        }
    }
    Ok(())
}
