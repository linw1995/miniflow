//! `jiff`-backed window evaluation engine for [`ScheduleExpr`].

use super::{
    AtSpec, ClockTime, ConflictingTimezoneSnafu, CronExpr, CronField, CronFieldKind, CronFuzzyKind,
    DayFilter, EvalOptions, IntervalWindow, MAX_SEARCH_YEARS, MinuteWindowSpec,
    MissingHashSeedSnafu, MonthDaySelector, ScheduleExpr, ScheduleExprError, ScheduleSpec,
    ScheduleWindow, TimeOfDaySpec, TimestampRangeSnafu, WindowModifier, YearOverflowSnafu,
};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, DateTime},
    tz::TimeZone,
};
use snafu::{OptionExt, ResultExt, ensure};

pub(crate) fn next_window(
    expr: &ScheduleExpr,
    after: Timestamp,
    options: &EvalOptions<'_>,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    match &expr.spec {
        ScheduleSpec::Every(interval) | ScheduleSpec::In(interval) => {
            if let Some(opt_tz) = options.timezone {
                return ConflictingTimezoneSnafu {
                    expr_tz: "none (duration-based)".to_owned(),
                    option_tz: opt_tz.to_owned(),
                }
                .fail();
            }
            Ok(Some(eval_interval(after, *interval)?))
        }
        ScheduleSpec::At(at) => eval_at(expr, *at, after, options),
        ScheduleSpec::Hourly(spec) => {
            let tz = expr.resolve_timezone(options)?;
            eval_hourly(*spec, after, &tz)
        }
        ScheduleSpec::Daily { days, time } => {
            let tz = expr.resolve_timezone(options)?;
            eval_daily(*days, *time, after, &tz)
        }
        ScheduleSpec::Weekly { weekdays, time } => {
            let tz = expr.resolve_timezone(options)?;
            eval_weekly(weekdays.as_deref(), *time, after, &tz)
        }
        ScheduleSpec::Monthly { days, time } => {
            let tz = expr.resolve_timezone(options)?;
            eval_monthly(days.as_deref(), *time, after, &tz)
        }
        ScheduleSpec::Cron { cron, window } => {
            let tz = expr.resolve_timezone(options)?;
            eval_cron(cron, *window, after, &tz, options.hash_seed)
        }
    }
}

pub(crate) fn next_windows(
    expr: &ScheduleExpr,
    after: Timestamp,
    count: usize,
    options: &EvalOptions<'_>,
) -> Result<Vec<ScheduleWindow>, ScheduleExprError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut results = Vec::with_capacity(if expr.is_one_shot() { 1 } else { count });
    let mut cursor = after;
    let limit = if expr.is_one_shot() { 1 } else { count };

    for _ in 0..limit {
        let Some(win) = next_window(expr, cursor, options)? else {
            break;
        };
        results.push(win);
        if expr.is_one_shot() {
            break;
        }
        cursor = win.end.max(win.anchor);
    }
    Ok(results)
}

fn eval_interval(
    after: Timestamp,
    interval: IntervalWindow,
) -> Result<ScheduleWindow, ScheduleExprError> {
    let start = add_secs(after, interval.min_secs)?;
    let anchor = add_secs(after, interval.anchor_secs)?;
    let end = add_secs(after, interval.max_secs)?;
    Ok(ScheduleWindow { start, anchor, end })
}

fn eval_at(
    expr: &ScheduleExpr,
    at: AtSpec,
    after: Timestamp,
    options: &EvalOptions<'_>,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    let win = match at {
        AtSpec::Instant { timestamp, window } => {
            if let Some(opt_tz) = options.timezone {
                return ConflictingTimezoneSnafu {
                    expr_tz: "explicit offset".to_owned(),
                    option_tz: opt_tz.to_owned(),
                }
                .fail();
            }
            apply_window(timestamp, window)?
        }
        AtSpec::CivilDateTime {
            date,
            hour,
            minute,
            second,
            window,
        } => {
            let tz = expr.resolve_timezone(options)?;
            let anchor = resolve_wall(&tz, date_hms(date, hour, minute, second)?)?;
            apply_window(anchor, window)?
        }
        AtSpec::CivilDate { date, time } => {
            let tz = expr.resolve_timezone(options)?;
            time_of_day_window(&tz, date, time)?
        }
    };
    if win.end > after {
        Ok(Some(win))
    } else {
        Ok(None)
    }
}

fn eval_hourly(
    spec: MinuteWindowSpec,
    after: Timestamp,
    tz: &TimeZone,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    // Look back 2 hours so an in-progress window (including DST or symmetric `~dur`) is never missed.
    let probe = add_secs(after, -7_200)?;
    let zoned = probe.to_zoned(tz.clone());
    let mut date = zoned.date();
    let mut hour = zoned.time().hour() as u8;
    let max_hours = 48 * 366;

    for _ in 0..max_hours {
        let win = match spec {
            MinuteWindowSpec::FullHour => {
                let start = resolve_wall(tz, date_hms(date, hour, 0, 0)?)?;
                let end = resolve_wall(tz, date_hms(date, hour, 59, 59)?)?;
                make_window_from_bounds(start, end)
            }
            MinuteWindowSpec::Range {
                start_minute,
                end_minute,
            } => {
                let start = resolve_wall(tz, date_hms(date, hour, start_minute, 0)?)?;
                let end = resolve_wall(tz, date_hms(date, hour, end_minute, 0)?)?;
                make_window_from_bounds(start, end)
            }
            MinuteWindowSpec::Point { minute, window } => {
                let anchor = resolve_wall(tz, date_hms(date, hour, minute, 0)?)?;
                apply_window(anchor, window)?
            }
        };
        if win.end > after {
            return Ok(Some(win));
        }
        if hour == 23 {
            hour = 0;
            date = date.tomorrow().context(TimestampRangeSnafu {
                operation: "advancing calendar date",
            })?;
        } else {
            hour += 1;
        }
    }
    Ok(None)
}

fn eval_daily(
    days: DayFilter,
    time: TimeOfDaySpec,
    after: Timestamp,
    tz: &TimeZone,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    let start_date = lookback_date(after, tz, 2)?;
    let max_days = i32::from(MAX_SEARCH_YEARS) * 366;
    let mut date = start_date;

    for _ in 0..max_days {
        let dow = date.weekday().to_sunday_zero_offset();
        let matches = match days {
            DayFilter::EveryDay => true,
            DayFilter::Weekdays => (1..=5).contains(&dow),
            DayFilter::Weekends => dow == 0 || dow == 6,
        };
        if matches {
            let win = time_of_day_window(tz, date, time)?;
            if win.end > after {
                return Ok(Some(win));
            }
        }
        date = date.tomorrow().context(TimestampRangeSnafu {
            operation: "advancing calendar date",
        })?;
    }
    Ok(None)
}

fn eval_weekly(
    weekdays: Option<&[u8]>,
    time: TimeOfDaySpec,
    after: Timestamp,
    tz: &TimeZone,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    match weekdays {
        None => {
            // Bare `@weekly`: full ISO week Mon 00:00:00 .. Sun 23:59:59.
            let mut date = lookback_date(after, tz, 7)?;
            let monday_offset = date.weekday().to_monday_zero_offset();
            for _ in 0..monday_offset {
                date = date.yesterday().context(TimestampRangeSnafu {
                    operation: "seeking week start",
                })?;
            }
            for _ in 0..53 * usize::try_from(MAX_SEARCH_YEARS).unwrap_or(8) {
                let mut sunday = date;
                for _ in 0..6 {
                    sunday = sunday.tomorrow().context(TimestampRangeSnafu {
                        operation: "seeking week end",
                    })?;
                }
                let start = resolve_wall(tz, date_hms(date, 0, 0, 0)?)?;
                let end = resolve_wall(tz, date_hms(sunday, 23, 59, 59)?)?;
                let win = make_window_from_bounds(start, end);
                if win.end > after {
                    return Ok(Some(win));
                }
                date = sunday.tomorrow().context(TimestampRangeSnafu {
                    operation: "advancing to next week",
                })?;
            }
            Ok(None)
        }
        Some(list) => {
            let mut date = lookback_date(after, tz, 2)?;
            let max_days = i32::from(MAX_SEARCH_YEARS) * 366;
            for _ in 0..max_days {
                let dow = date.weekday().to_sunday_zero_offset() as u8;
                if list.contains(&dow) {
                    let win = time_of_day_window(tz, date, time)?;
                    if win.end > after {
                        return Ok(Some(win));
                    }
                }
                date = date.tomorrow().context(TimestampRangeSnafu {
                    operation: "advancing calendar date",
                })?;
            }
            Ok(None)
        }
    }
}

fn eval_monthly(
    days: Option<&[MonthDaySelector]>,
    time: TimeOfDaySpec,
    after: Timestamp,
    tz: &TimeZone,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    match days {
        None => {
            // Bare `@monthly`: full calendar month day 1 00:00:00 .. last day 23:59:59.
            let zoned = after.to_zoned(tz.clone());
            let mut year = zoned.date().year();
            let mut month = zoned.date().month();
            for _ in 0..(12 * usize::try_from(MAX_SEARCH_YEARS).unwrap_or(8)) {
                let first = Date::new(year, month, 1).context(TimestampRangeSnafu {
                    operation: "constructing month start",
                })?;
                let last =
                    Date::new(year, month, first.days_in_month()).context(TimestampRangeSnafu {
                        operation: "constructing month end",
                    })?;
                let start = resolve_wall(tz, date_hms(first, 0, 0, 0)?)?;
                let end = resolve_wall(tz, date_hms(last, 23, 59, 59)?)?;
                let win = make_window_from_bounds(start, end);
                if win.end > after {
                    return Ok(Some(win));
                }
                if month == 12 {
                    month = 1;
                    year = year.checked_add(1).context(YearOverflowSnafu)?;
                } else {
                    month += 1;
                }
            }
            Ok(None)
        }
        Some(selectors) => {
            let mut date = lookback_date(after, tz, 2)?;
            let max_days = i32::from(MAX_SEARCH_YEARS) * 366;
            for _ in 0..max_days {
                let day = date.day() as u8;
                let dim = date.days_in_month() as u8;
                let matched = selectors.iter().any(|sel| match sel {
                    MonthDaySelector::Day(d) => *d == day,
                    MonthDaySelector::Last => day == dim,
                });
                if matched {
                    let win = time_of_day_window(tz, date, time)?;
                    if win.end > after {
                        return Ok(Some(win));
                    }
                }
                date = date.tomorrow().context(TimestampRangeSnafu {
                    operation: "advancing calendar date",
                })?;
            }
            Ok(None)
        }
    }
}

fn eval_cron(
    cron: &CronExpr,
    window: WindowModifier,
    after: Timestamp,
    tz: &TimeZone,
    hash_seed: Option<&str>,
) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
    if cron.fuzzy_kind() == CronFuzzyKind::DeterministicHash {
        ensure!(
            hash_seed.is_some_and(|s| !s.is_empty()),
            MissingHashSeedSnafu
        );
    }

    // Look back 2 days when a trailing window modifier or random range could cause an earlier
    // day's occurrence to still have `end > after` across midnight.
    let lookback_days = if !window.is_exact() || cron.fuzzy_kind() == CronFuzzyKind::RandomRange {
        2
    } else {
        1
    };
    let mut date = lookback_date(after, tz, lookback_days)?;
    let max_year = after.to_zoned(tz.clone()).date().year() + MAX_SEARCH_YEARS;

    let hour_mask = cron.hour.resolved_mask(hash_seed, CronFieldKind::Hour);
    let minute_mask = cron.minute.resolved_mask(hash_seed, CronFieldKind::Minute);

    while date.year() <= max_year {
        if cron.matches_date(date, hash_seed) {
            if let CronField::RandomRange(hour_range) = cron.hour {
                // Contiguous multi-hour window (`hour_range.min:00:00 .. hour_range.max:59:59`).
                let start = resolve_wall(tz, date_hms(date, hour_range.min, 0, 0)?)?;
                let end = resolve_wall(tz, date_hms(date, hour_range.max, 59, 59)?)?;
                let win = make_window_from_bounds(start, end);
                if win.end > after {
                    return Ok(Some(win));
                }
            } else if let CronField::RandomRange(min_range) = cron.minute {
                for hour in 0u8..=23 {
                    if (hour_mask & (1u64 << hour)) == 0 {
                        continue;
                    }
                    let start = resolve_wall(tz, date_hms(date, hour, min_range.min, 0)?)?;
                    let end = if min_range.max == 59 && min_range.min == 0 {
                        resolve_wall(tz, date_hms(date, hour, 59, 59)?)?
                    } else {
                        resolve_wall(tz, date_hms(date, hour, min_range.max, 0)?)?
                    };
                    let win = make_window_from_bounds(start, end);
                    if win.end > after {
                        return Ok(Some(win));
                    }
                }
            } else {
                for hour in 0u8..=23 {
                    if (hour_mask & (1u64 << hour)) == 0 {
                        continue;
                    }
                    for minute in 0u8..=59 {
                        if (minute_mask & (1u64 << minute)) == 0 {
                            continue;
                        }
                        let anchor = resolve_wall(tz, date_hms(date, hour, minute, 0)?)?;
                        let win = apply_window(anchor, window)?;
                        if win.end > after {
                            return Ok(Some(win));
                        }
                    }
                }
            }
        }
        date = date.tomorrow().context(TimestampRangeSnafu {
            operation: "advancing calendar date",
        })?;
    }
    Ok(None)
}

fn time_of_day_window(
    tz: &TimeZone,
    date: Date,
    spec: TimeOfDaySpec,
) -> Result<ScheduleWindow, ScheduleExprError> {
    match spec {
        TimeOfDaySpec::FullDay => {
            let start = resolve_wall(tz, date_hms(date, 0, 0, 0)?)?;
            let end = resolve_wall(tz, date_hms(date, 23, 59, 59)?)?;
            Ok(make_window_from_bounds(start, end))
        }
        TimeOfDaySpec::Range { start, end } => {
            let start_ts = resolve_wall(tz, date_clock(date, start)?)?;
            let end_date = if end < start {
                date.tomorrow().context(TimestampRangeSnafu {
                    operation: "computing overnight window end",
                })?
            } else {
                date
            };
            let end_ts = resolve_wall(tz, date_clock(end_date, end)?)?;
            Ok(make_window_from_bounds(start_ts, end_ts))
        }
        TimeOfDaySpec::Point { time, window } => {
            let anchor = resolve_wall(tz, date_clock(date, time)?)?;
            apply_window(anchor, window)
        }
    }
}

fn make_window_from_bounds(start: Timestamp, end: Timestamp) -> ScheduleWindow {
    // Guard against any pathological DST spring-forward inversion where resolved end < start.
    let (start, end) = if end < start {
        (start, start)
    } else {
        (start, end)
    };
    let span = end.as_second().saturating_sub(start.as_second());
    let anchor = start
        .checked_add(SignedDuration::from_secs(span / 2))
        .unwrap_or(start);
    ScheduleWindow { start, anchor, end }
}

fn apply_window(
    anchor: Timestamp,
    modifier: WindowModifier,
) -> Result<ScheduleWindow, ScheduleExprError> {
    let start = add_secs(anchor, -modifier.before_secs)?;
    let end = add_secs(anchor, modifier.after_secs)?;
    Ok(ScheduleWindow { start, anchor, end })
}

fn lookback_date(after: Timestamp, tz: &TimeZone, days: u8) -> Result<Date, ScheduleExprError> {
    let mut date = after.to_zoned(tz.clone()).date();
    for _ in 0..days {
        date = date.yesterday().context(TimestampRangeSnafu {
            operation: "stepping back lookback window",
        })?;
    }
    Ok(date)
}

fn date_clock(date: Date, clock: ClockTime) -> Result<DateTime, ScheduleExprError> {
    date_hms(date, clock.hour, clock.minute, 0)
}

fn date_hms(date: Date, hour: u8, minute: u8, second: u8) -> Result<DateTime, ScheduleExprError> {
    DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        hour as i8,
        minute as i8,
        second as i8,
        0,
    )
    .context(TimestampRangeSnafu {
        operation: "constructing wall-clock datetime",
    })
}

fn resolve_wall(tz: &TimeZone, dt: DateTime) -> Result<Timestamp, ScheduleExprError> {
    tz.to_ambiguous_timestamp(dt)
        .compatible()
        .context(TimestampRangeSnafu {
            operation: "resolving wall-clock timestamp in timezone",
        })
}

fn add_secs(ts: Timestamp, secs: i64) -> Result<Timestamp, ScheduleExprError> {
    ts.checked_add(SignedDuration::from_secs(secs))
        .context(TimestampRangeSnafu {
            operation: "offsetting timestamp",
        })
}
