use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use url::Url;

/// 内置保底公共 Tracker（离线或远程源全挂时兜底）
pub const BUILTIN_FALLBACK_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.tiny-vps.com:6969/announce",
    "udp://tracker.dler.org:6969/announce",
    "https://tracker.tamersunion.org:443/announce",
    "http://tracker.gbitt.info:80/announce",
    "udp://p4p.arenabg.com:1337/announce",
    "udp://tracker.moeking.me:6969/announce",
    "udp://opentracker.io:6969/announce",
    "udp://tracker.filemail.com:6969/announce",
];

#[derive(Debug, Clone)]
pub struct TrackerSyncResult {
    pub trackers: Vec<String>,
    pub source: String,
    pub from_remote: bool,
}

/// 校验并解析文本中的 Tracker 列表（每行一个，自动去重并过滤非法 URL）
pub fn parse_tracker_lines(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Ok(parsed) = Url::parse(trimmed) {
            let scheme = parsed.scheme();
            if matches!(scheme, "http" | "https" | "udp" | "ws" | "wss") {
                let normalized = parsed.to_string();
                if seen.insert(normalized.clone()) {
                    out.push(normalized);
                }
            }
        }
    }
    out
}

/// 读取本地缓存的公共 Tracker，若不存在或为空则回退内置保底列表
pub fn load_cached_or_fallback(cache_path: &Path) -> Vec<String> {
    if let Ok(content) = std::fs::read_to_string(cache_path) {
        let parsed = parse_tracker_lines(&content);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    BUILTIN_FALLBACK_TRACKERS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// 保存公共 Tracker 列表到本地缓存文件
pub fn save_tracker_cache(cache_path: &Path, trackers: &[String]) {
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let content = trackers.join("\n");
    if let Err(e) = std::fs::write(cache_path, content) {
        tracing::warn!("保存 Tracker 缓存失败: {e:#}");
    }
}

/// 合并公共 Tracker 与用户自定义 Tracker（去重）
pub fn merge_trackers(public: &[String], custom: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in custom.iter().chain(public.iter()) {
        for valid in parse_tracker_lines(item) {
            if seen.insert(valid.clone()) {
                out.push(valid);
            }
        }
    }
    out
}

/// 将字符串列表转换为 `HashSet<url::Url>` 供 `SessionOptions` 使用
pub fn to_url_set(trackers: &[String]) -> HashSet<Url> {
    trackers
        .iter()
        .filter_map(|s| Url::parse(s).ok())
        .collect()
}

/// 异步并发拉取所有远程订阅源并合并去重（按订阅顺序保留优先级，部分失败不影响其他源，全部失败降级本地缓存）
pub async fn fetch_public_trackers(
    client: &reqwest::Client,
    urls: &[String],
    cache_path: &Path,
) -> TrackerSyncResult {
    let clean_urls: Vec<String> = urls
        .iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();

    if clean_urls.is_empty() {
        let fallback = load_cached_or_fallback(cache_path);
        return TrackerSyncResult {
            trackers: fallback,
            source: "本地缓存 / 内置兜底".to_string(),
            from_remote: false,
        };
    }

    let total_sources = clean_urls.len();
    let mut join_set = tokio::task::JoinSet::new();

    for (idx, url) in clean_urls.into_iter().enumerate() {
        let c = client.clone();
        join_set.spawn(async move {
            tracing::info!("尝试拉取公共 Tracker 列表: {url}");
            let req = c
                .get(&url)
                .timeout(Duration::from_secs(12))
                .header(reqwest::header::USER_AGENT, "rbit/0.1.0");

            match req.send().await {
                Ok(resp) if resp.status().is_success() => match resp.text().await {
                    Ok(body) => {
                        let parsed = parse_tracker_lines(&body);
                        if !parsed.is_empty() {
                            tracing::info!("成功从 {url} 拉取 {} 条公共 Tracker", parsed.len());
                            (idx, url, Ok(parsed))
                        } else {
                            (idx, url, Err("返回内容中无有效 Tracker".to_string()))
                        }
                    }
                    Err(e) => (idx, url, Err(format!("读取响应失败 ({e})"))),
                },
                Ok(resp) => (idx, url, Err(format!("HTTP {}", resp.status()))),
                Err(e) => (idx, url, Err(format!("请求失败 ({e})"))),
            }
        });
    }

    let mut per_source: Vec<(usize, String, Result<Vec<String>, String>)> =
        Vec::with_capacity(total_sources);
    while let Some(joined) = join_set.join_next().await {
        if let Ok(item) = joined {
            per_source.push(item);
        }
    }
    // 按用户配置的订阅源顺序稳定合并，保证高优先级源排在前面
    per_source.sort_by_key(|(idx, _, _)| *idx);

    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    let mut succeeded = 0usize;
    let mut errors = Vec::new();

    for (_, url, res) in per_source {
        match res {
            Ok(list) => {
                succeeded += 1;
                for tr in list {
                    if seen.insert(tr.clone()) {
                        merged.push(tr);
                    }
                }
            }
            Err(err) => {
                errors.push(format!("{url}: {err}"));
            }
        }
    }

    if !merged.is_empty() {
        save_tracker_cache(cache_path, &merged);
        tracing::info!(
            "公共 Tracker 聚合完成：命中 {succeeded}/{total_sources} 个源，去重后共 {} 条",
            merged.len()
        );
        return TrackerSyncResult {
            trackers: merged,
            source: format!("{succeeded}/{total_sources} 个订阅源聚合"),
            from_remote: true,
        };
    }

    tracing::warn!("远程公共 Tracker 拉取全部失败: {}", errors.join("; "));
    let fallback = load_cached_or_fallback(cache_path);
    TrackerSyncResult {
        trackers: fallback,
        source: "本地缓存 / 内置兜底".to_string(),
        from_remote: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_tracker_lines_dedup_and_filter() {
        let raw = r#"
# comment line
udp://tracker.opentrackr.org:1337/announce

https://tracker.tamersunion.org:443/announce
udp://tracker.opentrackr.org:1337/announce
ftp://invalid.scheme/announce
not a url
"#;
        let parsed = parse_tracker_lines(raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], "udp://tracker.opentrackr.org:1337/announce");
        assert_eq!(parsed[1], "https://tracker.tamersunion.org/announce");
    }

    #[test]
    fn test_merge_trackers_custom_first_and_dedup() {
        let public = vec![
            "udp://a.example:80/announce".to_string(),
            "udp://b.example:80/announce".to_string(),
        ];
        let custom = vec![
            "udp://b.example:80/announce".to_string(),
            "https://custom.example/announce".to_string(),
        ];
        let merged = merge_trackers(&public, &custom);
        assert_eq!(
            merged,
            vec![
                "udp://b.example:80/announce",
                "https://custom.example/announce",
                "udp://a.example:80/announce",
            ]
        );
    }

    #[tokio::test]
    async fn test_fetch_public_trackers_merges_multiple_sources_concurrently() {
        use axum::{Router, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/s1.txt",
                get(|| async {
                    "udp://t1.example:1337/announce\nudp://shared.example:6969/announce\n"
                }),
            )
            .route(
                "/s2.txt",
                get(|| async {
                    "udp://shared.example:6969/announce\nhttps://t2.example/announce\n"
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cache = std::env::temp_dir().join("rbit_test_multi_tracker_cache.txt");
        let _ = std::fs::remove_file(&cache);

        let urls = vec![
            format!("http://{addr}/s1.txt"),
            format!("http://{addr}/missing_404.txt"),
            format!("http://{addr}/s2.txt"),
        ];

        let res = fetch_public_trackers(&client, &urls, &cache).await;
        assert!(res.from_remote);
        assert_eq!(res.source, "2/3 个订阅源聚合");
        assert_eq!(
            res.trackers,
            vec![
                "udp://t1.example:1337/announce",
                "udp://shared.example:6969/announce",
                "https://t2.example/announce",
            ]
        );

        let _ = std::fs::remove_file(&cache);
        srv.abort();
    }
}
