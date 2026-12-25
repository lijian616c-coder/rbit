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

/// 异步从远程订阅源拉取公共 Tracker 列表（按顺序尝试，命中首个有效源即返回，失败降级本地缓存）
pub async fn fetch_public_trackers(
    client: &reqwest::Client,
    urls: &[String],
    cache_path: &Path,
) -> TrackerSyncResult {
    let mut errors = Vec::new();

    for url in urls {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            continue;
        }
        tracing::info!("尝试拉取公共 Tracker 列表: {trimmed}");
        let req = client
            .get(trimmed)
            .timeout(Duration::from_secs(10))
            .header(reqwest::header::USER_AGENT, "rbit/0.1.0");

        match req.send().await {
            Ok(resp) if resp.status().is_success() => match resp.text().await {
                Ok(body) => {
                    let parsed = parse_tracker_lines(&body);
                    if !parsed.is_empty() {
                        save_tracker_cache(cache_path, &parsed);
                        tracing::info!(
                            "成功从 {trimmed} 拉取 {} 条公共 Tracker",
                            parsed.len()
                        );
                        return TrackerSyncResult {
                            trackers: parsed,
                            source: trimmed.to_string(),
                            from_remote: true,
                        };
                    }
                    errors.push(format!("{trimmed}: 返回内容中无有效 Tracker"));
                }
                Err(e) => errors.push(format!("{trimmed}: 读取响应失败 ({e})")),
            },
            Ok(resp) => {
                errors.push(format!("{trimmed}: HTTP {}", resp.status()));
            }
            Err(e) => {
                errors.push(format!("{trimmed}: 请求失败 ({e})"));
            }
        }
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
}
