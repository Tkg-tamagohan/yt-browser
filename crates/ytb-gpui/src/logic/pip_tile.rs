//! 再生窓の一括整列（FR-41、仕様決定 BQ）の整列先モニター解決と格子計算。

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

/// 再生窓 `count` 台を並べる格子の `(cols, rows)` を返す。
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum MonitorGroupKey {
    Name(String),
    Bounds(i32, i32, u32, u32),
}

fn monitor_group_key(monitor: &MonitorInfo) -> MonitorGroupKey {
    if let Some(name) = monitor
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        MonitorGroupKey::Name(name.to_string())
    } else {
        MonitorGroupKey::Bounds(monitor.x, monitor.y, monitor.width, monitor.height)
    }
}

/// 各再生窓（`(instance_id, 現在表示中のモニター)`）をモニターごとにグルーピングし、
/// モニター単位の格子セル geometry（解像度全体基準）を算出する。
///
/// 現在モニターが未取得の窓は `fallback`（設定ディスプレイ／プライマリ）へ割り当て、
/// 同じモニター上の窓と合流して整列する。
pub fn plan_tile_geometries(
    entries: &[(u32, Option<MonitorInfo>)],
    fallback: Option<&MonitorInfo>,
) -> Vec<(u32, String)> {
    let mut groups: Vec<(MonitorGroupKey, MonitorInfo, Vec<u32>)> = Vec::new();
    for (id, current) in entries {
        let Some(monitor) = current.as_ref().or(fallback) else {
            continue;
        };
        if monitor.width == 0 || monitor.height == 0 {
            continue;
        }
        let key = monitor_group_key(monitor);
        if let Some((_, _, ids)) = groups.iter_mut().find(|(k, _, _)| *k == key) {
            ids.push(*id);
        } else {
            groups.push((key, monitor.clone(), vec![*id]));
        }
    }

    let mut plan = Vec::with_capacity(entries.len());
    for (_, monitor, ids) in groups {
        let (cols, rows) = pip_tile_grid(ids.len());
        for (idx, id) in ids.into_iter().enumerate() {
            plan.push((
                id,
                pip_tile_geometry(idx, cols, rows, monitor.width, monitor.height),
            ));
        }
    }
    plan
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

    /// PT-02: モニター単位のグルーピング整列・解像度差・フォールバック合流。
    #[test]
    fn pt_02_plan_tile_geometries_groups_by_current_monitor() {
        let mon_a = mon(0, r"\\.\DISPLAY1", true);
        let mon_b = MonitorInfo {
            name: Some(r"\\.\DISPLAY2".into()),
            index: 1,
            width: 2560,
            height: 1440,
            x: 1920,
            y: 0,
            primary: false,
        };
        // モニター A に 2 窓、モニター B に 1 窓 → A は 2x1、B は 1x1 でそれぞれの解像度基準
        let plan = plan_tile_geometries(
            &[
                (1, Some(mon_a.clone())),
                (2, Some(mon_b.clone())),
                (3, Some(mon_a.clone())),
            ],
            Some(&mon_a),
        );
        assert_eq!(
            plan,
            vec![
                (1, "960x1080+0+0".to_string()),
                (3, "960x1080+960+0".to_string()),
                (2, "2560x1440+0+0".to_string()),
            ]
        );

        // 現在モニター未取得（None）はフォールバックモニターへ合流して整列される
        let fallback_plan =
            plan_tile_geometries(&[(10, Some(mon_b.clone())), (11, None)], Some(&mon_b));
        assert_eq!(
            fallback_plan,
            vec![
                (10, "1280x1440+0+0".to_string()),
                (11, "1280x1440+1280+0".to_string()),
            ]
        );

        // 全窓未取得かつフォールバック不在なら空を返す
        assert!(plan_tile_geometries(&[(1, None)], None).is_empty());
    }
}
