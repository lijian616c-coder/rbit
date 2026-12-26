//! 百度网盘集成模块（独立 feature `baidu` 控制）

pub mod api;
pub mod manager;
pub mod model;
pub mod qr;
pub mod session;
pub mod share;

pub use manager::{BaiduCommand, BaiduManager, BaiduViewState};
pub use share::is_baidu_share_url;
