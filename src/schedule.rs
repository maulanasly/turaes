//! When backups run and which copies stay. Shared by the control plane, which
//! checks and previews schedules, and the agent, which follows them.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use croner::parser::{CronParser, Seconds};
use croner::Cron;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use turaes_core::{Error, Result};

pub const MAX_LINES: usize = 4;
const MIN_GAP: i64 = 60;
/// Runs looked at for the smallest gap: about six weeks of hourly runs, so a
/// monthly line that lands close to another one is seen.
const LOOK_AHEAD: usize = 1000;

fn refuse(field: &str, detail: impl Into<String>) -> Error {
    Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    }
}

fn in_zone(at: DateTime<Utc>, tz: &TimeZone) -> ZonedDateTime {
    Timestamp::from_second(at.timestamp())
        .unwrap_or_default()
        .to_zoned_datetime(tz.clone())
}

pub fn time_zone(name: &str) -> Result<TimeZone> {
    TimeZone::get(name).map_err(|_| refuse("time_zone", "must be a name like Asia/Jakarta"))
}

/// One or more cron lines in one time zone.
#[derive(Debug, Clone)]
pub struct Schedule {
    lines: Vec<Cron>,
    tz: TimeZone,
}

impl Schedule {
    pub fn parse(lines: &[String], tz: &str) -> Result<Self> {
        let tz = time_zone(tz)?;
        if lines.len() > MAX_LINES {
            return Err(refuse(
                "schedules",
                format!("can have at most {MAX_LINES} lines"),
            ));
        }
        let parser = CronParser::builder().seconds(Seconds::Disallowed).build();
        let lines = lines
            .iter()
            .map(|line| {
                let line = line.trim();
                let bad = |why: String| refuse("schedules", format!("'{line}': {why}"));
                if line.len() > 100 || line.split_whitespace().count() != 5 {
                    return Err(bad(
                        "needs 5 parts: minute, hour, day, month, weekday".into()
                    ));
                }
                parser.parse(line).map_err(|e| bad(e.to_string()))
            })
            .collect::<Result<_>>()?;
        Ok(Self { lines, tz })
    }

    /// Extra checks for what a person enters.
    pub fn check(&self, now: DateTime<Utc>) -> Result<()> {
        for line in &self.lines {
            if line.iter_after(in_zone(now, &self.tz)).next().is_none() {
                return Err(refuse(
                    "schedules",
                    format!("'{}' never runs, that date does not exist", line.pattern),
                ));
            }
        }
        let runs = self.upcoming(now, LOOK_AHEAD);
        if runs
            .windows(2)
            .any(|w| (w[1] - w[0]).num_minutes() < MIN_GAP)
        {
            return Err(refuse(
                "schedules",
                "there must be at least an hour between runs",
            ));
        }
        Ok(())
    }

    /// First run after `after`; `None` without lines.
    pub fn next(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let after = in_zone(after, &self.tz);
        self.lines
            .iter()
            .filter_map(|l| l.iter_after(after.clone()).next())
            .filter_map(|t| DateTime::from_timestamp(t.timestamp().as_second(), 0))
            .min()
    }

    pub fn upcoming(&self, after: DateTime<Utc>, count: usize) -> Vec<DateTime<Utc>> {
        std::iter::successors(self.next(after), |t| self.next(*t))
            .take(count)
            .collect()
    }
}

/// How long copies stay.
#[derive(Debug, Clone, Copy)]
pub struct Keep {
    /// Everything this recent.
    pub hours: i64,
    /// The last one of each of this many days.
    pub days: i64,
    /// The last one of each of this many months.
    pub months: i64,
}

/// Which of `times` stay, in the same order. The newest always does.
pub fn keep(times: &[DateTime<Utc>], now: DateTime<Utc>, tz: &TimeZone, keep: Keep) -> Vec<bool> {
    let today = in_zone(now, tz).date();
    let month = |d: Date| i64::from(d.year()) * 12 + i64::from(d.month());
    let age = |d: Date| d.duration_until(today).as_hours() / 24;
    let mut newest_first: Vec<usize> = (0..times.len()).collect();
    newest_first.sort_by_key(|i| std::cmp::Reverse(times[*i]));
    let (mut days, mut months) = (HashSet::new(), HashSet::new());
    let mut stays = vec![false; times.len()];
    for (place, i) in newest_first.into_iter().enumerate() {
        let day = in_zone(times[i], tz).date();
        let of_day = days.insert(day) && age(day) < keep.days;
        let of_month = months.insert(month(day)) && month(today) - month(day) < keep.months;
        let recent = now - times[i] < Duration::hours(keep.hours);
        stays[i] = place == 0 || recent || of_day || of_month;
    }
    stays
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 1, day, hour, 0, 0).unwrap()
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn schedules_follow_their_own_time_zone() {
        // 02:30 in Jakarta is 19:30 UTC the day before.
        let s = Schedule::parse(&lines(&["30 2 * * *"]), "Asia/Jakarta").unwrap();
        let next = s.next(at(1, 8)).unwrap();
        assert_eq!(next.to_rfc3339(), "2027-01-01T19:30:00+00:00");
        // A run that is due now is not "after" itself.
        assert_eq!((s.next(next).unwrap() - next).num_hours(), 24);

        let s = Schedule::parse(&lines(&["30 8 * * *", "0 17 * * *"]), "UTC").unwrap();
        let hours: Vec<_> = s
            .upcoming(at(1, 8), 3)
            .iter()
            .map(|t| t.format("%d %H:%M").to_string())
            .collect();
        assert_eq!(hours, ["01 08:30", "01 17:00", "02 08:30"]);
        assert!(Schedule::parse(&[], "UTC")
            .unwrap()
            .next(at(1, 8))
            .is_none());
    }

    #[test]
    fn mistakes_are_refused() {
        let check = |text: &[&str]| {
            Schedule::parse(&lines(text), "Asia/Jakarta").and_then(|s| s.check(at(1, 8)))
        };
        for good in [
            &["0 * * * *"][..],
            &["0 8-20/2 * * 1-5"],
            &["0 3 L * *"],
            &["0 2 29 2 *"],
            &[],
        ] {
            check(good).unwrap();
        }
        for (bad, why) in [
            (&["30 25 * * *"][..], "'30 25 * * *'"),
            (&["0 30 2 * * *"], "5 parts"),
            (&["hello"], "5 parts"),
            (&["0 2 30 2 *"], "never runs"),
            (&["*/5 * * * *"], "at least an hour"),
            // Each line is fine, together they are not, and only once a month.
            (&["0 * * * *", "30 3 1 * *"], "at least an hour"),
            (&["0 1 * * *"; 5], "at most 4"),
        ] {
            let error = check(bad).unwrap_err().to_string();
            assert!(error.contains(why), "{bad:?}: {error}");
        }
        assert!(Schedule::parse(&[], "WIB").is_err());
    }

    #[test]
    fn old_copies_thin_out_and_the_newest_always_stays() {
        let now = at(31, 12);
        let tz = time_zone("Asia/Jakarta").unwrap();
        // Every 6 hours for 90 days.
        let times: Vec<_> = (0..360).map(|n| now - Duration::hours(6 * n)).collect();
        let kept = |k| {
            let stays = keep(&times, now, &tz, k);
            times
                .iter()
                .zip(stays)
                .filter_map(|(t, stays)| stays.then_some(*t))
                .collect::<Vec<_>>()
        };
        let local = kept(Keep {
            hours: 24,
            days: 14,
            months: 0,
        });
        // Four from today and last night, then one a day.
        assert_eq!(
            local
                .iter()
                .filter(|t| now - **t < Duration::hours(24))
                .count(),
            4
        );
        let days: HashSet<_> = local.iter().map(|t| in_zone(*t, &tz).date()).collect();
        assert_eq!(days.len(), 14);

        let offsite = kept(Keep {
            hours: 0,
            days: 30,
            months: 12,
        });
        // 30 days, and the end of November and of the earlier months there are.
        let days: HashSet<_> = offsite.iter().map(|t| in_zone(*t, &tz).date()).collect();
        assert_eq!(days.len(), offsite.len(), "one per day");
        assert!(days.contains(&jiff::civil::date(2026, 11, 30)));
        assert!(days.contains(&jiff::civil::date(2026, 12, 31)));

        let old = [now - Duration::days(900)];
        assert_eq!(
            keep(
                &old,
                now,
                &tz,
                Keep {
                    hours: 0,
                    days: 0,
                    months: 0
                }
            ),
            [true]
        );
    }
}
