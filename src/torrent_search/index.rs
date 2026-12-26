use super::{Hit, Page, client, read_bytes};
use anyhow::{Context, Result, ensure};
use librqbit_core::hash_id::Id20;
use reqwest::RequestBuilder;
use serde::Deserialize;
use url::Url;

const PAGE_SIZE: u64 = 25;

#[derive(Debug, Clone)]
pub struct Keyword(String);

impl Keyword {
    pub fn parse(raw: &str) -> Result<Self> {
        let keyword = raw.trim();
        ensure!(!keyword.is_empty(), "请输入种子名称");
        ensure!(
            !keyword.to_ascii_lowercase().starts_with("magnet:")
                && keyword.parse::<Id20>().is_err(),
            "请在公共 Tracker 查询框中输入磁力链接或哈希"
        );
        Ok(Self(keyword.to_owned()))
    }

    pub fn text(&self) -> &str {
        &self.0
    }
}

// 声明顺序同时决定同哈希记录的展示优先级，与各请求的完成时间无关。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Source {
    TorrentsCsv,
    Bitsearch,
    Knaben,
    ApiBay,
}

impl Source {
    pub const ALL: [Self; 4] = [
        Self::TorrentsCsv,
        Self::Bitsearch,
        Self::Knaben,
        Self::ApiBay,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::TorrentsCsv => "Torrents.csv",
            Self::Bitsearch => "Bitsearch",
            Self::Knaben => "Knaben",
            Self::ApiBay => "APIBay",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::TorrentsCsv => "https://torrents-csv.com/service/search",
            Self::Bitsearch => "https://bitsearch.eu/api/v1/search",
            Self::Knaben => "https://api.knaben.org/v1",
            Self::ApiBay => "https://apibay.org/q.php",
        }
    }

    fn request(self, keyword: &Keyword, after: Option<u64>) -> Result<RequestBuilder> {
        let client = client()?;
        let mut url = Url::parse(self.endpoint())?;
        match self {
            Self::TorrentsCsv => {
                if let Some(cursor) = after {
                    url.query_pairs_mut()
                        .append_pair("after", &cursor.to_string());
                }
            }
            Self::Bitsearch => {
                url.query_pairs_mut()
                    .append_pair("limit", &PAGE_SIZE.to_string())
                    .append_pair("page", &after.unwrap_or(1).to_string())
                    .append_pair("sort", "seeders");
            }
            Self::ApiBay => (),
            Self::Knaben => {
                let body = serde_json::json!({
                    "query": keyword.text(), "search_field":"title", "order_by":"seeders",
                    "order_direction":"desc", "size":PAGE_SIZE, "from":after.unwrap_or(0)
                });
                return Ok(client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .body(body.to_string()));
            }
        }
        url.query_pairs_mut().append_pair("q", keyword.text());
        Ok(client.get(url))
    }

    pub async fn search(self, keyword: &Keyword, after: Option<u64>) -> Result<Page> {
        let bytes = read_bytes(self.request(keyword, after)?, 1024 * 1024).await?;
        self.decode(&bytes, after).context("索引返回数据无效")
    }

    fn decode(self, bytes: &[u8], after: Option<u64>) -> Result<Page> {
        let page = match self {
            Self::TorrentsCsv => serde_json::from_slice(bytes)?,
            Self::Bitsearch => bitsearch(bytes, after.unwrap_or(1))?,
            Self::Knaben => knaben(bytes, after.unwrap_or(0))?,
            Self::ApiBay => api_bay(bytes)?,
        };
        ensure!(
            page.torrents
                .iter()
                .all(|h| !h.name.trim().is_empty() && h.infohash != Id20::default()),
            "名称为空或哈希为零"
        );
        if let Some(next) = page.next {
            ensure!(next > after.unwrap_or(0), "翻页游标未前进");
        }
        Ok(page)
    }
}

fn bitsearch(bytes: &[u8], requested: u64) -> Result<Page> {
    #[derive(Deserialize)]
    struct Response {
        success: bool,
        pagination: Pagination,
        results: Vec<Row>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Pagination {
        page: u64,
        has_next: bool,
    }
    #[derive(Deserialize)]
    struct Row {
        infohash: Id20,
        title: String,
        size: u64,
        seeders: u64,
        leechers: u64,
    }
    let data: Response = serde_json::from_slice(bytes)?;
    ensure!(
        data.success && data.pagination.page == requested,
        "搜索失败或页码不匹配"
    );
    let next = if data.pagination.has_next {
        Some(requested.checked_add(1).context("页码溢出")?)
    } else {
        None
    };
    let torrents = data
        .results
        .into_iter()
        .map(|r| Hit {
            infohash: r.infohash,
            name: r.title,
            size_bytes: r.size,
            seeders: r.seeders,
            leechers: r.leechers,
        })
        .collect();
    Ok(Page { torrents, next })
}

fn knaben(bytes: &[u8], offset: u64) -> Result<Page> {
    #[derive(Deserialize)]
    struct Response {
        total: Total,
        hits: Vec<Row>,
    }
    #[derive(Deserialize)]
    struct Total {
        value: u64,
    }
    #[derive(Deserialize)]
    struct Row {
        hash: Option<Id20>,
        title: String,
        bytes: u64,
        seeders: u64,
        peers: u64,
    }
    let data: Response = serde_json::from_slice(bytes)?;
    // 只有详情页、没有 BTIH 的条目无法生成磁力，但仍占用服务端的分页位置。
    let end = offset
        .checked_add(data.hits.len() as u64)
        .context("偏移量溢出")?;
    let next = (end < data.total.value).then_some(end);
    let torrents = data
        .hits
        .into_iter()
        .filter_map(|r| {
            Some(Hit {
                infohash: r.hash?,
                name: r.title,
                size_bytes: r.bytes,
                seeders: r.seeders,
                leechers: r.peers,
            })
        })
        .collect();
    Ok(Page { torrents, next })
}

fn api_bay(bytes: &[u8]) -> Result<Page> {
    #[derive(Deserialize)]
    struct Row {
        id: String,
        info_hash: Id20,
        name: String,
        size: String,
        seeders: String,
        leechers: String,
    }
    let rows: Vec<Row> = serde_json::from_slice(bytes)?;
    // APIBay 用一条 id=0、哈希全零的记录表示无匹配，无翻页接口。
    if let [row] = &rows[..]
        && row.id == "0"
        && row.info_hash == Id20::default()
    {
        return Ok(Page {
            torrents: vec![],
            next: None,
        });
    }
    let torrents = rows
        .into_iter()
        .map(|r| {
            Ok(Hit {
                infohash: r.info_hash,
                name: r.name,
                size_bytes: r.size.parse()?,
                seeders: r.seeders.parse()?,
                leechers: r.leechers.parse()?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Page {
        torrents,
        next: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_encodes_only_keyword_and_source_pagination() {
        let keyword = Keyword::parse("  中文 & x#y  ").unwrap();
        for source in Source::ALL {
            let cursor = (source != Source::ApiBay).then_some(25);
            let request = source.request(&keyword, cursor).unwrap().build().unwrap();
            if source == Source::Knaben {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
                assert_eq!(body["query"], "中文 & x#y");
                assert_eq!(body["from"], 25);
                assert!(request.url().query().is_none());
            } else {
                let params: std::collections::HashMap<_, _> = request.url().query_pairs().collect();
                assert_eq!(params["q"], "中文 & x#y");
                match source {
                    Source::TorrentsCsv => assert_eq!(params["after"], "25"),
                    Source::Bitsearch => assert_eq!(params["page"], "25"),
                    Source::ApiBay => assert_eq!(params.len(), 1),
                    Source::Knaben => unreachable!(),
                }
            }
        }
    }

    #[test]
    fn pagination_and_unusable_rows() {
        let csv = br#"{"torrents":[],"next":12}"#;
        assert!(Source::TorrentsCsv.decode(csv, Some(12)).is_err());
        let bit=br#"{"success":true,"pagination":{"page":3,"hasNext":true},"results":[{"infohash":"0123456789abcdef0123456789abcdef01234567","size":123,"seeders":1,"leechers":0,"title":"Ubuntu"}]}"#;
        assert!(Source::Bitsearch.decode(bit, Some(2)).is_err());
        let page = Source::Bitsearch.decode(bit, Some(3)).unwrap();
        assert_eq!(page.next, Some(4));
        let knaben=br#"{"total":{"value":40},"hits":[{"hash":null,"title":"details only","bytes":1,"seeders":0,"peers":2},{"hash":"0123456789ABCDEF0123456789ABCDEF01234567","title":"Ubuntu ISO","bytes":123,"seeders":2,"peers":0}]}"#;
        let second = Source::Knaben.decode(knaben, Some(25)).unwrap();
        assert_eq!(second.next, Some(27));
        assert_eq!(second.torrents.len(), 1);
        assert_eq!(second.torrents[0].infohash, page.torrents[0].infohash);
        let empty=br#"[{"id":"0","name":"No results returned","info_hash":"0000000000000000000000000000000000000000","leechers":"0","seeders":"0","size":"0"}]"#;
        assert!(
            Source::ApiBay
                .decode(empty, None)
                .unwrap()
                .torrents
                .is_empty()
        );
        let bay=br#"[{"id":"42","name":"Ubuntu","info_hash":"0123456789ABCDEF0123456789ABCDEF01234567","leechers":"2","seeders":"11","size":"123"}]"#;
        let page = Source::ApiBay.decode(bay, None).unwrap();
        assert_eq!(page.torrents[0].seeders, 11);
        assert_eq!(page.next, None);
        for source in Source::ALL {
            assert!(source.decode(b"<html>", None).is_err());
        }
    }
}
