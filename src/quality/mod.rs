//! 画质探测：对标 Node 版 `11-media.js`。
//!
//! - `sps`：分片 SPS 解析（去仿真预防字节 + Exp-Golomb）。
//! - `width`：等效宽度与阈值。
//! - `probe`：HLS 抓取、变体/字幕解析、后台探测循环、媒体源生成。
//! - 本文件：屏蔽阈值/开关、探测结果读写、统计、手动放出来。

use crate::config::QUALITY_MIN_WIDTH_DEFAULT;
use crate::db::{self, Db};
use serde_json::{json, Value};

pub mod probe;
pub mod sps;
pub mod width;

/// 屏蔽阈值：等效宽度低于该值的条目不进播放器列表；默认 1920（720p 及以下
/// 全部屏蔽）；0 表示关闭屏蔽。面板可改，存 meta。
pub fn min_width(db: &Db) -> i64 {
    match db::meta_get(db, "quality_min_width") {
        Some(v) if !v.is_empty() => v
            .parse::<i64>()
            .map(|n| n.clamp(0, 3840))
            .unwrap_or(QUALITY_MIN_WIDTH_DEFAULT),
        _ => QUALITY_MIN_WIDTH_DEFAULT,
    }
}

/// 画质屏蔽总开关：默认开启；关闭后过滤与统计都不再屏蔽，探测器也不启动。
pub fn block_enabled(db: &Db) -> bool {
    db::meta_get(db, "quality_block_enabled").as_deref() != Some("0")
}

#[derive(Debug, Clone, Copy)]
pub struct QualityRow {
    pub vod_id: i64,
    pub width: i64,
    pub height: i64,
    pub eff_width: i64,
    pub probed_at: i64,
    pub keep: i64,
}

/// 只保留等效宽度最大的那次探测：同一条目多组源里有一组是 1080p 就不屏蔽。
pub fn quality_upsert(db: &Db, vod_id: i64, width: i64, height: i64) {
    if vod_id <= 0 {
        return;
    }
    let w = width.max(0);
    let h = height.max(0);
    let eff = width::eff_width(w, h);
    let _ = db.lock().execute(
        "INSERT INTO quality(vod_id,width,height,eff_width,probed_at) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(vod_id) DO UPDATE SET width=excluded.width, height=excluded.height,
         eff_width=excluded.eff_width, probed_at=excluded.probed_at
         WHERE excluded.eff_width > quality.eff_width",
        rusqlite::params![vod_id, w, h, eff, crate::users::now_ms()],
    );
}

pub fn quality_get(db: &Db, vod_id: i64) -> Option<QualityRow> {
    let conn = db.lock();
    conn.query_row(
        "SELECT vod_id, width, height, eff_width, probed_at, keep FROM quality WHERE vod_id=?1",
        [vod_id],
        |r| {
            Ok(QualityRow {
                vod_id: r.get(0)?,
                width: r.get(1)?,
                height: r.get(2)?,
                eff_width: r.get(3)?,
                probed_at: r.get(4)?,
                keep: r.get(5)?,
            })
        },
    )
    .ok()
}

/// 详情弹窗用的单条画质信息：没探测过返回 null；blocked 与过滤/统计同口径。
pub fn quality_info_for(db: &Db, vod_id: i64) -> Option<Value> {
    let q = quality_get(db, vod_id)?;
    let min_w = min_width(db);
    let blocked =
        block_enabled(db) && min_w > 0 && q.width > 0 && q.eff_width < min_w && q.keep == 0;
    Some(json!({
        "probed": true,
        "width": q.width,
        "height": q.height,
        "effWidth": q.eff_width,
        "keep": q.keep,
        "blocked": if blocked { 1 } else { 0 },
    }))
}

/// 手动把一条已屏蔽的放出来：keep=1 后过滤与统计都不再把它当屏蔽；行还在表里，
/// 探测器跳过已探测的行，所以不会被重新屏蔽。
pub fn quality_unblock(db: &Db, vod_id: i64) -> bool {
    if vod_id <= 0 {
        return false;
    }
    db.lock()
        .execute("UPDATE quality SET keep=1 WHERE vod_id=?1", [vod_id])
        .map(|n| n > 0)
        .unwrap_or(false)
}

/// 屏蔽统计：已探测总数 / 当前被屏蔽数（开关关时 blocked 为 0）。
pub fn quality_stats(db: &Db) -> (i64, i64) {
    // 先读阈值/开关（各自加锁），再拿连接锁计数——顺序反了会自死锁。
    let min_w = min_width(db);
    let blocking = block_enabled(db) && min_w > 0;
    let conn = db.lock();
    let probed = conn
        .query_row("SELECT COUNT(*) FROM quality", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0);
    let blocked = if blocking {
        conn.query_row(
            "SELECT COUNT(*) FROM quality WHERE width > 0 AND eff_width < ?1 AND keep=0",
            [min_w],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
    } else {
        0
    };
    (probed, blocked)
}
