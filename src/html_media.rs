use url::Url;

/// 根据 HTTP `Content-Type` 映射常见文件扩展名（不含前导点）
pub fn extension_from_content_type(content_type: &str) -> Option<&'static str> {
    let mime = content_type
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/avif" => Some("avif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/svg+xml" => Some("svg"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/x-matroska" => Some("mkv"),
        "video/quicktime" => Some("mov"),
        "video/x-flv" => Some("flv"),
        "audio/mpeg" => Some("mp3"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/flac" => Some("flac"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/ogg" => Some("ogg"),
        "application/pdf" => Some("pdf"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "application/x-7z-compressed" => Some("7z"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some("rar"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/x-bittorrent" => Some("torrent"),
        "application/epub+zip" => Some("epub"),
        _ => None,
    }
}

pub fn is_html_content_type(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime == "text/html" || mime == "application/xhtml+xml"
}

/// 判断文件名是否已经具备有效扩展名（排除纯数字如 `.1` 或过长片段）
pub fn has_valid_extension(filename: &str) -> bool {
    let Some(dot) = filename.rfind('.') else {
        return false;
    };
    if dot == 0 || dot + 1 >= filename.len() {
        return false;
    }
    let ext = &filename[dot + 1..];
    ext.len() <= 8
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && ext.bytes().any(|b| b.is_ascii_alphabetic())
}

/// 当文件名缺少有效扩展名时，依据 `Content-Type` 自动补全后缀
pub fn ensure_filename_extension(filename: &str, content_type: Option<&str>) -> String {
    if has_valid_extension(filename) {
        return filename.to_string();
    }
    if let Some(ext) = content_type.and_then(extension_from_content_type) {
        format!("{filename}.{ext}")
    } else {
        filename.to_string()
    }
}

/// 对 HTML 属性值中的常见实体（特别是 `&amp;`）执行反转义
pub fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&#x26;", "&")
        .replace("&#X26;", "&")
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

/// 轻量标签扫描器：提取 HTML 中所有指定标签名（如 `img`、`meta`）的属性键值对
fn extract_tag_attrs(html: &str, target_tag: &str) -> Vec<Vec<(String, String)>> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let target_lower = target_tag.to_ascii_lowercase();
    let mut results = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        i += 1;
        // 跳过注释 <!-- ... -->
        if i + 2 < len && &bytes[i..i + 3] == b"!--" {
            if let Some(end) = html[i..].find("-->") {
                i += end + 3;
                continue;
            } else {
                break;
            }
        }
        // 读取标签名
        let name_start = i;
        while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b':')
        {
            i += 1;
        }
        let tag_name = html[name_start..i].to_ascii_lowercase();
        if tag_name != target_lower {
            continue;
        }
        // 确保标签名后是空白、`/` 或 `>`
        if i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' && bytes[i] != b'>' {
            continue;
        }

        let mut attrs = Vec::new();
        while i < len {
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len || bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                i += 1;
                if i < len && bytes[i] == b'>' {
                    i += 1;
                }
                break;
            }
            let attr_start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            let attr_name = html[attr_start..i].to_ascii_lowercase();
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut attr_val = String::new();
            if i < len && bytes[i] == b'=' {
                i += 1;
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i];
                    i += 1;
                    let val_start = i;
                    while i < len && bytes[i] != quote {
                        i += 1;
                    }
                    attr_val = decode_html_entities(&html[val_start..i]);
                    if i < len {
                        i += 1;
                    }
                } else {
                    let val_start = i;
                    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                    attr_val = decode_html_entities(&html[val_start..i]);
                }
            }
            if !attr_name.is_empty() {
                attrs.push((attr_name, attr_val));
            }
        }

        results.push(attrs);
    }

    results
}

fn get_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.trim().is_empty())
}

fn parse_px_dimension(val: &str) -> Option<u32> {
    let digits: String = val
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok()
}

fn parse_style_dimension(style: &str, prop: &str) -> Option<u32> {
    let target = format!("{prop}:");
    for decl in style.split(';') {
        let lower = decl.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix(&target) {
            return parse_px_dimension(rest);
        }
    }
    None
}

fn is_noise_image_url(url_lower: &str, id_or_class_lower: &str) -> bool {
    if url_lower.starts_with("data:") || url_lower.ends_with(".svg") || url_lower.contains(".svg?")
    {
        return true;
    }
    let noise_tokens = [
        "favicon",
        "logo",
        "sprite",
        "avatar",
        "emoji",
        "smiley",
        "spinner",
        "loading",
        "placeholder",
        "blank.gif",
        "spacer.gif",
        "pixel.gif",
        "ehgt.org/g/",
        "/ads/",
        "/advert",
        "doubleclick",
        "googlesyndication",
        "banner",
    ];
    noise_tokens
        .iter()
        .any(|t| url_lower.contains(t) || id_or_class_lower.contains(t))
}

/// 从画廊/图站/相册的二级 HTML 预览页中自动识别并提取最高置信度的主图/原图直链
pub fn extract_primary_image_url(html: &str, base_url: &Url) -> Option<String> {
    let mut best: Option<(i32, String)> = None;

    let mut consider = |score: i32, raw_url: &str| {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() || trimmed.starts_with("data:") || trimmed.starts_with("javascript:")
        {
            return;
        }
        let Ok(abs) = base_url.join(trimmed) else {
            return;
        };
        if !matches!(abs.scheme(), "http" | "https") {
            return;
        }
        let url_str = abs.to_string();
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, url_str));
        }
    };

    // 1. 扫描所有 <img> 标签进行精准打分
    for attrs in extract_tag_attrs(html, "img") {
        let raw_src = get_attr(&attrs, "data-original")
            .or_else(|| get_attr(&attrs, "data-full-src"))
            .or_else(|| get_attr(&attrs, "data-src"))
            .or_else(|| get_attr(&attrs, "src"));
        let Some(src) = raw_src else {
            continue;
        };

        let id = get_attr(&attrs, "id").unwrap_or("").to_ascii_lowercase();
        let class = get_attr(&attrs, "class").unwrap_or("").to_ascii_lowercase();
        let style = get_attr(&attrs, "style").unwrap_or("");
        let src_lower = src.to_ascii_lowercase();
        let meta_hint = format!("{id} {class}");

        if is_noise_image_url(&src_lower, &meta_hint) {
            continue;
        }

        let width = get_attr(&attrs, "width")
            .and_then(parse_px_dimension)
            .or_else(|| parse_style_dimension(style, "width"));
        let height = get_attr(&attrs, "height")
            .and_then(parse_px_dimension)
            .or_else(|| parse_style_dimension(style, "height"));

        // 明确的小图标/小按钮直接跳过
        if width.is_some_and(|w| w < 160) || height.is_some_and(|h| h < 160) {
            continue;
        }

        let mut score = 40;

        // 经典画廊/图站主图 ID（覆盖 E-Hentai `id="img"`, Danbooru `id="image"`, Wallhaven `id="wallpaper"` 等）
        if matches!(
            id.as_str(),
            "img"
                | "image"
                | "wallpaper"
                | "main-img"
                | "main-image"
                | "comic-img"
                | "manga-img"
                | "page-img"
                | "viewer-img"
                | "picture"
        ) {
            score += 500;
        }

        if class.contains("main-image")
            || class.contains("reader")
            || class.contains("comic")
            || class.contains("full-image")
            || class.contains("wallpaper")
        {
            score += 250;
        }

        if get_attr(&attrs, "data-original").is_some()
            || get_attr(&attrs, "data-full-src").is_some()
        {
            score += 120;
        }

        // 尺寸越大越可能是真正的大图
        let max_dim = width.unwrap_or(0).max(height.unwrap_or(0));
        if max_dim >= 1000 {
            score += 220;
        } else if max_dim >= 500 {
            score += 140;
        } else if max_dim >= 250 {
            score += 60;
        }

        // URL 带有明确图片后缀加分
        let path_part = src_lower.split('?').next().unwrap_or("");
        if path_part.ends_with(".jpg")
            || path_part.ends_with(".jpeg")
            || path_part.ends_with(".png")
            || path_part.ends_with(".webp")
            || path_part.ends_with(".avif")
            || path_part.ends_with(".gif")
        {
            score += 80;
        }

        if src_lower.contains("thumb") || src_lower.contains("preview") || src_lower.contains("/t/")
        {
            score -= 90;
        }

        if score > 50 {
            consider(score, src);
        }
    }

    // 2. OpenGraph / Twitter 预览图兜底（优先级低于明确的主图 <img>）
    for attrs in extract_tag_attrs(html, "meta") {
        let prop = get_attr(&attrs, "property")
            .or_else(|| get_attr(&attrs, "name"))
            .unwrap_or("")
            .to_ascii_lowercase();
        if prop == "og:image" || prop == "twitter:image" {
            if let Some(content) = get_attr(&attrs, "content") {
                let lower = content.to_ascii_lowercase();
                if !is_noise_image_url(&lower, "") {
                    consider(130, content);
                }
            }
        }
    }

    best.map(|(_, url)| url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_filename_extension() {
        assert_eq!(
            ensure_filename_extension("4430909-1", Some("image/jpeg; charset=binary")),
            "4430909-1.jpg"
        );
        assert_eq!(
            ensure_filename_extension("photo.webp", Some("image/jpeg")),
            "photo.webp"
        );
        assert_eq!(
            ensure_filename_extension("file.1", Some("image/png")),
            "file.1.png"
        );
        assert_eq!(
            ensure_filename_extension("sample.torrent", Some("application/x-bittorrent")),
            "sample.torrent"
        );
    }

    #[test]
    fn test_extract_gallery_primary_image() {
        let html = r#"
        <html>
          <head>
            <meta property="og:image" content="https://cdn.example.com/thumb/small.jpg" />
          </head>
          <body>
            <img src="https://ehgt.org/g/p.png" width="30" height="30" />
            <div id="i3">
              <a href="next">
                <img id="img" src="https://img.example.net/h/abc/keystamp=123&amp;fileindex=456/01.jpg" style="height:1800px;width:1280px" />
              </a>
            </div>
          </body>
        </html>
        "#;
        let base = Url::parse("https://e-hentai.org/s/abc123/4430909-1").unwrap();
        let found = extract_primary_image_url(html, &base).unwrap();
        assert_eq!(
            found,
            "https://img.example.net/h/abc/keystamp=123&fileindex=456/01.jpg"
        );
    }

    #[test]
    fn test_extract_og_image_fallback() {
        let html = r#"
        <html>
          <head>
            <meta property="og:image" content="/media/full_pic.png?token=a&amp;b=2" />
          </head>
          <body><img src="/static/logo.png" /></body>
        </html>
        "#;
        let base = Url::parse("https://gallery.example.com/view/99").unwrap();
        let found = extract_primary_image_url(html, &base).unwrap();
        assert_eq!(
            found,
            "https://gallery.example.com/media/full_pic.png?token=a&b=2"
        );
    }
}
