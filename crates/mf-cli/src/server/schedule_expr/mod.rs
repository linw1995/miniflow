//! Fuzzy schedule expression parser and window evaluator built on `jiff`.
//!
//! Every expression evaluates to a concrete [`ScheduleWindow`] (`[start, end]` with a
//! reference `anchor` inside that interval). Exact schedules are represented as
//! degenerate windows where `start == anchor == end`.
//!
//! # Supported Expression Families
//!
//! 1. **Extended 5-field crontab**: `min hour dom month dow [window_mod] [tz=<IANA>]`
//!    - Standard `*`, `n`, `a-b`, `*/s`, `a-b/s`, `,`, named months (`jan`–`dec`), named
//!      weekdays (`sun`–`sat`, `0` and `7` both mean Sunday).
//!    - Calendar extensions: `L` (last day of month or `<dow>L`), `W` (nearest weekday),
//!      `#` (nth weekday such as `mon#1`).
//!    - Field-level Cronie random ranges (`~`, `a~b`, `~b`, `a~`) on minute/hour, or
//!      Jenkins deterministic hash (`H`, `H/s`, `H(a-b)`, `H(a-b)/s`).
//!    - Trailing continuous window modifiers (`~<dur>`, `±<dur>`, `+<dur>`, `-<d1>+<d2>`).
//!    - Ambiguous combinations (mixing `~` with `H`, or field-level `~`/`H` with trailing
//!      window modifiers, or disjoint `a~b` minute with `c~d` hour) are strictly rejected.
//! 2. **Shorthand calendar window macros**:
//!    - `@hourly [ :MM..:MM | :MM [window_mod] ]` (bare = `:00:00..:59:59`)
//!    - `@daily [ HH:MM..HH:MM | HH:MM [window_mod] ]` (bare = `00:00:00..23:59:59`)
//!    - `@weekdays ...` / `@weekends ...` (bare = `00:00:00..23:59:59` on matching days)
//!    - `@weekly [ <dow_list> [ HH:MM..HH:MM | HH:MM [window_mod] ] ]`
//!      (bare = full week `Mon 00:00:00..Sun 23:59:59`)
//!    - `@monthly [ <dom_list> [ HH:MM..HH:MM | HH:MM [window_mod] ] ]`
//!      (bare = full month `day 1 00:00:00..last day 23:59:59`)
//! 3. **Fuzzy intervals**:
//!    - `@every <dur>`, `@every <min>..<max>`, `@every <dur> ~<d>`, `@every <dur> +<d>`,
//!      `@every <dur> -<d1>+<d2>`
//! 4. **One-shot fuzzy schedules**:
//!    - `@in <dur>`, `@in <min>..<max>`, `@in <dur> ~<d>`, `@in <dur> +<d>`,
//!      `@in <dur> -<d1>+<d2>`
//!    - `@at <YYYY-MM-DD> [ HH:MM..HH:MM ]` (bare date = `00:00:00..23:59:59`)
//!    - `@at <ISO-datetime> [ window_mod ]`

mod cron;
mod eval;
mod parser;

pub use cron::{
    CronDom, CronDow, CronExpr, CronField, CronFieldKind, CronFuzzyKind, CronHashSpec,
    CronRangeSpec,
};

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use snafu::{ResultExt, Snafu};
use std::{fmt, str::FromStr};

/// Maximum accepted byte length of a schedule expression string.
pub const MAX_EXPR_LEN: usize = 512;

/// Minimum allowed positive duration for intervals and relative delays (1 second).
pub const MIN_DURATION_SECS: i64 = 1;

/// Maximum allowed duration for intervals and relative delays (366 days).
pub const MAX_DURATION_SECS: i64 = 366 * 86_400;

/// Maximum allowed half/total span of a calendar window modifier (24 hours).
pub const MAX_CALENDAR_WINDOW_SECS: i64 = 24 * 3_600;

/// Maximum number of years searched forward when evaluating calendar recurrences.
pub(crate) const MAX_SEARCH_YEARS: i16 = 8;

/// A parsed, validated fuzzy schedule expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleExpr {
    raw: String,
    spec: ScheduleSpec,
    timezone: Option<String>,
}

/// Normalized AST of a parsed schedule expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleSpec {
    /// Extended 5-field crontab expression with optional trailing window modifier.
    Cron {
        cron: CronExpr,
        window: WindowModifier,
    },
    /// `@hourly` shorthand macro.
    Hourly(MinuteWindowSpec),
    /// `@daily`, `@weekdays`, `@weekends` shorthand macro.
    Daily {
        days: DayFilter,
        time: TimeOfDaySpec,
    },
    /// `@weekly` shorthand macro.
    Weekly {
        /// `None` means the entire week (`Mon 00:00:00..Sun 23:59:59`).
        weekdays: Option<Vec<u8>>,
        time: TimeOfDaySpec,
    },
    /// `@monthly` shorthand macro.
    Monthly {
        /// `None` means the entire month (`day 1 00:00:00..last day 23:59:59`).
        days: Option<Vec<MonthDaySelector>>,
        time: TimeOfDaySpec,
    },
    /// `@every` recurring interval with optional fuzzy bounds.
    Every(IntervalWindow),
    /// `@in` relative one-shot window resolved against the evaluation reference instant.
    In(IntervalWindow),
    /// `@at` absolute one-shot window.
    At(AtSpec),
}

/// Day-of-week filter for `@daily`, `@weekdays`, and `@weekends`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DayFilter {
    EveryDay,
    Weekdays,
    Weekends,
}

/// Day-of-month selector for `@monthly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonthDaySelector {
    /// Calendar day `1..=31`.
    Day(u8),
    /// Last day of the month (`L`).
    Last,
}

/// Hour and minute on a 24-hour wall clock (`00:00..=23:59`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClockTime {
    pub hour: u8,
    pub minute: u8,
}

impl ClockTime {
    pub fn total_minutes(self) -> u16 {
        u16::from(self.hour) * 60 + u16::from(self.minute)
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// Minute selection within an hour for `@hourly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MinuteWindowSpec {
    /// Bare `@hourly` (`:00:00..:59:59`).
    FullHour,
    /// Explicit minute range (`:15..:45`), inclusive of end minute's 00 second.
    Range { start_minute: u8, end_minute: u8 },
    /// Anchor minute with optional continuous window modifier (`:30 ~10m`, `:00 +15m`).
    Point { minute: u8, window: WindowModifier },
}

/// Time-of-day selection for `@daily`, `@weekdays`, `@weekends`, `@weekly`, `@monthly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeOfDaySpec {
    /// Full matching day (`00:00:00..23:59:59`).
    FullDay,
    /// Explicit wall-clock range (`09:00..11:00`, or overnight `22:00..02:00` when `start > end`).
    Range { start: ClockTime, end: ClockTime },
    /// Anchor wall-clock time with optional window modifier (`09:30 ~30m`, `09:00 +2h`).
    Point {
        time: ClockTime,
        window: WindowModifier,
    },
}

/// Continuous window tolerance relative to a reference anchor timestamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowModifier {
    /// Non-negative seconds allowed before the anchor (`~d` or `-d1+d2`).
    pub before_secs: i64,
    /// Non-negative seconds allowed after the anchor (`~d`, `+d`, or `-d1+d2`).
    pub after_secs: i64,
}

impl WindowModifier {
    pub const EXACT: Self = Self {
        before_secs: 0,
        after_secs: 0,
    };

    pub fn is_exact(self) -> bool {
        self.before_secs == 0 && self.after_secs == 0
    }

    pub fn total_secs(self) -> i64 {
        self.before_secs + self.after_secs
    }
}

/// Positive duration window (`min_secs <= anchor_secs <= max_secs`), used by `@every` and `@in`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntervalWindow {
    pub min_secs: i64,
    pub anchor_secs: i64,
    pub max_secs: i64,
}

impl IntervalWindow {
    pub fn is_exact(self) -> bool {
        self.min_secs == self.max_secs
    }
}

/// Target specification for `@at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtSpec {
    /// Wall-clock calendar date interpreted in the schedule timezone (`@at 2026-12-23` or `@at 2026-12-23 09:00..12:00`).
    CivilDate { date: Date, time: TimeOfDaySpec },
    /// Wall-clock civil date and time interpreted in the schedule timezone (`@at 2026-12-23T09:00 +2h`).
    CivilDateTime {
        date: Date,
        hour: u8,
        minute: u8,
        second: u8,
        window: WindowModifier,
    },
    /// Fixed UTC/offset instant (`@at 2026-12-23T09:00:00Z +2h` or `@at 2026-12-23T09:00+08:00 ~30m`).
    Instant {
        timestamp: Timestamp,
        window: WindowModifier,
    },
}

/// Evaluation options supplied by the caller when computing next windows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvalOptions<'a> {
    /// Optional IANA timezone override (e.g. `"Asia/Shanghai"`).
    /// Must not conflict with an explicit `tz=...` in the expression or an offset in `@at`.
    pub timezone: Option<&'a str>,
    /// Deterministic hash seed (e.g. `schedule_id`) required when evaluating cron expressions
    /// containing Jenkins `H` hash specifiers.
    pub hash_seed: Option<&'a str>,
}

/// Concrete evaluated firing window `[start, end]` with a reference `anchor` inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduleWindow {
    pub start: Timestamp,
    pub anchor: Timestamp,
    pub end: Timestamp,
}

impl ScheduleWindow {
    /// Total duration of the window (`end - start`).
    pub fn duration(self) -> SignedDuration {
        self.end.duration_since(self.start)
    }

    /// Returns `true` when the window represents an exact single instant (`start == end`).
    pub fn is_exact(self) -> bool {
        self.start == self.end
    }

    /// Returns `true` if `ts` falls inside `[start, end]` inclusively.
    pub fn contains(self, ts: Timestamp) -> bool {
        self.start <= ts && ts <= self.end
    }

    /// Returns the remaining active portion `[max(start, now), end]`, or `None` if `now > end`.
    pub fn remaining_from(self, now: Timestamp) -> Option<Self> {
        if now > self.end {
            return None;
        }
        let start = self.start.max(now);
        let anchor = self.anchor.clamp(start, self.end);
        Some(Self {
            start,
            anchor,
            end: self.end,
        })
    }

    /// Deterministically selects a fire timestamp within `[start, end]` using FNV-1a over `seed` and `salt`.
    pub fn pick_stable(self, seed: &str, salt: u64) -> Timestamp {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in seed.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for byte in salt.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.pick_with_u64(hash)
    }

    /// Selects a fire timestamp within `[start, end]` at second granularity from a uniform `u64`.
    pub fn pick_with_u64(self, value: u64) -> Timestamp {
        let span_secs = self.end.as_second().saturating_sub(self.start.as_second());
        if span_secs <= 0 {
            return self.start;
        }
        let span_u64 = u64::try_from(span_secs).unwrap_or(0);
        let offset = span_u64
            .checked_add(1)
            .map_or(value % span_u64, |modulus| value % modulus);
        self.start
            .checked_add(SignedDuration::from_secs(
                i64::try_from(offset).unwrap_or(span_secs),
            ))
            .unwrap_or(self.end)
    }
}

/// Errors returned when parsing or evaluating a [`ScheduleExpr`].
#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
pub enum ScheduleExprError {
    #[snafu(display("schedule expression cannot be empty"))]
    Empty,

    #[snafu(display("schedule expression exceeds maximum length of {max} bytes (got {actual})"))]
    TooLong { actual: usize, max: usize },

    #[snafu(display("invalid schedule expression syntax near `{token}`: {reason}"))]
    InvalidSyntax { token: String, reason: String },

    #[snafu(display("invalid cron {field} field `{token}`: {reason}"))]
    InvalidCronField {
        field: &'static str,
        token: String,
        reason: String,
    },

    #[snafu(display("ambiguous or unsupported fuzzy combination: {reason}"))]
    ConflictingFuzzyModifiers { reason: String },

    #[snafu(display("invalid duration `{token}`: {reason}"))]
    InvalidDuration { token: String, reason: String },

    #[snafu(display("invalid time or date `{token}`: {reason}"))]
    InvalidDateTime { token: String, reason: String },

    #[snafu(display("invalid IANA timezone `{timezone}`: {source}"))]
    InvalidTimezone {
        timezone: String,
        source: jiff::Error,
    },

    #[snafu(display(
        "conflicting timezones: expression specifies `{expr_tz}` but options specify `{option_tz}`"
    ))]
    ConflictingTimezone { expr_tz: String, option_tz: String },

    #[snafu(display("schedule expression matches no valid calendar dates: {reason}"))]
    ImpossibleDate { reason: String },

    #[snafu(display(
        "cron expression uses deterministic `H` hash specifier and requires `EvalOptions::hash_seed`"
    ))]
    MissingHashSeed,

    #[snafu(display("timestamp arithmetic failed while {operation}: {source}"))]
    TimestampRange {
        operation: &'static str,
        source: jiff::Error,
    },

    #[snafu(display("calendar year overflow while evaluating schedule"))]
    YearOverflow,
}

impl ScheduleExpr {
    /// Parses and strictly validates a fuzzy schedule expression string.
    pub fn parse(input: &str) -> Result<Self, ScheduleExprError> {
        parser::parse_expr(input)
    }

    /// Returns the original trimmed expression text.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Returns the normalized parsed AST.
    pub fn spec(&self) -> &ScheduleSpec {
        &self.spec
    }

    /// Returns the explicit `tz=...` timezone embedded in the expression, if any.
    pub fn timezone(&self) -> Option<&str> {
        self.timezone.as_deref()
    }

    /// Returns `true` for one-shot schedules (`@in` and `@at`).
    pub fn is_one_shot(&self) -> bool {
        matches!(self.spec, ScheduleSpec::In(_) | ScheduleSpec::At(_))
    }

    /// Returns `true` if the expression defines a non-zero window or fuzzy scatter (`H` / `~`).
    pub fn is_fuzzy(&self) -> bool {
        match &self.spec {
            ScheduleSpec::Cron { cron, window } => {
                !window.is_exact() || cron.fuzzy_kind() != CronFuzzyKind::None
            }
            ScheduleSpec::Hourly(spec) => match spec {
                MinuteWindowSpec::FullHour => true,
                MinuteWindowSpec::Range {
                    start_minute,
                    end_minute,
                } => start_minute != end_minute,
                MinuteWindowSpec::Point { window, .. } => !window.is_exact(),
            },
            ScheduleSpec::Daily { time, .. } => time.is_fuzzy(),
            ScheduleSpec::Weekly { weekdays, time } => weekdays.is_none() || time.is_fuzzy(),
            ScheduleSpec::Monthly { days, time } => days.is_none() || time.is_fuzzy(),
            ScheduleSpec::Every(interval) | ScheduleSpec::In(interval) => !interval.is_exact(),
            ScheduleSpec::At(at) => match at {
                AtSpec::CivilDate { time, .. } => time.is_fuzzy(),
                AtSpec::CivilDateTime { window, .. } | AtSpec::Instant { window, .. } => {
                    !window.is_exact()
                }
            },
        }
    }

    /// Computes the earliest schedule window whose `end > after`.
    ///
    /// - For `@in`, `after` is treated as the creation/reference instant (`[after + min, after + max]`).
    /// - For `@every`, `after` is treated as the cadence anchor (`[after + min, after + max]`).
    /// - For `@at`, returns `Ok(None)` once `end <= after`.
    /// - For recurring calendar expressions, returns the earliest occurrence with `end > after`
    ///   (including an active in-progress window if `start <= after < end`).
    pub fn next_window(
        &self,
        after: Timestamp,
        options: &EvalOptions<'_>,
    ) -> Result<Option<ScheduleWindow>, ScheduleExprError> {
        eval::next_window(self, after, options)
    }

    /// Computes up to `count` consecutive upcoming schedule windows starting from `after`.
    ///
    /// One-shot expressions (`@in`, `@at`) yield at most one window.
    pub fn next_windows(
        &self,
        after: Timestamp,
        count: usize,
        options: &EvalOptions<'_>,
    ) -> Result<Vec<ScheduleWindow>, ScheduleExprError> {
        eval::next_windows(self, after, count, options)
    }

    pub(crate) fn resolve_timezone(
        &self,
        options: &EvalOptions<'_>,
    ) -> Result<TimeZone, ScheduleExprError> {
        let tz_name = match (self.timezone.as_deref(), options.timezone) {
            (Some(expr_tz), Some(option_tz)) => {
                if expr_tz != option_tz {
                    return ConflictingTimezoneSnafu {
                        expr_tz: expr_tz.to_owned(),
                        option_tz: option_tz.to_owned(),
                    }
                    .fail();
                }
                Some(expr_tz)
            }
            (Some(expr_tz), None) => Some(expr_tz),
            (None, Some(option_tz)) => Some(option_tz),
            (None, None) => None,
        };
        match tz_name {
            None => Ok(TimeZone::UTC),
            Some(name) if name.eq_ignore_ascii_case("utc") => Ok(TimeZone::UTC),
            Some(name) => TimeZone::get(name).with_context(|_| InvalidTimezoneSnafu {
                timezone: name.to_owned(),
            }),
        }
    }
}

impl TimeOfDaySpec {
    pub fn is_fuzzy(self) -> bool {
        match self {
            Self::FullDay => true,
            Self::Range { start, end } => start != end,
            Self::Point { window, .. } => !window.is_exact(),
        }
    }
}

impl FromStr for ScheduleExpr {
    type Err = ScheduleExprError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ScheduleExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

#[cfg(test)]
mod tests;
