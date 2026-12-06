//! 自动任务领域模型：调度规则、任务定义、运行历史的纯数据结构，
//! 以及 `next_fire` 无副作用调度计算。
//!
//! 时间约定：一律 unix epoch 秒；日历型规则（每日/每周/每月/cron）按
//! 本机时区求值——与 ZCode「所有时间使用计算机本地时区」语义对齐。

use chrono::{DateTime, Datelike, Local, TimeZone};
use serde::{Deserialize, Serialize};

/// 调度规则。`next_fire` 返回严格大于 `after` 的下一次触发时刻；
/// 间隔型以 `anchor`（创建/变更时刻）为相位原点，与 ZCode「分钟间隔从
/// 创建或变更时刻起算」对齐。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// 一次性：到点触发后任务完成。
    Once { at: i64 },
    /// 每 N 分钟（相位锚定 anchor）。
    Interval { minutes: u32 },
    /// 每天定时。
    Daily { hour: u32, minute: u32 },
    /// 每工作日（周一至周五）定时。
    Weekdays { hour: u32, minute: u32 },
    /// 每周定时。weekday 0=周一 … 6=周日（chrono num_days_from_monday）。
    Weekly { weekday: u32, hour: u32, minute: u32 },
    /// 每月定时。day 1-31，超出当月天数时钳到月末（如 31 在二月 → 28/29）。
    Monthly { day: u32, hour: u32, minute: u32 },
    /// 完整 cron 表达式（高级）：五段（分 时 日 月 周）或六段（含秒）。
    Cron { expr: String },
}

/// 任务创建时快照的模型配置——自动化运行不随 UI 当前模型选择漂移。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationModelConfig {
    pub provider: String,
    pub credential_provider: Option<String>,
    pub base_url: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub vision_capable: bool,
    #[serde(default)]
    pub memory_enabled: bool,
}

/// 任务定义（automations 表行）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Automation {
    pub id: i64,
    pub title: String,
    pub prompt: String,
    pub project_id: Option<i64>,
    pub schedule: Schedule,
    pub mode: crate::domain::Mode,
    pub model: AutomationModelConfig,
    pub status: AutomationStatus,
    pub next_run_at: Option<i64>,
    pub end_date: Option<i64>,
    pub max_runs: Option<u32>,
    pub run_count: i64,
    pub consecutive_start_failures: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// 列表视图附加：是否存在进行中的运行。
    #[serde(default)]
    pub has_active_run: bool,
    /// 列表视图附加：项目名（展示用）。
    #[serde(default)]
    pub project_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationStatus {
    Active,
    Paused,
    Completed,
    Failure,
}

impl AutomationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failure => "failure",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "failure" => Some(Self::Failure),
            _ => None,
        }
    }
}

/// 运行历史行（automation_runs 表）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRun {
    pub id: i64,
    pub automation_id: i64,
    pub run_id: Option<i64>,
    pub session_id: Option<i64>,
    pub trigger_kind: TriggerKind,
    pub status: AutomationRunStatus,
    pub error: Option<String>,
    pub triggered_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Scheduled,
    Manual,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunStatus {
    Running,
    Succeeded,
    Failed,
    Stopped,
    /// 应用未运行错过的触发窗口（启动时补记）。
    Skipped,
}

impl AutomationRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Skipped => "skipped",
        }
    }
}

fn local_of(epoch: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp(epoch, 0).map(|utc| utc.with_timezone(&Local))
}

/// 本地「某日某时」构造；DST 不存在/重叠时刻退化为最早合法映射。
fn local_at(date: chrono::NaiveDate, hour: u32, minute: u32) -> Option<DateTime<Local>> {
    let naive = date.and_hms_opt(hour, minute, 0)?;
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(value) => Some(value),
        chrono::LocalResult::Ambiguous(first, _) => Some(first),
        chrono::LocalResult::None => {
            // 时刻不存在（春季拨快跳过）：顺移一小时再试，最差退化 None。
            let shifted = date.and_hms_opt((hour + 1) % 24, minute, 0)?;
            Local.from_local_datetime(&shifted).single()
        }
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let Some(first_next) = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1) else {
        return 30;
    };
    first_next.pred_opt().map(|d| d.day()).unwrap_or(30)
}

/// 校验调度规则的字段合法性（cron 表达式做真实解析检验）。
pub fn validate_schedule(schedule: &Schedule) -> Result<(), String> {
    match schedule {
        Schedule::Once { at } => {
            if *at <= 0 {
                return Err("一次性任务时间无效".into());
            }
        }
        Schedule::Interval { minutes } => {
            if *minutes == 0 || *minutes > 43200 {
                return Err("间隔须在 1 分钟到 30 天之间".into());
            }
        }
        Schedule::Daily { hour, minute } | Schedule::Weekdays { hour, minute } => {
            if *hour >= 24 || *minute >= 60 {
                return Err("时间无效".into());
            }
        }
        Schedule::Weekly { weekday, hour, minute } => {
            if *weekday >= 7 || *hour >= 24 || *minute >= 60 {
                return Err("每周调度字段无效".into());
            }
        }
        Schedule::Monthly { day, hour, minute } => {
            if *day == 0 || *day > 31 || *hour >= 24 || *minute >= 60 {
                return Err("每月调度字段无效".into());
            }
        }
        Schedule::Cron { expr } => {
            use std::str::FromStr;
            if croner::Cron::from_str(expr.trim()).is_err() {
                return Err(format!("cron 表达式无法解析：{}", expr.trim()));
            }
        }
    }
    Ok(())
}

/// 严格大于 `after` 的下一次触发时刻（本地时区求值）。
/// `anchor`：创建/变更时刻，仅 Interval 使用（相位原点）。
/// 返回 None 表示不再触发（一次性已过期等）。
pub fn next_fire(schedule: &Schedule, after: i64, anchor: i64) -> Option<i64> {
    match schedule {
        Schedule::Once { at } => {
            if *at > after {
                Some(*at)
            } else {
                None
            }
        }
        Schedule::Interval { minutes } => {
            let step = i64::from(*minutes) * 60;
            if step <= 0 {
                return None;
            }
            // 最小 k 使 anchor + k*step > after。
            let elapsed = after - anchor;
            let k = if elapsed < 0 { 0 } else { elapsed / step + 1 };
            Some(anchor + k * step)
        }
        Schedule::Daily { hour, minute } => next_daily(local_of(after)?, *hour, *minute),
        Schedule::Weekdays { hour, minute } => {
            let start = local_of(after)?;
            for offset in 0..8_i64 {
                let naive_date = start.date_naive() + chrono::Duration::days(offset);
                let weekday = naive_date.weekday().num_days_from_monday();
                if weekday < 5 {
                    if let Some(candidate) = local_at(naive_date, *hour, *minute) {
                        if candidate.timestamp() > after {
                            return Some(candidate.timestamp());
                        }
                    }
                }
            }
            None
        }
        Schedule::Weekly { weekday, hour, minute } => {
            let start = local_of(after)?;
            for offset in 0..8_i64 {
                let naive_date = start.date_naive() + chrono::Duration::days(offset);
                if naive_date.weekday().num_days_from_monday() == *weekday {
                    if let Some(candidate) = local_at(naive_date, *hour, *minute) {
                        if candidate.timestamp() > after {
                            return Some(candidate.timestamp());
                        }
                    }
                }
            }
            None
        }
        Schedule::Monthly { day, hour, minute } => {
            let start = local_of(after)?;
            let mut year = start.year();
            let mut month = start.month();
            for _ in 0..14 {
                let clamped = (*day).min(days_in_month(year, month));
                if let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, clamped) {
                    if let Some(candidate) = local_at(date, *hour, *minute) {
                        if candidate.timestamp() > after {
                            return Some(candidate.timestamp());
                        }
                    }
                }
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
            }
            None
        }
        Schedule::Cron { expr } => {
            use std::str::FromStr;
            let cron = croner::Cron::from_str(expr.trim()).ok()?;
            let start = local_of(after)?;
            cron.find_next_occurrence(&start, false)
                .ok()
                .map(|next| next.timestamp())
        }
    }
}

fn next_daily(start: DateTime<Local>, hour: u32, minute: u32) -> Option<i64> {
    for offset in 0..3_i64 {
        let date = start.date_naive() + chrono::Duration::days(offset);
        if let Some(candidate) = local_at(date, hour, minute) {
            if candidate.timestamp() > start.timestamp() {
                return Some(candidate.timestamp());
            }
        }
    }
    None
}

/// 人类可读的调度摘要（列表/表单展示）。
pub fn describe_schedule(schedule: &Schedule) -> String {
    let hhmm = |hour: &u32, minute: &u32| format!("{hour:02}:{minute:02}");
    match schedule {
        Schedule::Once { .. } => "一次性".to_string(),
        Schedule::Interval { minutes } => {
            if *minutes >= 60 && minutes % 60 == 0 {
                format!("每 {} 小时", minutes / 60)
            } else {
                format!("每 {minutes} 分钟")
            }
        }
        Schedule::Daily { hour, minute } => format!("每天 {}", hhmm(hour, minute)),
        Schedule::Weekdays { hour, minute } => format!("每工作日 {}", hhmm(hour, minute)),
        Schedule::Weekly { weekday, hour, minute } => {
            let names = ["一", "二", "三", "四", "五", "六", "日"];
            let name = names.get(*weekday as usize).copied().unwrap_or("?");
            format!("每周{name} {}", hhmm(hour, minute))
        }
        Schedule::Monthly { day, hour, minute } => {
            format!("每月 {day} 日 {}", hhmm(hour, minute))
        }
        Schedule::Cron { expr } => format!("cron：{}", expr.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch_of(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        let date = chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap();
        local_at(date, hour, minute).unwrap().timestamp()
    }

    #[test]
    fn once_fires_only_in_future() {
        let at = epoch_of(2030, 1, 1, 9, 0);
        let before = at - 100;
        let after = at + 100;
        assert_eq!(next_fire(&Schedule::Once { at }, before, 0), Some(at));
        assert_eq!(next_fire(&Schedule::Once { at }, after, 0), None);
    }

    #[test]
    fn interval_anchors_to_creation_phase() {
        // 锚点 11:46，间隔 10 分钟——首次应为 11:56 而非 11:50（ZCode 语义）。
        let anchor = epoch_of(2030, 3, 5, 11, 46);
        let after = anchor;
        let next = next_fire(&Schedule::Interval { minutes: 10 }, after, anchor).unwrap();
        assert_eq!(next, anchor + 600);
        // 跨多次触发后仍对齐锚点相位。
        let later = anchor + 600 * 3 + 1;
        let next = next_fire(&Schedule::Interval { minutes: 10 }, later, anchor).unwrap();
        assert_eq!(next, anchor + 600 * 4);
        // after 早于 anchor（时钟回拨容错）：首次触发即 anchor。
        let early = anchor - 500;
        assert_eq!(
            next_fire(&Schedule::Interval { minutes: 10 }, early, anchor),
            Some(anchor)
        );
    }

    #[test]
    fn daily_rolls_to_tomorrow_after_time_passed() {
        let morning = epoch_of(2030, 6, 10, 8, 0);
        let evening = epoch_of(2030, 6, 10, 20, 0);
        let sched = Schedule::Daily { hour: 9, minute: 30 };
        let first = next_fire(&sched, morning, 0).unwrap();
        assert_eq!(first, epoch_of(2030, 6, 10, 9, 30));
        let second = next_fire(&sched, evening, 0).unwrap();
        assert_eq!(second, epoch_of(2030, 6, 11, 9, 30));
    }

    #[test]
    fn weekdays_skips_weekend() {
        // 2030-06-08 是周六。下一工作日触发应为周一 09:00。
        let saturday = epoch_of(2030, 6, 8, 10, 0);
        assert_eq!(
            chrono::NaiveDate::from_ymd_opt(2030, 6, 8).unwrap().weekday(),
            chrono::Weekday::Sat
        );
        let sched = Schedule::Weekdays { hour: 9, minute: 0 };
        let next = next_fire(&sched, saturday, 0).unwrap();
        assert_eq!(next, epoch_of(2030, 6, 10, 9, 0)); // 周一
    }

    #[test]
    fn weekly_hits_same_weekday_next_week() {
        // 2030-06-10 周一已过 09:00 → 下周一 09:00。
        let monday_late = epoch_of(2030, 6, 10, 10, 0);
        let sched = Schedule::Weekly { weekday: 0, hour: 9, minute: 0 };
        let next = next_fire(&sched, monday_late, 0).unwrap();
        assert_eq!(next, epoch_of(2030, 6, 17, 9, 0));
    }

    #[test]
    fn monthly_clamps_day_to_month_length() {
        // day=31，二月（2031 非闰年）应触发 2 月 28 日。
        let jan = epoch_of(2031, 1, 15, 0, 0);
        let sched = Schedule::Monthly { day: 31, hour: 9, minute: 0 };
        let next = next_fire(&sched, jan, 0).unwrap();
        assert_eq!(next, epoch_of(2031, 1, 31, 9, 0));
        let feb = epoch_of(2031, 2, 1, 0, 0);
        let next = next_fire(&sched, feb, 0).unwrap();
        assert_eq!(next, epoch_of(2031, 2, 28, 9, 0));
    }

    #[test]
    fn cron_expression_evaluates_bounded_weekday_hours() {
        // 反馈区典型诉求：工作日 8-18 点每 10 分钟。
        let sched = Schedule::Cron {
            expr: "*/10 8-18 * * MON-FRI".into(),
        };
        assert!(validate_schedule(&sched).is_ok());
        // 周一 07:59 → 首次 08:00。
        let monday_early = epoch_of(2030, 6, 10, 7, 59);
        let next = next_fire(&sched, monday_early, 0).unwrap();
        assert_eq!(next, epoch_of(2030, 6, 10, 8, 0));
        // 周五 18:50 之后 → 下周一 08:00（跨周末有界）。
        let friday_late = epoch_of(2030, 6, 14, 18, 55);
        assert_eq!(
            chrono::NaiveDate::from_ymd_opt(2030, 6, 14).unwrap().weekday(),
            chrono::Weekday::Fri
        );
        let next = next_fire(&sched, friday_late, 0).unwrap();
        assert_eq!(next, epoch_of(2030, 6, 17, 8, 0));
    }

    #[test]
    fn invalid_cron_is_rejected() {
        assert!(validate_schedule(&Schedule::Cron { expr: "not a cron".into() }).is_err());
        assert!(validate_schedule(&Schedule::Interval { minutes: 0 }).is_err());
        assert!(validate_schedule(&Schedule::Daily { hour: 25, minute: 0 }).is_err());
        assert!(validate_schedule(&Schedule::Monthly { day: 0, hour: 1, minute: 0 }).is_err());
    }

    #[test]
    fn schedule_serde_roundtrip() {
        let sched = Schedule::Weekly { weekday: 2, hour: 9, minute: 30 };
        let json = serde_json::to_string(&sched).unwrap();
        let back: Schedule = serde_json::from_str(&json).unwrap();
        assert_eq!(sched, back);
        assert!(json.contains("\"kind\":\"weekly\""));
    }
}
