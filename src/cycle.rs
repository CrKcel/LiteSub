use crate::config::{parse_reset_time, parse_timezone, TrafficConfig};
use anyhow::Result;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

#[derive(Debug, Clone, Copy)]
pub struct ResetSchedule {
    pub reset_day: u32,
    pub reset_time: NaiveTime,
    pub offset: FixedOffset,
}

impl ResetSchedule {
    pub fn from_config(cfg: &TrafficConfig) -> Result<Self> {
        Ok(Self {
            reset_day: cfg.reset_day,
            reset_time: parse_reset_time(&cfg.reset_time)?,
            offset: parse_timezone(&cfg.timezone)?,
        })
    }

    /// Returns `(cycle_start, next_reset)` for the given instant `now`.
    pub fn cycle_bounds(&self, now: DateTime<FixedOffset>) -> (DateTime<FixedOffset>, DateTime<FixedOffset>) {
        let local_now = now.with_timezone(&self.offset);
        let year = local_now.year();
        let month = local_now.month();

        let this_month_reset = self.reset_datetime_for(year, month);
        if local_now >= this_month_reset {
            let (ny, nm) = next_year_month(year, month);
            let next_reset = self.reset_datetime_for(ny, nm);
            (this_month_reset, next_reset)
        } else {
            let (py, pm) = prev_year_month(year, month);
            let prev_reset = self.reset_datetime_for(py, pm);
            (prev_reset, this_month_reset)
        }
    }

    fn reset_datetime_for(&self, year: i32, month: u32) -> DateTime<FixedOffset> {
        let max_day = days_in_month(year, month);
        let day = self.reset_day.min(max_day);
        let date = NaiveDate::from_ymd_opt(year, month, day).expect("valid clamped calendar date");
        let naive = NaiveDateTime::new(date, self.reset_time);
        self.offset
            .from_local_datetime(&naive)
            .single()
            .expect("fixed offset always has a single local datetime")
    }
}

fn next_year_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

fn prev_year_month(year: i32, month: u32) -> (i32, u32) {
    if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = next_year_month(year, month);
    let first_of_next = NaiveDate::from_ymd_opt(ny, nm, 1).expect("valid first of next month");
    first_of_next
        .pred_opt()
        .expect("valid last day of month")
        .day()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_schedule(day: u32, time: &str, tz: &str) -> ResetSchedule {
        ResetSchedule {
            reset_day: day,
            reset_time: parse_reset_time(time).unwrap(),
            offset: parse_timezone(tz).unwrap(),
        }
    }

    #[test]
    fn normal_mid_month_cycle() {
        let sched = make_schedule(15, "08:30:00", "+08:00");
        let now = DateTime::parse_from_rfc3339("2026-05-20T10:00:00+08:00").unwrap();
        let (start, next) = sched.cycle_bounds(now);
        assert_eq!(start.to_rfc3339(), "2026-05-15T08:30:00+08:00");
        assert_eq!(next.to_rfc3339(), "2026-06-15T08:30:00+08:00");
    }

    #[test]
    fn before_reset_time_on_reset_day() {
        let sched = make_schedule(15, "08:30:00", "+08:00");
        let now = DateTime::parse_from_rfc3339("2026-05-15T08:29:59+08:00").unwrap();
        let (start, next) = sched.cycle_bounds(now);
        assert_eq!(start.to_rfc3339(), "2026-04-15T08:30:00+08:00");
        assert_eq!(next.to_rfc3339(), "2026-05-15T08:30:00+08:00");
    }

    #[test]
    fn clamps_day_31_in_february_non_leap_and_leap() {
        let sched = make_schedule(31, "00:00:00", "+08:00");

        // 2026 is non-leap
        let now_non_leap = DateTime::parse_from_rfc3339("2026-02-10T12:00:00+08:00").unwrap();
        let (s1, n1) = sched.cycle_bounds(now_non_leap);
        assert_eq!(s1.to_rfc3339(), "2026-01-31T00:00:00+08:00");
        assert_eq!(n1.to_rfc3339(), "2026-02-28T00:00:00+08:00");

        // 2028 is leap
        let now_leap = DateTime::parse_from_rfc3339("2028-02-29T00:00:00+08:00").unwrap();
        let (s2, n2) = sched.cycle_bounds(now_leap);
        assert_eq!(s2.to_rfc3339(), "2028-02-29T00:00:00+08:00");
        assert_eq!(n2.to_rfc3339(), "2028-03-31T00:00:00+08:00");
    }

    #[test]
    fn crosses_year_boundary() {
        let sched = make_schedule(1, "00:00:00", "+08:00");
        let now = DateTime::parse_from_rfc3339("2026-12-15T00:00:00+08:00").unwrap();
        let (start, next) = sched.cycle_bounds(now);
        assert_eq!(start.to_rfc3339(), "2026-12-01T00:00:00+08:00");
        assert_eq!(next.to_rfc3339(), "2027-01-01T00:00:00+08:00");
    }
}
