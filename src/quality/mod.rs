//! 画质探测：分片 SPS 解析、等效宽度、后台探测（对标 Node 版 `11-media.js`）。
//!
//! 已移植：`sps`（SPS 解析）、`width`（等效宽度与阈值）。
//! 待移植：分片抓取（`probe_segment_resolution`）、后台探测循环
//! （`run_quality_probe`）、屏蔽统计与手动放出来。

pub mod sps;
pub mod width;
