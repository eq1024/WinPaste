use tauri::{AppHandle, Manager, Emitter};
use crate::domain::models::ClipboardEntry;
use crate::app_state::{SettingsState, SessionHistory, AppDataDir, PasteQueue};
use crate::database::{DbState, is_text_type};
use crate::services::clipboard::utils::*;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};
use crate::infrastructure::windows_api::window_tracker::{
    get_clipboard_source_app_info,
    ActiveAppInfo,
};
use base64::Engine;

#[derive(Debug, Clone)]
pub enum ClipboardData {
    Text(String),
    RichText { text: String, html: String },
    Image {
        data_url: String,
        raw_bytes: Option<(Vec<u8>, String)>,
        precomputed_hash: Option<i64>,
        precomputed_preview: Option<String>,
    },
    Files(Vec<String>),
}

pub struct PipelineContext {
    pub data: ClipboardData,
    pub app_handle: AppHandle,
    pub source_app: String,
    pub source_app_path: Option<String>,
    pub timestamp: i64,
    pub entry: Option<ClipboardEntry>,
    pub should_stop: bool,
    pub pending_removals: Vec<i64>,
    pub reuse_session_id: Option<i64>,
    pub precomputed_hash: Option<i64>,
    pub raw_image_bytes: Option<(Vec<u8>, String)>,
}

impl PipelineContext {
    pub fn new(app_handle: AppHandle, data: ClipboardData, source_snapshot: Option<ActiveAppInfo>) -> Self {
        let active_app = source_snapshot.unwrap_or_else(get_clipboard_source_app_info);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;

        Self {
            data,
            app_handle,
            source_app: active_app.app_name,
            source_app_path: active_app.process_path,
            timestamp,
            entry: None,
            should_stop: false,
            pending_removals: Vec::new(),
            reuse_session_id: None,
            precomputed_hash: None,
            raw_image_bytes: None,
        }
    }
}

pub trait PipelineStage {
    fn process(&self, context: &mut PipelineContext);
}

pub struct ClipboardPipeline {
    stages: Vec<Box<dyn PipelineStage + Send + Sync>>,
}

impl ClipboardPipeline {
    pub fn new() -> Self {
        Self {
            stages: vec![
                Box::new(DiscoveryStage),
                Box::new(TransformationStage),
                Box::new(ValidationStage),
                Box::new(PersistenceStage),
                Box::new(DistributionStage),
            ]
        }
    }

    pub fn execute(&self, context: &mut PipelineContext) {
        for stage in &self.stages {
            stage.process(context);
            if context.should_stop { break; }
        }
    }
}

// Stage 1: Discovery
pub struct DiscoveryStage;
impl PipelineStage for DiscoveryStage {
    fn process(&self, ctx: &mut PipelineContext) {
        let mut precomputed_preview: Option<String> = None;
        let (content_type, content, html_content, source_file_path) = match &ctx.data {
            ClipboardData::Text(t) => (detect_content_type(t), t.clone(), None, None),
            ClipboardData::RichText { text, html } => (
                "rich_text".to_string(),
                derive_rich_text_content(text, Some(html)),
                Some(html.clone()),
                None,
            ),
            ClipboardData::Image {
                data_url,
                raw_bytes,
                precomputed_hash,
                precomputed_preview: preview_opt,
            } => {
                ctx.precomputed_hash = *precomputed_hash;
                ctx.raw_image_bytes = raw_bytes.clone();
                precomputed_preview = preview_opt.clone();
                ("image".to_string(), data_url.clone(), None, None)
            }
            ClipboardData::Files(f) => {
                let content = f.join("\n");
                if f.len() == 1 {
                    let path = &f[0];
                    let lower = path.to_lowercase();
                    if lower.ends_with(".gif") {
                         ("image".to_string(), path.clone(), None, Some(path.clone()))
                    // .avif intentionally excluded: image crate has no AVIF
                    // decoder, so embedded AVIF could never be pasted. It stays
                    // a plain file (CF_HDROP).
                    } else if lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".jfif") || lower.ends_with(".bmp") || lower.ends_with(".webp") || lower.ends_with(".svg") {
                        if let Ok(metadata) = std::fs::metadata(path) {
                            // If file size > 1MB (1024 * 1024 bytes), just save path
                            if metadata.len() > 1024 * 1024 {
                                ("image".to_string(), path.clone(), None, Some(path.clone()))
                            } else if let Ok(img_data) = std::fs::read(path) {
                                // SVG 为矢量文本，直接内嵌 data URL 保留渲染与粘贴能力
                                if lower.ends_with(".svg") {
                                    let b64 = base64::engine::general_purpose::STANDARD.encode(img_data);
                                    ("image".to_string(), format!("data:image/svg+xml;base64,{}", b64), None, Some(path.clone()))
                                } else if let Ok(fmt) = image::guess_format(&img_data) {
                                    let ext = match fmt {
                                        image::ImageFormat::Jpeg => "jpg",
                                        image::ImageFormat::Bmp => "bmp",
                                        image::ImageFormat::WebP => "webp",
                                        image::ImageFormat::Gif => "gif",
                                        _ => "png",
                                    };
                                    if let Ok(dyn_img) = image::load_from_memory(&img_data) {
                                        ctx.precomputed_hash = Some(crate::database::calc_image_hash_from_dynamic(&dyn_img));
                                        precomputed_preview = build_image_thumbnail_from_dynamic(&dyn_img, 160);
                                    }
                                    ctx.raw_image_bytes = Some((img_data, ext.to_string()));
                                    ("image".to_string(), String::new(), None, Some(path.clone()))
                                } else {
                                    // Not a real image (renamed/corrupted file) —
                                    // keep the path so pasting still works via
                                    // CF_HDROP instead of failing to decode.
                                    ("image".to_string(), path.clone(), None, Some(path.clone()))
                                }
                            } else { ("image".to_string(), path.clone(), None, Some(path.clone())) }
                        } else { ("image".to_string(), path.clone(), None, Some(path.clone())) }
                    } else if lower.ends_with(".mp4") || lower.ends_with(".mkv") || lower.ends_with(".avi") || lower.ends_with(".mov") || lower.ends_with(".wmv") || lower.ends_with(".flv") || lower.ends_with(".webm") {
                        ("video".to_string(), path.clone(), None, Some(path.clone()))
                    } else { ("file".to_string(), content, None, None) }
                } else {
                    ("file".to_string(), content, None, None)
                }
            }
        };

        let preview = precomputed_preview
            .unwrap_or_else(|| build_entry_preview(&content_type, &content, html_content.as_deref()));

        let is_external = (content_type == "file" || content_type == "video" || content_type == "image")
            && !content.is_empty()
            && !content.starts_with("data:")
            && !crate::database::is_attachment_uri(&content);

        let file_preview_exists = if is_external {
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

        ctx.entry = Some(ClipboardEntry {
            id: 0,
            content_type,
            content,
            html_content,
            source_app: ctx.source_app.clone(),
            source_app_path: ctx.source_app_path.clone(),
            source_file_path,
            timestamp: ctx.timestamp,
            preview,
            is_pinned: false,
            tags: Vec::new(),
            use_count: 0,
            is_external,
            pinned_order: 0,
            file_preview_exists,
        });
    }
}

// Stage 2: Transformation
pub struct TransformationStage;
impl PipelineStage for TransformationStage {
    fn process(&self, ctx: &mut PipelineContext) {
        let entry = ctx.entry.as_mut().unwrap();
        let settings = ctx.app_handle.state::<SettingsState>();

        // 仅对文本类或非托管/非 data URL 内容做换行归一化以避免无谓拷贝大图串
        if is_text_type(&entry.content_type)
            || (!entry.content.starts_with("data:") && !crate::database::is_attachment_uri(&entry.content))
        {
            entry.content = entry.content.trim().replace("\r\n", "\n");
        }

        // 在拿 DB 锁之前完成图片落盘、哈希预计算与缩略图生成
        if entry.content_type == "image" {
            let persistent = settings.persistent.load(Ordering::Relaxed);
            let is_svg = entry.content.starts_with("data:image/svg");
            if persistent && !is_svg {
                let data_dir = ctx.app_handle.state::<AppDataDir>().0.lock().unwrap().clone();
                if let Some((bytes, ext)) = ctx.raw_image_bytes.take() {
                    if ctx.precomputed_hash.is_none() || !entry.preview.starts_with("data:") {
                        if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                            if ctx.precomputed_hash.is_none() {
                                ctx.precomputed_hash = Some(crate::database::calc_image_hash_from_dynamic(&dyn_img));
                            }
                            if !entry.preview.starts_with("data:") {
                                if let Some(thumb) = build_image_thumbnail_from_dynamic(&dyn_img, 160) {
                                    entry.preview = thumb;
                                }
                            }
                        }
                    }
                    if let Some(uri) = crate::database::save_image_bytes_to_attachment(&bytes, &ext, &data_dir) {
                        entry.content = uri;
                        entry.is_external = false;
                        entry.file_preview_exists = true;
                    } else {
                        let mime = match ext.as_str() {
                            "jpg" | "jpeg" => "image/jpeg",
                            "gif" => "image/gif",
                            "webp" => "image/webp",
                            "bmp" => "image/bmp",
                            _ => "image/png",
                        };
                        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                        entry.content = format!("data:{};base64,{}", mime, b64);
                    }
                } else if entry.content.starts_with("data:image/") {
                    if ctx.precomputed_hash.is_none() || !entry.preview.starts_with("data:") {
                        if let Some((bytes, _)) = decode_data_url_bytes(&entry.content) {
                            if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                                if ctx.precomputed_hash.is_none() {
                                    ctx.precomputed_hash = Some(crate::database::calc_image_hash_from_dynamic(&dyn_img));
                                }
                                if !entry.preview.starts_with("data:") {
                                    if let Some(thumb) = build_image_thumbnail_from_dynamic(&dyn_img, 160) {
                                        entry.preview = thumb;
                                    }
                                }
                            }
                        }
                    }
                    if let Some(uri) = crate::database::save_data_url_to_attachment(&entry.content, &data_dir) {
                        entry.content = uri;
                        entry.is_external = false;
                        entry.file_preview_exists = true;
                    }
                }
            } else if !persistent && !is_svg && entry.content.is_empty() {
                if let Some((bytes, ext)) = ctx.raw_image_bytes.take() {
                    if !entry.preview.starts_with("data:") {
                        if let Some(thumb) = build_image_thumbnail_from_bytes(&bytes, 160) {
                            entry.preview = thumb;
                        }
                    }
                    let mime = match ext.as_str() {
                        "jpg" | "jpeg" => "image/jpeg",
                        "gif" => "image/gif",
                        "webp" => "image/webp",
                        "bmp" => "image/bmp",
                        _ => "image/png",
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                    entry.content = format!("data:{};base64,{}", mime, b64);
                }
            }
        }

        // Sensitive Info Detection: mark entry as sensitive if it matches privacy rules
        let protect_kinds = settings.privacy_protection_kinds.lock().unwrap().clone();
        let custom_rules = settings.privacy_protection_custom_rules.lock().unwrap().clone();
        if settings.privacy_protection.load(Ordering::Relaxed) && is_text_type(&entry.content_type) {
            if contains_sensitive_info(&entry.content, &protect_kinds, &custom_rules) {
                entry.tags.push("sensitive".to_string());
            }
        }

        // Rich Text Image Processing
        if let Some(html) = &entry.html_content {
            let app_data_dir = ctx.app_handle.state::<AppDataDir>();
            let data_dir = app_data_dir.0.lock().unwrap().clone();
            
            entry.html_content = if settings.persistent.load(Ordering::Relaxed) {
                let html_with_local_assets = process_local_images_in_html(html, &data_dir);
                Some(externalize_rich_image_fallback(&html_with_local_assets, &data_dir))
            } else {
                Some(embed_local_images(html))
            };
        }
    }
}

// Stage 3: Validation (Deduplication & Sequential Echo)
pub struct ValidationStage;
impl PipelineStage for ValidationStage {
    fn process(&self, ctx: &mut PipelineContext) {
        let settings = ctx.app_handle.state::<SettingsState>();

        // Sequential Echo Check
        if settings.sequential_mode.load(Ordering::Relaxed) {
            let entry = ctx.entry.as_ref().unwrap();
            let queue_state = ctx.app_handle.state::<PasteQueue>();
            let queue = queue_state.0.lock().unwrap();
            if queue.last_action_was_paste && queue.last_pasted_content.as_deref() == Some(&entry.content) {
                crate::info!("Ignoring echo paste from queue");
                ctx.should_stop = true;
                return;
            }
        }

        // Deduplication
        if settings.deduplicate.load(Ordering::Relaxed) {
            let persistent_enabled = settings.persistent.load(Ordering::Relaxed);
            let db_state = ctx.app_handle.state::<DbState>();
            let conn = db_state.conn.lock().unwrap();
            
            let mut existing_id = None;
            let (content, content_type, html_content) = {
                let e = ctx.entry.as_ref().unwrap();
                (e.content.clone(), e.content_type.clone(), e.html_content.clone())
            };

            // Try precise match and normalized match
            let normalized_content = content.trim().replace("\r\n", "\n");
            let normalized_html = |html: &str| html.trim().replace("\r\n", "\n");
            let htmls_equivalent = |a: Option<&str>, b: Option<&str>| -> bool {
                match (a, b) {
                    (None, None) => true,
                    (Some(left), Some(right)) => normalized_html(left) == normalized_html(right),
                    _ => false,
                }
            };
            let rich_text_html_matches = |id: i64| -> bool {
                if let Ok(Some((_content, c_type, h_content))) =
                    db_state.repo.get_entry_content_with_html_with_conn(&conn, id)
                {
                    if c_type != "rich_text" {
                        return false;
                    }
                    return htmls_equivalent(html_content.as_deref(), h_content.as_deref());
                }
                false
            };
            
            // For rich text, we want to deduplicate against all text types
            let types_to_check = if content_type == "rich_text" {
                vec!["rich_text", "text", "code", "url"]
            } else {
                vec![content_type.as_str()]
            };

            for t in types_to_check {
                if let Ok(Some(id)) = db_state.repo.find_by_content_with_hash_with_conn(&conn, &content, Some(t), ctx.precomputed_hash) {
                    if content_type == "rich_text" && t == "rich_text" && !rich_text_html_matches(id) {
                        continue;
                    }
                    existing_id = Some(id);
                    break;
                }
                if is_text_type(&content_type) && normalized_content != content {
                    if let Ok(Some(id)) = db_state.repo.find_by_content_with_hash_with_conn(&conn, &normalized_content, Some(t), None) {
                        if content_type == "rich_text" && t == "rich_text" && !rich_text_html_matches(id) {
                            continue;
                        }
                        existing_id = Some(id);
                        break;
                    }
                }
            }

            if persistent_enabled {
                if let Some(id) = existing_id {
                    // Instead of deleting, we set the entry ID so PersistenceStage performs an UPDATE
                    // This ensures the item is "moved to top" without risking data loss
                    let entry_mut = ctx.entry.as_mut().unwrap();
                    entry_mut.id = id;
                }
            }
            
            // Session history cleanup
            let session_history = ctx.app_handle.state::<SessionHistory>();
            let mut removed_ids = Vec::new();
            let mut reuse_session_id: Option<i64> = None;
            {
                let session = session_history.0.lock().unwrap();
                let entry = ctx.entry.as_ref().expect("entry exists");
                let normalized_content = entry.content.trim().replace("\r\n", "\n");
                for item in session.iter() {
                    let item_normalized = item.content.trim().replace("\r\n", "\n");
                    let html_match = if entry.content_type == "rich_text" && item.content_type == "rich_text" {
                        htmls_equivalent(item.html_content.as_deref(), entry.html_content.as_deref())
                    } else {
                        true
                    };
                    let match_found = (item.content == entry.content || item_normalized == normalized_content) && html_match;
                    if match_found {
                        removed_ids.push(item.id);
                        if !persistent_enabled {
                            reuse_session_id = Some(item.id);
                        }
                    }
                }
            }
            if !persistent_enabled {
                if let Some(reuse_id) = reuse_session_id {
                    ctx.reuse_session_id = Some(reuse_id);
                    if let Some(entry_mut) = ctx.entry.as_mut() {
                        entry_mut.id = reuse_id;
                    }
                    removed_ids.retain(|id| *id != reuse_id);
                }
            }
            ctx.pending_removals.extend(removed_ids);
        }
    }
}

// Stage 4: Persistence
pub struct PersistenceStage;
impl PipelineStage for PersistenceStage {
    fn process(&self, ctx: &mut PipelineContext) {
        let entry = ctx.entry.as_mut().unwrap();
        let settings = ctx.app_handle.state::<SettingsState>();
        let db_state = ctx.app_handle.state::<DbState>();

        if settings.persistent.load(Ordering::Relaxed) {
            let app_data_dir = ctx.app_handle.state::<AppDataDir>();
            let data_dir = app_data_dir.0.lock().unwrap().clone();
            let (deleted_ids, orphan_paths) = {
                let conn = db_state.conn.lock().unwrap();
                match db_state.repo.save_with_conn_and_hash(&conn, entry, Some(&data_dir), ctx.precomputed_hash) {
                    Ok(id) => {
                        entry.id = id;
                        db_state
                            .repo
                            .enforce_limit_collect_orphans_with_conn(&conn, Some(&data_dir))
                            .unwrap_or_default()
                    }
                    Err(_) => (Vec::new(), Vec::new()),
                }
            };
            if !orphan_paths.is_empty() {
                std::thread::spawn(move || {
                    for path in orphan_paths {
                        let _ = std::fs::remove_file(path);
                    }
                });
            }
            for rid in deleted_ids {
                crate::app::commands::history_cmd::invalidate_image_caches(rid);
                let _ = ctx.app_handle.emit("clipboard-removed", rid);
            }
        } else {
            // Session-only items
            if let Some(reuse_id) = ctx.reuse_session_id {
                let session_history = ctx.app_handle.state::<SessionHistory>();
                let mut updated_entry: Option<ClipboardEntry> = None;
                {
                    let mut session = session_history.0.lock().unwrap();
                    if let Some(existing) = session.iter_mut().find(|i| i.id == reuse_id) {
                        let preserved_tags = existing.tags.clone();
                        let preserved_pinned = existing.is_pinned;
                        let preserved_pinned_order = existing.pinned_order;
                        let preserved_use_count = existing.use_count;

                        existing.content_type = entry.content_type.clone();
                        existing.content = entry.content.clone();
                        existing.html_content = entry.html_content.clone();
                        existing.source_app = entry.source_app.clone();
                        existing.source_app_path = entry.source_app_path.clone();
                        existing.source_file_path = entry.source_file_path.clone();
                        existing.timestamp = entry.timestamp;
                        existing.preview = entry.preview.clone();
                        existing.is_external = entry.is_external;
                        existing.file_preview_exists = entry.file_preview_exists;
                        existing.is_pinned = preserved_pinned;
                        existing.pinned_order = preserved_pinned_order;
                        existing.tags = if entry.tags.is_empty() { preserved_tags } else { entry.tags.clone() };
                        existing.use_count = preserved_use_count + 1;

                        updated_entry = Some(existing.clone());
                    }
                }

                if let Some(updated) = updated_entry {
                    *entry = updated;
                    return;
                }
            }

            // Use a unique negative ID for new session-only items
            let id = -(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as i64 / 1000);
            entry.id = id;
            let session_history = ctx.app_handle.state::<SessionHistory>();
            let mut session = session_history.0.lock().unwrap();
            session.push_back(entry.clone());
            if session.len() > 500 {
                if let Some(removed) = session.pop_front() {
                    let _ = ctx.app_handle.emit("clipboard-removed", removed.id);
                }
            }
        }
    }
}

// Stage 5: Distribution
pub struct DistributionStage;
impl PipelineStage for DistributionStage {
    fn process(&self, ctx: &mut PipelineContext) {
        let entry = ctx.entry.as_ref().unwrap();
        let settings = ctx.app_handle.state::<SettingsState>();

        if entry.id == 0 && settings.persistent.load(Ordering::Relaxed) {
            return; // Failed to save
        }

        if !ctx.pending_removals.is_empty() {
            let mut pending = std::mem::take(&mut ctx.pending_removals);
            pending.retain(|id| *id != entry.id);
            if !pending.is_empty() {
                let unique: std::collections::HashSet<i64> = pending.into_iter().collect();
                {
                    let session_history = ctx.app_handle.state::<SessionHistory>();
                    let mut session = session_history.0.lock().unwrap();
                    session.retain(|item| !unique.contains(&item.id));
                }
                for rid in unique {
                    let _ = ctx.app_handle.emit("clipboard-removed", rid);
                }
            }
        }

        // Sequential Queue updates
        if settings.sequential_mode.load(Ordering::Relaxed) {
            let queue_state = ctx.app_handle.state::<PasteQueue>();
            let mut queue = queue_state.0.lock().unwrap();
            if queue.last_action_was_paste {
                queue.items.clear();
                queue.last_action_was_paste = false;
                queue.last_pasted_content = None;
            }
            queue.items.push_back(entry.id);
        }

        // Sound
        if settings.sound_enabled.load(Ordering::Relaxed) {
            let _ = ctx.app_handle.emit("play-sound", "copy");
        }

        // 实时事件同样经过 UI 瘦身以避免把多 MB 图片原图推给前端列表
        let ui_entry = crate::app::commands::history_cmd::prepare_entry_for_ui(entry.clone());
        let _ = ctx.app_handle.emit("clipboard-updated", ui_entry);
    }
}
