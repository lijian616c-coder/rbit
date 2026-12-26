use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use librqbit_core::hash_id::Id20;
use reqwest::Client;
use serde::Deserialize;
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::oneshot;
use url::Url;

mod index;
pub use index::{Keyword, Source};

pub enum Request {
    Search {
        source: Source,
        keyword: Keyword,
        after: Option<u64>,
        reply: oneshot::Sender<Result<Page>>,
    },
    Scrape {
        tracker: String,
        input: String,
        reply: oneshot::Sender<Result<Counts>>,
    },
}

impl Request {
    pub async fn run(self) {
        match self {
            Self::Search {
                source,
                keyword,
                after,
                reply,
            } => {
                respond(reply, source.search(&keyword, after)).await;
            }
            Self::Scrape {
                tracker,
                input,
                reply,
            } => {
                respond(reply, scrape(&tracker, &input)).await;
            }
        }
    }
}

// 一个查询对应一个接收端。切换查询或关闭窗口时释放接收端，中止网络请求。
async fn respond<T>(mut tx: oneshot::Sender<Result<T>>, work: impl Future<Output = Result<T>>) {
    tokio::select! {
        biased;
        _ = tx.closed() => (),
        result = tokio::time::timeout(Duration::from_secs(16), work) => {
            let _ = tx.send(result.context("查询超时，请检查网络或更换查询目标").and_then(|r| r));
        }
    }
}

#[derive(Deserialize, Debug)]
pub struct Hit {
    pub infohash: Id20,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub leechers: u64,
}

impl Hit {
    pub fn magnet(&self) -> String {
        let name: String = url::form_urlencoded::byte_serialize(self.name.as_bytes()).collect();
        format!(
            "magnet:?xt=urn:btih:{}&dn={name}",
            self.infohash.as_string()
        )
    }
}

#[derive(Deserialize, Debug)]
pub struct Page {
    pub torrents: Vec<Hit>,
    pub next: Option<u64>,
}

fn client() -> Result<&'static Client> {
    // 限定为界面标明的服务，不沿用下载客户端的重定向策略。
    static CLIENT: std::sync::LazyLock<reqwest::Result<Client>> = std::sync::LazyLock::new(|| {
        Client::builder()
            .user_agent(concat!("rbit/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
    });
    CLIENT
        .as_ref()
        .map_err(|e| anyhow::anyhow!("查询客户端初始化失败：{e}"))
}

async fn read_bytes(request: reqwest::RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let mut response = request.send().await?;
    ensure!(response.status().is_success(), "HTTP {}", response.status());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit, "响应超过 {limit} 字节");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Counts {
    pub complete: u32,
    pub incomplete: u32,
}

fn parse_hash(input: &str) -> Result<Id20> {
    let input = input.trim();
    if !input.to_ascii_lowercase().starts_with("magnet:") {
        return input.parse().context("请输入有效的 BTIH 或磁力链接");
    }
    // 仅提取 BTIH，不解析文件选择范围，也不访问磁力自带的 tr、xs 或其他 URL。
    let url = Url::parse(input)?;
    let mut hashes = url
        .query_pairs()
        .filter(|(k, _)| k == "xt")
        .filter_map(|(_, v)| v.strip_prefix("urn:btih:").map(str::to_owned));
    let hash = hashes.next().context("磁力链接缺少 BTIH")?;
    ensure!(hashes.next().is_none(), "请每次只查询一个 BTIH");
    hash.parse().context("磁力链接的 BTIH 无效")
}

async fn scrape(tracker: &str, input: &str) -> Result<Counts> {
    let hash = parse_hash(input)?;
    let url = Url::parse(tracker)?;
    match url.scheme() {
        "udp" => udp_scrape(&url, hash).await,
        "http" | "https" => {
            let bytes = read_bytes(client()?.get(scrape_url(url, hash)?), 64 * 1024).await?;
            decode_scrape(&bytes, hash)
        }
        _ => bail!("该协议不支持标准 Scrape 查询"),
    }
}

// BEP 48 要求传输原始 20 字节，而不是十六进制字符串。
fn scrape_url(mut url: Url, hash: Id20) -> Result<Url> {
    let path = url.path();
    let pos = path.rfind('/').context("无效的 Tracker 路径")? + 1;
    let suffix = path[pos..]
        .strip_prefix("announce")
        .context("此地址没有标准 announce 端点")?;
    url.set_path(&format!("{}scrape{suffix}", &path[..pos]));
    let mut query = url.query().unwrap_or_default().to_owned();
    if !query.is_empty() {
        query.push('&');
    }
    query.push_str("info_hash=");
    for b in hash.0 {
        use std::fmt::Write;
        write!(query, "%{b:02X}")?;
    }
    url.set_query(Some(&query));
    Ok(url)
}

fn decode_scrape(bytes: &[u8], hash: Id20) -> Result<Counts> {
    #[derive(Deserialize)]
    struct Reply {
        files: Option<HashMap<Id20, Counts>>,
        #[serde(rename = "failure reason", alias = "failure_reason")]
        failure: Option<String>,
    }
    let response: Reply = librqbit_bencode::from_bytes(bytes)
        .map_err(|_| anyhow::anyhow!("Tracker 未返回有效的 Scrape 数据"))?;
    if let Some(message) = response.failure {
        bail!("Tracker 拒绝查询：{message}");
    }
    response
        .files
        .context("Tracker 响应缺少 files")?
        .remove(&hash)
        .context("此 Tracker 未返回该哈希的记录")
}

// BEP 15：以同一个已连接的 UDP socket 完成连接握手和单哈希 scrape。
async fn udp_scrape(url: &Url, hash: Id20) -> Result<Counts> {
    let host = url.host_str().context("缺少 UDP 主机")?;
    let port = url.port().context("缺少 UDP 端口")?;
    let addr = lookup_host((host.trim_matches(['[', ']']), port))
        .await?
        .next()
        .context("无法解析 Tracker 地址")?;
    let socket = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    socket.connect(addr).await?;
    let mut buf = [0; 2048];
    let connection = exchange(&socket, 0x41727101980, 0, &[], &mut buf).await?;
    let id = u64::from_be_bytes(
        connection
            .first_chunk()
            .copied()
            .context("连接响应不完整")?,
    );
    let data = exchange(&socket, id, 2, &hash.0, &mut buf).await?;
    let (complete, rest) = data.split_first_chunk().context("Scrape 响应缺少做种数")?;
    let (_, incomplete) = rest.split_at_checked(4).context("Scrape 响应缺少完成数")?;
    let incomplete = incomplete.first_chunk().context("Scrape 响应缺少下载数")?;
    Ok(Counts {
        complete: u32::from_be_bytes(*complete),
        incomplete: u32::from_be_bytes(*incomplete),
    })
}

async fn exchange<'a>(
    socket: &UdpSocket,
    id: u64,
    action: u32,
    payload: &[u8],
    buf: &'a mut [u8],
) -> Result<&'a [u8]> {
    let tid = rand::random::<u32>().to_be_bytes();
    let mut request = Vec::with_capacity(16 + payload.len());
    request.extend(id.to_be_bytes());
    request.extend(action.to_be_bytes());
    request.extend(tid);
    request.extend(payload);
    socket.send(&request).await?;
    let n = socket.recv(buf).await?;
    let (header, data) = buf[..n].split_at_checked(8).context("UDP 回包缺少头部")?;
    ensure!(header[4..] == tid, "Tracker 回包事务 ID 不匹配");
    if header[..4] == 3u32.to_be_bytes() {
        bail!("Tracker 拒绝查询：{}", String::from_utf8_lossy(data));
    }
    ensure!(
        header[..4] == action.to_be_bytes(),
        "Tracker 回包类型不匹配"
    );
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_boundary_and_safe_magnet() {
        assert!(Keyword::parse(" ").is_err());
        assert!(Keyword::parse("magnet:?xt=invalid").is_err());
        assert!(Keyword::parse(&"01".repeat(20)).is_err());
        let json = r#"{"torrents":[{"name":"中文 + &tr=abc#","infohash":"00112233445566778899aabbccddeeff00112233","size_bytes":123,"seeders":9,"leechers":0}],"next":12}"#;
        let page: Page = serde_json::from_str(json).unwrap();
        let hit = &page.torrents[0];
        let link = hit.magnet();
        let magnet = librqbit::Magnet::parse(&link).unwrap();
        assert_eq!(magnet.name.as_ref(), Some(&hit.name));
        assert!(magnet.trackers.is_empty());
        assert_eq!(magnet.as_id20(), Some(hit.infohash));
        assert_eq!(parse_hash(&link).unwrap(), hit.infohash);
        assert_eq!(parse_hash(&hit.infohash.as_string()).unwrap(), hit.infohash);
        assert!(parse_hash("magnet:?dn=x").is_err());
        assert!(parse_hash(&format!("{link}&xt=urn:btih:{}", "02".repeat(20))).is_err());
        assert!(serde_json::from_str::<Page>(&json.replace("00112233", "zz")).is_err());
    }

    #[test]
    fn http_scrape_binary_hash_and_missing_records() {
        let hash = Id20::new([0xff; 20]);
        let url = scrape_url(
            Url::parse("https://example.org/x/announce.php?key=v").unwrap(),
            hash,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            format!(
                "https://example.org/x/scrape.php?key=v&info_hash={}",
                "%FF".repeat(20)
            )
        );
        let mut bytes = b"d5:filesd20:".to_vec();
        bytes.extend(hash.0);
        bytes.extend(b"d8:completei5e10:downloadedi1e10:incompletei0eeee");
        assert_eq!(
            decode_scrape(&bytes, hash).unwrap(),
            Counts {
                complete: 5,
                incomplete: 0
            }
        );
        assert!(decode_scrape(&bytes, Id20::default()).is_err());
        assert!(decode_scrape(b"<html>", hash).is_err());
        assert!(
            decode_scrape(b"d14:failure reason4:nopee", hash)
                .unwrap_err()
                .to_string()
                .contains("nope")
        );
    }

    #[tokio::test]
    async fn udp_tracker_handshake_and_scrape() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("udp://{}/announce", server.local_addr().unwrap())).unwrap();
        let hash = Id20::new([0xab; 20]);
        let peer = async {
            let mut buf = [0; 64];
            let (len, src) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(len, 16);
            assert_eq!(buf[..8], 0x41727101980u64.to_be_bytes());
            let mut response = buf[8..16].to_vec();
            response.extend(123u64.to_be_bytes());
            server.send_to(&response, src).await.unwrap();
            let (len, src) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(buf[..8], 123u64.to_be_bytes());
            assert_eq!(buf[8..12], 2u32.to_be_bytes());
            assert_eq!(buf[16..len], hash.0);
            let mut response = buf[8..16].to_vec();
            for n in [10u32, 300, 4] {
                response.extend(n.to_be_bytes());
            }
            server.send_to(&response, src).await.unwrap();
        };
        let work = async { tokio::join!(peer, udp_scrape(&url, hash)) };
        let (_, result) = tokio::time::timeout(Duration::from_secs(2), work)
            .await
            .unwrap();
        assert_eq!(
            result.unwrap(),
            Counts {
                complete: 10,
                incomplete: 4
            }
        );
    }

    #[tokio::test]
    #[ignore = "访问公开索引，不创建下载任务"]
    async fn live_index() -> Result<()> {
        let mut jobs = tokio::task::JoinSet::new();
        for source in Source::ALL {
            jobs.spawn(async move {
                let keyword = Keyword::parse("ubuntu")?;
                let page = source.search(&keyword, None).await?;
                ensure!(!page.torrents.is_empty(), "空结果");
                println!("{source:?}: {} results", page.torrents.len());
                if let Some(cursor) = page.next {
                    let next = source.search(&keyword, Some(cursor)).await?;
                    println!("{source:?} next: {} results", next.torrents.len());
                }
                Ok::<_, anyhow::Error>(page.torrents)
            });
        }
        let mut seen = std::collections::HashSet::new();
        let mut total = 0;
        while let Some(records) = jobs.join_next().await {
            let rows = records??;
            total += rows.len();
            seen.extend(rows.into_iter().map(|h| h.infohash));
        }
        println!("Ubuntu: {total} hits, {} unique", seen.len());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "向明确指定的公共 Tracker 查询 Ubuntu ISO 的做种数"]
    async fn live_tracker() -> Result<()> {
        let tracker = std::env::var("RBIT_TEST_TRACKER")?;
        let hash = "8c98c0495f30074d6eb25b6369c131e4e1b44527";
        let counts =
            tokio::time::timeout(Duration::from_secs(16), scrape(&tracker, hash)).await??;
        println!("{tracker}: {counts:?}");
        Ok(())
    }
}
