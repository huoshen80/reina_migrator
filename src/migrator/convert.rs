//! 数据转换工具函数
//!
//! 纯函数，负责 Whitecloud 旧数据 → Reina 新数据的字段映射与格式转换。

use anyhow::{Context, Result};
use chrono::{NaiveDate, NaiveTime, TimeZone};
use std::collections::BTreeMap;

use crate::whitecloud;

// ─────────────────────────── 路径 & JSON 构建 ───────────────────────────

/// 将 Whitecloud 启动路径映射为 ReinaManager 的目录和文件名字段。
///
/// ReinaManager v0.25.0 起，`localpath` 只保存目录，`executable` 只保存
/// 启动文件名。若旧数据仅有启动文件名，则以 `.` 表示其相对目录，避免产生
/// `localpath IS NULL AND executable IS NOT NULL` 的非法状态。
pub fn build_launch_fields(
    game_dir: &Option<String>,
    exe_path: &Option<String>,
) -> (Option<String>, Option<String>) {
    let localpath = game_dir
        .as_ref()
        .filter(|value| !value.trim().is_empty())
        .cloned();
    let executable = exe_path
        .as_ref()
        .filter(|value| !value.trim().is_empty())
        .cloned();

    match (localpath, executable) {
        (Some(localpath), executable) => (Some(localpath), executable),
        (None, Some(executable)) => (Some(".".to_string()), Some(executable)),
        (None, None) => (None, None),
    }
}

/// 将游戏名称封装为 `custom_data` JSON 字符串
pub fn build_custom_data_json(name: &Option<String>) -> Result<Option<String>> {
    let mut data = serde_json::Map::new();
    if let Some(n) = name {
        data.insert("name".to_string(), serde_json::Value::String(n.clone()));
    }
    if data.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::to_string(&data)?))
    }
}

/// 按日期倒序输出，与 ReinaManager 的统计重建结果保持一致。
///
/// 输出格式：`[{"date":"2025-05-31","playtime":108}, ...]`
pub fn build_daily_stats_json(daily_stats: BTreeMap<NaiveDate, i64>) -> Result<String> {
    let daily_array: Vec<serde_json::Value> = daily_stats
        .into_iter()
        .rev()
        .map(|(date, playtime)| serde_json::json!({ "date": date, "playtime": playtime }))
        .collect();
    Ok(serde_json::to_string(&daily_array)?)
}

// ─────────────────────────── 时间 & 时长 ───────────────────────────

/// 会话日期取本地结束日，每日统计按本地午夜拆分。
pub fn record_session<T: TimeZone>(
    daily_stats: &mut BTreeMap<NaiveDate, i64>,
    timezone: &T,
    start: i32,
    end: i32,
) -> Result<String> {
    let local_date = |timestamp: i32| {
        timezone
            .timestamp_opt(i64::from(timestamp), 0)
            .single()
            .map(|dt| dt.date_naive())
            .context("无法转换会话时间")
    };
    let mut day = local_date(start)?;
    let end_day = local_date(end)?;
    let mut allocated = 0;
    while day < end_day {
        let next = day.succ_opt().context("会话日期超出范围")?;
        let boundary = timezone
            .from_local_datetime(&next.and_time(NaiveTime::MIN))
            .earliest()
            .with_context(|| format!("无法解析本地午夜：{next}"))?
            .timestamp();
        // Whitecloud 起点由整分钟时长反推，累计秒数取整可避免跨天重复舍入。
        let cumulative = (boundary - i64::from(start) + 30) / 60;
        if cumulative > allocated {
            *daily_stats.entry(day).or_default() += cumulative - allocated;
        }
        allocated = cumulative;
        day = next;
    }
    let remaining = (i64::from(end) - i64::from(start)) / 60 - allocated;
    if remaining > 0 {
        *daily_stats.entry(end_day).or_default() += remaining;
    }
    Ok(end_day.to_string())
}

/// 解析单条事件的游戏时长（分钟）
///
/// 优先从 event.context 中提取 playtime，失败则回退到 history 时间匹配。
pub fn resolve_event_duration(
    event: &whitecloud::event::Model,
    histories: Option<&[whitecloud::history::Model]>,
) -> i64 {
    let time_ms = match event.time {
        Some(t) => t,
        None => return 0,
    };
    let time_s = (time_ms / 1000.0) as i64;

    // 优先从 context JSON 解析
    if let Some(context) = &event.context {
        if let Ok(playtime_ms) = parse_playtime_from_context(context) {
            return playtime_ms / 1000 / 60; // 毫秒 → 分钟
        }
    }

    // 回退：在 history 记录中按时间窗口匹配
    find_duration_from_histories(histories, time_s)
}

// ─────────────────────────── 内部辅助 ───────────────────────────

/// 从 PlayEvent context 字节中提取 playtime 字段（毫秒）
fn parse_playtime_from_context(context: &[u8]) -> Result<i64> {
    let context_str = String::from_utf8(context.to_vec())?;
    let json: serde_json::Value = serde_json::from_str(&context_str)?;
    json.get("playtime")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow::anyhow!("No playtime found in context"))
}

/// 在 history 列表中找到与 target_time 最匹配的记录，返回时长（分钟）
fn find_duration_from_histories(
    histories: Option<&[whitecloud::history::Model]>,
    target_time: i64,
) -> i64 {
    let histories = match histories {
        Some(h) => h,
        None => return 0,
    };
    for history in histories {
        if let (Some(start_ms), Some(end_ms)) = (history.start, history.end) {
            let start_s = (start_ms / 1000.0) as i64;
            let end_s = (end_ms / 1000.0) as i64;
            // 5 分钟容差窗口
            if (target_time - end_s).abs() < 300 {
                return (end_s - start_s) / 60;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{build_daily_stats_json, build_launch_fields, record_session};
    use chrono::{FixedOffset, TimeZone};
    use std::collections::BTreeMap;

    #[test]
    fn records_local_end_date_and_splits_minutes_at_midnight() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        let mut daily = BTreeMap::new();
        let end = tz
            .with_ymd_and_hms(2024, 2, 27, 0, 3, 14)
            .unwrap()
            .timestamp() as i32;
        assert_eq!(
            record_session(&mut daily, &tz, end - 27 * 60, end).unwrap(),
            "2024-02-27"
        );
        assert_eq!(
            record_session(&mut daily, &tz, end, end + 20 * 60).unwrap(),
            "2024-02-27"
        );
        let stats: serde_json::Value =
            serde_json::from_str(&build_daily_stats_json(daily).unwrap()).unwrap();
        assert_eq!(
            stats,
            serde_json::json!([
                {"date":"2024-02-27","playtime":23},
                {"date":"2024-02-26","playtime":24}
            ])
        );
    }

    #[test]
    fn maps_directory_and_executable_to_separate_fields() {
        let actual = build_launch_fields(
            &Some(r"D:\Games\Foo".to_string()),
            &Some("Foo.exe".to_string()),
        );

        assert_eq!(
            actual,
            (
                Some(r"D:\Games\Foo".to_string()),
                Some("Foo.exe".to_string())
            )
        );
    }

    #[test]
    fn preserves_a_directory_without_an_executable() {
        let actual = build_launch_fields(&Some(r"D:\Games\Foo".to_string()), &None);

        assert_eq!(actual, (Some(r"D:\Games\Foo".to_string()), None));
    }

    #[test]
    fn gives_an_orphan_executable_a_relative_directory() {
        let actual = build_launch_fields(&None, &Some("Foo.exe".to_string()));

        assert_eq!(actual, (Some(".".to_string()), Some("Foo.exe".to_string())));
    }

    #[test]
    fn treats_blank_path_fields_as_missing() {
        let actual = build_launch_fields(&Some("  ".to_string()), &Some("\t".to_string()));

        assert_eq!(actual, (None, None));
    }
}
