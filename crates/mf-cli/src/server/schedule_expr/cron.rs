//! Extended 5-field crontab representation, parser, and calendar matching.

use super::{
    ConflictingFuzzyModifiersSnafu, ImpossibleDateSnafu, InvalidCronFieldSnafu, ScheduleExprError,
};
use jiff::civil::Date;
use snafu::{OptionExt, ensure};

/// Field identity in a 5-field cron expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CronFieldKind {
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

impl CronFieldKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::DayOfMonth => "day-of-month",
            Self::Month => "month",
            Self::DayOfWeek => "day-of-week",
        }
    }

    pub fn bounds(self) -> (u8, u8) {
        match self {
            Self::Minute => (0, 59),
            Self::Hour => (0, 23),
            Self::DayOfMonth => (1, 31),
            Self::Month => (1, 12),
            Self::DayOfWeek => (0, 6),
        }
    }
}

/// Kind of field-level fuzziness present in a [`CronExpr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CronFuzzyKind {
    /// No field-level `~` or `H`.
    None,
    /// Cronie/OpenBSD random range (`~`, `a~b`, `~b`, `a~`).
    RandomRange,
    /// Jenkins deterministic hash (`H`, `H/s`, `H(a-b)`, `H(a-b)/s`).
    DeterministicHash,
}

/// Cronie/OpenBSD inclusive random range (`min..=max`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CronRangeSpec {
    pub min: u8,
    pub max: u8,
}

/// Jenkins deterministic hash specification (`H`, `H/s`, `H(min-max)`, `H(min-max)/s`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CronHashSpec {
    pub min: u8,
    pub max: u8,
    pub step: Option<u8>,
}

impl CronHashSpec {
    /// Resolves this hash specifier into sorted matching field values for a given `seed`.
    pub fn resolve_values(self, seed: &str, field: CronFieldKind) -> Vec<u8> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in field.label().as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        for byte in seed.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }

        let span = u64::from(self.max - self.min) + 1;
        match self.step {
            None => {
                let offset = (hash % span) as u8;
                vec![self.min + offset]
            }
            Some(step) => {
                let step_u64 = u64::from(step);
                let phase_mod = step_u64.min(span);
                let start = self.min + (hash % phase_mod) as u8;
                let mut values = Vec::new();
                let mut current = start;
                while current <= self.max {
                    values.push(current);
                    match current.checked_add(step) {
                        Some(next) => current = next,
                        None => break,
                    }
                }
                values
            }
        }
    }
}

/// Value specification for minute, hour, and month fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronField {
    /// Exact bitmask of matched values (`bit i` corresponds to value `i`).
    Values { mask: u64, wildcard: bool },
    /// Cronie/OpenBSD random range (allowed only on minute/hour).
    RandomRange(CronRangeSpec),
    /// Jenkins deterministic hash specifier.
    Hash(CronHashSpec),
}

impl CronField {
    pub fn is_wildcard(&self) -> bool {
        matches!(self, Self::Values { wildcard: true, .. })
    }

    pub fn is_random_range(&self) -> bool {
        matches!(self, Self::RandomRange(_))
    }

    pub fn is_hash(&self) -> bool {
        matches!(self, Self::Hash(_))
    }

    /// Returns the bitmask of matching values, resolving `Hash` with `seed`.
    pub fn resolved_mask(&self, seed: Option<&str>, field: CronFieldKind) -> u64 {
        match self {
            Self::Values { mask, .. } => *mask,
            Self::RandomRange(range) => {
                let mut mask = 0u64;
                for v in range.min..=range.max {
                    mask |= 1u64 << v;
                }
                mask
            }
            Self::Hash(spec) => {
                let seed = seed.expect("hash seed checked prior to mask resolution");
                let mut mask = 0u64;
                for v in spec.resolve_values(seed, field) {
                    mask |= 1u64 << v;
                }
                mask
            }
        }
    }
}

/// Day-of-month field specification (supports `L`, `nW`, `H`, and standard lists/ranges/steps).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronDom {
    /// Standard bitmask (`bits 1..=31`) plus optional `L` (last day) and `W` (nearest weekday) days.
    Standard {
        mask: u64,
        wildcard: bool,
        last_day: bool,
        nearest_weekdays: Vec<u8>,
    },
    /// Jenkins deterministic hash (`H` defaults to `1..=28` so every month has a valid date).
    Hash(CronHashSpec),
}

impl CronDom {
    pub fn is_wildcard(&self) -> bool {
        matches!(
            self,
            Self::Standard {
                wildcard: true,
                last_day: false,
                nearest_weekdays,
                ..
            } if nearest_weekdays.is_empty()
        )
    }

    pub fn is_hash(&self) -> bool {
        matches!(self, Self::Hash(_))
    }

    pub fn matches_date(&self, date: Date, seed: Option<&str>) -> bool {
        let day = date.day() as u8;
        let dim = date.days_in_month() as u8;
        match self {
            Self::Standard {
                mask,
                last_day,
                nearest_weekdays,
                ..
            } => {
                if (*mask & (1u64 << day)) != 0 {
                    return true;
                }
                if *last_day && day == dim {
                    return true;
                }
                for &target in nearest_weekdays {
                    if target <= dim
                        && nearest_weekday_in_month(date.year(), date.month(), target) == day
                    {
                        return true;
                    }
                }
                false
            }
            Self::Hash(spec) => {
                let seed = seed.expect("hash seed checked prior to date matching");
                spec.resolve_values(seed, CronFieldKind::DayOfMonth)
                    .contains(&day)
            }
        }
    }
}

/// Day-of-week field specification (`0` = Sunday .. `6` = Saturday, supports `<dow>L`, `<dow>#<nth>`, `H`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronDow {
    Standard {
        mask: u64,
        wildcard: bool,
        /// Last occurrence of each listed weekday (`0..=6`) in the month (`5L` / `friL`).
        last_weekdays: Vec<u8>,
        /// Nth occurrence (`(dow 0..=6, nth 1..=5)`) of a weekday in the month (`mon#1`).
        nth_weekdays: Vec<(u8, u8)>,
    },
    Hash(CronHashSpec),
}

impl CronDow {
    pub fn is_wildcard(&self) -> bool {
        matches!(
            self,
            Self::Standard {
                wildcard: true,
                last_weekdays,
                nth_weekdays,
                ..
            } if last_weekdays.is_empty() && nth_weekdays.is_empty()
        )
    }

    pub fn is_hash(&self) -> bool {
        matches!(self, Self::Hash(_))
    }

    pub fn matches_date(&self, date: Date, seed: Option<&str>) -> bool {
        let dow = date.weekday().to_sunday_zero_offset() as u8;
        let day = date.day() as u8;
        let dim = date.days_in_month() as u8;
        match self {
            Self::Standard {
                mask,
                last_weekdays,
                nth_weekdays,
                ..
            } => {
                if (*mask & (1u64 << dow)) != 0 {
                    return true;
                }
                if last_weekdays.contains(&dow) && day + 7 > dim {
                    return true;
                }
                let nth = (day - 1) / 7 + 1;
                if nth_weekdays.contains(&(dow, nth)) {
                    return true;
                }
                false
            }
            Self::Hash(spec) => {
                let seed = seed.expect("hash seed checked prior to date matching");
                spec.resolve_values(seed, CronFieldKind::DayOfWeek)
                    .contains(&dow)
            }
        }
    }
}

/// Parsed 5-field extended cron expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExpr {
    pub minute: CronField,
    pub hour: CronField,
    pub dom: CronDom,
    pub month: CronField,
    pub dow: CronDow,
}

impl CronExpr {
    /// Parses 5 whitespace-separated cron fields and validates cross-field invariants.
    pub fn parse_fields(fields: [&str; 5]) -> Result<Self, ScheduleExprError> {
        let minute = parse_numeric_field(fields[0], CronFieldKind::Minute, true)?;
        let hour = parse_numeric_field(fields[1], CronFieldKind::Hour, true)?;
        let dom = parse_dom_field(fields[2])?;
        let month = parse_numeric_field(fields[3], CronFieldKind::Month, false)?;
        let dow = parse_dow_field(fields[4])?;

        let has_random = minute.is_random_range() || hour.is_random_range();
        let has_hash =
            minute.is_hash() || hour.is_hash() || dom.is_hash() || month.is_hash() || dow.is_hash();

        ensure!(
            !(has_random && has_hash),
            ConflictingFuzzyModifiersSnafu {
                reason: "cannot mix random range `~` and deterministic hash `H` in the same cron expression"
            }
        );

        // Disallow disjoint multi-hour random sub-minute windows such as `0~30 9~11 * * *`.
        if let CronField::RandomRange(_) = hour {
            match minute {
                CronField::RandomRange(m) if m.min == 0 && m.max == 59 => {}
                CronField::Values { wildcard: true, .. } => {}
                _ => {
                    return ConflictingFuzzyModifiersSnafu {
                        reason: "random hour range (`a~b` or `~`) requires minute to be `~` or `*` to form one contiguous window (use `@daily HH:MM..HH:MM` for custom cross-hour windows)",
                    }
                    .fail();
                }
            }
        }

        let expr = Self {
            minute,
            hour,
            dom,
            month,
            dow,
        };
        expr.validate_calendar_feasibility()?;
        Ok(expr)
    }

    pub fn fuzzy_kind(&self) -> CronFuzzyKind {
        if self.minute.is_random_range() || self.hour.is_random_range() {
            CronFuzzyKind::RandomRange
        } else if self.minute.is_hash()
            || self.hour.is_hash()
            || self.dom.is_hash()
            || self.month.is_hash()
            || self.dow.is_hash()
        {
            CronFuzzyKind::DeterministicHash
        } else {
            CronFuzzyKind::None
        }
    }

    /// Standard Vixie cron date match (OR when both DOM and DOW are restricted).
    pub fn matches_date(&self, date: Date, seed: Option<&str>) -> bool {
        let month = date.month() as u8;
        let month_mask = self.month.resolved_mask(seed, CronFieldKind::Month);
        if (month_mask & (1u64 << month)) == 0 {
            return false;
        }
        let dom_wild = self.dom.is_wildcard();
        let dow_wild = self.dow.is_wildcard();
        match (dom_wild, dow_wild) {
            (true, true) => true,
            (false, true) => self.dom.matches_date(date, seed),
            (true, false) => self.dow.matches_date(date, seed),
            (false, false) => {
                self.dom.matches_date(date, seed) || self.dow.matches_date(date, seed)
            }
        }
    }

    /// Rejects statically impossible month/day combinations such as Feb 30/31 or Apr 31.
    fn validate_calendar_feasibility(&self) -> Result<(), ScheduleExprError> {
        // Only check when DOW is wildcard (otherwise DOW alone can match valid dates under OR semantics)
        // and month/dom are concrete standard masks.
        if !self.dow.is_wildcard() {
            return Ok(());
        }
        let month_mask = match &self.month {
            CronField::Values { mask, .. } => *mask,
            CronField::Hash(_) | CronField::RandomRange(_) => return Ok(()),
        };
        let (dom_mask, last_day, nearest_weekdays) = match &self.dom {
            CronDom::Standard {
                mask,
                last_day,
                nearest_weekdays,
                ..
            } => (*mask, *last_day, nearest_weekdays),
            CronDom::Hash(_) => return Ok(()),
        };
        if last_day {
            return Ok(());
        }
        // Check if at least one selected month can ever satisfy any selected day (including leap Feb 29).
        const MAX_DAYS_PER_MONTH: [u8; 13] = [0, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        for month in 1u8..=12 {
            if (month_mask & (1u64 << month)) == 0 {
                continue;
            }
            let max_day = MAX_DAYS_PER_MONTH[usize::from(month)];
            for day in 1u8..=max_day {
                if (dom_mask & (1u64 << day)) != 0 || nearest_weekdays.contains(&day) {
                    return Ok(());
                }
            }
        }
        ImpossibleDateSnafu {
            reason: "selected day-of-month does not exist in any selected month",
        }
        .fail()
    }
}

fn nearest_weekday_in_month(year: i16, month: i8, target_day: u8) -> u8 {
    let date = Date::new(year, month, target_day as i8).expect("valid calendar date");
    let dow = date.weekday().to_sunday_zero_offset();
    let dim = date.days_in_month() as u8;
    match dow {
        // Saturday -> Friday, unless 1st of month -> Monday (3rd)
        6 => {
            if target_day == 1 {
                3
            } else {
                target_day - 1
            }
        }
        // Sunday -> Monday, unless last day of month -> Friday (dim - 2)
        0 => {
            if target_day == dim {
                dim - 2
            } else {
                target_day + 1
            }
        }
        _ => target_day,
    }
}

fn parse_numeric_field(
    raw: &str,
    kind: CronFieldKind,
    allow_random_range: bool,
) -> Result<CronField, ScheduleExprError> {
    let (min, max) = kind.bounds();
    if raw == "*" {
        let mut mask = 0u64;
        for v in min..=max {
            mask |= 1u64 << v;
        }
        return Ok(CronField::Values {
            mask,
            wildcard: true,
        });
    }

    if raw.contains('~') {
        ensure!(
            allow_random_range,
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "random range `~` is only allowed on minute and hour fields",
            }
        );
        ensure!(
            !raw.contains(',') && !raw.contains('/') && !raw.contains('-'),
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "random range `~` cannot be combined with `,`, `/`, or `-`",
            }
        );
        let range = parse_random_range(raw, kind, min, max)?;
        return Ok(CronField::RandomRange(range));
    }

    if raw.starts_with('H') || raw.starts_with('h') {
        let spec = parse_hash_spec(raw, kind, min, max)?;
        return Ok(CronField::Hash(spec));
    }

    let mut mask = 0u64;
    for part in raw.split(',') {
        ensure!(
            !part.is_empty(),
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "empty list entry",
            }
        );
        ensure!(
            !part.contains('~') && !part.starts_with('H') && !part.starts_with('h'),
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "`~` and `H` cannot be mixed into comma-separated lists",
            }
        );
        mask |= parse_standard_item(part, kind, min, max)?;
    }

    Ok(CronField::Values {
        mask,
        wildcard: false,
    })
}

fn parse_dom_field(raw: &str) -> Result<CronDom, ScheduleExprError> {
    let kind = CronFieldKind::DayOfMonth;
    if raw == "*" || raw == "?" {
        let mut mask = 0u64;
        for v in 1u8..=31 {
            mask |= 1u64 << v;
        }
        return Ok(CronDom::Standard {
            mask,
            wildcard: true,
            last_day: false,
            nearest_weekdays: Vec::new(),
        });
    }
    if raw.contains('~') {
        return InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: "random range `~` is only allowed on minute and hour fields",
        }
        .fail();
    }
    if raw.starts_with('H') || raw.starts_with('h') {
        // Following Jenkins convention, bare `H` on day-of-month picks within 1..=28 so every month matches.
        let spec = parse_hash_spec_with_default(raw, kind, 1, 31, 1, 28)?;
        return Ok(CronDom::Hash(spec));
    }

    let mut mask = 0u64;
    let mut last_day = false;
    let mut nearest_weekdays = Vec::new();
    for part in raw.split(',') {
        ensure!(
            !part.is_empty(),
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "empty list entry",
            }
        );
        if part.eq_ignore_ascii_case("L") {
            last_day = true;
            continue;
        }
        if let Some(day_str) = part.strip_suffix('W').or_else(|| part.strip_suffix('w')) {
            let day = parse_u8_value(day_str, kind, 1, 31)?;
            if !nearest_weekdays.contains(&day) {
                nearest_weekdays.push(day);
            }
            continue;
        }
        mask |= parse_standard_item(part, kind, 1, 31)?;
    }

    Ok(CronDom::Standard {
        mask,
        wildcard: false,
        last_day,
        nearest_weekdays,
    })
}

fn parse_dow_field(raw: &str) -> Result<CronDow, ScheduleExprError> {
    let kind = CronFieldKind::DayOfWeek;
    if raw == "*" || raw == "?" {
        let mut mask = 0u64;
        for v in 0u8..=6 {
            mask |= 1u64 << v;
        }
        return Ok(CronDow::Standard {
            mask,
            wildcard: true,
            last_weekdays: Vec::new(),
            nth_weekdays: Vec::new(),
        });
    }
    if raw.contains('~') {
        return InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: "random range `~` is only allowed on minute and hour fields",
        }
        .fail();
    }
    if raw.starts_with('H') || raw.starts_with('h') {
        let spec = parse_hash_spec(raw, kind, 0, 6)?;
        return Ok(CronDow::Hash(spec));
    }

    let mut mask = 0u64;
    let mut last_weekdays = Vec::new();
    let mut nth_weekdays = Vec::new();
    for part in raw.split(',') {
        ensure!(
            !part.is_empty(),
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "empty list entry",
            }
        );
        if let Some((dow_str, nth_str)) = part.split_once('#') {
            let dow = parse_dow_atom(dow_str, raw)?;
            let nth = parse_u8_value(nth_str, kind, 1, 5)?;
            if !nth_weekdays.contains(&(dow, nth)) {
                nth_weekdays.push((dow, nth));
            }
            continue;
        }
        if let Some(dow_str) = part.strip_suffix('L').or_else(|| part.strip_suffix('l'))
            && !dow_str.is_empty()
        {
            let dow = parse_dow_atom(dow_str, raw)?;
            if !last_weekdays.contains(&dow) {
                last_weekdays.push(dow);
            }
            continue;
        }
        mask |= parse_standard_item(part, kind, 0, 6)?;
    }

    Ok(CronDow::Standard {
        mask,
        wildcard: false,
        last_weekdays,
        nth_weekdays,
    })
}

fn parse_random_range(
    raw: &str,
    kind: CronFieldKind,
    field_min: u8,
    field_max: u8,
) -> Result<CronRangeSpec, ScheduleExprError> {
    let mut parts = raw.split('~');
    let left = parts.next().unwrap_or("");
    let right = parts.next().unwrap_or("");
    ensure!(
        parts.next().is_none(),
        InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: "multiple `~` operators in one field",
        }
    );
    let min = if left.is_empty() {
        field_min
    } else {
        parse_u8_value(left, kind, field_min, field_max)?
    };
    let max = if right.is_empty() {
        field_max
    } else {
        parse_u8_value(right, kind, field_min, field_max)?
    };
    ensure!(
        min <= max,
        InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: format!("range start {min} exceeds end {max}"),
        }
    );
    Ok(CronRangeSpec { min, max })
}

fn parse_hash_spec(
    raw: &str,
    kind: CronFieldKind,
    field_min: u8,
    field_max: u8,
) -> Result<CronHashSpec, ScheduleExprError> {
    parse_hash_spec_with_default(raw, kind, field_min, field_max, field_min, field_max)
}

fn parse_hash_spec_with_default(
    raw: &str,
    kind: CronFieldKind,
    field_min: u8,
    field_max: u8,
    default_min: u8,
    default_max: u8,
) -> Result<CronHashSpec, ScheduleExprError> {
    let (base, step_opt) = match raw.split_once('/') {
        Some((b, s)) => (b, Some(s)),
        None => (raw, None),
    };
    let step = match step_opt {
        Some(s) => {
            let max_step = field_max - field_min + 1;
            let parsed = parse_u8_value(s, kind, 1, max_step)?;
            Some(parsed)
        }
        None => None,
    };

    let (min, max) = if base.eq_ignore_ascii_case("H") {
        (default_min, default_max)
    } else if (base.starts_with("H(") || base.starts_with("h(")) && base.ends_with(')') {
        let inner = &base[2..base.len() - 1];
        let Some((lo_str, hi_str)) = inner.split_once('-') else {
            return InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: "expected `H(min-max)` range syntax",
            }
            .fail();
        };
        let lo = parse_field_atom(lo_str, kind, field_min, field_max, raw)?;
        let hi = parse_field_atom(hi_str, kind, field_min, field_max, raw)?;
        ensure!(
            lo <= hi,
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: raw.to_owned(),
                reason: format!("hash range start {lo} exceeds end {hi}"),
            }
        );
        (lo, hi)
    } else {
        return InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: "expected `H`, `H/step`, `H(min-max)`, or `H(min-max)/step`",
        }
        .fail();
    };

    Ok(CronHashSpec { min, max, step })
}

fn parse_standard_item(
    part: &str,
    kind: CronFieldKind,
    field_min: u8,
    field_max: u8,
) -> Result<u64, ScheduleExprError> {
    let (range_part, step) = match part.split_once('/') {
        Some((r, s)) => {
            let max_step = field_max - field_min + 1;
            let step = parse_u8_value(s, kind, 1, max_step)?;
            (r, step)
        }
        None => (part, 1),
    };

    let (start, end) = if range_part == "*" {
        (field_min, field_max)
    } else if let Some((lo_str, hi_str)) = range_part.split_once('-') {
        let lo = parse_field_atom(lo_str, kind, field_min, field_max, part)?;
        let hi = parse_field_atom_end(hi_str, kind, field_min, field_max, part)?;
        ensure!(
            lo <= hi,
            InvalidCronFieldSnafu {
                field: kind.label(),
                token: part.to_owned(),
                reason: format!("range start {lo} exceeds end {hi}"),
            }
        );
        (lo, hi)
    } else {
        let single = parse_field_atom(range_part, kind, field_min, field_max, part)?;
        if part.contains('/') {
            // `5/15` means starting at 5 through field_max every 15.
            (single, field_max)
        } else {
            (single, single)
        }
    };

    let mut mask = 0u64;
    let mut current = start;
    while current <= end {
        let normalized = if kind == CronFieldKind::DayOfWeek && current == 7 {
            0
        } else {
            current
        };
        mask |= 1u64 << normalized;
        match current.checked_add(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(mask)
}

fn parse_field_atom(
    atom: &str,
    kind: CronFieldKind,
    min: u8,
    max: u8,
    full_token: &str,
) -> Result<u8, ScheduleExprError> {
    match kind {
        CronFieldKind::Month => parse_month_atom(atom, full_token),
        CronFieldKind::DayOfWeek => parse_dow_atom(atom, full_token),
        _ => parse_u8_value(atom, kind, min, max),
    }
}

fn parse_field_atom_end(
    atom: &str,
    kind: CronFieldKind,
    min: u8,
    max: u8,
    full_token: &str,
) -> Result<u8, ScheduleExprError> {
    if kind == CronFieldKind::DayOfWeek {
        // Allow `5-7` or `fri-sun` (ending on Sunday = 7) as an inclusive range end.
        if atom == "7" || atom.eq_ignore_ascii_case("sun") || atom.eq_ignore_ascii_case("sunday") {
            return Ok(7);
        }
        return parse_dow_atom(atom, full_token);
    }
    parse_field_atom(atom, kind, min, max, full_token)
}

fn parse_month_atom(atom: &str, full_token: &str) -> Result<u8, ScheduleExprError> {
    let lower = atom.to_ascii_lowercase();
    let named = match lower.as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    };
    if let Some(m) = named {
        return Ok(m);
    }
    parse_u8_value(atom, CronFieldKind::Month, 1, 12)
        .ok()
        .with_context(|| InvalidCronFieldSnafu {
            field: CronFieldKind::Month.label(),
            token: full_token.to_owned(),
            reason: format!("expected 1-12 or jan-dec, got `{atom}`"),
        })
}

pub(crate) fn parse_dow_atom(atom: &str, full_token: &str) -> Result<u8, ScheduleExprError> {
    let lower = atom.to_ascii_lowercase();
    let named = match lower.as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    };
    if let Some(d) = named {
        return Ok(d);
    }
    if let Ok(v) = atom.parse::<u8>() {
        if v <= 6 {
            return Ok(v);
        }
        if v == 7 {
            return Ok(0);
        }
    }
    InvalidCronFieldSnafu {
        field: CronFieldKind::DayOfWeek.label(),
        token: full_token.to_owned(),
        reason: format!("expected 0-7 or sun-sat, got `{atom}`"),
    }
    .fail()
}

fn parse_u8_value(
    raw: &str,
    kind: CronFieldKind,
    min: u8,
    max: u8,
) -> Result<u8, ScheduleExprError> {
    ensure!(
        !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()),
        InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: format!("expected integer in {min}..={max}"),
        }
    );
    let val = raw
        .parse::<u8>()
        .ok()
        .with_context(|| InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: format!("integer out of range {min}..={max}"),
        })?;
    ensure!(
        (min..=max).contains(&val),
        InvalidCronFieldSnafu {
            field: kind.label(),
            token: raw.to_owned(),
            reason: format!("value {val} is outside allowed range {min}..={max}"),
        }
    );
    Ok(val)
}
