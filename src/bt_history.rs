use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 记录已经 100% 下载完成的 BT 任务，用于：
/// 1) 重启前检测本地文件是否已被用户解压删除或移走，防止 librqbit 自动重建空文件并从 0% 重新下载；
/// 2) 将已移走文件的完成任务平滑归档到「已完成」列表，保留记录且零磁盘/网络占用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedBtRecord {
    pub id: u64,
    pub info_hash: String,
    pub name: String,
    pub output_folder: PathBuf,
    /// 该任务中已勾选下载的文件相对路径列表
    #[serde(default)]
    pub files: Vec<String>,
    pub total_bytes: u64,
    #[serde(default)]
    pub uploaded_bytes: u64,
    pub completed_ts: u64,
    /// true 表示已从 librqbit session 中摘除，仅在「已完成」分组中作为历史记录保留
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Default)]
pub struct BtCompletedStore {
    state_file: PathBuf,
    next_id: u64,
    /// key: 小写 info_hash
    by_hash: HashMap<String, CompletedBtRecord>,
}

impl BtCompletedStore {
    pub fn load_or_new(state_file: PathBuf) -> Self {
        let mut by_hash = HashMap::new();
        let mut next_id = 1u64;

        if let Ok(raw) = std::fs::read_to_string(&state_file)
            && let Ok(list) = serde_json::from_str::<Vec<CompletedBtRecord>>(&raw)
        {
            for mut rec in list {
                rec.info_hash = rec.info_hash.to_ascii_lowercase();
                next_id = next_id.max(rec.id + 1);
                by_hash.insert(rec.info_hash.clone(), rec);
            }
        }

        Self {
            state_file,
            next_id,
            by_hash,
        }
    }

    pub fn save(&self) {
        let mut list: Vec<&CompletedBtRecord> = self.by_hash.values().collect();
        list.sort_by_key(|r| r.id);
        if let Some(parent) = self.state_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let tmp = self.state_file.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.state_file);
            }
        }
    }

    /// 记录某个 BT 任务已 100% 完成；返回 `true` 表示这是首次记录完成（或从归档重新下载完成）
    pub fn record_completed(
        &mut self,
        info_hash: &str,
        name: String,
        output_folder: PathBuf,
        files: Vec<String>,
        total_bytes: u64,
        uploaded_bytes: u64,
    ) -> bool {
        let key = info_hash.to_ascii_lowercase();
        if let Some(existing) = self.by_hash.get_mut(&key) {
            let became_active_complete = existing.archived;
            let mut changed = became_active_complete;
            if existing.archived {
                existing.archived = false;
            }
            if existing.name != name && !name.is_empty() {
                existing.name = name;
                changed = true;
            }
            if existing.output_folder != output_folder {
                existing.output_folder = output_folder;
                changed = true;
            }
            if !files.is_empty() && existing.files != files {
                existing.files = files;
                changed = true;
            }
            if total_bytes > 0 && existing.total_bytes != total_bytes {
                existing.total_bytes = total_bytes;
                changed = true;
            }
            if uploaded_bytes > existing.uploaded_bytes {
                existing.uploaded_bytes = uploaded_bytes;
                changed = true;
            }
            if changed {
                self.save();
            }
            return became_active_complete;
        }

        let id = self.next_id;
        self.next_id += 1;
        self.by_hash.insert(
            key.clone(),
            CompletedBtRecord {
                id,
                info_hash: key,
                name,
                output_folder,
                files,
                total_bytes,
                uploaded_bytes,
                completed_ts: now_unix_secs(),
                archived: false,
            },
        );
        self.save();
        true
    }

    pub fn remove_by_hash(&mut self, info_hash: &str) {
        let key = info_hash.to_ascii_lowercase();
        if self.by_hash.remove(&key).is_some() {
            self.save();
        }
    }

    pub fn remove_by_id(&mut self, id: u64) -> bool {
        let key = self
            .by_hash
            .values()
            .find(|r| r.id == id)
            .map(|r| r.info_hash.clone());
        if let Some(k) = key {
            self.by_hash.remove(&k);
            self.save();
            true
        } else {
            false
        }
    }

    pub fn archived_records(&self) -> Vec<CompletedBtRecord> {
        let mut out: Vec<CompletedBtRecord> = self
            .by_hash
            .values()
            .filter(|r| r.archived)
            .cloned()
            .collect();
        out.sort_by_key(|r| r.id);
        out
    }

    /// 在 librqbit `Session` 启动前检查 `session.json`：
    /// 若某个曾经 100% 完成过的 BT 任务，其本地文件已被用户移动/解压删除，
    /// 则将其从 `session.json` 中安全摘除并转为归档记录，避免重启后自动重建空文件重新下载！
    pub fn prune_moved_completed_from_session(&mut self, session_dir: &Path) -> Vec<String> {
        let session_file = session_dir.join("session.json");
        let Ok(raw) = std::fs::read_to_string(&session_file) else {
            return Vec::new();
        };
        let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Vec::new();
        };
        let Some(torrents_map) = root.get_mut("torrents").and_then(|v| v.as_object_mut()) else {
            return Vec::new();
        };

        let mut keys_to_remove = Vec::new();
        let mut pruned_names = Vec::new();
        let mut hashes_to_clean = Vec::new();

        for (tid_key, entry) in torrents_map.iter() {
            let Some(hash_raw) = entry.get("info_hash").and_then(|v| v.as_str()) else {
                continue;
            };
            let hash_lower = hash_raw.to_ascii_lowercase();
            let Some(rec) = self.by_hash.get_mut(&hash_lower) else {
                continue;
            };

            let out_dir = entry
                .get("output_folder")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| rec.output_folder.clone());

            // 只要该已完成任务记录的任一输出文件已经不在原目录，就不交给 librqbit 重下
            let any_missing = !rec.files.is_empty()
                && rec.files.iter().any(|rel| !out_dir.join(rel).exists());

            if any_missing {
                rec.archived = true;
                keys_to_remove.push(tid_key.clone());
                pruned_names.push(rec.name.clone());
                hashes_to_clean.push(hash_lower);
            }
        }

        if keys_to_remove.is_empty() {
            return Vec::new();
        }

        for k in &keys_to_remove {
            torrents_map.remove(k);
        }

        if let Ok(updated_json) = serde_json::to_string(&root) {
            let tmp = session_file.with_extension("json.tmp");
            if std::fs::write(&tmp, updated_json).is_ok() {
                let _ = std::fs::rename(&tmp, &session_file);
            }
        }

        for hash in hashes_to_clean {
            let _ = std::fs::remove_file(session_dir.join(format!("{hash}.torrent")));
            let _ = std::fs::remove_file(session_dir.join(format!("{hash}.bitv")));
        }

        self.save();
        pruned_names
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prune_moved_completed_bt_prevents_redownload_while_keeping_intact() {
        let base = std::env::temp_dir().join(format!("rbit_bt_hist_test_{}", now_unix_secs()));
        let _ = std::fs::remove_dir_all(&base);
        let session_dir = base.join("session");
        let dl_dir = base.join("downloads");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();

        // intact.zip 仍在硬盘上；deleted.zip 已被用户解压后删掉
        std::fs::write(dl_dir.join("intact.zip"), b"ok").unwrap();

        let hash_deleted = "d0048d3d4197ce81931ba18aff9c047c3fbd64d9";
        let hash_intact = "7338f843702b354ed80b4de01c0ba68d283cde0e";

        let session_json = serde_json::json!({
            "torrents": {
                "0": {
                    "info_hash": hash_deleted,
                    "output_folder": dl_dir.to_string_lossy(),
                    "is_paused": false
                },
                "1": {
                    "info_hash": hash_intact,
                    "output_folder": dl_dir.to_string_lossy(),
                    "is_paused": false
                }
            }
        });
        std::fs::write(
            session_dir.join("session.json"),
            serde_json::to_string(&session_json).unwrap(),
        )
        .unwrap();
        std::fs::write(session_dir.join(format!("{hash_deleted}.bitv")), b"bitv").unwrap();
        std::fs::write(session_dir.join(format!("{hash_deleted}.torrent")), b"tor").unwrap();

        let hist_file = base.join("bt_completed.json");
        let mut store = BtCompletedStore::load_or_new(hist_file.clone());
        assert!(store.record_completed(
            hash_deleted,
            "deleted.zip".to_string(),
            dl_dir.clone(),
            vec!["deleted.zip".to_string()],
            100_000,
            50_000,
        ));
        assert!(store.record_completed(
            hash_intact,
            "intact.zip".to_string(),
            dl_dir.clone(),
            vec!["intact.zip".to_string()],
            200_000,
            10_000,
        ));

        // 模拟程序重启前校验
        let mut store2 = BtCompletedStore::load_or_new(hist_file);
        let pruned = store2.prune_moved_completed_from_session(&session_dir);
        assert_eq!(pruned, vec!["deleted.zip".to_string()]);

        // deleted.zip 应已从 session.json 移除并归档，intact.zip 仍留在 session.json 继续做种
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(session_dir.join("session.json")).unwrap())
                .unwrap();
        let map = after["torrents"].as_object().unwrap();
        assert!(!map.contains_key("0"));
        assert!(map.contains_key("1"));
        assert!(!session_dir.join(format!("{hash_deleted}.bitv")).exists());
        assert!(!session_dir.join(format!("{hash_deleted}.torrent")).exists());

        let archived = store2.archived_records();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].info_hash, hash_deleted);

        let _ = std::fs::remove_dir_all(&base);
    }
}
