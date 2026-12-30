//! SQLite 连接与 meta 读写：对标 Node 版 `01-db.js`。
//!
//! 打开已有的 `czzy.db`（与 Node 版同一文件、同一 schema，可直接接管线上库），
//! WAL + `synchronous=NORMAL`；建表与列迁移见 [`schema`]。

use rusqlite::Connection;
use std::path::Path;

pub mod schema;

/// 打开数据库：建目录、开连接、跑建表与迁移。返回连接与 FTS 是否可用。
pub fn open(data_dir: &Path) -> anyhow::Result<Connection> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join("czzy.db");
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    schema::migrate(&conn)?;
    Ok(conn)
}

/// `meta` 读写：对标 Node 版 `metaGet` / `metaSet` / `metaDel`。
pub fn meta_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .ok()
}

pub fn meta_set(conn: &Connection, key: &str, value: &str) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

pub fn meta_del(conn: &Connection, key: &str) -> anyhow::Result<()> {
    conn.execute("DELETE FROM meta WHERE key=?1", [key])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_memory_schema_and_meta_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        schema::migrate(&conn).unwrap();
        // 表都在
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for t in [
            "items",
            "meta",
            "detail_cache",
            "userdata",
            "tmdb_matches",
            "users",
            "sessions",
            "tmdb_failed",
            "quality",
            "full_seen",
        ] {
            assert!(tables.contains(&t.to_string()), "缺表 {}", t);
        }
        // meta 读写
        assert_eq!(meta_get(&conn, "k"), None);
        meta_set(&conn, "k", "v").unwrap();
        assert_eq!(meta_get(&conn, "k").as_deref(), Some("v"));
        meta_set(&conn, "k", "v2").unwrap();
        assert_eq!(meta_get(&conn, "k").as_deref(), Some("v2"));
        meta_del(&conn, "k").unwrap();
        assert_eq!(meta_get(&conn, "k"), None);
        // 列迁移：items 有 score / play_hash，quality 有 keep
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(items)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(cols.contains(&"score".to_string()));
        assert!(cols.contains(&"play_hash".to_string()));
    }

    #[test]
    fn fts5_trigram_available() {
        // FTS5 trigram 是 Node 版的搜索索引；bundled SQLite 应自带，
        // 不可用时搜索回退 LIKE（与 Node 版行为一致）。
        let conn = Connection::open_in_memory().unwrap();
        schema::migrate(&conn).unwrap();
        let fts: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='items_fts'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(false);
        assert!(fts, "bundled SQLite 应带 FTS5");
        conn.execute(
            "INSERT INTO items(vod_id, name, sub) VALUES(1, '超级飞侠', '')",
            [],
        )
        .unwrap();
        // FTS5 trigram 只能查 ≥3 字的词（Node 版同款守卫：单字长 < 3 不走 FTS）；
        // “飞侠”只有 2 字，查不到是符合设计的，搜索回退 LIKE。
        let hit: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '超级飞'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, 1);
        let short: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '飞侠'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(short, 0);
    }
}
