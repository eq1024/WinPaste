use tauri::{AppHandle, Manager, Emitter, State};
use crate::app_state::{SessionHistory, AppDataDir, EncryptionQueueState};
use crate::database::{self, DbState, has_sensitive_tag};
use crate::infrastructure::repository::clipboard_repo::ClipboardRepository;
use crate::infrastructure::repository::tag_repo::TagRepository;
use crate::error::{AppResult, AppError};
use crate::services::encryption_queue::{EncryptionAction, EncryptionJob};
use serde_json;

fn truncate_chars_with_suffix(text: &str, max_chars: usize, suffix: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&text[..cut]);
    out.push_str(suffix);
    out
}

#[tauri::command]
pub fn toggle_clipboard_pin(
    app_handle: AppHandle,
    state: State<'_, DbState>,
    session: State<'_, SessionHistory>,
    app_data_dir: State<'_, AppDataDir>,
    id: i64,
    is_pinned: bool,
) -> AppResult<()> {
    let mut real_id = id;
    let mut entry_to_save = None;

    {
        let mut session_items = session.inner().0.lock().unwrap();
        if let Some(item) = session_items.iter_mut().find(|i| i.id == id) {
            item.is_pinned = is_pinned;
            if id < 0 && is_pinned {
                entry_to_save = Some(item.clone());
            }
        }
    }
    
    // 先取 data_dir 再拿 DB 锁：不要在持有 DB 锁时获取 AppDataDir 锁，
    // 和其他路径保持同一锁序，避免 ABBA 死锁。
    let data_dir = app_data_dir.0.lock().unwrap().clone();
    let conn = state.conn.lock().unwrap();

    if let Some(entry) = entry_to_save {
        if let Ok(new_id) = state.repo.save_with_conn(&conn, &entry, Some(&data_dir)) {
             real_id = new_id;
             if let Ok(deleted_ids) = state.repo.enforce_limit_with_conn(&conn, Some(&data_dir)) {
                 for deleted_id in deleted_ids {
                     let _ = app_handle.emit("clipboard-removed", deleted_id);
                 }
             }
             {
                 let mut session_items = session.inner().0.lock().unwrap();
                 if let Some(item) = session_items.iter_mut().find(|i| i.id == id) {
                     item.id = new_id;
                 }
             }
        }
    }

    if real_id > 0 {
        state.repo.toggle_pin_with_conn(&conn, real_id, is_pinned).map_err(AppError::from)?;
    }
    Ok(())
}

#[tauri::command]
pub fn update_tags(app_handle: AppHandle, state: State<'_, DbState>, session: State<'_, SessionHistory>, app_data_dir: State<'_, AppDataDir>, id: i64, tags: Vec<String>) -> AppResult<i64> {
    if id < 0 {
        // 锁内只取快照,不碰数据库:持有 session 锁期间访问 DB 会与
        // pipeline.rs 的锁序(DB → Session)相反,并发时形成 ABBA 死锁(#53)。
        let snapshot = {
            let session_items = session.inner().0.lock().unwrap();
            let Some(index) = session_items.iter().position(|item| item.id == id) else {
                return Err(AppError::Validation("Item not found".to_string()));
            };
            let mut item = session_items[index].clone();
            item.tags = tags;
            item
        };

        let data_dir = app_data_dir.0.lock().unwrap().clone();
        let new_id = state.repo.save(&snapshot, Some(&data_dir))?;

        // 短暂重拿锁回写;期间条目若已被清空则跳过(记录已在库中)
        {
            let mut session_items = session.inner().0.lock().unwrap();
            if let Some(item) = session_items.iter_mut().find(|i| i.id == id) {
                item.id = new_id;
                item.tags = snapshot.tags;
            }
        }
        return Ok(new_id);
    }

    let old_sensitive = {
        let conn = state.conn.lock().unwrap();
        let tags_json: Option<String> = conn
            .query_row("SELECT tags FROM clipboard_history WHERE id = ?", [id], |row| row.get(0))
            .ok();
        let prev_tags: Vec<String> = tags_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default();
        has_sensitive_tag(&prev_tags)
    };

    let new_sensitive = has_sensitive_tag(&tags);
    state.tag_repo.update_entry_tags(id, tags).map_err(AppError::from)?;
    if old_sensitive != new_sensitive {
        let queue = app_handle.state::<EncryptionQueueState>();
        let action = if new_sensitive {
            EncryptionAction::Encrypt
        } else {
            EncryptionAction::Decrypt
        };
        queue.0.enqueue(EncryptionJob { id, action });
    }
    Ok(id)
}

#[tauri::command]
pub async fn add_manual_item(
    app_handle: AppHandle,
    state: State<'_, DbState>,
    content: String,
    content_type: String,
    tags: Vec<String>,
) -> AppResult<i64> {
    let preview = truncate_chars_with_suffix(&content, 200, "...");
    
    let entry = database::ClipboardEntry {
        id: 0,
        content_type,
        content,
        html_content: None,
        source_app: "Manual".to_string(),
        source_app_path: None,
        source_file_path: None,
        timestamp: chrono::Utc::now().timestamp_millis(),
        preview,
        is_pinned: false,
        tags,
        use_count: 0,
        is_external: false,
        pinned_order: 0,
        file_preview_exists: true,
    };
    
    let app_data_dir = app_handle.state::<AppDataDir>();
    let data_dir = app_data_dir.0.lock().unwrap().clone();
    let new_id = state.repo.save(&entry, Some(&data_dir))?;
    let _ = app_handle.emit("clipboard-changed", ());
    Ok(new_id)
}

#[tauri::command]
pub async fn update_item_content(
    app_handle: AppHandle,
    state: State<'_, DbState>,
    session: State<'_, SessionHistory>,
    id: i64,
    new_content: String,
) -> AppResult<()> {
    let preview = truncate_chars_with_suffix(&new_content, 500, "...");
    
    {
        let mut session_items = session.inner().0.lock().unwrap();
        if let Some(item) = session_items.iter_mut().find(|i| i.id == id) {
            item.content = new_content.clone();
            item.preview = preview.clone();
        }
    }

    state.repo.update_entry_content(id, &new_content, &preview).map_err(AppError::from)?;
    let _ = app_handle.emit("clipboard-changed", ());
    Ok(())
}
