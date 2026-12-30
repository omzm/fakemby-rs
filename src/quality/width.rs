//! 等效宽度与屏蔽阈值：对标 Node 版 `11-media.js` 的 `qualityEffWidth` /
//! `qualityMinWidth`（阈值读库的部分在 `crate::db` 接线后补）。

use crate::config::QUALITY_MIN_WIDTH_DEFAULT;

/// 等效宽度 `max(width, round(height * 16 / 9))`——宽银幕片（1920x808）与
/// 4:3 片（1440x1080）按高度折算后也是 1080p，不按高度误杀。
pub fn eff_width(width: i64, height: i64) -> i64 {
    width.max((height as f64 * 16.0 / 9.0).round() as i64)
}

/// 默认阈值 1920（Node `QUALITY_MIN_WIDTH_DEFAULT`）。
pub fn min_width_default() -> i64 {
    QUALITY_MIN_WIDTH_DEFAULT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eff_width_cases() {
        assert_eq!(eff_width(1920, 802), 1920); // 宽银幕 1080p
        assert_eq!(eff_width(1920, 1080), 1920);
        assert_eq!(eff_width(1792, 1080), 1920); // 横向裁切的 1080p
        assert_eq!(eff_width(1440, 1080), 1920); // 4:3 的 1080p
        assert_eq!(eff_width(2560, 1440), 2560);
        assert_eq!(eff_width(1280, 720), 1280); // 720p
        assert_eq!(eff_width(1280, 564), 1280); // 宽银幕 720p
        assert_eq!(eff_width(1080, 606), 1080);
        assert_eq!(eff_width(656, 480), 853);
        assert_eq!(eff_width(0, 0), 0);
    }
}
