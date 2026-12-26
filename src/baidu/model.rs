//! 百度网盘通用数据模型与云端路径工具函数

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountInfo {
    pub username: String,
    pub uk: u64,
    /// 0 = 普通用户, 1 = 会员, 2 = 超级会员
    pub vip_type: i32,
}

impl AccountInfo {
    pub fn vip_label(&self) -> &'static str {
        match self.vip_type {
            2 => "SVIP",
            1 => "VIP",
            _ => "普通用户",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuotaInfo {
    pub total: u64,
    pub used: u64,
}

impl QuotaInfo {
    pub fn ratio(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteEntry {
    pub fs_id: u64,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub mtime: i64,
    pub category: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Folder,
    Video,
    Audio,
    Image,
    Archive,
    Document,
    Code,
    App,
    Other,
}

impl FileKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Folder => "目录",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Image => "图片",
            Self::Archive => "压缩",
            Self::Document => "文档",
            Self::Code => "代码",
            Self::App => "程序",
            Self::Other => "文件",
        }
    }
}

impl RemoteEntry {
    pub fn kind(&self) -> FileKind {
        file_kind_of(&self.name, self.is_dir, self.category)
    }
}

pub fn file_kind_of(name: &str, is_dir: bool, category: i32) -> FileKind {
    if is_dir {
        return FileKind::Folder;
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "flv" | "wmv" | "webm" | "m2ts" | "mts" | "rmvb" => {
            FileKind::Video
        }
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "ape" => FileKind::Audio,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "heic" => {
            FileKind::Image
        }
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "iso" | "zst" => FileKind::Archive,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub"
        | "mobi" => FileKind::Document,
        "rs" | "py" | "js" | "ts" | "tsx" | "c" | "cpp" | "h" | "go" | "java" | "json"
        | "toml" | "yaml" | "yml" | "sh" | "ps1" => FileKind::Code,
        "exe" | "msi" | "apk" | "dmg" | "deb" | "rpm" => FileKind::App,
        _ => match category {
            1 => FileKind::Video,
            2 => FileKind::Audio,
            3 => FileKind::Image,
            4 => FileKind::Document,
            5 => FileKind::App,
            _ => FileKind::Other,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Name,
    Size,
    Time,
}

impl SortField {
    pub fn api_order(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Time => "time",
        }
    }
}

/// 目录永远排在文件前面，再按字段排序
pub fn sort_entries(entries: &mut [RemoteEntry], field: SortField, desc: bool) {
    entries.sort_by(|a, b| {
        match (a.is_dir, b.is_dir) {
            (true, false) => return std::cmp::Ordering::Less,
            (false, true) => return std::cmp::Ordering::Greater,
            _ => {}
        }
        let ord = match field {
            SortField::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortField::Size => a.size.cmp(&b.size),
            SortField::Time => a.mtime.cmp(&b.mtime),
        };
        if desc { ord.reverse() } else { ord }
    });
}

pub fn normalize_remote_path(path: &str) -> String {
    let parts: Vec<&str> = path.trim().split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

#[cfg(test)]
pub fn join_remote_path(dir: &str, name: &str) -> String {
    let clean_name = name.trim_matches('/');
    let clean_dir = normalize_remote_path(dir);
    if clean_name.is_empty() {
        clean_dir
    } else if clean_dir == "/" {
        format!("/{clean_name}")
    } else {
        format!("{clean_dir}/{clean_name}")
    }
}

pub fn parent_remote_path(path: &str) -> String {
    let norm = normalize_remote_path(path);
    match norm.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => norm[..idx].to_string(),
    }
}

/// 面包屑：`[("全部文件", "/"), ("工作", "/工作"), ...]`
pub fn breadcrumb_segments(path: &str) -> Vec<(String, String)> {
    let norm = normalize_remote_path(path);
    let mut out = vec![("全部文件".to_string(), "/".to_string())];
    let mut acc = String::new();
    for seg in norm.split('/').filter(|s| !s.is_empty()) {
        acc.push('/');
        acc.push_str(seg);
        out.push((seg.to_string(), acc.clone()));
    }
    out
}

pub fn format_timestamp(ts: i64) -> String {
    use chrono::TimeZone;
    if ts <= 0 {
        return "-".to_string();
    }
    match chrono::Local.timestamp_opt(ts, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_path_helpers() {
        assert_eq!(normalize_remote_path(""), "/");
        assert_eq!(normalize_remote_path("///a//b/"), "/a/b");
        assert_eq!(join_remote_path("/", "x.txt"), "/x.txt");
        assert_eq!(join_remote_path("/docs/", "a.pdf"), "/docs/a.pdf");
        assert_eq!(parent_remote_path("/docs/a.pdf"), "/docs");
        assert_eq!(parent_remote_path("/docs"), "/");
        let crumbs = breadcrumb_segments("/工作/2026");
        assert_eq!(crumbs.len(), 3);
        assert_eq!(crumbs[2], ("2026".to_string(), "/工作/2026".to_string()));
    }

    #[test]
    fn test_dirs_sorted_first() {
        let mk = |name: &str, is_dir: bool, size: u64| RemoteEntry {
            fs_id: 1,
            path: format!("/{name}"),
            name: name.to_string(),
            size,
            is_dir,
            mtime: 0,
            category: 6,
        };
        let mut list = vec![mk("b.zip", false, 9), mk("A", true, 0), mk("a.txt", false, 1)];
        sort_entries(&mut list, SortField::Size, true);
        assert!(list[0].is_dir);
        assert_eq!(list[1].name, "b.zip");
    }
}
