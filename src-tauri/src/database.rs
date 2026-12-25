use rusqlite::{Connection, Result};

use base64::Engine;

pub use crate::infrastructure::encryption::{self, ENCRYPT_PREFIX};

pub use crate::domain::models::ClipboardEntry;
use crate::infrastructure::repository::clipboard_repo::SqliteClipboardRepository;
use crate::infrastructure::repository::settings_repo::SqliteSettingsRepository;
use crate::infrastructure::repository::tag_repo::SqliteTagRepository;
use crate::infrastructure::repository::sticky_repo::SqliteStickyRepository;
use std::sync::{Arc, Mutex};

pub struct DbState {
    pub conn: Arc<Mutex<Connection>>,
    pub repo: SqliteClipboardRepository,
    /// Read-only connection used exclusively by search. WAL lets it read
    /// concurrently with the write connection, so a slow LIKE scan can no
    /// longer block paste/bookkeeping work behind the shared mutex.
    pub search_repo: SqliteClipboardRepository,
    pub settings_repo: SqliteSettingsRepository,
    pub tag_repo: SqliteTagRepository,
    pub sticky_repo: SqliteStickyRepository,
}

const SENSITIVE_KEYS: &[&str] = &[
    "mqtt_password",
    "ai_profiles",
    "cloud_sync_api_key",
    "cloud_sync_webdav_password",
];

pub const SENSITIVE_TAGS: &[&str] = &[
    "sensitive",
    "密码",
];

pub fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS.iter().any(|k| k.eq_ignore_ascii_case(key))
}

pub fn has_sensitive_tag(tags: &[String]) -> bool {
    tags.iter().any(|t| {
        SENSITIVE_TAGS
            .iter()
            .any(|s| s.eq_ignore_ascii_case(t))
    })
}

pub fn is_text_type(content_type: &str) -> bool {
    matches!(content_type, "text" | "code" | "url" | "rich_text")
}

pub const ATTACHMENT_PREFIX: &str = "attachment://";

// 大小写不敏感判断是否为托管附件 URI
pub fn is_attachment_uri(value: &str) -> bool {
    value
        .get(..ATTACHMENT_PREFIX.len())
        .map(|p| p.eq_ignore_ascii_case(ATTACHMENT_PREFIX))
        .unwrap_or(false)
}

// 仅允许单段文件名解析到 attachments 目录以防路径穿越
pub fn resolve_attachment_path(content: &str, data_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if !is_attachment_uri(content) {
        return None;
    }
    let name = content.get(ATTACHMENT_PREFIX.len()..)?.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    Some(data_dir.join("attachments").join(name))
}

// 根据图片 MIME 推断落盘扩展名并排除 SVG
fn image_ext_from_mime(mime_header: &str) -> Option<&'static str> {
    let lower = mime_header.to_ascii_lowercase();
    if lower.contains("svg") {
        None
    } else if lower.contains("gif") {
        Some("gif")
    } else if lower.contains("jpeg") || lower.contains("jpg") || lower.contains("jfif") {
        Some("jpg")
    } else if lower.contains("webp") {
        Some("webp")
    } else if lower.contains("bmp") {
        Some("bmp")
    } else {
        Some("png")
    }
}

// 将二进制图片原子写入 attachments 目录并返回 attachment:// URI
pub fn save_image_bytes_to_attachment(
    bytes: &[u8],
    ext: &str,
    data_dir: &std::path::Path,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    if bytes.is_empty() {
        return None;
    }
    let safe_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let safe_ext = if safe_ext.is_empty() || safe_ext.contains('/') || safe_ext.contains('\\') {
        "png".to_string()
    } else {
        safe_ext
    };

    let attachments_dir = data_dir.join("attachments");
    if !attachments_dir.exists() {
        std::fs::create_dir_all(&attachments_dir).ok()?;
    }

    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }

    let file_name = format!("img_{}.{}", hex, safe_ext);
    let file_path = attachments_dir.join(&file_name);

    if !file_path.exists() {
        let tmp_name = format!(
            ".tmp_{}_{}_{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            file_name
        );
        let tmp_path = attachments_dir.join(tmp_name);
        {
            let mut file = std::fs::File::create(&tmp_path).ok()?;
            if file.write_all(bytes).is_err() || file.flush().is_err() {
                let _ = std::fs::remove_file(&tmp_path);
                return None;
            }
        }
        if std::fs::rename(&tmp_path, &file_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            if !file_path.exists() {
                return None;
            }
        }
    }

    Some(format!("{}{}", ATTACHMENT_PREFIX, file_name))
}

// 解码 data:image/ URL（SVG 返回 None）并落盘为托管附件
pub fn save_data_url_to_attachment(data_url: &str, data_dir: &std::path::Path) -> Option<String> {
    let (header, payload) = data_url.split_once(',')?;
    let ext = image_ext_from_mime(header)?;
    let trimmed = payload.trim();
    let decoded = if trimmed.contains('\r') || trimmed.contains('\n') {
        let cleaned = trimmed.replace('\r', "").replace('\n', "");
        base64::engine::general_purpose::STANDARD.decode(cleaned.trim()).ok()?
    } else {
        base64::engine::general_purpose::STANDARD.decode(trimmed).ok()?
    };
    save_image_bytes_to_attachment(&decoded, ext, data_dir)
}

fn normalize_text(content: &str) -> String {
    content.trim().replace("\r\n", "\n")
}

pub fn calc_text_hash(content: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let normalized = normalize_text(content);
    let mut hasher = DefaultHasher::new();
    normalized.hash(&mut hasher);
    hasher.finish()
}

// 基于已解码图像计算 32x32 缩略像素哈希以保持与历史 content_hash 一致
pub fn calc_image_hash_from_dynamic(img: &image::DynamicImage) -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let thumb = img.resize_exact(32, 32, image::imageops::FilterType::Nearest);
    let mut hasher = DefaultHasher::new();
    thumb.as_bytes().hash(&mut hasher);
    hasher.finish() as i64
}

// 直接从 RGBA 原始像素计算图片哈希以避免 PNG 往返编解码
pub fn calc_image_hash_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<i64> {
    let buf = image::RgbaImage::from_raw(width, height, rgba.to_vec())?;
    let img = image::DynamicImage::ImageRgba8(buf);
    Some(calc_image_hash_from_dynamic(&img))
}

pub fn calc_image_hash_from_bytes(bytes: &[u8]) -> Option<i64> {
    let img = image::load_from_memory(bytes).ok()?;
    Some(calc_image_hash_from_dynamic(&img))
}

pub fn calc_image_hash_from_path(path: &std::path::Path) -> Option<i64> {
    let img = image::open(path).ok()?;
    Some(calc_image_hash_from_dynamic(&img))
}

pub fn calc_image_hash(base64_data: &str) -> Option<i64> {
    let payload = base64_data
        .split_once(',')
        .map(|(_, p)| p)
        .unwrap_or(base64_data)
        .trim();
    let decoded = if payload.contains('\r') || payload.contains('\n') {
        let cleaned = payload.replace('\r', "").replace('\n', "");
        base64::engine::general_purpose::STANDARD.decode(cleaned.trim()).ok()?
    } else {
        base64::engine::general_purpose::STANDARD.decode(payload).ok()?
    };
    calc_image_hash_from_bytes(&decoded)
}

pub fn init_db(path: &str) -> Result<Connection> {
    let conn = Connection::open(path)?;
    
    // 使用 INCREMENTAL 回收并配合 WAL/缓存参数避免删除时全库搬页
    conn.execute_batch("
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA auto_vacuum = INCREMENTAL;
        PRAGMA cache_size = -16000;
        PRAGMA temp_store = MEMORY;
        PRAGMA busy_timeout = 5000;
    ")?;
    
    // Run migrations
    crate::infrastructure::repository::migrations::run_migrations(&conn)?;

    // Initialize default settings
    seed_defaults(&conn)?;

    Ok(conn)
}

pub fn save_image_to_file(data_url: &str, data_dir: &std::path::Path) -> Option<String> {
    use std::io::Write;
    let parts: Vec<&str> = data_url.splitn(2, ',').collect();
    if parts.len() < 2 { return None; }

    let decoded = base64::engine::general_purpose::STANDARD.decode(parts[1]).ok()?;

    let attachments_dir = data_dir.join("attachments");
    if !attachments_dir.exists() {
        let _ = std::fs::create_dir_all(&attachments_dir);
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    decoded.hash(&mut hasher);
    let hash = hasher.finish();

    // Use the MIME from the data URL for the extension: SVG bytes must not be
    // stored with a .png name — pasting such an entry would produce a broken
    // file (see clipboard_ops). Everything else keeps .png for compatibility.
    let mime = parts[0].to_ascii_lowercase();
    let ext = if mime.contains("svg") { "svg" } else { "png" };
    let file_name = format!("img_{:x}.{}", hash, ext);
    let file_path = attachments_dir.join(&file_name);
    
    if !file_path.exists() {
        let mut file = std::fs::File::create(&file_path).ok()?;
        file.write_all(&decoded).ok()?;
    }
    
    Some(file_path.to_string_lossy().to_string())
}

pub fn seed_defaults(conn: &Connection) -> Result<()> {
    // App settings
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.theme', 'fluent')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.color_mode', 'dark')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.show_app_border', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.persistent', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.capture_files', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.capture_rich_text', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.rich_text_snapshot_preview', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.deduplicate', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.silent_start', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.delete_after_paste', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.move_to_top_after_paste', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.privacy_protection', 'true')",
        [],
    );
    let _ = conn.execute("INSERT OR IGNORE INTO settings (key, value) VALUES ('app.privacy_protection_kinds', 'phone,idcard,email,secret')", []);
    let _ = conn.execute("INSERT OR IGNORE INTO settings (key, value) VALUES ('app.privacy_protection_custom_rules', '')", []);
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.use_win_v_shortcut', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sequential_mode', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sequential_hotkey', 'Alt+V')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.rich_paste_hotkey', 'Ctrl+Shift+Z')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.search_hotkey', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sticky_enabled', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sound_enabled', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sound_paste_enabled', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.hide_tray_icon', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.lightweight_mode', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.edge_docking', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.follow_mouse', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.arrow_key_selection', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.window_pinned', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.hotkey', 'Alt+C')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.autostart', 'true')",
        [],
    );
    let _ = conn.execute("INSERT OR IGNORE INTO settings (key, value) VALUES ('app.win_clipboard_disabled', 'false')", []);
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.custom_background', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.surface_opacity', '50')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.notice_v028_shown', 'true')",
        [],
    );

    // Cloud sync settings
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_enabled', 'false')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_auto', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_provider', 'webdav')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_server', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_api_key', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_interval_sec', '120')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_snapshot_interval_min', '720')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_cursor', '0')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_settings_applied_at', '0')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_url', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_username', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_password', '')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_base_path', 'winpaste-sync')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_local_seq', '0')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_op_cursor_map', '{}')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_last_snapshot_push_at', '0')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('cloud_sync_webdav_last_snapshot_pull_at', '0')",
        [],
    );

    // Paste method setting: "shift_insert" (default) or "ctrl_v"
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.paste_method', 'shift_insert')",
        [],
    );

    // Storage limit settings
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.persistent_limit_enabled', 'true')",
        [],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.persistent_limit', '500')",
        [],
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::repository::clipboard_repo::{SqliteClipboardRepository, ClipboardRepository};
    use crate::infrastructure::repository::settings_repo::{SqliteSettingsRepository, SettingsRepository};

    // 辅助函数：创建一个内存中的临时测试数据库
    fn setup_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        // 调用你的 init_db 逻辑（手动执行部分关键建表语句）
        conn.execute(
            "CREATE TABLE clipboard_history (
                id INTEGER PRIMARY KEY,
                content_type TEXT NOT NULL,
                content TEXT NOT NULL,
                html_content TEXT,
                source_app TEXT NOT NULL,
                source_app_path TEXT,
                source_file_path TEXT,
                timestamp INTEGER NOT NULL,
                preview TEXT NOT NULL,
                is_pinned INTEGER NOT NULL DEFAULT 0,
                content_hash INTEGER NOT NULL DEFAULT 0,
                tags TEXT NOT NULL DEFAULT '[]',
                use_count INTEGER NOT NULL DEFAULT 0,
                is_external INTEGER NOT NULL DEFAULT 0,
                pinned_order INTEGER NOT NULL DEFAULT 0
            )",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE entry_tags (
                entry_id INTEGER NOT NULL,
                tag TEXT NOT NULL,
                PRIMARY KEY (entry_id, tag)
            )",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE cloud_sync_tombstones (
                content_type TEXT NOT NULL,
                content_hash INTEGER NOT NULL,
                deleted_at INTEGER NOT NULL,
                PRIMARY KEY (content_type, content_hash)
            )",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE cloud_sync_local_index (
                sync_key TEXT PRIMARY KEY,
                digest TEXT NOT NULL
            )",
            [],
        ).unwrap();
        // Run the real migrations so tests exercise the production schema
        // (FTS index + triggers included), not a hand-rolled subset of it.
        crate::infrastructure::repository::migrations::run_migrations(&conn).unwrap();
        conn
    }

    #[test]
    fn test_save_and_get_history() {
        let conn = setup_test_db();
        
        let entry = ClipboardEntry {
            id: 0,
            content_type: "text".to_string(),
            content: "Hello Integration Test".to_string(),
            html_content: None,
            source_app: "TestApp".to_string(),
            source_app_path: Some("C:\\TestApp.exe".to_string()),
            source_file_path: None,
            timestamp: 123456789,
            preview: "Hello...".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };

        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteClipboardRepository::new(conn_arc);

        // 1. 测试保存
        let id = repo.save(&entry, None).expect("保存失败");
        assert!(id > 0);

        // 2. 测试获取
        let history = repo.get_history(10, 0, None).expect("获取历史失败");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "Hello Integration Test");
        assert_eq!(history[0].source_app, "TestApp");
    }

    #[test]
    fn test_data_url_image_without_data_dir_stays_in_database() {
        let conn = setup_test_db();

        let mut png_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_bytes);
            image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png_bytes)
        );

        let entry = ClipboardEntry {
            id: 0,
            content_type: "image".to_string(),
            content: data_url.clone(),
            html_content: None,
            source_app: "TestApp".to_string(),
            source_app_path: Some("C:\\TestApp.exe".to_string()),
            source_file_path: None,
            timestamp: 123456789,
            preview: "[Image Content]".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };

        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteClipboardRepository::new(conn_arc);

        let id = repo.save(&entry, None).expect("保存失败");
        assert!(id > 0);
        let stored = repo.get_entry_content(id).unwrap().unwrap();
        assert_eq!(stored, data_url);
    }

    #[test]
    fn test_data_url_image_externalizes_to_attachment_and_ref_counts() {
        let conn = setup_test_db();

        let mut png_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_bytes);
            image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png_bytes)
        );

        let entry = ClipboardEntry {
            id: 0,
            content_type: "image".to_string(),
            content: data_url.clone(),
            html_content: None,
            source_app: "PixPin".to_string(),
            source_app_path: None,
            source_file_path: None,
            timestamp: 123456789,
            preview: "[Image Content]".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };

        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteClipboardRepository::new(conn_arc.clone());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!("winpaste_db_test_{}_{}", std::process::id(), nanos));

        let id1 = repo.save(&entry, Some(&data_dir)).expect("保存第一条失败");
        let id2 = repo.save(&entry, Some(&data_dir)).expect("保存第二条失败");
        assert!(id1 > 0 && id2 > 0);

        let uri = repo.get_entry_content(id1).unwrap().unwrap();
        assert!(is_attachment_uri(&uri));
        let file_path = resolve_attachment_path(&uri, &data_dir).unwrap();
        assert!(file_path.exists());

        // 列表查询应跳过已带缩略图的 attachment:// 原路径并携带持久化缩略图
        let history = repo.get_history(10, 0, None).expect("获取历史失败");
        assert_eq!(history.len(), 2);
        assert!(history[0].preview.starts_with("data:image/"));
        assert_eq!(history[0].content, "");
        assert!(!history[0].is_external);

        // 搜索不应命中 attachment:// URI 字符串本身
        assert!(repo.search("attachment", 20).unwrap().is_empty());
        assert!(repo.search("png", 20).unwrap().is_empty());

        // 两条记录共享同一附件时删除一条不得删除物理文件
        repo.delete(id1, Some(&data_dir)).expect("删除第一条失败");
        assert!(file_path.exists());

        // 删除最后一条引用时应清理物理文件
        repo.delete(id2, Some(&data_dir)).expect("删除第二条失败");
        assert!(!file_path.exists());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn test_clear_and_collect_orphans_preserves_pinned_attachments() {
        let conn = setup_test_db();
        let mut png_a = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_a);
            image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let mut png_b = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_b);
            image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]))
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let url_a = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png_a));
        let url_b = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png_b));

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!("winpaste_clear_test_{}_{}", std::process::id(), nanos));

        let repo = SqliteClipboardRepository::new(Arc::new(Mutex::new(conn)));
        let base_entry = |content: String, is_pinned: bool| ClipboardEntry {
            id: 0,
            content_type: "image".to_string(),
            content,
            html_content: None,
            source_app: "PixPin".to_string(),
            source_app_path: None,
            source_file_path: None,
            timestamp: 123456789,
            preview: "[Image Content]".to_string(),
            is_pinned,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };

        let id_pinned = repo.save(&base_entry(url_a.clone(), true), Some(&data_dir)).unwrap();
        let id_shared_unpinned = repo.save(&base_entry(url_a, false), Some(&data_dir)).unwrap();
        let id_orphan = repo.save(&base_entry(url_b, false), Some(&data_dir)).unwrap();

        let uri_pinned = repo.get_entry_content(id_pinned).unwrap().unwrap();
        let uri_orphan = repo.get_entry_content(id_orphan).unwrap().unwrap();
        let path_pinned = resolve_attachment_path(&uri_pinned, &data_dir).unwrap();
        let path_orphan = resolve_attachment_path(&uri_orphan, &data_dir).unwrap();

        let orphans = repo.clear_and_collect_orphans(Some(&data_dir)).unwrap();
        assert!(orphans.contains(&path_orphan));
        assert!(!orphans.contains(&path_pinned));
        assert!(repo.get_entry_content(id_pinned).unwrap().is_some());
        assert!(repo.get_entry_content(id_shared_unpinned).unwrap().is_none());
        assert!(repo.get_entry_content(id_orphan).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn test_search_excludes_base64_images_but_matches_local_path() {
        let conn = setup_test_db();
        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteClipboardRepository::new(conn_arc);

        let mut png_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_bytes);
            image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]))
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png_bytes)
        );

        // Screenshot: base64 image without a local address source → NOT searchable.
        let screenshot = ClipboardEntry {
            id: 0,
            content_type: "image".to_string(),
            content: data_url.clone(),
            html_content: None,
            source_app: "Snipping Tool".to_string(),
            source_app_path: None,
            source_file_path: None,
            timestamp: 123456789,
            preview: "[Image Content]".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };
        repo.save(&screenshot, None).expect("保存失败");

        // Image copied from disk: embedded as data URL, but has a local address
        // source (xx1 folder) → searching the folder name finds it.
        let from_disk = ClipboardEntry {
            id: 0,
            content_type: "image".to_string(),
            content: data_url,
            html_content: None,
            source_app: "Explorer".to_string(),
            source_app_path: None,
            source_file_path: Some("C:\\Users\\me\\xx1\\photo.png".to_string()),
            timestamp: 123456790,
            preview: "[Image Content]".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };
        repo.save(&from_disk, None).expect("保存失败");

        // The base64 payload / mime header must never match (this was the
        // freeze: every image matched "image"/"png" and the whole multi-MB
        // payload was lowercased per keystroke).
        assert!(repo.search("image", 20).unwrap().is_empty());
        assert!(repo.search("iVBOR", 20).unwrap().is_empty());

        // "png" no longer matches every screenshot through its base64 header,
        // but it still finds the disk-copied image through its local address
        // (source_file_path ...photo.png) — not through the base64 payload.
        let png = repo.search("png", 20).unwrap();
        assert_eq!(png.len(), 1);
        assert_eq!(png[0].source_file_path.as_deref(), Some("C:\\Users\\me\\xx1\\photo.png"));

        // The local address source still participates in search.
        let found = repo.search("xx1", 20).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].source_file_path.as_deref(), Some("C:\\Users\\me\\xx1\\photo.png"));
    }

    #[test]
    fn test_search_fts_substring_case_and_trigger_sync() {
        let conn = setup_test_db();
        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteClipboardRepository::new(conn_arc);

        let entry = ClipboardEntry {
            id: 0,
            content_type: "text".to_string(),
            content: "Microsoft Teams 微信支付记录 会议纪要".to_string(),
            html_content: None,
            source_app: "WeChat".to_string(),
            source_app_path: None,
            source_file_path: None,
            timestamp: 123456791,
            preview: "preview".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };
        let id = repo.save(&entry, None).expect("保存失败");

        // Mid-token latin substring — trigram FTS keeps LIKE semantics.
        assert_eq!(repo.search("crosof", 20).unwrap().len(), 1);
        // CJK substring via the FTS index (3+ chars).
        assert_eq!(repo.search("支付记", 20).unwrap().len(), 1);
        // 2-char term falls back to the legacy LIKE scan and still matches.
        assert_eq!(repo.search("支付", 20).unwrap().len(), 1);
        // source_app match stays (ASCII) case-insensitive like the old LIKE.
        assert_eq!(repo.search("wechat", 20).unwrap().len(), 1);

        // UPDATE trigger: a content change re-indexes the row.
        repo.update_entry_content(id, "彻底不同的内容 abcdef", "彻底不同的内容 abcdef").expect("更新失败");
        assert!(repo.search("crosof", 20).unwrap().is_empty());
        assert_eq!(repo.search("abcdef", 20).unwrap().len(), 1);

        // DELETE trigger: the row leaves the index.
        repo.delete(id, None).expect("删除失败");
        assert!(repo.search("abcdef", 20).unwrap().is_empty());
    }

    #[test]
    fn test_search_works_on_dedicated_read_only_connection() {
        // 正式版搜索跑在独立只读连接上（WAL 下与写连接并发）。这里用真实文件库
        // 验证：写连接仍在时，只读连接能读到已提交数据，FTS/触发器同步可见。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "winpaste_ro_search_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("clipboard.db");
        let db_path_str = db_path.to_string_lossy().to_string();

        let conn = init_db(&db_path_str).expect("初始化失败");
        let write_repo = SqliteClipboardRepository::new(Arc::new(Mutex::new(conn)));
        let entry = ClipboardEntry {
            id: 0,
            content_type: "text".to_string(),
            content: "read only connection sentinel 只读连接搜索".to_string(),
            html_content: None,
            source_app: "WinPaste".to_string(),
            source_app_path: None,
            source_file_path: None,
            timestamp: 123456792,
            preview: "preview".to_string(),
            is_pinned: false,
            tags: vec![],
            use_count: 0,
            is_external: false,
            pinned_order: 0,
            file_preview_exists: true,
        };
        write_repo.save(&entry, None).expect("保存失败");

        let ro_conn = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("只读连接打开失败");
        let read_repo = SqliteClipboardRepository::new(Arc::new(Mutex::new(ro_conn)));

        // 3+ 字符走 FTS，1-2 字符走 LIKE 回退，两者都必须能读到写连接的提交。
        assert_eq!(read_repo.search("sentinel", 20).unwrap().len(), 1);
        assert_eq!(read_repo.search("只读", 20).unwrap().len(), 1);

        drop(read_repo);
        drop(write_repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settings_persistence() {
        let conn = setup_test_db();
        let conn_arc = Arc::new(Mutex::new(conn));
        let repo = SqliteSettingsRepository::new(conn_arc);
        
        // 测试设置保存
        repo.set("test_key", "test_value").unwrap();
        
        // 测试设置读取
        let val = repo.get("test_key").unwrap();
        assert_eq!(val, Some("test_value".to_string()));
    }
}
