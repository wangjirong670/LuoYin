use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};

/// Structured outcome of deterministic Gregorian day-difference and window evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateDiffEvalResult {
    pub occurred_date: String,
    pub reference_date: String,
    pub elapsed_days: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_window: Option<bool>,
    pub status_label: String,
}

/// Parse either `YYYY-MM-DD` or RFC3339 timestamp into a Gregorian `NaiveDate`.
pub fn parse_gregorian_date(input: &str) -> Result<NaiveDate, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("日期不能为空".into());
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.date_naive());
    }
    Err(format!(
        "日期 '{trimmed}' 格式非法，请使用 YYYY-MM-DD 或 RFC3339"
    ))
}

/// Deterministic Gregorian calendar day-difference and optional window evaluation.
pub fn evaluate_date_diff(
    occurred_at: &str,
    reference_date: Option<&str>,
    window_days: Option<i64>,
    window_range: Option<[i64; 2]>,
) -> Result<DateDiffEvalResult, String> {
    let occ = parse_gregorian_date(occurred_at)?;
    let ref_d = match reference_date {
        Some(s) => parse_gregorian_date(s)?,
        None => Local::now().date_naive(),
    };
    let elapsed_days = (ref_d - occ).num_days();

    let (within_window, status_label) = if let Some([min_d, max_d]) = window_range {
        if min_d > max_d {
            return Err(format!(
                "window_range [{min_d}, {max_d}] 非法：最小值不能大于最大值"
            ));
        }
        let ok = elapsed_days >= min_d && elapsed_days <= max_d;
        let label = if ok {
            format!("在窗口 [{min_d}, {max_d}] 天内（已过 {elapsed_days} 天）")
        } else if elapsed_days < min_d {
            format!("未满窗口下限（已过 {elapsed_days} 天 < {min_d} 天）")
        } else {
            format!("已超过窗口上限（已过 {elapsed_days} 天 > {max_d} 天）")
        };
        (Some(ok), label)
    } else if let Some(days) = window_days {
        if days < 0 {
            return Err(format!("window_days ({days}) 不能为负数"));
        }
        let ok = elapsed_days >= 0 && elapsed_days <= days;
        let label = if ok {
            format!("在 {days} 天窗口内（已过 {elapsed_days} 天）")
        } else if elapsed_days < 0 {
            format!("发生日期晚于基准日（差值 {elapsed_days} 天）")
        } else {
            format!("已超出 {days} 天窗口（已过 {elapsed_days} 天）")
        };
        (Some(ok), label)
    } else {
        (None, format!("相距 {elapsed_days} 天"))
    };

    Ok(DateDiffEvalResult {
        occurred_date: occ.format("%Y-%m-%d").to_string(),
        reference_date: ref_d.format("%Y-%m-%d").to_string(),
        elapsed_days,
        within_window,
        status_label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_exact_day_diff_and_windows() {
        let leap = evaluate_date_diff("2024-02-28", Some("2024-03-01"), None, None).unwrap();
        assert_eq!(leap.elapsed_days, 2);
        assert_eq!(leap.within_window, None);

        let ok = evaluate_date_diff("2026-01-01", Some("2026-01-10"), Some(14), None).unwrap();
        assert_eq!(ok.elapsed_days, 9);
        assert_eq!(ok.within_window, Some(true));

        let expired =
            evaluate_date_diff("2026-01-01", Some("2026-01-20"), Some(14), None).unwrap();
        assert_eq!(expired.within_window, Some(false));

        let range =
            evaluate_date_diff("2026-01-01T08:30:00+08:00", Some("2026-01-06"), None, Some([3, 7]))
                .unwrap();
        assert_eq!(range.elapsed_days, 5);
        assert_eq!(range.within_window, Some(true));
    }

    #[test]
    fn rejects_invalid_dates_and_windows() {
        assert!(evaluate_date_diff("not-a-date", Some("2026-01-01"), None, None).is_err());
        assert!(evaluate_date_diff("2026-01-01", Some("2026-01-05"), Some(-1), None).is_err());
        assert!(
            evaluate_date_diff("2026-01-01", Some("2026-01-05"), None, Some([10, 5])).is_err()
        );
    }
}
