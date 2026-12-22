//! Parser for fuzzy schedule expressions (extended cron, shorthand macros, `@every`, `@in`, `@at`).

use super::{
    AtSpec, ClockTime, ConflictingFuzzyModifiersSnafu, ConflictingTimezoneSnafu, CronExpr,
    CronFuzzyKind, DayFilter, EmptySnafu, IntervalWindow, InvalidDateTimeSnafu,
    InvalidDurationSnafu, InvalidSyntaxSnafu, InvalidTimezoneSnafu, MAX_CALENDAR_WINDOW_SECS,
    MAX_DURATION_SECS, MAX_EXPR_LEN, MIN_DURATION_SECS, MinuteWindowSpec, MonthDaySelector,
    ScheduleExpr, ScheduleExprError, ScheduleSpec, TimeOfDaySpec, TooLongSnafu, WindowModifier,
    cron::parse_dow_atom,
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use snafu::{OptionExt, ResultExt, ensure};

pub(crate) fn parse_expr(input: &str) -> Result<ScheduleExpr, ScheduleExprError> {
    ensure!(
        input.len() <= MAX_EXPR_LEN,
        TooLongSnafu {
            actual: input.len(),
            max: MAX_EXPR_LEN,
        }
    );
    let trimmed = input.trim();
    ensure!(!trimmed.is_empty(), EmptySnafu);

    let mut tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let timezone = extract_trailing_timezone(&mut tokens)?;
    ensure!(!tokens.is_empty(), EmptySnafu);

    let spec = if tokens[0].starts_with('@') {
        parse_macro(&tokens, timezone.as_deref())?
    } else {
        parse_cron_tokens(&tokens)?
    };

    Ok(ScheduleExpr {
        raw: trimmed.to_owned(),
        spec,
        timezone,
    })
}

fn extract_trailing_timezone(tokens: &mut Vec<&str>) -> Result<Option<String>, ScheduleExprError> {
    let mut found: Option<String> = None;
    while let Some(&last) = tokens.last() {
        let Some(tz_raw) = last
            .strip_prefix("tz=")
            .or_else(|| last.strip_prefix("TZ="))
        else {
            break;
        };
        ensure!(
            found.is_none(),
            InvalidSyntaxSnafu {
                token: last.to_owned(),
                reason: "duplicate `tz=` modifier",
            }
        );
        if !tz_raw.eq_ignore_ascii_case("utc") {
            TimeZone::get(tz_raw).with_context(|_| InvalidTimezoneSnafu {
                timezone: tz_raw.to_owned(),
            })?;
        }
        found = Some(tz_raw.to_owned());
        tokens.pop();
    }
    // Reject `tz=` appearing in the middle of the expression.
    if let Some(mid) = tokens
        .iter()
        .find(|t| t.starts_with("tz=") || t.starts_with("TZ="))
    {
        return InvalidSyntaxSnafu {
            token: (*mid).to_owned(),
            reason: "`tz=<IANA>` must appear at the end of the expression",
        }
        .fail();
    }
    Ok(found)
}

fn parse_cron_tokens(tokens: &[&str]) -> Result<ScheduleSpec, ScheduleExprError> {
    ensure!(
        tokens.len() == 5 || tokens.len() == 6,
        InvalidSyntaxSnafu {
            token: tokens.join(" "),
            reason: format!(
                "expected 5 cron fields (optionally followed by a window modifier such as `~30m`, `+2h`, or `-10m+30m`), got {} tokens",
                tokens.len()
            ),
        }
    );
    let cron = CronExpr::parse_fields([tokens[0], tokens[1], tokens[2], tokens[3], tokens[4]])?;
    let window = if tokens.len() == 6 {
        let w = parse_window_modifier(tokens[5], MAX_CALENDAR_WINDOW_SECS)?;
        ensure!(
            cron.fuzzy_kind() == CronFuzzyKind::None,
            ConflictingFuzzyModifiersSnafu {
                reason: "cannot combine field-level `~` or `H` with a trailing window modifier (`~dur`, `+dur`, `-d1+d2`)",
            }
        );
        w
    } else {
        WindowModifier::EXACT
    };
    Ok(ScheduleSpec::Cron { cron, window })
}

fn parse_macro(tokens: &[&str], tz: Option<&str>) -> Result<ScheduleSpec, ScheduleExprError> {
    let head = tokens[0].to_ascii_lowercase();
    let rest = &tokens[1..];
    match head.as_str() {
        "@hourly" => Ok(ScheduleSpec::Hourly(parse_hourly_args(rest)?)),
        "@daily" => Ok(ScheduleSpec::Daily {
            days: DayFilter::EveryDay,
            time: parse_time_of_day_args(rest)?,
        }),
        "@weekdays" => Ok(ScheduleSpec::Daily {
            days: DayFilter::Weekdays,
            time: parse_time_of_day_args(rest)?,
        }),
        "@weekends" => Ok(ScheduleSpec::Daily {
            days: DayFilter::Weekends,
            time: parse_time_of_day_args(rest)?,
        }),
        "@weekly" => parse_weekly_args(rest),
        "@monthly" => parse_monthly_args(rest),
        "@every" => {
            ensure!(
                tz.is_none(),
                InvalidSyntaxSnafu {
                    token: format!("tz={}", tz.unwrap_or_default()),
                    reason: "`@every` is duration-based and does not accept `tz=`",
                }
            );
            Ok(ScheduleSpec::Every(parse_interval_args("@every", rest)?))
        }
        "@in" => {
            ensure!(
                tz.is_none(),
                InvalidSyntaxSnafu {
                    token: format!("tz={}", tz.unwrap_or_default()),
                    reason: "`@in` is relative duration-based and does not accept `tz=`",
                }
            );
            Ok(ScheduleSpec::In(parse_interval_args("@in", rest)?))
        }
        "@at" => Ok(ScheduleSpec::At(parse_at_args(rest, tz)?)),
        _ => InvalidSyntaxSnafu {
            token: tokens[0].to_owned(),
            reason: "unknown schedule macro; supported macros are @hourly, @daily, @weekdays, @weekends, @weekly, @monthly, @every, @in, @at",
        }
        .fail(),
    }
}

fn parse_hourly_args(args: &[&str]) -> Result<MinuteWindowSpec, ScheduleExprError> {
    match args {
        [] => Ok(MinuteWindowSpec::FullHour),
        [spec] => {
            if let Some((a, b)) = spec.split_once("..") {
                let start_minute = parse_colon_minute(a, spec)?;
                let end_minute = parse_colon_minute(b, spec)?;
                ensure!(
                    start_minute <= end_minute,
                    InvalidDateTimeSnafu {
                        token: (*spec).to_owned(),
                        reason: format!(
                            "minute range start :{start_minute:02} exceeds end :{end_minute:02}"
                        ),
                    }
                );
                Ok(MinuteWindowSpec::Range {
                    start_minute,
                    end_minute,
                })
            } else {
                let minute = parse_colon_minute(spec, spec)?;
                Ok(MinuteWindowSpec::Point {
                    minute,
                    window: WindowModifier::EXACT,
                })
            }
        }
        [spec, modifier] => {
            ensure!(
                !spec.contains(".."),
                ConflictingFuzzyModifiersSnafu {
                    reason: "cannot combine an explicit minute range (`:MM..:MM`) with a trailing window modifier",
                }
            );
            let minute = parse_colon_minute(spec, spec)?;
            let window = parse_window_modifier(modifier, 3_600)?;
            Ok(MinuteWindowSpec::Point { minute, window })
        }
        _ => InvalidSyntaxSnafu {
            token: args.join(" "),
            reason: "expected `@hourly`, `@hourly :MM..:MM`, or `@hourly :MM [window_mod]`",
        }
        .fail(),
    }
}

fn parse_colon_minute(raw: &str, full: &str) -> Result<u8, ScheduleExprError> {
    let digits = raw
        .strip_prefix(':')
        .with_context(|| InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: "expected `:MM` minute format (e.g. `:15` or `:15..:45`)",
        })?;
    ensure!(
        digits.len() == 2 && digits.bytes().all(|b| b.is_ascii_digit()),
        InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: "expected two-digit minute `:00`..`:59`",
        }
    );
    let m: u8 = digits.parse().ok().with_context(|| InvalidDateTimeSnafu {
        token: full.to_owned(),
        reason: "minute out of range 00..59",
    })?;
    ensure!(
        m <= 59,
        InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: format!("minute {m} is outside 00..59"),
        }
    );
    Ok(m)
}

fn parse_time_of_day_args(args: &[&str]) -> Result<TimeOfDaySpec, ScheduleExprError> {
    match args {
        [] => Ok(TimeOfDaySpec::FullDay),
        [spec] => {
            if let Some((a, b)) = spec.split_once("..") {
                let start = parse_clock_time(a, spec)?;
                let end = parse_clock_time(b, spec)?;
                Ok(TimeOfDaySpec::Range { start, end })
            } else {
                let time = parse_clock_time(spec, spec)?;
                Ok(TimeOfDaySpec::Point {
                    time,
                    window: WindowModifier::EXACT,
                })
            }
        }
        [spec, modifier] => {
            ensure!(
                !spec.contains(".."),
                ConflictingFuzzyModifiersSnafu {
                    reason: "cannot combine an explicit time range (`HH:MM..HH:MM`) with a trailing window modifier",
                }
            );
            let time = parse_clock_time(spec, spec)?;
            let window = parse_window_modifier(modifier, MAX_CALENDAR_WINDOW_SECS)?;
            Ok(TimeOfDaySpec::Point { time, window })
        }
        _ => InvalidSyntaxSnafu {
            token: args.join(" "),
            reason: "expected optional `HH:MM..HH:MM` or `HH:MM [window_mod]`",
        }
        .fail(),
    }
}

fn parse_weekly_args(args: &[&str]) -> Result<ScheduleSpec, ScheduleExprError> {
    if args.is_empty() {
        return Ok(ScheduleSpec::Weekly {
            weekdays: None,
            time: TimeOfDaySpec::FullDay,
        });
    }
    let mut weekdays = Vec::new();
    for item in args[0].split(',') {
        ensure!(
            !item.is_empty(),
            InvalidSyntaxSnafu {
                token: args[0].to_owned(),
                reason: "empty weekday entry in `@weekly`",
            }
        );
        if let Some((lo_str, hi_str)) = item.split_once('-') {
            let lo = parse_dow_atom(lo_str, args[0])?;
            let hi = if hi_str == "7"
                || hi_str.eq_ignore_ascii_case("sun")
                || hi_str.eq_ignore_ascii_case("sunday")
            {
                7
            } else {
                parse_dow_atom(hi_str, args[0])?
            };
            ensure!(
                lo <= hi,
                InvalidSyntaxSnafu {
                    token: args[0].to_owned(),
                    reason: format!("weekday range `{item}` is inverted"),
                }
            );
            for d in lo..=hi {
                let norm = if d == 7 { 0 } else { d };
                if !weekdays.contains(&norm) {
                    weekdays.push(norm);
                }
            }
        } else {
            let d = parse_dow_atom(item, args[0])?;
            if !weekdays.contains(&d) {
                weekdays.push(d);
            }
        }
    }
    weekdays.sort_unstable();
    let time = parse_time_of_day_args(&args[1..])?;
    Ok(ScheduleSpec::Weekly {
        weekdays: Some(weekdays),
        time,
    })
}

fn parse_monthly_args(args: &[&str]) -> Result<ScheduleSpec, ScheduleExprError> {
    if args.is_empty() {
        return Ok(ScheduleSpec::Monthly {
            days: None,
            time: TimeOfDaySpec::FullDay,
        });
    }
    let mut days = Vec::new();
    for item in args[0].split(',') {
        ensure!(
            !item.is_empty(),
            InvalidSyntaxSnafu {
                token: args[0].to_owned(),
                reason: "empty day-of-month entry in `@monthly`",
            }
        );
        if item.eq_ignore_ascii_case("L") {
            if !days.contains(&MonthDaySelector::Last) {
                days.push(MonthDaySelector::Last);
            }
        } else {
            ensure!(
                item.bytes().all(|b| b.is_ascii_digit()),
                InvalidSyntaxSnafu {
                    token: args[0].to_owned(),
                    reason: format!("expected day 1..31 or `L`, got `{item}`"),
                }
            );
            let d: u8 = item.parse().ok().with_context(|| InvalidSyntaxSnafu {
                token: args[0].to_owned(),
                reason: format!("day `{item}` out of range 1..31"),
            })?;
            ensure!(
                (1..=31).contains(&d),
                InvalidSyntaxSnafu {
                    token: args[0].to_owned(),
                    reason: format!("day {d} out of range 1..31"),
                }
            );
            let sel = MonthDaySelector::Day(d);
            if !days.contains(&sel) {
                days.push(sel);
            }
        }
    }
    let time = parse_time_of_day_args(&args[1..])?;
    Ok(ScheduleSpec::Monthly {
        days: Some(days),
        time,
    })
}

fn parse_interval_args(
    macro_name: &'static str,
    args: &[&str],
) -> Result<IntervalWindow, ScheduleExprError> {
    match args {
        [spec] => {
            if let Some((lo_str, hi_str)) = spec.split_once("..") {
                let min_secs = parse_duration_secs(lo_str, MAX_DURATION_SECS)?;
                let max_secs = parse_duration_secs(hi_str, MAX_DURATION_SECS)?;
                ensure!(
                    min_secs <= max_secs,
                    InvalidDurationSnafu {
                        token: (*spec).to_owned(),
                        reason: "minimum duration cannot exceed maximum duration",
                    }
                );
                let anchor_secs = min_secs + (max_secs - min_secs) / 2;
                Ok(IntervalWindow {
                    min_secs,
                    anchor_secs,
                    max_secs,
                })
            } else {
                let secs = parse_duration_secs(spec, MAX_DURATION_SECS)?;
                Ok(IntervalWindow {
                    min_secs: secs,
                    anchor_secs: secs,
                    max_secs: secs,
                })
            }
        }
        [base_str, mod_str] => {
            ensure!(
                !base_str.contains(".."),
                ConflictingFuzzyModifiersSnafu {
                    reason: "cannot combine a duration range (`a..b`) with a trailing window modifier",
                }
            );
            let base = parse_duration_secs(base_str, MAX_DURATION_SECS)?;
            let modifier = parse_window_modifier(mod_str, MAX_DURATION_SECS)?;
            let min_secs = base
                .checked_sub(modifier.before_secs)
                .with_context(|| InvalidDurationSnafu {
                    token: format!("{base_str} {mod_str}"),
                    reason: "duration underflow",
                })?;
            ensure!(
                min_secs >= MIN_DURATION_SECS,
                InvalidDurationSnafu {
                    token: format!("{base_str} {mod_str}"),
                    reason: format!(
                        "minimum duration after subtracting tolerance must be at least {MIN_DURATION_SECS}s"
                    ),
                }
            );
            let max_secs = base
                .checked_add(modifier.after_secs)
                .with_context(|| InvalidDurationSnafu {
                    token: format!("{base_str} {mod_str}"),
                    reason: "duration overflow",
                })?;
            ensure!(
                max_secs <= MAX_DURATION_SECS,
                InvalidDurationSnafu {
                    token: format!("{base_str} {mod_str}"),
                    reason: format!("maximum duration exceeds limit of {MAX_DURATION_SECS}s"),
                }
            );
            Ok(IntervalWindow {
                min_secs,
                anchor_secs: base,
                max_secs,
            })
        }
        _ => InvalidSyntaxSnafu {
            token: args.join(" "),
            reason: format!(
                "expected `{macro_name} <dur>`, `{macro_name} <min>..<max>`, or `{macro_name} <dur> <window_mod>`"
            ),
        }
        .fail(),
    }
}

fn parse_at_args(args: &[&str], expr_tz: Option<&str>) -> Result<AtSpec, ScheduleExprError> {
    ensure!(
        !args.is_empty() && args.len() <= 3,
        InvalidSyntaxSnafu {
            token: args.join(" "),
            reason: "expected `@at <YYYY-MM-DD> [HH:MM..HH:MM | HH:MM [window_mod]]` or `@at <ISO-datetime> [window_mod]`",
        }
    );

    let first = args[0];
    // Case 1: Pure calendar date `YYYY-MM-DD`.
    if first.len() == 10 && !first.contains('T') && !first.contains('t') {
        let date = parse_iso_date(first)?;
        let time = parse_time_of_day_args(&args[1..])?;
        return Ok(AtSpec::CivilDate { date, time });
    }

    // Case 2: ISO datetime (either offset-aware instant or naive civil datetime).
    ensure!(
        args.len() <= 2,
        InvalidSyntaxSnafu {
            token: args.join(" "),
            reason: "expected `@at <ISO-datetime> [window_mod]`",
        }
    );
    let window = if args.len() == 2 {
        parse_window_modifier(args[1], MAX_DURATION_SECS)?
    } else {
        WindowModifier::EXACT
    };

    if has_explicit_offset(first) {
        ensure!(
            expr_tz.is_none(),
            ConflictingTimezoneSnafu {
                expr_tz: expr_tz.unwrap_or_default().to_owned(),
                option_tz: first.to_owned(),
            }
        );
        let timestamp: Timestamp = first.parse().ok().with_context(|| InvalidDateTimeSnafu {
            token: first.to_owned(),
            reason: "expected valid RFC 3339 timestamp (e.g. `2026-12-23T09:00:00Z`)",
        })?;
        return Ok(AtSpec::Instant { timestamp, window });
    }

    let (date, hour, minute, second) = parse_civil_datetime(first)?;
    Ok(AtSpec::CivilDateTime {
        date,
        hour,
        minute,
        second,
        window,
    })
}

fn has_explicit_offset(raw: &str) -> bool {
    let Some((_, time_part)) = raw.split_once('T').or_else(|| raw.split_once('t')) else {
        return false;
    };
    time_part.ends_with('Z')
        || time_part.ends_with('z')
        || time_part.contains('+')
        || time_part.contains('-')
}

fn parse_iso_date(raw: &str) -> Result<Date, ScheduleExprError> {
    let parts: Vec<&str> = raw.split('-').collect();
    ensure!(
        parts.len() == 3
            && parts[0].len() == 4
            && parts[1].len() == 2
            && parts[2].len() == 2
            && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())),
        InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "expected date in `YYYY-MM-DD` format",
        }
    );
    let year: i16 = parts[0]
        .parse()
        .ok()
        .with_context(|| InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "invalid year",
        })?;
    let month: i8 = parts[1]
        .parse()
        .ok()
        .with_context(|| InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "invalid month",
        })?;
    let day: i8 = parts[2]
        .parse()
        .ok()
        .with_context(|| InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "invalid day",
        })?;
    Date::new(year, month, day)
        .ok()
        .with_context(|| InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "invalid calendar date",
        })
}

fn parse_civil_datetime(raw: &str) -> Result<(Date, u8, u8, u8), ScheduleExprError> {
    let Some((date_part, time_part)) = raw.split_once('T').or_else(|| raw.split_once('t')) else {
        return InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "expected `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM`, or `YYYY-MM-DDTHH:MM:SS[Z|±HH:MM]`",
        }
        .fail();
    };
    let date = parse_iso_date(date_part)?;
    let time_parts: Vec<&str> = time_part.split(':').collect();
    ensure!(
        (time_parts.len() == 2 || time_parts.len() == 3)
            && time_parts
                .iter()
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit())),
        InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "expected time in `HH:MM` or `HH:MM:SS` format",
        }
    );
    let hour: u8 = time_parts[0].parse().unwrap_or(99);
    let minute: u8 = time_parts[1].parse().unwrap_or(99);
    let second: u8 = if time_parts.len() == 3 {
        time_parts[2].parse().unwrap_or(99)
    } else {
        0
    };
    ensure!(
        hour <= 23 && minute <= 59 && second <= 59,
        InvalidDateTimeSnafu {
            token: raw.to_owned(),
            reason: "time components out of range (hour 00..23, minute/second 00..59)",
        }
    );
    Ok((date, hour, minute, second))
}

fn parse_clock_time(raw: &str, full: &str) -> Result<ClockTime, ScheduleExprError> {
    let Some((h_str, m_str)) = raw.split_once(':') else {
        return InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: "expected 24-hour `HH:MM` clock time",
        }
        .fail();
    };
    ensure!(
        h_str.len() == 2
            && m_str.len() == 2
            && h_str.bytes().all(|b| b.is_ascii_digit())
            && m_str.bytes().all(|b| b.is_ascii_digit()),
        InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: "expected two-digit `HH:MM` (e.g. `09:30`)",
        }
    );
    let hour: u8 = h_str.parse().unwrap_or(99);
    let minute: u8 = m_str.parse().unwrap_or(99);
    ensure!(
        hour <= 23 && minute <= 59,
        InvalidDateTimeSnafu {
            token: full.to_owned(),
            reason: "clock time out of range (`00:00`..`23:59`)",
        }
    );
    Ok(ClockTime { hour, minute })
}

fn parse_window_modifier(raw: &str, max_secs: i64) -> Result<WindowModifier, ScheduleExprError> {
    if let Some(dur_str) = raw.strip_prefix('~').or_else(|| raw.strip_prefix('±')) {
        let half = parse_duration_secs(dur_str, max_secs)?;
        let total = half.checked_mul(2).with_context(|| InvalidDurationSnafu {
            token: raw.to_owned(),
            reason: "window duration overflow",
        })?;
        ensure!(
            total <= max_secs,
            InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: format!(
                    "total symmetric window ({total}s) exceeds maximum allowed window ({max_secs}s)"
                ),
            }
        );
        return Ok(WindowModifier {
            before_secs: half,
            after_secs: half,
        });
    }
    if let Some(dur_str) = raw.strip_prefix('+') {
        let after = parse_duration_secs(dur_str, max_secs)?;
        return Ok(WindowModifier {
            before_secs: 0,
            after_secs: after,
        });
    }
    if let Some(rest) = raw.strip_prefix('-') {
        let Some((before_str, after_str)) = rest.split_once('+') else {
            return InvalidSyntaxSnafu {
                token: raw.to_owned(),
                reason: "asymmetric window modifier requires `-<before>+<after>` (e.g. `-10m+30m`)",
            }
            .fail();
        };
        let before = parse_duration_secs(before_str, max_secs)?;
        let after = parse_duration_secs(after_str, max_secs)?;
        let total = before
            .checked_add(after)
            .with_context(|| InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "window duration overflow",
            })?;
        ensure!(
            total <= max_secs,
            InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: format!("total window ({total}s) exceeds maximum allowed ({max_secs}s)"),
            }
        );
        return Ok(WindowModifier {
            before_secs: before,
            after_secs: after,
        });
    }
    InvalidSyntaxSnafu {
        token: raw.to_owned(),
        reason: "expected window modifier `~<dur>`, `±<dur>`, `+<dur>`, or `-<d1>+<d2>`",
    }
    .fail()
}

pub(crate) fn parse_duration_secs(raw: &str, max_secs: i64) -> Result<i64, ScheduleExprError> {
    ensure!(
        !raw.is_empty(),
        InvalidDurationSnafu {
            token: raw.to_owned(),
            reason: "duration cannot be empty",
        }
    );
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut total: i64 = 0;
    let mut seen_mask: u8 = 0;

    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        ensure!(
            i > num_start && i < bytes.len(),
            InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "expected `<integer><unit>` components using units `d`, `h`, `m`, `s` (e.g. `1h30m`)",
            }
        );
        let value: i64 = raw[num_start..i]
            .parse()
            .ok()
            .with_context(|| InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "duration component overflow",
            })?;
        let (unit_bit, multiplier): (u8, i64) = match bytes[i] {
            b'd' | b'D' => (1, 86_400),
            b'h' | b'H' => (2, 3_600),
            b'm' | b'M' => (4, 60),
            b's' | b'S' => (8, 1),
            other => {
                return InvalidDurationSnafu {
                    token: raw.to_owned(),
                    reason: format!(
                        "unsupported duration unit `{}` (allowed: `d`, `h`, `m`, `s`)",
                        other as char
                    ),
                }
                .fail();
            }
        };
        i += 1;
        ensure!(
            (seen_mask & unit_bit) == 0,
            InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "duplicate duration unit",
            }
        );
        seen_mask |= unit_bit;

        let part = value
            .checked_mul(multiplier)
            .with_context(|| InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "duration overflow",
            })?;
        total = total
            .checked_add(part)
            .with_context(|| InvalidDurationSnafu {
                token: raw.to_owned(),
                reason: "duration overflow",
            })?;
    }

    ensure!(
        total >= MIN_DURATION_SECS,
        InvalidDurationSnafu {
            token: raw.to_owned(),
            reason: format!("duration must be at least {MIN_DURATION_SECS}s"),
        }
    );
    ensure!(
        total <= max_secs,
        InvalidDurationSnafu {
            token: raw.to_owned(),
            reason: format!("duration ({total}s) exceeds maximum allowed ({max_secs}s)"),
        }
    );
    Ok(total)
}
