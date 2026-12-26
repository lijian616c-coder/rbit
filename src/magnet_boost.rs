use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use librqbit_core::hash_id::Id20;
use librqbit_core::magnet::Magnet;
use librqbit_core::torrent_metainfo::torrent_from_bytes;
use rand::Rng;
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::Semaphore;
use url::Url;

/// 6 个全球高存活 DHT 引导节点（比 librqbit 默认的 2 个更快完成冷启动与找节点）
pub const DHT_BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "router.utorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "dht.aelitis.com:6881",
    "dht.anacrolix.link:42069",
];

/// 公开 .torrent 元数据缓存镜像模板（仅接受本地校验 SHA-1 与目标 info_hash 完全一致的字节）
const TORRENT_CACHE_TEMPLATES: &[&str] = &["https://itorrents.org/torrent/{HASH_UPPER}.torrent"];

/// 下载缓存 .torrent 的体积上限（16 MiB，足以覆盖绝大多数大合集种子并防止恶意大包）
const MAX_CACHED_TORRENT_BYTES: usize = 16 * 1024 * 1024;
/// 预汇报单次向 Tracker 声明的剩余字节数（> 0，避免 librqbit 解析期误报 left=0 导致被当作 Seeder 过滤）
const LEECHER_ANNOUNCE_LEFT_BYTES: u64 = 100 * 1024 * 1024;
const UDP_CONNECT_MAGIC: u64 = 0x41727101980;
const UDP_ACTION_CONNECT: u32 = 0;
const UDP_ACTION_ANNOUNCE: u32 = 1;
const UDP_EVENT_STARTED: u32 = 2;

pub fn dht_bootstrap_addrs() -> Vec<String> {
    DHT_BOOTSTRAP_NODES.iter().map(|s| (*s).to_string()).collect()
}

/// 规范化用户填写的 BT SOCKS5 代理地址（兼容简写 `127.0.0.1:10808` -> `socks5h://127.0.0.1:10808`）
pub fn normalize_bt_socks_proxy(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("代理地址不能为空");
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("socks5h://{trimmed}")
    };
    let parsed = Url::parse(&normalized).with_context(|| format!("无效的代理地址: {trimmed}"))?;
    match parsed.scheme() {
        "socks5" | "socks5h" => {}
        other => bail!("BT 代理仅支持 socks5:// 或 socks5h:// 协议（当前为 {other}://）"),
    }
    if parsed.host_str().is_none() || parsed.port().is_none() {
        bail!("代理地址必须包含主机与端口（例如 socks5h://127.0.0.1:10808）");
    }
    Ok(normalized)
}

#[derive(Debug, Clone)]
pub struct ParsedMagnetTarget {
    pub info_hash: Id20,
    pub magnet_trackers: Vec<String>,
    pub select_only: Option<Vec<usize>>,
}

/// 解析磁力链接或 40 位裸 InfoHash，提取 BTv1 哈希、自带 Tracker 与单文件筛选
pub fn parse_magnet_target(raw: &str) -> Option<ParsedMagnetTarget> {
    let magnet = Magnet::parse(raw.trim()).ok()?;
    let info_hash = magnet.as_id20()?;
    let select_only = magnet.get_select_only();
    Some(ParsedMagnetTarget {
        info_hash,
        magnet_trackers: magnet.trackers,
        select_only,
    })
}

#[derive(Debug, Clone)]
pub struct CachedTorrentHit {
    pub bytes: Vec<u8>,
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct PeerDiscoverySummary {
    pub peers: Vec<SocketAddr>,
    pub max_seeders: u32,
    pub responded_trackers: usize,
}

#[derive(Debug)]
pub enum MagnetBoostOutcome {
    /// 命中公共 .torrent 缓存并通过本地 SHA-1 哈希强校验，可直接跳过磁力解析秒开任务
    CachedTorrent {
        bytes: Vec<u8>,
        source: String,
        peers: Vec<SocketAddr>,
    },
    /// 未命中缓存，但通过 Leecher 模式（left > 0）向多路 UDP/HTTP Tracker 预拉取到了做种/下载节点
    DiscoveredPeers(PeerDiscoverySummary),
}

/// 并发执行：
/// 1) HTTPS 公开 .torrent 缓存秒拉（如启用，自动走系统代理并严格校验 SHA-1 == info_hash）
/// 2) Leecher 模式（left > 0）UDP + HTTP/HTTPS Tracker 并发预汇报（绕过 librqbit 解析期 left=0 被过滤做种者的缺陷）
pub async fn boost_magnet_resolution(
    client: &reqwest::Client,
    target: &ParsedMagnetTarget,
    extra_trackers: &[String],
    announce_port: u16,
    ipv4_only: bool,
    enable_torrent_cache: bool,
) -> MagnetBoostOutcome {
    let started = Instant::now();
    let pool = Arc::new(Mutex::new(SharedPeerPool::default()));

    let selected_trackers = select_boost_trackers(&target.magnet_trackers, extra_trackers);
    let port = if announce_port == 0 { 6881 } else { announce_port };

    // 通道 B：Leecher 模式预汇报（持续往共享 pool 里写入真实 Seeder/Peer 地址）
    let pool_b = pool.clone();
    let client_b = client.clone();
    let hash = target.info_hash;
    let announce_task = tokio::spawn(async move {
        run_leecher_pre_announces(client_b, hash, selected_trackers, port, ipv4_only, pool_b).await;
    });

    // 通道 A：HTTPS 公开 .torrent 缓存并发拉取
    if enable_torrent_cache {
        let cache_urls = build_cache_urls(hash);
        let cache_fut = fetch_cached_torrent_from_urls(client, hash, &cache_urls);
        // 最多等 4.5s，若命中缓存立刻返回；未命中则尽快衔接已收集到的 Seeder 节点
        if let Ok(Some(hit)) = tokio::time::timeout(Duration::from_millis(4500), cache_fut).await {
            announce_task.abort();
            let snap = pool.lock().map(|g| g.snapshot()).unwrap_or_default();
            tracing::info!(
                "磁力 {} 命中公共种子缓存 ({})，耗时 {}ms，同时预发现 {} 个节点",
                hash.as_string(),
                hit.source,
                started.elapsed().as_millis(),
                snap.peers.len()
            );
            return MagnetBoostOutcome::CachedTorrent {
                bytes: hit.bytes,
                source: hit.source,
                peers: snap.peers,
            };
        }
    }

    // 缓存未命中或已禁用：给 Leecher 预汇报最多总计 3.5 秒窗口（若提前集满 30+ 节点或任务完成则立刻返回）
    let deadline = started + Duration::from_millis(3500);
    loop {
        if announce_task.is_finished() {
            break;
        }
        let peer_count = pool.lock().map(|g| g.peers.len()).unwrap_or(0);
        if peer_count >= 30 && started.elapsed() >= Duration::from_millis(900) {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(120))).await;
    }

    announce_task.abort();
    let summary = pool.lock().map(|g| g.snapshot()).unwrap_or_default();
    tracing::info!(
        "磁力 {} Leecher 预汇报完成（{}ms）：{} 个 Tracker 响应，发现 {} 个去重节点（汇报做种上限 {}）",
        hash.as_string(),
        started.elapsed().as_millis(),
        summary.responded_trackers,
        summary.peers.len(),
        summary.max_seeders
    );
    MagnetBoostOutcome::DiscoveredPeers(summary)
}

#[derive(Default)]
struct SharedPeerPool {
    peers: HashSet<SocketAddr>,
    max_seeders: u32,
    responded_trackers: usize,
}

impl SharedPeerPool {
    fn record(&mut self, peers: &[SocketAddr], seeders: u32) {
        self.responded_trackers += 1;
        self.max_seeders = self.max_seeders.max(seeders);
        for &p in peers {
            if self.peers.len() < 400 {
                self.peers.insert(p);
            }
        }
    }

    fn snapshot(&self) -> PeerDiscoverySummary {
        PeerDiscoverySummary {
            peers: self.peers.iter().copied().collect(),
            max_seeders: self.max_seeders,
            responded_trackers: self.responded_trackers,
        }
    }
}

fn build_cache_urls(info_hash: Id20) -> Vec<(String, String)> {
    let upper = info_hash.as_string().to_ascii_uppercase();
    TORRENT_CACHE_TEMPLATES
        .iter()
        .map(|tpl| {
            let url = tpl.replace("{HASH_UPPER}", &upper);
            let source = Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_string()))
                .unwrap_or_else(|| "torrent-cache".to_string());
            (source, url)
        })
        .collect()
}

/// 校验字节是否为合法 .torrent 且其 info 字典 SHA-1 与期望的 info_hash 完全一致
pub fn validate_torrent_bytes_for_hash(bytes: &[u8], expected_hash: Id20) -> bool {
    if bytes.len() < 16 || bytes.len() > MAX_CACHED_TORRENT_BYTES || bytes[0] != b'd' {
        return false;
    }
    match torrent_from_bytes(bytes) {
        Ok(parsed) => parsed.info_hash == expected_hash,
        Err(_) => false,
    }
}

pub async fn fetch_cached_torrent_from_urls(
    client: &reqwest::Client,
    expected_hash: Id20,
    urls: &[(String, String)],
) -> Option<CachedTorrentHit> {
    if urls.is_empty() {
        return None;
    }
    let mut join_set = tokio::task::JoinSet::new();
    for (source, url) in urls {
        let client = client.clone();
        let source = source.clone();
        let url = url.clone();
        join_set.spawn(async move {
            let resp = client
                .get(&url)
                .timeout(Duration::from_secs(4))
                .header(reqwest::header::ACCEPT, "application/x-bittorrent, */*;q=0.5")
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            if let Some(cl) = resp.content_length()
                && (cl as usize) > MAX_CACHED_TORRENT_BYTES
            {
                return None;
            }
            let mut resp = resp;
            let mut buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.ok()? {
                if buf.len() + chunk.len() > MAX_CACHED_TORRENT_BYTES {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
            if validate_torrent_bytes_for_hash(&buf, expected_hash) {
                Some(CachedTorrentHit { bytes: buf, source })
            } else {
                None
            }
        });
    }

    while let Some(joined) = join_set.join_next().await {
        if let Ok(Some(hit)) = joined {
            join_set.abort_all();
            return Some(hit);
        }
    }
    None
}

/// 挑选高质量且协议均衡的 Tracker 用于 Leecher 预汇报：
/// 磁力自带 Tracker 最高优先，随后均衡选取高速 UDP（≤32）与可走系统代理的 HTTP/HTTPS（≤24）
pub fn select_boost_trackers(magnet_trackers: &[String], extra_trackers: &[String]) -> Vec<Url> {
    let mut seen = HashSet::new();
    let mut udp_list = Vec::new();
    let mut http_list = Vec::new();

    let mut push_candidate = |raw: &str, max_udp: usize, max_http: usize| -> bool {
        if let Ok(url) = Url::parse(raw.trim()) {
            let norm = url.to_string();
            if seen.insert(norm) {
                match url.scheme() {
                    "udp" if udp_list.len() < max_udp => udp_list.push(url),
                    "http" | "https" if http_list.len() < max_http => http_list.push(url),
                    _ => {}
                }
            }
        }
        udp_list.len() >= max_udp && http_list.len() >= max_http
    };

    // 1. 磁力链接自身携带的 Tracker 优先全收（上限 30）
    for tr in magnet_trackers.iter().take(30) {
        let _ = push_candidate(tr, 20, 15);
    }

    // 2. 从当前生效的自定义 + 公共 Tracker 补足高存活 UDP + HTTP/HTTPS
    for tr in extra_trackers {
        if push_candidate(tr, 32, 24) {
            break;
        }
    }

    // 交替合并，确保 UDP 与 HTTP/HTTPS 同时快速起跑
    let mut out = Vec::with_capacity(udp_list.len() + http_list.len());
    let mut ui = udp_list.into_iter();
    let mut hi = http_list.into_iter();
    loop {
        let mut progressed = false;
        if let Some(u) = ui.next() {
            out.push(u);
            progressed = true;
        }
        if let Some(h) = hi.next() {
            out.push(h);
            progressed = true;
        }
        if !progressed {
            break;
        }
    }
    out
}

fn generate_leecher_peer_id() -> [u8; 20] {
    let mut id = *b"-RB0200-000000000000";
    let mut rng = rand::rng();
    for b in &mut id[8..] {
        *b = b'0' + (rng.random::<u8>() % 10);
    }
    id
}

async fn run_leecher_pre_announces(
    client: reqwest::Client,
    info_hash: Id20,
    trackers: Vec<Url>,
    announce_port: u16,
    ipv4_only: bool,
    pool: Arc<Mutex<SharedPeerPool>>,
) {
    if trackers.is_empty() {
        return;
    }
    let peer_id = generate_leecher_peer_id();
    let sem = Arc::new(Semaphore::new(28));
    let mut join_set = tokio::task::JoinSet::new();

    for tracker in trackers {
        let sem = sem.clone();
        let client = client.clone();
        let pool = pool.clone();
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let res = match tracker.scheme() {
                "udp" => {
                    announce_udp_tracker(&tracker, info_hash, peer_id, announce_port, ipv4_only)
                        .await
                }
                "http" | "https" => {
                    announce_http_tracker(
                        &client,
                        &tracker,
                        info_hash,
                        peer_id,
                        announce_port,
                        ipv4_only,
                    )
                    .await
                }
                _ => return,
            };
            if let Ok(hit) = res
                && let Ok(mut guard) = pool.lock()
            {
                guard.record(&hit.peers, hit.seeders);
            }
        });
    }

    while join_set.join_next().await.is_some() {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleTrackerHit {
    pub peers: Vec<SocketAddr>,
    pub seeders: u32,
    pub leechers: u32,
}

fn is_usable_peer(addr: SocketAddr, ipv4_only: bool) -> bool {
    if addr.port() == 0 {
        return false;
    }
    let ip = addr.ip();
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return false;
    }
    if ipv4_only && addr.is_ipv6() {
        return false;
    }
    true
}

fn parse_compact_peers_v4(raw: &[u8], ipv4_only: bool, out: &mut Vec<SocketAddr>) {
    for chunk in raw.chunks_exact(6) {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        if is_usable_peer(addr, ipv4_only) {
            out.push(addr);
        }
    }
}

fn parse_compact_peers_v6(raw: &[u8], ipv4_only: bool, out: &mut Vec<SocketAddr>) {
    if ipv4_only {
        return;
    }
    for chunk in raw.chunks_exact(18) {
        let mut ip_bytes = [0u8; 16];
        ip_bytes.copy_from_slice(&chunk[..16]);
        let ip = Ipv6Addr::from(ip_bytes);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        let addr = SocketAddr::new(IpAddr::V6(ip), port);
        if is_usable_peer(addr, ipv4_only) {
            out.push(addr);
        }
    }
}

/// 发送标准 BEP-15 UDP Announce（left = 100 MiB，强制以 Leecher 身份拉取 Seeder 列表）
pub async fn announce_udp_tracker(
    tracker: &Url,
    info_hash: Id20,
    peer_id: [u8; 20],
    announce_port: u16,
    ipv4_only: bool,
) -> Result<SingleTrackerHit> {
    let host = tracker.host_str().context("UDP tracker 缺少主机名")?;
    let port = tracker.port().context("UDP tracker 缺少端口")?;

    let resolved: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_millis(1800),
        lookup_host((host, port)),
    )
    .await
    .context("UDP tracker DNS 超时")??
    .collect();

    // 优先 IPv4，若无 IPv4 且允许 IPv6 则用 IPv6
    let target_addr = resolved
        .iter()
        .copied()
        .find(|a| a.is_ipv4())
        .or_else(|| {
            if ipv4_only {
                None
            } else {
                resolved.iter().copied().find(|a| a.is_ipv6())
            }
        })
        .context("UDP tracker 未解析出可用地址")?;

    announce_udp_addr(target_addr, info_hash, peer_id, announce_port, ipv4_only).await
}

pub async fn announce_udp_addr(
    target_addr: SocketAddr,
    info_hash: Id20,
    peer_id: [u8; 20],
    announce_port: u16,
    ipv4_only: bool,
) -> Result<SingleTrackerHit> {
    let bind_addr = if target_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    sock.connect(target_addr).await?;

    // Step 1: CONNECT (BEP-15)
    let tid1: u32 = rand::rng().random();
    let mut connect_req = [0u8; 16];
    connect_req[0..8].copy_from_slice(&UDP_CONNECT_MAGIC.to_be_bytes());
    connect_req[8..12].copy_from_slice(&UDP_ACTION_CONNECT.to_be_bytes());
    connect_req[12..16].copy_from_slice(&tid1.to_be_bytes());
    sock.send(&connect_req).await?;

    let mut buf = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_millis(2000), sock.recv(&mut buf))
        .await
        .context("UDP connect 响应超时")??;
    if n < 16 {
        bail!("UDP connect 响应过短: {n}");
    }
    let action = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let rx_tid = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if action != UDP_ACTION_CONNECT || rx_tid != tid1 {
        bail!("UDP connect 响应校验失败 (action={action})");
    }
    let conn_id = u64::from_be_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);

    // Step 2: ANNOUNCE (left > 0, event = started, num_want = 200)
    let tid2: u32 = rand::rng().random();
    let key: u32 = rand::rng().random();
    let mut ann_req = [0u8; 98];
    ann_req[0..8].copy_from_slice(&conn_id.to_be_bytes());
    ann_req[8..12].copy_from_slice(&UDP_ACTION_ANNOUNCE.to_be_bytes());
    ann_req[12..16].copy_from_slice(&tid2.to_be_bytes());
    ann_req[16..36].copy_from_slice(&info_hash.0);
    ann_req[36..56].copy_from_slice(&peer_id);
    ann_req[56..64].copy_from_slice(&0u64.to_be_bytes()); // downloaded
    ann_req[64..72].copy_from_slice(&LEECHER_ANNOUNCE_LEFT_BYTES.to_be_bytes()); // left > 0 !
    ann_req[72..80].copy_from_slice(&0u64.to_be_bytes()); // uploaded
    ann_req[80..84].copy_from_slice(&UDP_EVENT_STARTED.to_be_bytes()); // event = started
    ann_req[84..88].copy_from_slice(&0u32.to_be_bytes()); // ip = 0
    ann_req[88..92].copy_from_slice(&key.to_be_bytes()); // key
    ann_req[92..96].copy_from_slice(&200i32.to_be_bytes()); // num_want = 200
    ann_req[96..98].copy_from_slice(&announce_port.to_be_bytes()); // port

    sock.send(&ann_req).await?;
    let n2 = tokio::time::timeout(Duration::from_millis(2200), sock.recv(&mut buf))
        .await
        .context("UDP announce 响应超时")??;
    if n2 < 20 {
        bail!("UDP announce 响应过短: {n2}");
    }
    let action2 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let rx_tid2 = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if action2 != UDP_ACTION_ANNOUNCE || rx_tid2 != tid2 {
        bail!("UDP announce 响应校验失败 (action={action2})");
    }
    let leechers = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let seeders = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);

    let mut peers = Vec::new();
    if target_addr.is_ipv6() {
        parse_compact_peers_v6(&buf[20..n2], ipv4_only, &mut peers);
    } else {
        parse_compact_peers_v4(&buf[20..n2], ipv4_only, &mut peers);
    }

    Ok(SingleTrackerHit {
        peers,
        seeders,
        leechers,
    })
}

fn percent_encode_raw_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 发送标准 BEP-3/BEP-23 HTTP(S) Announce（自动复用 rbit 的系统代理客户端，left = 100 MiB）
pub async fn announce_http_tracker(
    client: &reqwest::Client,
    tracker: &Url,
    info_hash: Id20,
    peer_id: [u8; 20],
    announce_port: u16,
    ipv4_only: bool,
) -> Result<SingleTrackerHit> {
    let enc_hash = percent_encode_raw_bytes(&info_hash.0);
    let enc_pid = percent_encode_raw_bytes(&peer_id);
    let sep = if tracker.query().is_some() { '&' } else { '?' };
    let url = format!(
        "{tracker}{sep}info_hash={enc_hash}&peer_id={enc_pid}&port={announce_port}&uploaded=0&downloaded=0&left={LEECHER_ANNOUNCE_LEFT_BYTES}&compact=1&numwant=200&event=started"
    );

    let mut resp = client
        .get(&url)
        .timeout(Duration::from_millis(3200))
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("HTTP tracker 返回 {}", resp.status());
    }

    const MAX_TRACKER_BODY: usize = 512 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > MAX_TRACKER_BODY {
            bail!("HTTP tracker 响应体过大");
        }
        body.extend_from_slice(&chunk);
    }

    parse_http_announce_response(&body, ipv4_only)
}

pub fn parse_http_announce_response(body: &[u8], ipv4_only: bool) -> Result<SingleTrackerHit> {
    use librqbit_bencode::BencodeValue;

    let (val, _) = librqbit_bencode::from_bytes_with_rest::<BencodeValue<&[u8]>>(body)
        .map_err(|e| anyhow::anyhow!("解析 HTTP tracker bencode 失败: {e}"))?;

    let BencodeValue::Dict(dict) = val else {
        bail!("HTTP tracker 响应不是 bencode 字典");
    };

    let get_key = |k: &[u8]| -> Option<&BencodeValue<&[u8]>> { dict.get(k) };

    if let Some(BencodeValue::Bytes(reason)) = get_key(b"failure reason") {
        bail!("Tracker 返回错误: {}", String::from_utf8_lossy(reason));
    }

    let seeders = match get_key(b"complete") {
        Some(BencodeValue::Integer(n)) if *n >= 0 => *n as u32,
        _ => 0,
    };
    let leechers = match get_key(b"incomplete") {
        Some(BencodeValue::Integer(n)) if *n >= 0 => *n as u32,
        _ => 0,
    };

    let mut peers = Vec::new();
    match get_key(b"peers") {
        Some(BencodeValue::Bytes(raw)) => {
            parse_compact_peers_v4(raw, ipv4_only, &mut peers);
        }
        Some(BencodeValue::List(items)) => {
            for item in items {
                let BencodeValue::Dict(pd) = item else {
                    continue;
                };
                let ip_bytes = pd.get(b"ip".as_slice()).and_then(|v| match v {
                    BencodeValue::Bytes(b) => Some(*b),
                    _ => None,
                });
                let port = pd.get(b"port".as_slice()).and_then(|v| match v {
                    BencodeValue::Integer(p) if (1..=65535).contains(p) => Some(*p as u16),
                    _ => None,
                });
                if let (Some(ip_b), Some(p)) = (ip_bytes, port)
                    && let Ok(ip_str) = std::str::from_utf8(ip_b)
                    && let Ok(ip) = ip_str.parse::<IpAddr>()
                {
                    let addr = SocketAddr::new(ip, p);
                    if is_usable_peer(addr, ipv4_only) {
                        peers.push(addr);
                    }
                }
            }
        }
        _ => {}
    }

    if let Some(BencodeValue::Bytes(raw6)) = get_key(b"peers6") {
        parse_compact_peers_v6(raw6, ipv4_only, &mut peers);
    }

    Ok(SingleTrackerHit {
        peers,
        seeders,
        leechers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use tokio::net::TcpListener;

    /// 构造一个最小合法的单文件 .torrent 字节并返回 (torrent_bytes, info_hash)
    fn make_sample_torrent(name: &str) -> (Vec<u8>, Id20) {
        let pieces = [0xABu8; 20];
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:infod6:lengthi1024e4:name");
        torrent.extend_from_slice(format!("{}:{name}", name.len()).as_bytes());
        torrent.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
        torrent.extend_from_slice(&pieces);
        torrent.extend_from_slice(b"ee");
        let hash = torrent_from_bytes(&torrent).unwrap().info_hash;
        (torrent, hash)
    }

    #[test]
    fn test_normalize_bt_socks_proxy() {
        assert_eq!(
            normalize_bt_socks_proxy("127.0.0.1:10808").unwrap(),
            "socks5h://127.0.0.1:10808"
        );
        assert_eq!(
            normalize_bt_socks_proxy("socks5://127.0.0.1:10808").unwrap(),
            "socks5://127.0.0.1:10808"
        );
        assert!(normalize_bt_socks_proxy("http://127.0.0.1:10808").is_err());
        assert!(normalize_bt_socks_proxy("   ").is_err());
    }

    #[test]
    fn test_validate_torrent_bytes_verifies_sha1_hash() {
        let (good_bytes, good_hash) = make_sample_torrent("ubuntu.iso");
        let (other_bytes, _other_hash) = make_sample_torrent("tampered.iso");

        assert!(validate_torrent_bytes_for_hash(&good_bytes, good_hash));
        assert!(!validate_torrent_bytes_for_hash(&other_bytes, good_hash));
        assert!(!validate_torrent_bytes_for_hash(b"<html>404</html>", good_hash));
    }

    #[test]
    fn test_parse_http_announce_compact_and_dict_peers() {
        // compact v4: 1.2.3.4:6881 + 0.0.0.0:6881 (filtered) + 8.8.8.8:0 (filtered)
        let mut compact = Vec::new();
        compact.extend_from_slice(b"d8:completei12e10:incompletei3e5:peers18:");
        compact.extend_from_slice(&[1, 2, 3, 4, 0x1A, 0xE1]); // 1.2.3.4:6881
        compact.extend_from_slice(&[0, 0, 0, 0, 0x1A, 0xE1]); // unspecified -> drop
        compact.extend_from_slice(&[8, 8, 8, 8, 0x00, 0x00]); // port 0 -> drop
        compact.extend_from_slice(b"e");

        let hit = parse_http_announce_response(&compact, false).unwrap();
        assert_eq!(hit.seeders, 12);
        assert_eq!(hit.leechers, 3);
        assert_eq!(
            hit.peers,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 6881)]
        );

        // dict list format
        let dict_resp = b"d8:completei5e5:peersld2:ip7:5.6.7.84:porti51413eeee";
        let hit2 = parse_http_announce_response(dict_resp, false).unwrap();
        assert_eq!(hit2.seeders, 5);
        assert_eq!(
            hit2.peers,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8)), 51413)]
        );
    }

    #[tokio::test]
    async fn test_fetch_cached_torrent_rejects_mismatched_and_accepts_verified() {
        let (good_bytes, good_hash) = make_sample_torrent("verified.bin");
        let (bad_bytes, _) = make_sample_torrent("wrong.bin");

        let good_clone = good_bytes.clone();
        let bad_clone = bad_bytes.clone();
        let app = Router::new()
            .route("/bad.torrent", get(move || async move { bad_clone.clone() }))
            .route(
                "/good.torrent",
                get(move || async move { good_clone.clone() }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let urls = vec![
            ("bad".to_string(), format!("http://{addr}/bad.torrent")),
            ("good".to_string(), format!("http://{addr}/good.torrent")),
        ];

        let hit = fetch_cached_torrent_from_urls(&client, good_hash, &urls)
            .await
            .expect("should accept matching torrent");
        assert_eq!(hit.source, "good");
        assert_eq!(hit.bytes, good_bytes);

        srv.abort();
    }

    #[tokio::test]
    async fn test_udp_leecher_announce_sends_nonzero_left_and_parses_seeders() {
        let (_, hash) = make_sample_torrent("udp_test.bin");
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = server.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n1, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n1, 16);
            let tid1 = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
            let mut resp1 = [0u8; 16];
            resp1[0..4].copy_from_slice(&0u32.to_be_bytes());
            resp1[4..8].copy_from_slice(&tid1.to_be_bytes());
            resp1[8..16].copy_from_slice(&0x1122334455667788u64.to_be_bytes());
            server.send_to(&resp1, peer).await.unwrap();

            let (n2, peer2) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n2, 98);
            let left = u64::from_be_bytes(buf[64..72].try_into().unwrap());
            assert!(left > 0, "must announce as leecher with left > 0!");
            let tid2 = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);

            let mut resp2 = Vec::new();
            resp2.extend_from_slice(&1u32.to_be_bytes()); // action=announce
            resp2.extend_from_slice(&tid2.to_be_bytes());
            resp2.extend_from_slice(&1800u32.to_be_bytes()); // interval
            resp2.extend_from_slice(&0u32.to_be_bytes()); // leechers = 0
            resp2.extend_from_slice(&7u32.to_be_bytes()); // seeders = 7
            resp2.extend_from_slice(&[9, 9, 9, 9, 0x1A, 0xE1]); // 9.9.9.9:6881
            server.send_to(&resp2, peer2).await.unwrap();
        });

        let hit = announce_udp_addr(srv_addr, hash, generate_leecher_peer_id(), 6881, false)
            .await
            .unwrap();
        assert_eq!(hit.seeders, 7);
        assert_eq!(hit.leechers, 0);
        assert_eq!(
            hit.peers,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)), 6881)]
        );
        srv_task.await.unwrap();
    }

    #[tokio::test]
    async fn test_http_leecher_announce_sends_nonzero_left_and_parses_peers() {
        use axum::extract::RawQuery;

        let (_, hash) = make_sample_torrent("http_test.bin");
        let app = Router::new().route(
            "/announce",
            get(|RawQuery(q): RawQuery| async move {
                let q = q.unwrap_or_default();
                assert!(
                    q.contains(&format!("left={LEECHER_ANNOUNCE_LEFT_BYTES}")),
                    "expected nonzero left in query: {q}"
                );
                assert!(q.contains("event=started"));
                assert!(q.contains("numwant=200"));
                let mut body = Vec::new();
                body.extend_from_slice(b"d8:completei9e10:incompletei0e5:peers6:");
                body.extend_from_slice(&[11, 22, 33, 44, 0x1A, 0xE1]);
                body.extend_from_slice(b"e");
                body
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let tracker = Url::parse(&format!("http://{addr}/announce")).unwrap();
        let hit = announce_http_tracker(&client, &tracker, hash, generate_leecher_peer_id(), 6881, false)
            .await
            .unwrap();
        assert_eq!(hit.seeders, 9);
        assert_eq!(hit.leechers, 0);
        assert_eq!(
            hit.peers,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(11, 22, 33, 44)), 6881)]
        );
        srv.abort();
    }

    #[tokio::test]
    #[ignore = "实网验证公共种子缓存与 Leecher 模式预汇报"]
    async fn live_boost_magnet_resolution() {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent("rbit/0.2.0")
            .build()
            .unwrap();
        // Sintel (Blender Foundation 公开合法测试种子)
        let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel";
        let target = parse_magnet_target(magnet).unwrap();
        let fallback: Vec<String> = crate::trackers::BUILTIN_FALLBACK_TRACKERS
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        // 1) 通道 A：缓存秒拉 + SHA-1 强校验
        let t0 = Instant::now();
        let res_cache = boost_magnet_resolution(&client, &target, &fallback, 6881, false, true).await;
        match res_cache {
            MagnetBoostOutcome::CachedTorrent { bytes, source, peers } => {
                println!(
                    "[LIVE CACHE HIT] source={source} bytes={} pre_peers={} elapsed={}ms",
                    bytes.len(),
                    peers.len(),
                    t0.elapsed().as_millis()
                );
                assert!(validate_torrent_bytes_for_hash(&bytes, target.info_hash));
            }
            other => panic!("expected cache hit on Sintel, got {other:?}"),
        }

        // 2) 通道 B：关闭缓存，实测 Leecher 模式(left>0) 预汇报拿到真实 Seeder 节点
        let t1 = Instant::now();
        let res_peers = boost_magnet_resolution(&client, &target, &fallback, 6881, false, false).await;
        match res_peers {
            MagnetBoostOutcome::DiscoveredPeers(sum) => {
                println!(
                    "[LIVE LEECHER ANNOUNCE] responded_trackers={} peers={} max_seeders={} elapsed={}ms",
                    sum.responded_trackers,
                    sum.peers.len(),
                    sum.max_seeders,
                    t1.elapsed().as_millis()
                );
                assert!(
                    !sum.peers.is_empty(),
                    "expected real peers from Leecher-mode announce"
                );
            }
            other => panic!("expected DiscoveredPeers when cache disabled, got {other:?}"),
        }
    }
}
