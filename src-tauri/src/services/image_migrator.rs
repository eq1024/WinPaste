use std::thread;
use std::time::Duration;
use rusqlite::params;
use tauri::{AppHandle, Manager};

use crate::app_state::AppDataDir;
use crate::database::{
    calc_image_hash_from_dynamic, has_sensitive_tag, is_attachment_uri, resolve_attachment_path,
    save_image_bytes_to_attachment, DbState, ENCRYPT_PREFIX,
};
use crate::infrastructure::encryption;
use crate::infrastructure::repository::settings_repo::SettingsRepository;
use crate::services::clipboard::{build_image_thumbnail_from_dynamic, decode_data_url_bytes};

// 启动低优先级后台线程将历史 data:image/ 大图落盘并补齐持久化缩略图
pub fn spawn_image_externalization(app_handle: AppHandle) {
    thread::spawn(move || run_migration(app_handle));
}

fn maybe_decrypt(value: &str) -> String {
    if value.starts_with(ENCRYPT_PREFIX) {
        encryption::decrypt_value(value).unwrap_or_else(|| value.to_string())
    } else {
        value.to_string()
    }
}

fn maybe_encrypt(value: &str) -> String {
    #[cfg(not(feature = "portable"))]
    {
        if value.starts_with(ENCRYPT_PREFIX) {
            return value.to_string();
        }
        encryption::encrypt_value(value).unwrap_or_else(|| value.to_string())
    }
    #[cfg(feature = "portable")]
    {
        value.to_string()
    }
}

fn run_migration(app_handle: AppHandle) {
    let db_state = app_handle.state::<DbState>();
    let done = db_state
        .settings_repo
        .get("db.image_externalize_done")
        .unwrap_or(None)
        .unwrap_or_else(|| "false".to_string());
    if done == "true" {
        return;
    }

    // 延后启动避免抢占首屏加载 I/O
    thread::sleep(Duration::from_secs(2));

    let data_dir = match app_handle.try_state::<AppDataDir>() {
        Some(d) => d.0.lock().unwrap().clone(),
        None => return,
    };

    let mut cursor_id: i64 = 0;
    let batch_size: i64 = 5;

    loop {
        let batch: Vec<(i64, String, String, String)> = {
            let Ok(conn) = db_state.conn.lock() else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            let mut stmt = match conn.prepare(
                "SELECT id, content, preview, tags FROM clipboard_history \
                 WHERE id > ?1 \
                   AND content_type = 'image' \
                   AND content NOT LIKE 'data:image/svg%' \
                   AND (content LIKE 'data:image/%' OR (content LIKE 'attachment://%' AND preview NOT LIKE 'data:%')) \
                 ORDER BY id ASC \
                 LIMIT ?2",
            ) {
                Ok(s) => s,
                Err(_) => break,
            };
            let rows = match stmt.query_map(params![cursor_id, batch_size], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3).unwrap_or_else(|_| "[]".to_string()),
                ))
            }) {
                Ok(r) => r,
                Err(_) => break,
            };
            rows.filter_map(Result::ok).collect()
        };

        if batch.is_empty() {
            break;
        }

        for (id, content_raw, preview_raw, tags_json) in batch {
            cursor_id = id;
            let content_plain = maybe_decrypt(&content_raw);
            let preview_plain = maybe_decrypt(&preview_raw);
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let sensitive = has_sensitive_tag(&tags);

            let mut next_content: Option<String> = None;
            let mut next_preview: Option<String> = None;
            let mut next_hash: Option<i64> = None;

            if content_plain.starts_with("data:image/") && !content_plain.starts_with("data:image/svg") {
                if let Some((bytes, ext)) = decode_data_url_bytes(&content_plain) {
                    if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                        next_hash = Some(calc_image_hash_from_dynamic(&dyn_img));
                        if !preview_plain.starts_with("data:") {
                            next_preview = build_image_thumbnail_from_dynamic(&dyn_img, 160);
                        }
                    }
                    if let Some(uri) = save_image_bytes_to_attachment(&bytes, &ext, &data_dir) {
                        next_content = Some(uri);
                    }
                }
            } else if is_attachment_uri(&content_plain) && !preview_plain.starts_with("data:") {
                if let Some(path) = resolve_attachment_path(&content_plain, &data_dir) {
                    if let Ok(dyn_img) = image::open(path) {
                        next_preview = build_image_thumbnail_from_dynamic(&dyn_img, 160);
                    }
                }
            }

            if next_content.is_none() && next_preview.is_none() {
                continue;
            }

            let Ok(conn) = db_state.conn.lock() else {
                continue;
            };
            let final_content = match next_content {
                Some(ref c) if sensitive => maybe_encrypt(c),
                Some(ref c) => c.clone(),
                None => content_raw,
            };
            let final_preview = match next_preview {
                Some(ref p) if sensitive => maybe_encrypt(p),
                Some(ref p) => p.clone(),
                None => preview_raw,
            };
            if let Some(h) = next_hash {
                let _ = conn.execute(
                    "UPDATE clipboard_history SET content = ?1, preview = ?2, content_hash = ?3, is_external = 0 WHERE id = ?4",
                    params![final_content, final_preview, h, id],
                );
            } else {
                let _ = conn.execute(
                    "UPDATE clipboard_history SET content = ?1, preview = ?2 WHERE id = ?3",
                    params![final_content, final_preview, id],
                );
            }
            drop(conn);
            thread::sleep(Duration::from_millis(20));
        }

        thread::sleep(Duration::from_millis(60));
    }

    let _ = db_state.settings_repo.set("db.image_externalize_done", "true");

    // 分批增量回收历史大图释放出的数据库页
    for _ in 0..32 {
        let freed = {
            let Ok(conn) = db_state.conn.lock() else { break };
            let before: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
            if before <= 0 {
                break;
            }
            let _ = conn.execute_batch("PRAGMA incremental_vacuum(256);");
            let after: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
            before - after
        };
        if freed <= 0 {
            break;
        }
        thread::sleep(Duration::from_millis(60));
    }
    if let Ok(conn) = db_state.conn.lock() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    };
}
