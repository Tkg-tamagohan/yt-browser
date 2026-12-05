//! PiP 窓の一括整列（FR-41、仕様決定 BQ）の整列先モニター解決と格子計算。

use ytb_core::model::MonitorInfo;

/// 整列先モニターを解決する。
/// 保存名に一致するモニターがあればそれを選び、未設定または見つからない場合はプライマリ、
/// それも無ければ先頭モニターへフォールバックする。空列なら `None`。
pub fn pip_tile_monitor<'a>(
    monitors: &'a [MonitorInfo],
    saved: Option<&str>,
) -> Option<&'a MonitorInfo> {
    if monitors.is_empty() {
        return None;
    }
    let name = saved.map(str::trim).unwrap_or("");
    if !name.is_empty() {
        if let Some(hit) = monitors.iter().find(|m| m.name.as_deref() == Some(name)) {
            return Some(hit);
        }
    }
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
}

/// PiP 窓 `count` 台を並べる格子の `(cols, rows)` を返す。
pub fn pip_tile_grid(count: usize) -> (usize, usize) {
    let n = count.max(1);
    let cols = (n as f64).sqrt().ceil() as usize;
    let rows = n.div_ceil(cols);
    (cols, rows)
}

/// `index` 番目の窓に割り当てるマス目の geometry 文字列（`WxH+x+y`）。
pub fn pip_tile_geometry(
    index: usize,
    cols: usize,
    rows: usize,
    screen_w: u32,
    screen_h: u32,
) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let col = index % cols;
    let row = index / cols;
    let x1 = (col as u64 * screen_w as u64) / cols as u64;
    let x2 = ((col + 1) as u64 * screen_w as u64) / cols as u64;
    let y1 = (row as u64 * screen_h as u64) / rows as u64;
    let y2 = ((row + 1) as u64 * screen_h as u64) / rows as u64;
    format!("{}x{}+{}+{}", x2 - x1, y2 - y1, x1, y1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(index: u32, name: &str, primary: bool) -> MonitorInfo {
        MonitorInfo {
            name: Some(name.into()),
            index,
            width: 1920,
            height: 1080,
            x: 0,
            y: 0,
            primary,
        }
    }

    /// PT-01: 整列先モニター解決・格子計算・geometry 生成。
    #[test]
    fn pt_01_monitor_grid_and_geometry() {
        let monitors = vec![
            mon(0, r"\\.\DISPLAY1", true),
            mon(1, r"\\.\DISPLAY2", false),
        ];
        assert_eq!(
            pip_tile_monitor(&monitors, Some(r"\\.\DISPLAY2"))
                .unwrap()
                .name
                .as_deref(),
            Some(r"\\.\DISPLAY2")
        );
        assert_eq!(
            pip_tile_monitor(&monitors, Some(""))
                .unwrap()
                .name
                .as_deref(),
            Some(r"\\.\DISPLAY1")
        );
        assert_eq!(
            pip_tile_monitor(&monitors, Some("MISSING"))
                .unwrap()
                .name
                .as_deref(),
            Some(r"\\.\DISPLAY1")
        );
        assert!(pip_tile_monitor(&[], None).is_none());

        assert_eq!(pip_tile_grid(1), (1, 1));
        assert_eq!(pip_tile_grid(2), (2, 1));
        assert_eq!(pip_tile_grid(3), (2, 2));
        assert_eq!(pip_tile_grid(4), (2, 2));
        assert_eq!(pip_tile_grid(6), (3, 2));
        assert_eq!(pip_tile_grid(9), (3, 3));
        assert_eq!(pip_tile_grid(10), (4, 3));

        assert_eq!(pip_tile_geometry(0, 2, 2, 1920, 1080), "960x540+0+0");
        assert_eq!(pip_tile_geometry(1, 2, 2, 1920, 1080), "960x540+960+0");
        assert_eq!(pip_tile_geometry(2, 2, 2, 1920, 1080), "960x540+0+540");
        assert_eq!(pip_tile_geometry(3, 2, 2, 1920, 1080), "960x540+960+540");
        // 割り切れない幅（1366）でも隙間なく敷き詰める
        assert_eq!(pip_tile_geometry(0, 2, 2, 1366, 768), "683x384+0+0");
        assert_eq!(pip_tile_geometry(1, 2, 2, 1366, 768), "683x384+683+0");
    }
}
