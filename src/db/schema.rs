//! 建表与列迁移：对标 Node 版 `01-db.js`。
//!
//! 与 Node 版同一 schema，Rust 服务可直接打开线上 `czzy.db` 接管，
//! 不需要导库。列迁移（`score` / `play_hash` / `keep` / `legacy_revoked`）
//! 与 Node 版一一对应，跑在旧库上也能补齐。

use rusqlite::Connection;

const BASE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items(
  vod_id INTEGER PRIMARY KEY, type_id INTEGER, type_id_1 INTEGER,
  name TEXT, sub TEXT, year INTEGER, vod_time TEXT, vod_time_add INTEGER,
  first_seen_at INTEGER, json TEXT);
CREATE INDEX IF NOT EXISTS idx_items_lib ON items(type_id_1, vod_time DESC, vod_id DESC);
CREATE INDEX IF NOT EXISTS idx_items_genre ON items(type_id, vod_time DESC, vod_id DESC);
CREATE INDEX IF NOT EXISTS idx_items_latest ON items(first_seen_at DESC);
CREATE INDEX IF NOT EXISTS idx_items_type_seen ON items(type_id_1, first_seen_at DESC, vod_id DESC);
CREATE INDEX IF NOT EXISTS idx_items_time ON items(vod_time DESC, vod_id DESC);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS detail_cache(vod_id INTEGER PRIMARY KEY, json TEXT, fetched_at INTEGER);
CREATE TABLE IF NOT EXISTS userdata(item_id TEXT PRIMARY KEY, json TEXT);
CREATE TABLE IF NOT EXISTS tmdb_matches(
  vod_id INTEGER PRIMARY KEY, tmdb_id INTEGER NOT NULL, media_type TEXT NOT NULL,
  season INTEGER, source TEXT, title TEXT, year INTEGER, matched_at INTEGER);
CREATE INDEX IF NOT EXISTS idx_tmdb_matches_tmdb ON tmdb_matches(tmdb_id);
CREATE TABLE IF NOT EXISTS users(
  id TEXT PRIMARY KEY, username TEXT UNIQUE NOT NULL,
  salt TEXT NOT NULL, pass_hash TEXT NOT NULL, created_at INTEGER);
CREATE TABLE IF NOT EXISTS sessions(
  token_hash TEXT PRIMARY KEY, user_id TEXT NOT NULL, client TEXT, device_id TEXT, device_name TEXT,
  ip TEXT, created_at INTEGER, last_seen_at INTEGER, expires_at INTEGER);
CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE TABLE IF NOT EXISTS tmdb_failed(
  vod_id INTEGER PRIMARY KEY, error TEXT, attempts INTEGER DEFAULT 1, updated_at INTEGER);
CREATE INDEX IF NOT EXISTS idx_tmdb_failed_updated ON tmdb_failed(updated_at);
CREATE TABLE IF NOT EXISTS quality(
  vod_id INTEGER PRIMARY KEY, width INTEGER NOT NULL, height INTEGER NOT NULL,
  eff_width INTEGER NOT NULL, probed_at INTEGER NOT NULL, keep INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS idx_quality_eff ON quality(eff_width);
CREATE TABLE IF NOT EXISTS full_seen(
  lib_type INTEGER NOT NULL, vod_id INTEGER NOT NULL, PRIMARY KEY(lib_type, vod_id));
";

const FTS_SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
  name, sub, content='items', content_rowid='vod_id', tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS items_fts_ai AFTER INSERT ON items BEGIN
  INSERT INTO items_fts(rowid,name,sub) VALUES(new.vod_id,new.name,new.sub); END;
CREATE TRIGGER IF NOT EXISTS items_fts_ad AFTER DELETE ON items BEGIN
  INSERT INTO items_fts(items_fts,rowid,name,sub) VALUES('delete',old.vod_id,old.name,old.sub); END;
CREATE TRIGGER IF NOT EXISTS items_fts_au AFTER UPDATE OF name,sub ON items BEGIN
  INSERT INTO items_fts(items_fts,rowid,name,sub) VALUES('delete',old.vod_id,old.name,old.sub);
  INSERT INTO items_fts(rowid,name,sub) VALUES(new.vod_id,new.name,new.sub); END;
";

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare(&format!("PRAGMA table_info({})", table))
        .and_then(|mut stmt| {
            stmt.query_map([], |r| r.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl: &str,
) -> anyhow::Result<()> {
    if !columns(conn, table).iter().any(|c| c == column) {
        conn.execute_batch(ddl)?;
    }
    Ok(())
}

/// 建表 + 列迁移 + FTS5。FTS 不可用时只打日志，搜索回退 LIKE（与 Node 版一致）。
pub fn migrate(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(BASE_SCHEMA)?;
    // userdata 旧版迁移：item_id 主键 → (user_id, item_id) 复合主键
    if !columns(conn, "userdata").contains(&"user_id".to_string()) {
        conn.execute_batch(
            "CREATE TABLE userdata_v2(user_id TEXT, item_id TEXT, json TEXT, PRIMARY KEY(user_id,item_id));
             INSERT OR IGNORE INTO userdata_v2 SELECT 'legacy', item_id, json FROM userdata;
             DROP TABLE userdata; ALTER TABLE userdata_v2 RENAME TO userdata;",
        )?;
    }
    add_column_if_missing(
        conn,
        "items",
        "score",
        "ALTER TABLE items ADD COLUMN score REAL",
    )?;
    add_column_if_missing(
        conn,
        "quality",
        "keep",
        "ALTER TABLE quality ADD COLUMN keep INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        conn,
        "items",
        "play_hash",
        "ALTER TABLE items ADD COLUMN play_hash TEXT",
    )?;
    add_column_if_missing(
        conn,
        "users",
        "legacy_revoked",
        "ALTER TABLE users ADD COLUMN legacy_revoked INTEGER DEFAULT 0",
    )?;
    if conn.execute_batch(FTS_SCHEMA).is_err() {
        eprintln!("[db] FTS5 trigram 不可用，搜索将回退 LIKE");
        return Ok(());
    }
    // FTS 索引完整性：行数对不上或 integrity-check 失败就重建（与 Node 版一致）
    let item_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap_or(0);
    if item_count > 0 {
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM items_fts_docsize", [], |r| r.get(0))
            .unwrap_or(-1);
        let mut need_rebuild = indexed != item_count;
        if !need_rebuild
            && conn
                .execute(
                    "INSERT INTO items_fts(items_fts) VALUES('integrity-check')",
                    [],
                )
                .is_err()
        {
            need_rebuild = true;
        }
        if need_rebuild {
            conn.execute("INSERT INTO items_fts(items_fts) VALUES('rebuild')", [])?;
        }
    }
    Ok(())
}
