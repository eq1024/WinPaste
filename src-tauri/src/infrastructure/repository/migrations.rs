use rusqlite::{params, Connection, Result};

pub fn run_migrations(conn: &Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )",
        [],
    )?;

    let current_version: i32 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    ).unwrap_or(0);

    // Migration 1: Initial Baseline
    if current_version < 1 {
        conn.execute_batch("
            CREATE TABLE IF NOT EXISTS clipboard_history (
                id INTEGER PRIMARY KEY,
                content_type TEXT NOT NULL,
                content TEXT NOT NULL,
                source_app TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                preview TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
        ")?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (1)", [])?;
    }

    // Migration 2: Add core feature columns
    if current_version < 2 {
        let columns = [
            ("is_pinned", "INTEGER NOT NULL DEFAULT 0"),
            ("tags", "TEXT NOT NULL DEFAULT '[]'"),
            ("use_count", "INTEGER NOT NULL DEFAULT 0"),
            ("pinned_order", "INTEGER NOT NULL DEFAULT 0"),
            ("content_hash", "INTEGER NOT NULL DEFAULT 0"),
            ("html_content", "TEXT"),
        ];

        for (name, def) in columns {
            if !has_column(conn, "clipboard_history", name)? {
                conn.execute(&format!("ALTER TABLE clipboard_history ADD COLUMN {} {}", name, def), [])?;
            }
        }
        conn.execute("INSERT INTO schema_migrations (version) VALUES (2)", [])?;
    }

    // Migration 3: Add is_external
    if current_version < 3 {
        if !has_column(conn, "clipboard_history", "is_external")? {
            conn.execute("ALTER TABLE clipboard_history ADD COLUMN is_external INTEGER NOT NULL DEFAULT 0", [])?;
        }
        conn.execute("INSERT INTO schema_migrations (version) VALUES (3)", [])?;
    }

    // Migration 4: Tag management
    if current_version < 4 {
        conn.execute(
            "CREATE TABLE IF NOT EXISTS saved_tags (
                name TEXT PRIMARY KEY,
                color TEXT
            )",
            [],
        )?;
        
        // Insert default tags
        let _ = conn.execute("INSERT OR IGNORE INTO saved_tags (name) VALUES ('sensitive')", []);
        let _ = conn.execute("INSERT OR IGNORE INTO saved_tags (name) VALUES ('密码')", []);
        
        conn.execute("INSERT INTO schema_migrations (version) VALUES (4)", [])?;
    }

    // Migration 5: Performance indexes
    if current_version < 5 {
        conn.execute_batch("
            CREATE INDEX IF NOT EXISTS idx_clipboard_history_pinned_order_time
                ON clipboard_history (is_pinned, pinned_order, timestamp);
            CREATE INDEX IF NOT EXISTS idx_clipboard_history_type_hash
                ON clipboard_history (content_type, content_hash);
            CREATE INDEX IF NOT EXISTS idx_clipboard_history_timestamp
                ON clipboard_history (timestamp);
        ")?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (5)", [])?;
    }

    // Migration 6: Normalize tags into entry_tags
    if current_version < 6 {
        conn.execute_batch("
            CREATE TABLE IF NOT EXISTS entry_tags (
                entry_id INTEGER NOT NULL,
                tag TEXT NOT NULL,
                PRIMARY KEY (entry_id, tag)
            );
            CREATE INDEX IF NOT EXISTS idx_entry_tags_tag ON entry_tags (tag);
            CREATE INDEX IF NOT EXISTS idx_entry_tags_entry ON entry_tags (entry_id);
        ")?;

        // Backfill entry_tags from clipboard_history.tags JSON
        conn.execute("BEGIN", [])?;
        let backfill = (|| -> Result<()> {
            let mut stmt = conn.prepare("SELECT id, tags FROM clipboard_history")?;
            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let tags: Option<String> = row.get(1)?;
                Ok((id, tags.unwrap_or_else(|| "[]".to_string())))
            })?;

            for row in rows {
                let (id, tags_json) = row?;
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                for tag in tags {
                    if tag.trim().is_empty() { continue; }
                    conn.execute(
                        "INSERT OR IGNORE INTO entry_tags (entry_id, tag) VALUES (?1, ?2)",
                        params![id, tag],
                    )?;
                }
            }
            Ok(())
        })();

        if let Err(err) = backfill {
            let _ = conn.execute("ROLLBACK", []);
            return Err(err);
        }
        conn.execute("COMMIT", [])?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (6)", [])?;
    }

    // Migration 7: Cloud sync tombstones for deletion propagation
    if current_version < 7 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS cloud_sync_tombstones (
                content_type TEXT NOT NULL,
                content_hash INTEGER NOT NULL,
                deleted_at INTEGER NOT NULL,
                PRIMARY KEY (content_type, content_hash)
            );
            CREATE INDEX IF NOT EXISTS idx_cloud_sync_tombstones_deleted_at
                ON cloud_sync_tombstones (deleted_at);
            ",
        )?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (7)", [])?;
    }

    // Migration 8: Local incremental sync index (for delta diff against last uploaded state)
    if current_version < 8 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS cloud_sync_local_index (
                sync_key TEXT PRIMARY KEY,
                digest TEXT NOT NULL
            );
            ",
        )?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (8)", [])?;
    }

    // Migration 9: Persist source executable path for real app icon rendering
    if current_version < 9 {
        if !has_column(conn, "clipboard_history", "source_app_path")? {
            conn.execute(
                "ALTER TABLE clipboard_history ADD COLUMN source_app_path TEXT",
                [],
            )?;
        }
        conn.execute("INSERT INTO schema_migrations (version) VALUES (9)", [])?;
    }

    // Migration 10: Sticky windows for desktop pinning
    if current_version < 10 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sticky_windows (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                content_type TEXT NOT NULL,
                x INTEGER NOT NULL DEFAULT 0,
                y INTEGER NOT NULL DEFAULT 0,
                width INTEGER NOT NULL DEFAULT 400,
                height INTEGER NOT NULL DEFAULT 300,
                always_on_top INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );",
        )?;
        // Sticky feature disabled by default; existing enabled users keep their setting
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('app.sticky_enabled', 'false')",
            [],
        )?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (10)", [])?;
    }

    // Migration 11: Searchable origin path for embedded image/video entries.
    // Images copied from disk are embedded as data: URLs (so preview/paste
    // survive file moves), but their original path is kept here so searching
    // the folder name still finds them. Screenshots keep NULL → unsearchable.
    if current_version < 11 {
        if !has_column(conn, "clipboard_history", "source_file_path")? {
            conn.execute(
                "ALTER TABLE clipboard_history ADD COLUMN source_file_path TEXT",
                [],
            )?;
        }
        conn.execute("INSERT INTO schema_migrations (version) VALUES (11)", [])?;
    }

    // Migration 12: FTS5 trigram index for substring search.
    //
    // The legacy search is `substr(content, 1, 100000) LIKE '%term%'` — a full
    // table scan per keystroke. The trigram tokenizer keeps the exact same
    // substring semantics (any script, including mid-word CJK) but answers
    // from an index. Column values mirror the old WHERE clause: content is
    // truncated to 100_000 chars and base64 `data:` payloads are stored as
    // empty (they must never match); source_app / source_file_path are
    // indexed as-is. Encrypted rows index their ciphertext (same behavior as
    // the old LIKE, and the decrypt-scan still covers their plaintext).
    // Everything is stored LOWERCASED so the index lookup is case-insensitive
    // in exactly the same (ASCII) way as the LIKE it replaces — the search
    // term is lowercased before matching.
    //
    // The UPDATE trigger carries a WHEN clause so pure bookkeeping writes
    // (touch_entry / use_count / pin toggles) don't pay a delete+insert of
    // a potentially 100KB FTS document on every paste.
    if current_version < 12 {
        conn.execute_batch("
            CREATE VIRTUAL TABLE IF NOT EXISTS clipboard_fts USING fts5(
                content,
                source_app,
                source_file_path,
                tokenize='trigram'
            );

            -- Idempotent backfill: if a previous attempt crashed between
            -- creating the table and recording the migration version, the
            -- rerun must not double-index every row (FTS rowids are not
            -- enforced unique).
            DELETE FROM clipboard_fts;

            INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
            SELECT id,
                   CASE WHEN content LIKE 'data:%' THEN '' ELSE lower(substr(content, 1, 100000)) END,
                   lower(source_app),
                   lower(IFNULL(source_file_path, ''))
            FROM clipboard_history;

            CREATE TRIGGER IF NOT EXISTS clipboard_fts_ai AFTER INSERT ON clipboard_history BEGIN
                INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
                VALUES (new.id,
                        CASE WHEN new.content LIKE 'data:%' THEN '' ELSE lower(substr(new.content, 1, 100000)) END,
                        lower(new.source_app),
                        lower(IFNULL(new.source_file_path, '')));
            END;

            CREATE TRIGGER IF NOT EXISTS clipboard_fts_ad AFTER DELETE ON clipboard_history BEGIN
                DELETE FROM clipboard_fts WHERE rowid = old.id;
            END;

            CREATE TRIGGER IF NOT EXISTS clipboard_fts_au AFTER UPDATE ON clipboard_history
            WHEN new.content <> old.content
              OR new.source_app <> old.source_app
              OR IFNULL(new.source_file_path, '') <> IFNULL(old.source_file_path, '')
            BEGIN
                DELETE FROM clipboard_fts WHERE rowid = old.id;
                INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
                VALUES (new.id,
                        CASE WHEN new.content LIKE 'data:%' THEN '' ELSE lower(substr(new.content, 1, 100000)) END,
                        lower(new.source_app),
                        lower(IFNULL(new.source_file_path, '')));
            END;
        ")?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (12)", [])?;
    }

    // Migration 13: 补充列表排序复合索引并在 FTS 触发器中排除 attachment:// URI
    if current_version < 13 {
        conn.execute_batch("
            CREATE INDEX IF NOT EXISTS idx_clipboard_history_pinned_order_time_id
                ON clipboard_history (is_pinned, pinned_order, timestamp, id);
            CREATE INDEX IF NOT EXISTS idx_clipboard_history_type_pinned_time_id
                ON clipboard_history (content_type, is_pinned, pinned_order, timestamp, id);

            DROP TRIGGER IF EXISTS clipboard_fts_ai;
            DROP TRIGGER IF EXISTS clipboard_fts_au;

            CREATE TRIGGER clipboard_fts_ai AFTER INSERT ON clipboard_history BEGIN
                INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
                VALUES (new.id,
                        CASE WHEN new.content LIKE 'data:%' OR new.content LIKE 'attachment://%' THEN '' ELSE lower(substr(new.content, 1, 100000)) END,
                        lower(new.source_app),
                        lower(IFNULL(new.source_file_path, '')));
            END;

            CREATE TRIGGER clipboard_fts_au AFTER UPDATE ON clipboard_history
            WHEN new.content <> old.content
              OR new.source_app <> old.source_app
              OR IFNULL(new.source_file_path, '') <> IFNULL(old.source_file_path, '')
            BEGIN
                DELETE FROM clipboard_fts WHERE rowid = old.id;
                INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
                VALUES (new.id,
                        CASE WHEN new.content LIKE 'data:%' OR new.content LIKE 'attachment://%' THEN '' ELSE lower(substr(new.content, 1, 100000)) END,
                        lower(new.source_app),
                        lower(IFNULL(new.source_file_path, '')));
            END;

            DELETE FROM clipboard_fts
            WHERE rowid IN (SELECT id FROM clipboard_history WHERE content LIKE 'attachment://%');

            INSERT INTO clipboard_fts(rowid, content, source_app, source_file_path)
            SELECT id, '', lower(source_app), lower(IFNULL(source_file_path, ''))
            FROM clipboard_history
            WHERE content LIKE 'attachment://%';
        ")?;
        conn.execute("INSERT INTO schema_migrations (version) VALUES (13)", [])?;
    }

    Ok(())
}

fn has_column(conn: &Connection, table_name: &str, column_name: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table_name))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column_name {
            return Ok(true);
        }
    }
    Ok(false)
}
