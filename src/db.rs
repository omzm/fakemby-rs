//! SQLite 连接与 meta 读写：对标 Node 版 `01-db.js`。
//!
//! 打开已有的 `czzy.db`（与 Node 版同一文件、同一 schema，可直接接管线上库），
//! WAL + `synchronous=NORMAL`；建表与列迁移见 [`schema`]。

use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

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

/// 共享数据库句柄：`Arc<Mutex<Connection>>`。
///
/// HTTP 处理与后台任务（同步、匹配、画质探测）共用同一把锁，
/// 每次只在同步的数据库操作期间持有，绝不跨 `await`——
/// 这样 TMDB/源站网络等待不会阻塞其他请求。
#[derive(Clone)]
pub struct Db {
    inner: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn new(conn: Connection) -> Self {
        Self {
            inner: Arc::new(Mutex::new(conn)),
        }
    }

    pub fn open_memory() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        schema::migrate(&conn).unwrap();
        Self::new(conn)
    }

    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `meta` 读写：对标 Node 版 `metaGet` / `metaSet` / `metaDel`。
pub fn meta_get(db: &Db, key: &str) -> Option<String> {
    db.lock()
        .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .ok()
}

pub fn meta_set(db: &Db, key: &str, value: &str) -> anyhow::Result<()> {
    db.lock().execute(
        "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

pub fn meta_del(db: &Db, key: &str) -> anyhow::Result<()> {
    db.lock().execute("DELETE FROM meta WHERE key=?1", [key])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_memory_schema_and_meta_roundtrip() {
        let db = Db::open_memory();
        // 表都在
        let tables: Vec<String> = db
            .lock()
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
        assert_eq!(meta_get(&db, "k"), None);
        meta_set(&db, "k", "v").unwrap();
        assert_eq!(meta_get(&db, "k").as_deref(), Some("v"));
        meta_set(&db, "k", "v2").unwrap();
        assert_eq!(meta_get(&db, "k").as_deref(), Some("v2"));
        meta_del(&db, "k").unwrap();
        assert_eq!(meta_get(&db, "k"), None);
        // 列迁移：items 有 score / play_hash，quality 有 keep
        let cols: Vec<String> = db
            .lock()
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
        let db = Db::open_memory();
        let fts: bool = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='items_fts'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(false);
        assert!(fts, "bundled SQLite 应带 FTS5");
        db.lock()
            .execute(
                "INSERT INTO items(vod_id, name, sub) VALUES(1, '超级飞侠', '')",
                [],
            )
            .unwrap();
        // FTS5 trigram 只能查 ≥3 字的词（Node 版同款守卫：单字长 < 3 不走 FTS）；
        // “飞侠”只有 2 字，查不到是符合设计的，搜索回退 LIKE。
        let hit: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '超级飞'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, 1);
        let short: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '飞侠'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(short, 0);
    }
}
