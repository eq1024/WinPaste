use rusqlite::Connection;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use crate::domain::models::ClipboardEntry;
use crate::infrastructure::encryption;
use crate::database::{
    calc_image_hash, calc_image_hash_from_path, calc_text_hash, has_sensitive_tag,
    is_attachment_uri, is_text_type, resolve_attachment_path, save_data_url_to_attachment,
    ENCRYPT_PREFIX,
};
use rusqlite::params;
use crate::infrastructure::repository::settings_repo::SqliteSettingsRepository;
use urlencoding::decode;

const RICH_IMAGE_FALLBACK_PREFIX: &str = "<!--WINPASTE_RICH_IMAGE:";
const RICH_IMAGE_FALLBACK_SUFFIX: &str = "-->";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn is_syncable_content_type(content_type: &str) -> bool {
    matches!(content_type, "text" | "code" | "url" | "rich_text" | "image")
}

/// Search generation counter. Every new keystroke search bumps this once;
/// an in-flight search compares its captured generation at batch boundaries
/// and bails out early when a newer search superseded it. Without this,
/// every debounced keystroke queued a full table scan + decrypt scan on the
/// single connection mutex, and paste operations (which need the same
/// mutex) had to wait for the whole backlog.
static SEARCH_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn bump_search_generation() {
    SEARCH_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn current_search_generation() -> u64 {
    SEARCH_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

fn is_search_stale(gen: u64) -> bool {
    current_search_generation() != gen
}

/// Build an FTS5 MATCH expression with LIKE-equivalent substring semantics:
/// the whole term becomes one double-quoted phrase, which the trigram
/// tokenizer treats as a literal substring pattern (works for CJK too,
/// unlike token-prefix matching). Returns None for terms the trigram
/// tokenizer cannot match (< 3 characters) — callers fall back to the
/// legacy LIKE scan for those.
fn build_fts_match(term: &str) -> Option<String> {
    let trimmed = term.trim();
    if trimmed.chars().count() < 3 {
        return None;
    }
    Some(format!("\"{}\"", trimmed.replace('"', "\"\"")))
}

/// Raw search row as read from SQLite (content/preview/html still possibly
/// encrypted). Decryption happens after the connection lock is released.
type SearchRawRow = (
    i64,            // id
    String,         // content_type
    String,         // content
    Option<String>, // html_content
    String,         // source_app
    i64,            // timestamp
    String,         // preview
    i32,            // is_pinned
    String,         // tags JSON
    i32,            // use_count
    i32,            // is_external
    i64,            // pinned_order
    Option<String>, // source_app_path
    Option<String>, // source_file_path
);

/// Column list shared by every search query shape (LIKE / FTS / sensitive
/// scan). Order must match `map_search_row`.
// 搜索查询中跳过非 SVG 的 data: 大图和已有缩略图的 attachment:// 原图路径读取
const SEARCH_SELECT_COLS: &str = "ch.id, ch.content_type, CASE WHEN ch.content_type = 'image' AND ch.content LIKE 'data:%' AND ch.content NOT LIKE 'data:image/svg%' THEN '' WHEN ch.content_type = 'image' AND ch.content LIKE 'attachment://%' AND ch.preview LIKE 'data:%' THEN '' ELSE ch.content END, ch.html_content, ch.source_app, ch.timestamp, ch.preview, ch.is_pinned, ch.tags, ch.use_count, ch.is_external, ch.pinned_order, ch.source_app_path, ch.source_file_path";

/// Run a search query and collect raw rows. The caller holds the connection
/// lock; keep this strictly to SQL I/O (no decryption) so the lock is held
/// for the shortest possible time.
fn run_search_query(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<SearchRawRow>, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = stmt.query_map(params, map_search_row).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

fn map_search_row(row: &rusqlite::Row) -> rusqlite::Result<SearchRawRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3).ok(),
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get::<_, String>(8).unwrap_or_else(|_| "[]".to_string()),
        row.get(9).unwrap_or(0),
        row.get(10)?,
        row.get(11).unwrap_or(0),
        row.get(12).unwrap_or(None),
        row.get(13).unwrap_or(None),
    ))
}


pub trait ClipboardRepository {
    fn save(&self, entry: &ClipboardEntry, data_dir: Option<&std::path::Path>) -> Result<i64, String>;
    fn get_history(&self, limit: i32, offset: i32, content_type: Option<&str>) -> Result<Vec<ClipboardEntry>, String>;
    fn search(&self, query: &str, limit: i32) -> Result<Vec<ClipboardEntry>, String>;
    fn delete(&self, id: i64, data_dir: Option<&std::path::Path>) -> Result<(), String>;
    fn clear(&self, data_dir: Option<&std::path::Path>) -> Result<(), String>;
    fn get_count(&self) -> Result<i64, String>;
    fn increment_use_count(&self, id: i64) -> Result<(), String>;
    fn touch_entry(&self, id: i64, timestamp: i64) -> Result<(), String>;
    fn toggle_pin(&self, id: i64, is_pinned: bool) -> Result<(), String>;
    fn update_pinned_order(&self, orders: Vec<(i64, i64)>) -> Result<(), String>;
    fn get_entry_by_id(&self, id: i64) -> Result<Option<ClipboardEntry>, String>;
    fn get_entry_by_content(&self, content: &str, content_type: Option<&str>) -> Result<Option<i64>, String>;
    fn update_entry_content(&self, id: i64, content: &str, preview: &str) -> Result<(), String>;
    fn get_entry_content(&self, id: i64) -> Result<Option<String>, String>;
    fn get_entry_content_full(&self, id: i64) -> Result<Option<(String, String)>, String>;
    fn get_entry_content_with_html(&self, id: i64) -> Result<Option<(String, String, Option<String>)>, String>;
}

pub struct SqliteClipboardRepository {
    conn: Arc<Mutex<Connection>>,
}


impl SqliteClipboardRepository {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    pub fn encrypt_entry_with_conn(&self, conn: &Connection, id: i64) -> Result<(), String> {
        let (content_raw, preview_raw, html_raw, content_type, content_hash): (String, String, Option<String>, String, i64) =
            conn.query_row(
                "SELECT content, preview, html_content, content_type, content_hash FROM clipboard_history WHERE id = ?",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2).ok(), row.get(3)?, row.get(4)?)),
            ).map_err(|e| e.to_string())?;

        let already_encrypted = content_raw.starts_with(ENCRYPT_PREFIX)
            && preview_raw.starts_with(ENCRYPT_PREFIX)
            && html_raw
                .as_ref()
                .map(|h| h.starts_with(ENCRYPT_PREFIX))
                .unwrap_or(true);
        if already_encrypted {
            return Ok(());
        }

        let content_plain = self.maybe_decrypt_text(&content_raw);
        let preview_plain = self.maybe_decrypt_text(&preview_raw);
        let html_plain = html_raw.map(|h| self.maybe_decrypt_text(&h));

        let content_enc = self.maybe_encrypt_text(&content_plain);
        let preview_enc = self.maybe_encrypt_text(&preview_plain);
        let html_enc = html_plain.as_ref().map(|h| self.maybe_encrypt_text(h));
        let new_hash = if is_text_type(&content_type) {
            calc_text_hash(&content_plain) as i64
        } else {
            content_hash
        };

        conn.execute(
            "UPDATE clipboard_history SET content = ?, preview = ?, html_content = ?, content_hash = ? WHERE id = ?",
            params![content_enc, preview_enc, html_enc, new_hash, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn decrypt_entry_with_conn(&self, conn: &Connection, id: i64) -> Result<(), String> {
        let (content_raw, preview_raw, html_raw, content_type, content_hash): (String, String, Option<String>, String, i64) =
            conn.query_row(
                "SELECT content, preview, html_content, content_type, content_hash FROM clipboard_history WHERE id = ?",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2).ok(), row.get(3)?, row.get(4)?)),
            ).map_err(|e| e.to_string())?;

        let any_encrypted = content_raw.starts_with(ENCRYPT_PREFIX)
            || preview_raw.starts_with(ENCRYPT_PREFIX)
            || html_raw
                .as_ref()
                .map(|h| h.starts_with(ENCRYPT_PREFIX))
                .unwrap_or(false);
        if !any_encrypted {
            return Ok(());
        }

        let content_plain = self.maybe_decrypt_text(&content_raw);
        let preview_plain = self.maybe_decrypt_text(&preview_raw);
        let html_plain = html_raw.map(|h| self.maybe_decrypt_text(&h));
        let new_hash = if is_text_type(&content_type) {
            calc_text_hash(&content_plain) as i64
        } else {
            content_hash
        };

        conn.execute(
            "UPDATE clipboard_history SET content = ?, preview = ?, html_content = ?, content_hash = ? WHERE id = ?",
            params![content_plain, preview_plain, html_plain, new_hash, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn sync_entry_tags_with_conn(
        &self,
        conn: &Connection,
        entry_id: i64,
        tags: &[String],
    ) -> Result<(), String> {
        conn.execute("DELETE FROM entry_tags WHERE entry_id = ?", params![entry_id])
            .map_err(|e| e.to_string())?;
        for tag in tags {
            let clean = tag.trim();
            if clean.is_empty() {
                continue;
            }
            conn.execute(
                "INSERT OR IGNORE INTO entry_tags (entry_id, tag) VALUES (?1, ?2)",
                params![entry_id, clean],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn upsert_tombstone_with_conn(
        &self,
        conn: &Connection,
        content_type: &str,
        content_hash: i64,
        deleted_at: i64,
    ) -> Result<(), String> {
        if !is_syncable_content_type(content_type) || content_hash == 0 {
            return Ok(());
        }

        conn.execute(
            "INSERT INTO cloud_sync_tombstones (content_type, content_hash, deleted_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(content_type, content_hash)
             DO UPDATE SET deleted_at = MAX(cloud_sync_tombstones.deleted_at, excluded.deleted_at)",
            params![content_type, content_hash, deleted_at],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn clear_tombstone_with_conn(
        &self,
        conn: &Connection,
        content_type: &str,
        content_hash: i64,
    ) -> Result<(), String> {
        if !is_syncable_content_type(content_type) || content_hash == 0 {
            return Ok(());
        }

        conn.execute(
            "DELETE FROM cloud_sync_tombstones WHERE content_type = ?1 AND content_hash = ?2",
            params![content_type, content_hash],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn maybe_encrypt_text(&self, value: &str) -> String {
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

    fn maybe_decrypt_text(&self, value: &str) -> String {
        if value.starts_with(ENCRYPT_PREFIX) {
            encryption::decrypt_value(value).unwrap_or_else(|| value.to_string())
        } else {
            value.to_string()
        }
    }

    /// Build an entry from a raw search row, decrypting on the way. Pure
    /// CPU work — never call this while holding the connection lock.
    fn search_raw_row_to_entry(&self, row: SearchRawRow) -> ClipboardEntry {
        let (
            id, content_type, content_raw, html_raw, source_app, timestamp,
            preview_raw, is_pinned, tags_str, use_count, is_external,
            pinned_order, source_app_path, source_file_path,
        ) = row;
        ClipboardEntry {
            id,
            content_type,
            content: self.maybe_decrypt_text(&content_raw),
            html_content: html_raw.map(|v| self.maybe_decrypt_text(&v)),
            source_app,
            timestamp,
            preview: self.maybe_decrypt_text(&preview_raw),
            is_pinned: is_pinned == 1,
            tags: serde_json::from_str(&tags_str).unwrap_or_default(),
            use_count,
            is_external: is_external == 1,
            pinned_order,
            source_app_path,
            source_file_path,
            // No filesystem stat here — see the portable mapper below; the
            // frontend verifies external files lazily.
            file_preview_exists: true,
        }
    }

    fn extract_rich_image_fallback_payload(html: &str) -> Option<String> {
        if let Some(start) = html.rfind(RICH_IMAGE_FALLBACK_PREFIX) {
            let marker_start = start + RICH_IMAGE_FALLBACK_PREFIX.len();
            if let Some(end_rel) = html[marker_start..].find(RICH_IMAGE_FALLBACK_SUFFIX) {
                let marker_end = marker_start + end_rel;
                let payload = html[marker_start..marker_end].trim();
                if !payload.is_empty() {
                    return Some(payload.to_string());
                }
            }
        }
        None
    }

    fn fallback_payload_to_path(payload: &str) -> Option<PathBuf> {
        let value = payload.trim();
        if value.is_empty() || value.starts_with("data:image/") {
            return None;
        }

        let path_raw = if value.starts_with("file://") {
            value.trim_start_matches("file://")
        } else {
            value
        };

        let path_without_drive_prefix =
            if path_raw.starts_with('/') && path_raw.chars().nth(2) == Some(':') {
                &path_raw[1..]
            } else {
                path_raw
            };

        let decoded_path = decode(path_without_drive_prefix)
            .map(|p| p.into_owned())
            .unwrap_or_else(|_| path_without_drive_prefix.to_string());

        if decoded_path.is_empty() {
            None
        } else {
            Some(PathBuf::from(decoded_path))
        }
    }

    fn collect_attachment_paths_for_cleanup(
        &self,
        content_raw: &str,
        html_raw: Option<&str>,
        is_external: bool,
        attachments_dir: &std::path::Path,
        data_dir: &std::path::Path,
    ) -> (Option<String>, Vec<PathBuf>) {
        let mut paths = HashSet::new();
        let mut managed_uri: Option<String> = None;

        let decrypted_content = self.maybe_decrypt_text(content_raw);
        if is_attachment_uri(&decrypted_content) {
            if resolve_attachment_path(&decrypted_content, data_dir).is_some() {
                managed_uri = Some(decrypted_content);
            }
        } else if is_external {
            let content_path = PathBuf::from(decrypted_content);
            if content_path.starts_with(attachments_dir) {
                paths.insert(content_path);
            }
        }

        if let Some(html_raw_value) = html_raw {
            let html = self.maybe_decrypt_text(html_raw_value);
            if let Some(payload) = Self::extract_rich_image_fallback_payload(&html) {
                if let Some(path) = Self::fallback_payload_to_path(&payload) {
                    if path.starts_with(attachments_dir) {
                        paths.insert(path);
                    }
                }
            }
        }

        (managed_uri, paths.into_iter().collect())
    }

    // 仅在剩余历史记录不再引用该附件 URI 时返回对应物理文件路径
    fn is_attachment_uri_referenced(&self, conn: &Connection, uri: &str) -> bool {
        conn.query_row(
            "SELECT 1 FROM clipboard_history WHERE content = ?1 LIMIT 1",
            params![uri],
            |_| Ok(()),
        )
        .is_ok()
    }

    // 在事务内批量删除未置顶且无标签记录并计算无引用的孤立附件路径
    pub fn clear_and_collect_orphans(&self, data_dir: Option<&std::path::Path>) -> Result<Vec<PathBuf>, String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;

        let mut candidate_uris = HashSet::new();
        let mut candidate_files = HashSet::new();

        if let Some(dir) = data_dir {
            let attachments_dir = dir.join("attachments");
            let mut stmt = tx
                .prepare(
                    "SELECT content, html_content, is_external FROM clipboard_history \
                     WHERE is_pinned = 0 \
                       AND NOT EXISTS (SELECT 1 FROM entry_tags WHERE entry_id = clipboard_history.id) \
                       AND (content LIKE 'attachment://%' OR content LIKE ?1 OR is_external = 1 OR html_content IS NOT NULL)",
                )
                .map_err(|e| e.to_string())?;
            let enc_like = format!("{}%", ENCRYPT_PREFIX);
            let rows = stmt
                .query_map(params![enc_like], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1).ok().flatten(),
                        row.get::<_, i32>(2)? == 1,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                let (uri, files) = self.collect_attachment_paths_for_cleanup(
                    &row.0,
                    row.1.as_deref(),
                    row.2,
                    &attachments_dir,
                    dir,
                );
                if let Some(u) = uri {
                    candidate_uris.insert(u);
                }
                for f in files {
                    candidate_files.insert(f);
                }
            }
        }

        tx.execute(
            "DELETE FROM clipboard_history \
             WHERE is_pinned = 0 \
               AND NOT EXISTS (SELECT 1 FROM entry_tags WHERE entry_id = clipboard_history.id)",
            [],
        )
        .map_err(|e| e.to_string())?;

        let mut orphan_paths = Vec::new();
        if let Some(dir) = data_dir {
            if !candidate_uris.is_empty() || !candidate_files.is_empty() {
                let attachments_dir = dir.join("attachments");
                let mut active_uris = HashSet::new();
                let mut active_files = HashSet::new();
                let mut stmt = tx
                    .prepare(
                        "SELECT content, html_content, is_external FROM clipboard_history \
                         WHERE content LIKE 'attachment://%' OR content LIKE ?1 OR is_external = 1 OR html_content IS NOT NULL",
                    )
                    .map_err(|e| e.to_string())?;
                let enc_like = format!("{}%", ENCRYPT_PREFIX);
                let rows = stmt
                    .query_map(params![enc_like], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1).ok().flatten(),
                            row.get::<_, i32>(2)? == 1,
                        ))
                    })
                    .map_err(|e| e.to_string())?;
                for row in rows.flatten() {
                    let (uri, files) = self.collect_attachment_paths_for_cleanup(
                        &row.0,
                        row.1.as_deref(),
                        row.2,
                        &attachments_dir,
                        dir,
                    );
                    if let Some(u) = uri {
                        active_uris.insert(u);
                    }
                    for f in files {
                        active_files.insert(f);
                    }
                }

                for uri in candidate_uris {
                    if !active_uris.contains(&uri) {
                        if let Some(path) = resolve_attachment_path(&uri, dir) {
                            orphan_paths.push(path);
                        }
                    }
                }
                for f in candidate_files {
                    if !active_files.contains(&f) {
                        orphan_paths.push(f);
                    }
                }
            }
        }

        tx.commit().map_err(|e| e.to_string())?;
        Ok(orphan_paths)
    }

    pub fn update_entry_preview_if_empty(&self, id: i64, preview: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let (current_preview, tags_json): (String, String) = conn
            .query_row(
                "SELECT preview, tags FROM clipboard_history WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| e.to_string())?;

        let plain_current = self.maybe_decrypt_text(&current_preview);
        if plain_current.starts_with("data:") {
            return Ok(());
        }

        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        let next_preview = if has_sensitive_tag(&tags) {
            self.maybe_encrypt_text(preview)
        } else {
            preview.to_string()
        };
        conn.execute(
            "UPDATE clipboard_history SET preview = ?1 WHERE id = ?2",
            params![next_preview, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_with_conn(
        &self,
        conn: &Connection,
        entry: &ClipboardEntry,
        data_dir: Option<&std::path::Path>,
    ) -> Result<i64, String> {
        self.save_with_conn_and_hash(conn, entry, data_dir, None)
    }

    pub fn save_with_conn_and_hash(
        &self,
        conn: &Connection,
        entry: &ClipboardEntry,
        data_dir: Option<&std::path::Path>,
        precomputed_hash: Option<i64>,
    ) -> Result<i64, String> {
        // Encrypt only when explicitly marked as sensitive
        let should_encrypt = has_sensitive_tag(&entry.tags);

        let mut final_content = entry.content.clone();
        let mut final_is_external = entry.is_external;
        let mut final_preview = entry.preview.clone();
        let mut calculated_hash = precomputed_hash.unwrap_or(0);

        // 对仍为 data:image/ 且非 SVG 的图片在提供 data_dir 时自动落盘为 attachment://
        if entry.content_type == "image"
            && final_content.starts_with("data:image/")
            && !final_content.starts_with("data:image/svg")
        {
            if let Some(dir) = data_dir {
                if calculated_hash == 0 || !final_preview.starts_with("data:") {
                    if let Some((bytes, _)) = crate::services::clipboard::decode_data_url_bytes(&final_content) {
                        if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                            if calculated_hash == 0 {
                                calculated_hash = crate::database::calc_image_hash_from_dynamic(&dyn_img);
                            }
                            if !final_preview.starts_with("data:") {
                                if let Some(thumb) = crate::services::clipboard::build_image_thumbnail_from_dynamic(&dyn_img, 160) {
                                    final_preview = thumb;
                                }
                            }
                        }
                    }
                }
                if let Some(uri) = save_data_url_to_attachment(&final_content, dir) {
                    final_content = uri;
                    final_is_external = false;
                }
            }
        }

        if calculated_hash == 0 {
            calculated_hash = if entry.content_type == "image" {
                if is_attachment_uri(&final_content) {
                    if let Some(dir) = data_dir {
                        resolve_attachment_path(&final_content, dir)
                            .and_then(|p| calc_image_hash_from_path(&p))
                            .unwrap_or(0)
                    } else {
                        0
                    }
                } else if final_content.starts_with("data:") {
                    calc_image_hash(&final_content).unwrap_or(0)
                } else {
                    calc_image_hash_from_path(std::path::Path::new(&final_content)).unwrap_or(0)
                }
            } else {
                calc_text_hash(&final_content) as i64
            };
        }

        // Re-adding an item should clear an older delete tombstone for the same fingerprint.
        let _ = self.clear_tombstone_with_conn(conn, &entry.content_type, calculated_hash);

        let (content, preview, content_hash, html_content) = if should_encrypt {
            let encrypted_content = self.maybe_encrypt_text(&final_content);
            let encrypted_preview = self.maybe_encrypt_text(&final_preview);
            let encrypted_html = entry
                .html_content
                .as_ref()
                .map(|html| self.maybe_encrypt_text(html));
            (encrypted_content, encrypted_preview, calculated_hash, encrypted_html)
        } else {
            (final_content, final_preview, calculated_hash, entry.html_content.clone())
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut cleaned_tags: Vec<String> = Vec::new();
        for tag in &entry.tags {
            let t = tag.trim();
            if t.is_empty() {
                continue;
            }
            let t_owned = t.to_string();
            if seen.insert(t_owned.clone()) {
                cleaned_tags.push(t_owned);
            }
        }

        if entry.id > 0 {
            // Update existing entry (Move to top logic)
            conn.execute(
                "UPDATE clipboard_history SET 
                    content_type = ?1, 
                    content = ?2, 
                    html_content = ?3, 
                    source_app = ?4, 
                    timestamp = ?5, 
                    preview = ?6, 
                    content_hash = ?7, 
                    tags = ?8, 
                    is_external = ?9,
                    source_app_path = ?10,
                    source_file_path = ?11,
                    use_count = use_count + 1
                 WHERE id = ?12",
                params![
                    entry.content_type,
                    content,
                    html_content,
                    entry.source_app,
                    entry.timestamp,
                    preview,
                    content_hash,
                    serde_json::to_string(&cleaned_tags).unwrap_or_else(|_| "[]".to_string()),
                    if final_is_external { 1 } else { 0 },
                    entry.source_app_path.as_deref(),
                    entry.source_file_path.as_deref(),
                    entry.id
                ],
            ).map_err(|e| e.to_string())?;
            self.sync_entry_tags_with_conn(conn, entry.id, &cleaned_tags)?;
            Ok(entry.id)
        } else {
            // Insert new entry
            conn.execute(
                "INSERT INTO clipboard_history (content_type, content, html_content, source_app, timestamp, preview, is_pinned, content_hash, tags, is_external, pinned_order, source_app_path, source_file_path) 
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    entry.content_type,
                    content,
                    html_content,
                    entry.source_app,
                    entry.timestamp,
                    preview,
                    if entry.is_pinned { 1 } else { 0 },
                    content_hash,
                    serde_json::to_string(&cleaned_tags).unwrap_or_else(|_| "[]".to_string()),
                    if final_is_external { 1 } else { 0 },
                    entry.pinned_order,
                    entry.source_app_path.as_deref(),
                    entry.source_file_path.as_deref()
                ],
            ).map_err(|e| e.to_string())?;

            let new_id = conn.last_insert_rowid();
            self.sync_entry_tags_with_conn(conn, new_id, &cleaned_tags)?;
            Ok(new_id)
        }
    }

    pub fn delete_with_conn(&self, conn: &Connection, id: i64, data_dir: Option<&std::path::Path>) -> Result<(), String> {
        let orphans = self.delete_collect_orphans_with_conn(conn, id, data_dir)?;
        for path in orphans {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    // 删除单条记录并返回无引用可删除的附件文件路径列表
    pub fn delete_collect_orphans_with_conn(
        &self,
        conn: &Connection,
        id: i64,
        data_dir: Option<&std::path::Path>,
    ) -> Result<Vec<PathBuf>, String> {
        let mut tombstone: Option<(String, i64)> = None;
        let mut managed_uri: Option<String> = None;
        let mut extra_files: Vec<PathBuf> = Vec::new();

        if let Some(dir) = data_dir {
            let attachments_dir = dir.join("attachments");
            let mut stmt = conn
                .prepare("SELECT content, html_content, is_external, content_type, content_hash FROM clipboard_history WHERE id = ?")
                .map_err(|e| e.to_string())?;

            if let Ok(entry) = stmt.query_row([id], |row| {
                let content_raw: String = row.get(0)?;
                let html_raw: Option<String> = row.get(1).ok();
                let is_ext: i32 = row.get(2)?;
                let content_type: String = row.get(3)?;
                let content_hash: i64 = row.get(4)?;
                Ok((content_raw, html_raw, is_ext == 1, content_type, content_hash))
            }) {
                let (uri, files) = self.collect_attachment_paths_for_cleanup(
                    &entry.0,
                    entry.1.as_deref(),
                    entry.2,
                    &attachments_dir,
                    dir,
                );
                managed_uri = uri;
                extra_files = files;
                tombstone = Some((entry.3, entry.4));
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT content_type, content_hash FROM clipboard_history WHERE id = ?")
                .map_err(|e| e.to_string())?;
            if let Ok(entry) = stmt.query_row([id], |row| {
                let content_type: String = row.get(0)?;
                let content_hash: i64 = row.get(1)?;
                Ok((content_type, content_hash))
            }) {
                tombstone = Some(entry);
            }
        }

        if let Some((content_type, content_hash)) = tombstone {
            let _ = self.upsert_tombstone_with_conn(conn, &content_type, content_hash, now_ms());
        }

        conn.execute("DELETE FROM clipboard_history WHERE id = ?", [id]).map_err(|e| e.to_string())?;
        let _ = conn.execute("DELETE FROM entry_tags WHERE entry_id = ?", params![id]);

        let mut orphans = extra_files;
        if let (Some(dir), Some(uri)) = (data_dir, managed_uri) {
            if !self.is_attachment_uri_referenced(conn, &uri) {
                if let Some(path) = resolve_attachment_path(&uri, dir) {
                    orphans.push(path);
                }
            }
        }
        Ok(orphans)
    }

    pub fn delete_metadata_with_conn(&self, conn: &Connection, id: i64) -> Result<(), String> {
        conn.execute("DELETE FROM clipboard_history WHERE id = ?", params![id]).map_err(|e| e.to_string())?;
        let _ = conn.execute("DELETE FROM entry_tags WHERE entry_id = ?", params![id]);
        Ok(())
    }

    pub fn find_by_content_with_conn(&self, conn: &Connection, content: &str, content_type: Option<&str>) -> Result<Option<i64>, String> {
        self.find_by_content_with_hash_with_conn(conn, content, content_type, None)
    }

    // 仅走 content_type + content_hash 索引查候选行并在 Rust 侧精确校验防碰撞
    pub fn find_by_content_with_hash_with_conn(
        &self,
        conn: &Connection,
        content: &str,
        content_type: Option<&str>,
        precomputed_hash: Option<i64>,
    ) -> Result<Option<i64>, String> {
        if content_type == Some("image") {
            let hash = precomputed_hash.or_else(|| {
                if content.starts_with("data:") {
                    calc_image_hash(content)
                } else if !content.is_empty() && !is_attachment_uri(content) {
                    calc_image_hash_from_path(std::path::Path::new(content))
                } else {
                    None
                }
            });
            let Some(h) = hash.filter(|v| *v != 0) else {
                return Ok(None);
            };
            let mut stmt = conn
                .prepare(
                    "SELECT id FROM clipboard_history \
                     WHERE content_type = 'image' AND content_hash = ? \
                     ORDER BY timestamp DESC LIMIT 1",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query(params![h]).map_err(|e| e.to_string())?;
            if let Some(row) = rows.next().map_err(|e| e.to_string())? {
                return Ok(Some(row.get(0).map_err(|e| e.to_string())?));
            }
            return Ok(None);
        }

        let hash = calc_text_hash(content) as i64;
        let normalized_target = content.trim().replace("\r\n", "\n");

        let check_candidates = |rows: &mut rusqlite::Rows<'_>| -> Result<Option<i64>, String> {
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let id: i64 = row.get(0).map_err(|e| e.to_string())?;
                let existing_raw: String = row.get(1).map_err(|e| e.to_string())?;
                let existing = self.maybe_decrypt_text(&existing_raw);
                if existing == content || existing.trim().replace("\r\n", "\n") == normalized_target {
                    return Ok(Some(id));
                }
            }
            Ok(None)
        };

        if let Some(ct) = content_type {
            let mut stmt = conn
                .prepare(
                    "SELECT id, content FROM clipboard_history \
                     WHERE content_type = ? AND content_hash = ? \
                     ORDER BY timestamp DESC",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query(params![ct, hash]).map_err(|e| e.to_string())?;
            check_candidates(&mut rows)
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT id, content FROM clipboard_history \
                     WHERE content_type IN ('text', 'rich_text', 'code', 'url') AND content_hash = ? \
                     ORDER BY timestamp DESC",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query(params![hash]).map_err(|e| e.to_string())?;
            check_candidates(&mut rows)
        }
    }

    pub fn enforce_limit_with_conn(&self, conn: &Connection, data_dir: Option<&std::path::Path>) -> Result<Vec<i64>, String> {
        let (deleted_ids, orphans) = self.enforce_limit_collect_orphans_with_conn(conn, data_dir)?;
        for path in orphans {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(deleted_ids)
    }

    // 使用 SAVEPOINT 批量删除超限条目并返回可异步删除的孤立附件路径
    pub fn enforce_limit_collect_orphans_with_conn(
        &self,
        conn: &Connection,
        data_dir: Option<&std::path::Path>,
    ) -> Result<(Vec<i64>, Vec<PathBuf>), String> {
        if let Ok(Some(limit_enabled_str)) = SqliteSettingsRepository::get_raw(conn, "app.persistent_limit_enabled") {
            if limit_enabled_str == "false" {
                return Ok((Vec::new(), Vec::new()));
            }
        }

        if let Ok(Some(limit_str)) = SqliteSettingsRepository::get_raw(conn, "app.persistent_limit") {
            if let Ok(limit) = limit_str.parse::<i32>() {
                let count: i32 = conn.query_row(
                    "SELECT COUNT(*) FROM clipboard_history WHERE is_pinned = 0 AND (tags = '[]' OR tags IS NULL)",
                    [],
                    |row| row.get(0)
                ).map_err(|e| e.to_string())?;

                if count > limit {
                    let to_delete = count - limit;
                    let deleted_ids: Vec<i64> = {
                        let mut stmt = conn.prepare(
                            "SELECT id FROM clipboard_history 
                             WHERE is_pinned = 0 AND (tags = '[]' OR tags IS NULL)
                             ORDER BY timestamp ASC 
                             LIMIT ?"
                        ).map_err(|e| e.to_string())?;

                        let rows = stmt.query_map([to_delete], |row| row.get(0)).map_err(|e| e.to_string())?;
                        rows.filter_map(|r| r.ok()).collect()
                    };

                    let mut orphan_paths = Vec::new();
                    let _ = conn.execute_batch("SAVEPOINT enforce_limit_sp;");
                    for id in &deleted_ids {
                        if let Ok(mut paths) = self.delete_collect_orphans_with_conn(conn, *id, data_dir) {
                            orphan_paths.append(&mut paths);
                        }
                    }
                    let _ = conn.execute_batch("RELEASE SAVEPOINT enforce_limit_sp;");
                    return Ok((deleted_ids, orphan_paths));
                }
            }
        }

        Ok((Vec::new(), Vec::new()))
    }
    pub fn toggle_pin_with_conn(&self, conn: &Connection, id: i64, is_pinned: bool) -> Result<(), String> {
        if is_pinned {
            // Set pinned_order to max + 1 so it appears at top
            conn.execute(
                "UPDATE clipboard_history 
                 SET is_pinned = 1, 
                     pinned_order = (SELECT COALESCE(MAX(pinned_order), 0) + 1 FROM clipboard_history WHERE is_pinned = 1) 
                 WHERE id = ?",
                params![id],
            ).map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                "UPDATE clipboard_history SET is_pinned = 0, pinned_order = 0 WHERE id = ?",
                params![id],
            ).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn update_pinned_order_with_conn(&self, conn: &Connection, orders: Vec<(i64, i64)>) -> Result<(), String> {
        for (id, order) in orders {
            conn.execute(
                "UPDATE clipboard_history SET pinned_order = ? WHERE id = ?",
                params![order, id],
            ).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn get_entry_by_id_with_conn(&self, conn: &Connection, id: i64) -> Result<Option<ClipboardEntry>, String> {
        let mut stmt = conn.prepare(
            "SELECT id, content_type, content, html_content, source_app, timestamp, preview, is_pinned, tags, use_count, is_external, pinned_order, source_app_path, source_file_path 
             FROM clipboard_history 
             WHERE id = ? 
             LIMIT 1",
        ).map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let tags_str: String = row.get(8).unwrap_or_else(|_| "[]".to_string());
            let tags: Vec<String> = serde_json::from_str(&tags_str).unwrap_or_default();
    
            let content_raw: String = row.get(2).map_err(|e| e.to_string())?;
            let html_raw: Option<String> = row.get(3).map_err(|e| e.to_string()).unwrap_or(None);
            let preview_raw: String = row.get(6).map_err(|e| e.to_string())?;
            let content = self.maybe_decrypt_text(&content_raw);
            let preview = self.maybe_decrypt_text(&preview_raw);
            let html_content = html_raw.map(|v| self.maybe_decrypt_text(&v));
    
            Ok(Some(ClipboardEntry {
                id: row.get(0).map_err(|e| e.to_string())?,
                content_type: row.get(1).map_err(|e| e.to_string())?,
                html_content,
                source_app: row.get(4).map_err(|e| e.to_string())?,
                timestamp: row.get(5).map_err(|e| e.to_string())?,
                preview,
                is_pinned: row.get::<_, i32>(7).map_err(|e| e.to_string())? == 1,
                tags,
                use_count: row.get(9).unwrap_or(0),
                is_external: row.get::<_, i32>(10).unwrap_or(0) == 1,
                pinned_order: row.get(11).unwrap_or(0),
                source_app_path: row.get(12).unwrap_or(None),
                source_file_path: row.get(13).unwrap_or(None),
                file_preview_exists: {
                    let is_ext = row.get::<_, i32>(10).unwrap_or(0) == 1;
                    if is_ext {
                        let first_file = content.lines().next().unwrap_or(&content);
                        let clean_path = if first_file.starts_with("file://") {
                            first_file.strip_prefix("file://").unwrap_or(first_file)
                        } else {
                            first_file
                        };
                        std::path::Path::new(clean_path).exists()
                    } else {
                        true
                    }
                },
                content,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn update_entry_content_with_conn(
        &self,
        conn: &Connection,
        id: i64,
        content: &str,
        preview: &str,
    ) -> Result<(), String> {
        let (old_content_raw, content_type, tags_json) = conn
            .query_row(
                "SELECT content, content_type, tags FROM clipboard_history WHERE id = ?",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
            )
            .map_err(|e| e.to_string())?;

        let old_content = self.maybe_decrypt_text(&old_content_raw);
        if old_content == content {
            return Ok(());
        }

        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        let should_encrypt = has_sensitive_tag(&tags);

        if is_text_type(&content_type) {
            let hash = calc_text_hash(content) as i64;
            let new_type = if content_type == "rich_text" { "text" } else { &content_type };
            if should_encrypt {
                let encrypted_content = self.maybe_encrypt_text(content);
                let encrypted_preview = self.maybe_encrypt_text(preview);
                conn.execute(
                    "UPDATE clipboard_history SET content = ?, preview = ?, content_hash = ?, html_content = NULL, content_type = ? WHERE id = ?",
                    params![encrypted_content, encrypted_preview, hash, new_type, id],
                ).map_err(|e| e.to_string())?;
            } else {
                conn.execute(
                    "UPDATE clipboard_history SET content = ?, preview = ?, content_hash = ?, html_content = NULL, content_type = ? WHERE id = ?",
                    params![content, preview, hash, new_type, id],
                ).map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        if should_encrypt {
            let encrypted_content = self.maybe_encrypt_text(content);
            let encrypted_preview = self.maybe_encrypt_text(preview);
            conn.execute(
                "UPDATE clipboard_history SET content = ?, preview = ?, html_content = NULL WHERE id = ?",
                params![encrypted_content, encrypted_preview, id],
            ).map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                "UPDATE clipboard_history SET content = ?, preview = ?, html_content = NULL WHERE id = ?",
                params![content, preview, id],
            ).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn get_entry_content_full_with_conn(&self, conn: &Connection, id: i64) -> Result<Option<(String, String)>, String> {
        let mut stmt =
            conn.prepare("SELECT content, content_type FROM clipboard_history WHERE id = ?").map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let content: String = row.get(0).map_err(|e| e.to_string())?;
            let content_type: String = row.get(1).map_err(|e| e.to_string())?;
            Ok(Some((self.maybe_decrypt_text(&content), content_type)))
        } else {
            Ok(None)
        }
    }

    pub fn get_entry_content_with_html_with_conn(
        &self,
        conn: &Connection,
        id: i64,
    ) -> Result<Option<(String, String, Option<String>)>, String> {
        let mut stmt = conn.prepare(
            "SELECT content, content_type, html_content FROM clipboard_history WHERE id = ?",
        ).map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let content: String = row.get(0).map_err(|e| e.to_string())?;
            let content_type: String = row.get(1).map_err(|e| e.to_string())?;
            let html_raw: Option<String> = row.get(2).map_err(|e| e.to_string()).unwrap_or(None);
            let html_content = html_raw.map(|v| self.maybe_decrypt_text(&v));
            Ok(Some((self.maybe_decrypt_text(&content), content_type, html_content)))
        } else {
            Ok(None)
        }
    }
}

impl ClipboardRepository for SqliteClipboardRepository {
    fn save(&self, entry: &ClipboardEntry, data_dir: Option<&std::path::Path>) -> Result<i64, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.save_with_conn(&conn, entry, data_dir)
    }

    fn get_history(&self, limit: i32, offset: i32, content_type: Option<&str>) -> Result<Vec<ClipboardEntry>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let enc_prefix_like = format!("{}%", ENCRYPT_PREFIX);
        let map_row = |row: &rusqlite::Row| {
            let tags_str: String = row.get(8).unwrap_or_else(|_| "[]".to_string());
            let tags: Vec<String> = serde_json::from_str(&tags_str).unwrap_or_default();
            let content_type: String = row.get(1)?;
            let content_raw: String = row.get(2)?;
            let html_raw: Option<String> = row.get(3).ok();
            let preview_raw: String = row.get(6)?;
            let is_ext = row.get::<_, i32>(10)? == 1;
            let content_enc: i32 = row.get(14).unwrap_or(0);
            let preview_enc: i32 = row.get(15).unwrap_or(0);
            let html_present: i32 = row.get(16).unwrap_or(0);
            let html_enc: i32 = row.get(17).unwrap_or(0);

            let content = self.maybe_decrypt_text(&content_raw);
            let preview = self.maybe_decrypt_text(&preview_raw);
            let html_content = html_raw.map(|v| self.maybe_decrypt_text(&v));
            let file_preview_exists = if is_ext && !content.is_empty() {
                let first_file = content.lines().next().unwrap_or(&content);
                let clean_path = if first_file.starts_with("file://") {
                    first_file.strip_prefix("file://").unwrap_or(first_file)
                } else {
                    first_file
                };
                std::path::Path::new(clean_path).exists()
            } else {
                true
            };

            Ok((
                ClipboardEntry {
                    id: row.get(0)?,
                    content_type,
                    content,
                    html_content,
                    source_app: row.get(4)?,
                    timestamp: row.get(5)?,
                    preview,
                    is_pinned: row.get::<_, i32>(7)? == 1,
                    tags,
                    use_count: row.get(9).unwrap_or(0),
                    is_external: is_ext,
                    pinned_order: row.get(11).unwrap_or(0),
                    source_app_path: row.get(12).unwrap_or(None),
                    source_file_path: row.get(13).unwrap_or(None),
                    file_preview_exists,
                },
                content_enc == 1,
                preview_enc == 1,
                html_present == 1,
                html_enc == 1,
            ))
        };

        // 列表查询跳过非 SVG 的 data: 大图以及已有缩略图的 attachment:// 内容以减少 I/O 和内存
        let select_cols = "id, content_type, \
            CASE \
                WHEN content_type = 'image' AND content LIKE 'data:%' AND content NOT LIKE 'data:image/svg%' THEN '' \
                WHEN content_type = 'image' AND content LIKE 'attachment://%' AND preview LIKE 'data:%' THEN '' \
                ELSE content \
            END, \
            html_content, source_app, timestamp, preview, is_pinned, tags, use_count, is_external, pinned_order, source_app_path, source_file_path, \
            CASE WHEN content LIKE ?1 THEN 1 ELSE 0 END, \
            CASE WHEN preview LIKE ?1 THEN 1 ELSE 0 END, \
            CASE WHEN html_content IS NOT NULL THEN 1 ELSE 0 END, \
            CASE WHEN html_content LIKE ?1 THEN 1 ELSE 0 END";

        let mut mapped_rows = Vec::new();
        if let Some(ct) = content_type {
            let sql = format!(
                "SELECT {} FROM clipboard_history \
                 WHERE content_type = ?2 \
                 ORDER BY is_pinned DESC, pinned_order DESC, timestamp DESC, id DESC \
                 LIMIT ?3 OFFSET ?4",
                select_cols
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![enc_prefix_like, ct, limit, offset], map_row)
                .map_err(|e| e.to_string())?;
            for row in rows {
                mapped_rows.push(row.map_err(|e| e.to_string())?);
            }
        } else {
            let sql = format!(
                "SELECT {} FROM clipboard_history \
                 ORDER BY is_pinned DESC, pinned_order DESC, timestamp DESC, id DESC \
                 LIMIT ?2 OFFSET ?3",
                select_cols
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![enc_prefix_like, limit, offset], map_row)
                .map_err(|e| e.to_string())?;
            for row in rows {
                mapped_rows.push(row.map_err(|e| e.to_string())?);
            }
        }

        let mut history = Vec::with_capacity(mapped_rows.len());
        for (entry, content_encrypted, preview_encrypted, html_present, html_encrypted) in mapped_rows {
            #[cfg(not(feature = "portable"))]
            {
                let is_sensitive = has_sensitive_tag(&entry.tags);
                let html_needs_encrypt = html_present && !html_encrypted;

                if is_sensitive && (!content_encrypted || !preview_encrypted || html_needs_encrypt) {
                    let _ = self.encrypt_entry_with_conn(&conn, entry.id);
                } else if !is_sensitive && (content_encrypted || preview_encrypted || html_encrypted) {
                    let _ = self.decrypt_entry_with_conn(&conn, entry.id);
                }
            }
            let _ = (content_encrypted, preview_encrypted, html_present, html_encrypted);

            history.push(entry);
        }
        Ok(history)
    }

    fn search(&self, query: &str, limit: i32) -> Result<Vec<ClipboardEntry>, String> {
        let term = query.trim().to_lowercase();
        if term.is_empty() { return Ok(Vec::new()); }

        // Capture before doing any work: if a newer keystroke bumps the
        // generation while we run, the batch boundaries below bail out
        // early instead of piling up behind stale work on the DB mutex.
        let my_gen = current_search_generation();

        #[cfg(feature = "portable")]
        {
            // Portable version: data is NOT encrypted. FTS trigram index for
            // >= 3 char terms, legacy LIKE scan for shorter ones.
            let like_sql = format!(
                "SELECT DISTINCT {cols}
                 FROM clipboard_history ch
                 LEFT JOIN entry_tags et ON ch.id = et.entry_id
                 WHERE (ch.content NOT LIKE 'data:%' AND ch.content NOT LIKE 'attachment://%' AND substr(ch.content, 1, 100000) LIKE '%' || ?1 || '%')
                    OR ch.source_file_path LIKE '%' || ?1 || '%'
                    OR ch.source_app LIKE '%' || ?1 || '%'
                    OR et.tag LIKE '%' || ?1 || '%'
                 ORDER BY ch.timestamp DESC
                 LIMIT ?2",
                cols = SEARCH_SELECT_COLS
            );
            let fts_sql = format!(
                "SELECT DISTINCT {cols}
                 FROM clipboard_history ch
                 LEFT JOIN entry_tags et ON ch.id = et.entry_id
                 WHERE ch.id IN (SELECT rowid FROM clipboard_fts WHERE clipboard_fts MATCH ?1)
                    OR et.tag LIKE '%' || ?2 || '%'
                 ORDER BY ch.timestamp DESC
                 LIMIT ?3",
                cols = SEARCH_SELECT_COLS
            );

            let raw_rows: Vec<SearchRawRow> = {
                let conn = self.conn.lock().map_err(|e| e.to_string())?;
                match build_fts_match(&term) {
                    Some(fts_query) => run_search_query(&conn, &fts_sql, &[&fts_query as &dyn rusqlite::ToSql, &term, &limit])
                        // FTS missing/rejected -> behave exactly like before.
                        .or_else(|_| run_search_query(&conn, &like_sql, &[&term as &dyn rusqlite::ToSql, &limit]))?,
                    None => run_search_query(&conn, &like_sql, &[&term as &dyn rusqlite::ToSql, &limit])?,
                }
            }; // connection lock released here

            if is_search_stale(my_gen) {
                return Ok(Vec::new());
            }
            Ok(raw_rows.into_iter().map(|r| self.search_raw_row_to_entry(r)).collect())
        }

        #[cfg(not(feature = "portable"))]
        {
            let mut results: Vec<ClipboardEntry> = Vec::new();
            let mut seen: HashSet<i64> = HashSet::new();

            let sensitive_tags_sql = {
                let tags = crate::database::SENSITIVE_TAGS;
                let parts: Vec<String> = tags
                    .iter()
                    .map(|t| format!("'{}'", t.replace('\'', "''")))
                    .collect();
                format!("({})", parts.join(","))
            };

            // 1) SQL search for non-sensitive (plaintext) entries.
            // FTS trigram index for >= 3 char terms (same substring
            // semantics as LIKE -- base64 `data:` images are stored empty in
            // the index so they still never match, and local address sources
            // participate through source_file_path); shorter terms keep the
            // legacy LIKE scan. Only the query runs under the connection
            // lock; AES decryption of matched rows happens AFTER the lock is
            // released, so a paste never waits for decrypt work.
            let like_sql = format!(
                "SELECT DISTINCT {cols}
                 FROM clipboard_history ch
                 LEFT JOIN entry_tags et ON ch.id = et.entry_id
                 WHERE NOT EXISTS (
                     SELECT 1 FROM entry_tags se
                     WHERE se.entry_id = ch.id
                       AND se.tag COLLATE NOCASE IN {tags}
                 )
                   AND (
                     (ch.content NOT LIKE 'data:%' AND ch.content NOT LIKE 'attachment://%' AND substr(ch.content, 1, 100000) LIKE '%' || ?1 || '%')
                     OR ch.source_file_path LIKE '%' || ?1 || '%'
                     OR ch.source_app LIKE '%' || ?1 || '%'
                     OR et.tag LIKE '%' || ?1 || '%'
                   )
                 ORDER BY ch.timestamp DESC, ch.id DESC
                 LIMIT ?2",
                cols = SEARCH_SELECT_COLS,
                tags = sensitive_tags_sql
            );
            let fts_sql = format!(
                "SELECT DISTINCT {cols}
                 FROM clipboard_history ch
                 LEFT JOIN entry_tags et ON ch.id = et.entry_id
                 WHERE NOT EXISTS (
                     SELECT 1 FROM entry_tags se
                     WHERE se.entry_id = ch.id
                       AND se.tag COLLATE NOCASE IN {tags}
                 )
                   AND (
                     ch.id IN (SELECT rowid FROM clipboard_fts WHERE clipboard_fts MATCH ?1)
                     OR et.tag LIKE '%' || ?2 || '%'
                   )
                 ORDER BY ch.timestamp DESC, ch.id DESC
                 LIMIT ?3",
                cols = SEARCH_SELECT_COLS,
                tags = sensitive_tags_sql
            );

            let raw_rows: Vec<SearchRawRow> = {
                let conn = self.conn.lock().map_err(|e| e.to_string())?;
                match build_fts_match(&term) {
                    Some(fts_query) => run_search_query(&conn, &fts_sql, &[&fts_query as &dyn rusqlite::ToSql, &term, &limit])
                        // FTS missing/rejected -> behave exactly like before.
                        .or_else(|_| run_search_query(&conn, &like_sql, &[&term as &dyn rusqlite::ToSql, &limit]))?,
                    None => run_search_query(&conn, &like_sql, &[&term as &dyn rusqlite::ToSql, &limit])?,
                }
            }; // connection lock released here

            // A newer keystroke superseded this search while the query ran;
            // skip the decryption work, the caller discards these anyway.
            if is_search_stale(my_gen) {
                return Ok(results);
            }

            for raw in raw_rows {
                let entry = self.search_raw_row_to_entry(raw);
                if seen.insert(entry.id) {
                    results.push(entry);
                }
            }

            // 2) Decrypt-scan sensitive or encrypted entries (only if
            //    needed). Each batch takes the connection lock only long
            //    enough to READ 500 rows, then decrypts and matches with the
            //    lock released -- paste operations slip in between batches
            //    instead of waiting for the whole encrypted history.
            if results.len() < limit as usize {
                let mut cursor_ts = i64::MAX;
                let mut cursor_id = i64::MAX;
                let batch_size: i32 = 500;
                let enc_like = format!("{}%", ENCRYPT_PREFIX);
                let sql_sensitive = format!(
                    "SELECT {cols}
                     FROM clipboard_history ch
                     WHERE (
                         EXISTS (
                             SELECT 1 FROM entry_tags se
                             WHERE se.entry_id = ch.id
                               AND se.tag COLLATE NOCASE IN {tags}
                         )
                         OR ch.content LIKE ?1
                         OR ch.preview LIKE ?1
                         OR ch.html_content LIKE ?1
                     )
                       AND ((ch.timestamp < ?2) OR (ch.timestamp = ?2 AND ch.id < ?3))
                     ORDER BY ch.timestamp DESC, ch.id DESC
                     LIMIT ?4",
                    cols = SEARCH_SELECT_COLS,
                    tags = sensitive_tags_sql
                );

                loop {
                    if is_search_stale(my_gen) {
                        break;
                    }

                    let batch_raw: Vec<SearchRawRow> = {
                        let conn = self.conn.lock().map_err(|e| e.to_string())?;
                        run_search_query(
                            &conn,
                            &sql_sensitive,
                            &[&enc_like as &dyn rusqlite::ToSql, &cursor_ts, &cursor_id, &batch_size],
                        )?
                    };

                    if batch_raw.is_empty() {
                        break;
                    }

                    if let Some(last) = batch_raw.last() {
                        cursor_ts = last.5;
                        cursor_id = last.0;
                    }

                    for raw in batch_raw {
                        let entry = self.search_raw_row_to_entry(raw);
                        let matches = entry.searchable_text().to_lowercase().contains(&term)
                            || entry.source_app.to_lowercase().contains(&term)
                            || entry
                                .tags
                                .iter()
                                .any(|t| t.to_lowercase().contains(&term));

                        if matches && seen.insert(entry.id) {
                            results.push(entry);
                            if results.len() >= limit as usize {
                                break;
                            }
                        }
                    }

                    if results.len() >= limit as usize {
                        break;
                    }
                }
            }

            results.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then(b.id.cmp(&a.id)));
            if results.len() > limit as usize {
                results.truncate(limit as usize);
            }
            Ok(results)
        }
    }


    fn delete(&self, id: i64, data_dir: Option<&std::path::Path>) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.delete_with_conn(&conn, id, data_dir)
    }

    fn clear(&self, data_dir: Option<&std::path::Path>) -> Result<(), String> {
        let orphans = self.clear_and_collect_orphans(data_dir)?;
        for path in orphans {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    fn get_count(&self) -> Result<i64, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT COUNT(*) FROM clipboard_history").map_err(|e| e.to_string())?;
        let count: i64 = stmt.query_row([], |row| row.get(0)).map_err(|e| e.to_string())?;
        Ok(count)
    }

    fn increment_use_count(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE clipboard_history SET use_count = use_count + 1 WHERE id = ?",
            params![id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn touch_entry(&self, id: i64, timestamp: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE clipboard_history SET timestamp = ? WHERE id = ?",
            params![timestamp, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn toggle_pin(&self, id: i64, is_pinned: bool) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.toggle_pin_with_conn(&conn, id, is_pinned)
    }

    fn update_pinned_order(&self, orders: Vec<(i64, i64)>) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        self.update_pinned_order_with_conn(&tx, orders)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn get_entry_by_id(&self, id: i64) -> Result<Option<ClipboardEntry>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.get_entry_by_id_with_conn(&conn, id)
    }

    fn get_entry_by_content(&self, content: &str, content_type: Option<&str>) -> Result<Option<i64>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.find_by_content_with_conn(&conn, content, content_type)
    }

    fn update_entry_content(&self, id: i64, content: &str, preview: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.update_entry_content_with_conn(&conn, id, content, preview)
    }

    fn get_entry_content(&self, id: i64) -> Result<Option<String>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT content FROM clipboard_history WHERE id = ?").map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let content: String = row.get(0).map_err(|e| e.to_string())?;
            Ok(Some(self.maybe_decrypt_text(&content)))
        } else {
            Ok(None)
        }
    }

    fn get_entry_content_full(&self, id: i64) -> Result<Option<(String, String)>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.get_entry_content_full_with_conn(&conn, id)
    }

    fn get_entry_content_with_html(&self, id: i64) -> Result<Option<(String, String, Option<String>)>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        self.get_entry_content_with_html_with_conn(&conn, id)
    }
}
