use super::*;

fn ts(iso: &str) -> Timestamp {
    iso.parse().expect("valid test timestamp")
}

fn eval_utc(expr: &str, after: &str) -> ScheduleWindow {
    ScheduleExpr::parse(expr)
        .unwrap_or_else(|e| panic!("failed to parse `{expr}`: {e}"))
        .next_window(ts(after), &EvalOptions::default())
        .unwrap_or_else(|e| panic!("failed to evaluate `{expr}`: {e}"))
        .unwrap_or_else(|| panic!("expected window for `{expr}`"))
}

#[test]
fn parses_and_evaluates_standard_and_extended_cron() {
    // Standard exact cron.
    let expr = ScheduleExpr::parse("30 9 * * 1-5").unwrap();
    assert!(!expr.is_one_shot());
    assert!(!expr.is_fuzzy());
    assert_eq!(expr.raw(), "30 9 * * 1-5");
    assert_eq!(expr.to_string(), "30 9 * * 1-5");
    assert_eq!(expr.timezone(), None);

    // 2026-12-22 is Tuesday.
    let w = expr
        .next_window(ts("2026-12-22T09:00:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(w.start, ts("2026-12-22T09:30:00Z"));
    assert_eq!(w.anchor, w.start);
    assert_eq!(w.end, w.start);
    assert!(w.is_exact());
    assert_eq!(w.duration(), SignedDuration::ZERO);

    // Exact match at boundary advances to the next occurrence (Wednesday).
    let w2 = expr
        .next_window(ts("2026-12-22T09:30:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(w2.start, ts("2026-12-23T09:30:00Z"));

    // Named months, steps, Sunday as 0 and 7, fri-sun range.
    let w = eval_utc("5/15 8-10/2 1,15 jan,dec *", "2026-12-01T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-01T08:05:00Z"));

    let w = eval_utc("0 12 * * fri-sun", "2026-12-25T13:00:00Z"); // Fri Dec 25 -> Sat Dec 26
    assert_eq!(w.start, ts("2026-12-26T12:00:00Z"));

    let w = eval_utc("0 12 * * 7", "2026-12-26T13:00:00Z"); // Sun Dec 27
    assert_eq!(w.start, ts("2026-12-27T12:00:00Z"));

    // Last day of month `L` across non-leap Feb 2027 (28) and leap Feb 2028 (29).
    let w = eval_utc("0 9 L 2 *", "2027-02-01T00:00:00Z");
    assert_eq!(w.start, ts("2027-02-28T09:00:00Z"));
    let w = eval_utc("0 9 L 2 *", "2028-02-01T00:00:00Z");
    assert_eq!(w.start, ts("2028-02-29T09:00:00Z"));

    // Leap day Feb 29 (searches forward up to 8 years).
    let w = eval_utc("0 9 29 2 *", "2025-01-01T00:00:00Z");
    assert_eq!(w.start, ts("2028-02-29T09:00:00Z"));

    // Nearest weekday `W`:
    // 2026-08-01 is Saturday -> 1W shifts forward to Monday 2026-08-03.
    let w = eval_utc("0 9 1W 8 *", "2026-08-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-08-03T09:00:00Z"));
    // 2026-05-31 is Sunday -> 31W shifts back to Friday 2026-05-29.
    let w = eval_utc("0 9 31W 5 *", "2026-05-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-05-29T09:00:00Z"));
    // 2026-12-19 is Saturday -> 19W shifts back to Friday 2026-12-18.
    let w = eval_utc("0 9 19W 12 *", "2026-12-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-18T09:00:00Z"));
    // 2026-12-20 is Sunday -> 20W shifts forward to Monday 2026-12-21.
    let w = eval_utc("0 9 20W 12 *", "2026-12-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-21T09:00:00Z"));

    // Nth weekday `#` and last weekday `<dow>L`.
    // 2026-12-07 is first Monday of Dec 2026.
    let w = eval_utc("0 9 * 12 mon#1", "2026-12-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-07T09:00:00Z"));
    // 2026-12-25 is last Friday of Dec 2026.
    let w = eval_utc("0 9 * 12 friL", "2026-12-01T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-25T09:00:00Z"));

    // Vixie DOM OR DOW semantics when both restricted.
    // 2026-12-14 is Monday; 2026-12-15 is Tuesday (15th). Both match!
    let expr = ScheduleExpr::parse("0 9 15 12 mon").unwrap();
    let wins = expr
        .next_windows(ts("2026-12-13T00:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2026-12-14T09:00:00Z"));
    assert_eq!(wins[1].start, ts("2026-12-15T09:00:00Z"));
}

#[test]
fn evaluates_cron_with_trailing_window_modifiers_including_midnight_wrap() {
    // Symmetric `~30m` and Unicode `±30m`.
    let e1 = ScheduleExpr::parse("30 9 * * 1-5 ~30m").unwrap();
    let e2 = ScheduleExpr::parse("30 9 * * 1-5 ±30m").unwrap();
    assert!(e1.is_fuzzy());
    assert_eq!(e1.spec(), e2.spec());

    let w = e1
        .next_window(ts("2026-12-22T08:00:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T09:30:00Z"));
    assert_eq!(w.end, ts("2026-12-22T10:00:00Z"));

    // Forward-only `+2h`.
    let w = eval_utc("0 9 * * 1-5 +2h", "2026-12-22T09:30:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T11:00:00Z"));

    // Asymmetric `-10m+30m`.
    let w = eval_utc("0 9 * * * -10m+30m", "2026-12-22T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T08:50:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:30:00Z"));

    // Midnight wrap-around: `0 0 * * * ~15m` queried at 23:50 catches the active midnight window.
    let w = eval_utc("0 0 * * * ~15m", "2026-12-22T23:50:00Z");
    assert_eq!(w.start, ts("2026-12-22T23:45:00Z"));
    assert_eq!(w.anchor, ts("2026-12-23T00:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T00:15:00Z"));
}

#[test]
fn evaluates_cronie_random_ranges_and_jenkins_hash() {
    // Cronie minute random range.
    let w = eval_utc("0~30 9 * * 1-5", "2026-12-22T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:30:00Z"));

    // Open-ended `~15` and `45~` and full `~`.
    let w = eval_utc("~15 9 * * *", "2026-12-22T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:15:00Z"));

    let w = eval_utc("45~ 9 * * *", "2026-12-22T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:45:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:59:00Z"));

    let w = eval_utc("~ 9 * * *", "2026-12-22T08:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:59:59Z"));

    // Contiguous multi-hour random range `~ 9~11 * * *` and `* 9~11 * * *`.
    for expr in ["~ 9~11 * * *", "* 9~11 * * *"] {
        let w = eval_utc(expr, "2026-12-22T08:00:00Z");
        assert_eq!(w.start, ts("2026-12-22T09:00:00Z"));
        assert_eq!(w.end, ts("2026-12-22T11:59:59Z"));
    }

    // Jenkins `H` requires a hash seed.
    let h_expr = ScheduleExpr::parse("H/15 H(9-11) * * 1-5").unwrap();
    assert!(h_expr.is_fuzzy());
    let err = h_expr
        .next_window(ts("2026-12-22T00:00:00Z"), &EvalOptions::default())
        .unwrap_err();
    assert!(matches!(err, ScheduleExprError::MissingHashSeed));

    let opts_a = EvalOptions {
        timezone: None,
        hash_seed: Some("job-alpha"),
    };
    let opts_b = EvalOptions {
        timezone: None,
        hash_seed: Some("job-beta"),
    };
    let wins_a1 = h_expr
        .next_windows(ts("2026-12-22T00:00:00Z"), 4, &opts_a)
        .unwrap();
    let wins_a2 = h_expr
        .next_windows(ts("2026-12-22T00:00:00Z"), 4, &opts_a)
        .unwrap();
    let wins_b = h_expr
        .next_windows(ts("2026-12-22T00:00:00Z"), 4, &opts_b)
        .unwrap();
    // Deterministic for the same seed and exact 15m spacing within the hashed hour.
    assert_eq!(wins_a1, wins_a2);
    assert_eq!(wins_a1.len(), 4);
    assert_eq!(
        wins_a1[1].start.duration_since(wins_a1[0].start),
        SignedDuration::from_secs(15 * 60)
    );
    assert_ne!(wins_a1[0], wins_b[0]);

    // Bare `H` on DOM stays within 1..=28.
    let h_dom = ScheduleExpr::parse("H H H H H").unwrap();
    let w = h_dom
        .next_window(ts("2026-01-01T00:00:00Z"), &opts_a)
        .unwrap()
        .unwrap();
    let z = w.start.to_zoned(TimeZone::UTC);
    assert!((1..=28).contains(&z.date().day()));
}

#[test]
fn evaluates_shorthand_calendar_macros() {
    // Bare `@hourly` -> full hour `:00:00..:59:59`.
    let e = ScheduleExpr::parse("@hourly").unwrap();
    assert!(e.is_fuzzy());
    let wins = e
        .next_windows(ts("2026-12-22T09:15:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2026-12-22T09:00:00Z"));
    assert_eq!(wins[0].end, ts("2026-12-22T09:59:59Z"));
    assert_eq!(wins[1].start, ts("2026-12-22T10:00:00Z"));
    assert_eq!(wins[1].end, ts("2026-12-22T10:59:59Z"));

    // `@hourly :15..:45` and `@hourly :30 ~10m` and exact `@hourly :15`.
    let w = eval_utc("@hourly :15..:45", "2026-12-22T09:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:15:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:45:00Z"));

    let w = eval_utc("@hourly :30 ~10m", "2026-12-22T09:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T09:20:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T09:30:00Z"));
    assert_eq!(w.end, ts("2026-12-22T09:40:00Z"));

    let exact_h = ScheduleExpr::parse("@hourly :15").unwrap();
    assert!(!exact_h.is_fuzzy());
    assert_eq!(
        exact_h
            .next_window(ts("2026-12-22T09:15:00Z"), &EvalOptions::default())
            .unwrap()
            .unwrap()
            .start,
        ts("2026-12-22T10:15:00Z")
    );

    // Bare `@daily` -> full day `00:00:00..23:59:59`.
    let w = eval_utc("@daily", "2026-12-22T12:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T00:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T23:59:59Z"));

    // `@daily` overnight window `22:00..02:00` catches active window at `01:00`!
    let w = eval_utc("@daily 22:00..02:00", "2026-12-23T01:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T22:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T02:00:00Z"));

    // `@weekdays` skips Sat/Sun; `@weekends` hits Sat/Sun.
    // 2026-12-25 is Friday; 2026-12-26 is Saturday; 2026-12-28 is Monday.
    let w = eval_utc("@weekdays 09:00..11:00", "2026-12-25T12:00:00Z");
    assert_eq!(w.start, ts("2026-12-28T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-28T11:00:00Z"));

    let w = eval_utc("@weekends 10:00 +2h", "2026-12-25T12:00:00Z");
    assert_eq!(w.start, ts("2026-12-26T10:00:00Z"));
    assert_eq!(w.end, ts("2026-12-26T12:00:00Z"));

    // Bare `@weekly` -> full ISO week Mon 00:00:00 .. Sun 23:59:59.
    // 2026-12-22 is Tuesday; week is Mon Dec 21 .. Sun Dec 27.
    let e = ScheduleExpr::parse("@weekly").unwrap();
    assert!(e.is_fuzzy());
    let wins = e
        .next_windows(ts("2026-12-22T12:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2026-12-21T00:00:00Z"));
    assert_eq!(wins[0].end, ts("2026-12-27T23:59:59Z"));
    assert_eq!(wins[1].start, ts("2026-12-28T00:00:00Z"));
    assert_eq!(wins[1].end, ts("2027-01-03T23:59:59Z"));

    // `@weekly mon,thu 14:00 ~1h` and `@weekly fri-sun`.
    let w = eval_utc("@weekly mon,thu 14:00 ~1h", "2026-12-22T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-24T13:00:00Z"));
    assert_eq!(w.anchor, ts("2026-12-24T14:00:00Z"));
    assert_eq!(w.end, ts("2026-12-24T15:00:00Z"));

    let w = eval_utc("@weekly fri-sun", "2026-12-22T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-25T00:00:00Z"));
    assert_eq!(w.end, ts("2026-12-25T23:59:59Z"));

    // Bare `@monthly` -> full month, including leap Feb 2028.
    let e = ScheduleExpr::parse("@monthly").unwrap();
    let wins = e
        .next_windows(ts("2028-01-15T00:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2028-01-01T00:00:00Z"));
    assert_eq!(wins[0].end, ts("2028-01-31T23:59:59Z"));
    assert_eq!(wins[1].start, ts("2028-02-01T00:00:00Z"));
    assert_eq!(wins[1].end, ts("2028-02-29T23:59:59Z"));

    // `@monthly 1,L 18:00 +2h`.
    let e = ScheduleExpr::parse("@monthly 1,L 18:00 +2h").unwrap();
    let wins = e
        .next_windows(ts("2027-02-01T00:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2027-02-01T18:00:00Z"));
    assert_eq!(wins[0].end, ts("2027-02-01T20:00:00Z"));
    assert_eq!(wins[1].start, ts("2027-02-28T18:00:00Z"));
    assert_eq!(wins[1].end, ts("2027-02-28T20:00:00Z"));
}

#[test]
fn evaluates_every_in_and_at_schedules() {
    // `@every` exact, range, symmetric, forward, asymmetric, compound duration.
    let e = ScheduleExpr::parse("@every 15m").unwrap();
    assert!(!e.is_one_shot());
    assert!(!e.is_fuzzy());
    let wins = e
        .next_windows(ts("2026-12-22T00:00:00Z"), 3, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2026-12-22T00:15:00Z"));
    assert_eq!(wins[1].start, ts("2026-12-22T00:30:00Z"));
    assert_eq!(wins[2].start, ts("2026-12-22T00:45:00Z"));

    let e = ScheduleExpr::parse("@every 30m..1h").unwrap();
    assert!(e.is_fuzzy());
    let w = e
        .next_window(ts("2026-12-22T00:00:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(w.start, ts("2026-12-22T00:30:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T00:45:00Z"));
    assert_eq!(w.end, ts("2026-12-22T01:00:00Z"));

    let w = eval_utc("@every 1h ~15m", "2026-12-22T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-22T00:45:00Z"));
    assert_eq!(w.anchor, ts("2026-12-22T01:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T01:15:00Z"));

    let w = eval_utc("@every 1d2h30m15s +20m", "2026-12-22T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-23T02:30:15Z"));
    assert_eq!(w.end, ts("2026-12-23T02:50:15Z"));

    // `@in` one-shot.
    let e = ScheduleExpr::parse("@in 20m..40m").unwrap();
    assert!(e.is_one_shot());
    assert!(e.is_fuzzy());
    let wins = e
        .next_windows(ts("2026-12-22T10:00:00Z"), 5, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins.len(), 1);
    assert_eq!(wins[0].start, ts("2026-12-22T10:20:00Z"));
    assert_eq!(wins[0].end, ts("2026-12-22T10:40:00Z"));

    // `@at` bare date, date + range, civil datetime + modifier, RFC 3339 instant + modifier.
    let e = ScheduleExpr::parse("@at 2026-12-23").unwrap();
    assert!(e.is_one_shot());
    assert!(e.is_fuzzy());
    let w = e
        .next_window(ts("2026-12-22T10:00:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(w.start, ts("2026-12-23T00:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T23:59:59Z"));
    // Expired `@at` returns None.
    assert_eq!(
        e.next_window(ts("2026-12-24T00:00:00Z"), &EvalOptions::default())
            .unwrap(),
        None
    );

    let w = eval_utc("@at 2026-12-23 09:00..12:00", "2026-12-23T10:00:00Z");
    assert_eq!(w.start, ts("2026-12-23T09:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T12:00:00Z"));
    let rem = w.remaining_from(ts("2026-12-23T10:00:00Z")).unwrap();
    assert_eq!(rem.start, ts("2026-12-23T10:00:00Z"));
    assert_eq!(rem.end, ts("2026-12-23T12:00:00Z"));
    assert_eq!(w.remaining_from(ts("2026-12-23T12:00:01Z")), None);

    let w = eval_utc(
        "@at 2026-12-23T09:00 +3h tz=Asia/Shanghai",
        "2026-12-22T00:00:00Z",
    );
    assert_eq!(w.start, ts("2026-12-23T01:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T04:00:00Z"));

    let w = eval_utc("@at 2026-12-23T09:00:00+08:00 ~30m", "2026-12-22T00:00:00Z");
    assert_eq!(w.start, ts("2026-12-23T00:30:00Z"));
    assert_eq!(w.anchor, ts("2026-12-23T01:00:00Z"));
    assert_eq!(w.end, ts("2026-12-23T01:30:00Z"));

    // Zero count returns empty.
    assert!(
        e.next_windows(ts("2026-12-22T00:00:00Z"), 0, &EvalOptions::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn handles_timezones_and_dst_transitions() {
    // Explicit `tz=Asia/Shanghai` matches options with same timezone.
    let e = ScheduleExpr::parse("@daily 09:00..11:00 tz=Asia/Shanghai").unwrap();
    assert_eq!(e.timezone(), Some("Asia/Shanghai"));
    let w = e
        .next_window(
            ts("2026-12-22T00:00:00Z"),
            &EvalOptions {
                timezone: Some("Asia/Shanghai"),
                hash_seed: None,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(w.start, ts("2026-12-22T01:00:00Z"));
    assert_eq!(w.end, ts("2026-12-22T03:00:00Z"));

    // Spring-forward gap: America/New_York 2026-03-08 skips 02:00..02:59 -> 03:00 EDT (-04:00).
    let spring = ScheduleExpr::parse("30 2 * * * tz=America/New_York").unwrap();
    let w = spring
        .next_window(ts("2026-03-08T05:00:00Z"), &EvalOptions::default())
        .unwrap()
        .unwrap();
    // Compatible disambiguation shifts 02:30 forward 1h to 03:30 EDT = 07:30Z.
    assert_eq!(w.start, ts("2026-03-08T07:30:00Z"));

    // Fall-back fold: America/New_York 2026-11-01 repeats 01:00..01:59.
    // Must fire ONCE (01:30 EDT = 05:30Z), then advance to 2026-11-02 (01:30 EST = 06:30Z).
    let fall = ScheduleExpr::parse("30 1 * * * tz=America/New_York").unwrap();
    let wins = fall
        .next_windows(ts("2026-11-01T04:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(wins[0].start, ts("2026-11-01T05:30:00Z"));
    assert_eq!(wins[1].start, ts("2026-11-02T06:30:00Z"));
}

#[test]
fn window_sampling_and_helpers_stay_within_bounds() {
    let w = eval_utc("@daily 09:00..11:00", "2026-12-22T00:00:00Z");
    assert_eq!(w.duration(), SignedDuration::from_secs(2 * 3_600));
    assert!(w.contains(w.start));
    assert!(w.contains(w.anchor));
    assert!(w.contains(w.end));

    let p1 = w.pick_stable("sched-1", 0);
    let p2 = w.pick_stable("sched-1", 0);
    let p3 = w.pick_stable("sched-1", 1);
    let p4 = w.pick_stable("sched-2", 0);
    assert_eq!(p1, p2);
    assert!(w.contains(p1));
    assert!(w.contains(p3));
    assert!(w.contains(p4));
    assert!(p1 != p3 || p1 != p4);

    for v in [0u64, 1, 42, u64::MAX] {
        assert!(w.contains(w.pick_with_u64(v)));
    }

    // Exact window always returns start.
    let exact = eval_utc("0 9 * * *", "2026-12-22T00:00:00Z");
    assert_eq!(exact.pick_stable("s", 0), exact.start);
    assert_eq!(exact.pick_with_u64(12345), exact.start);

    // ClockTime helpers.
    let ct = ClockTime {
        hour: 9,
        minute: 30,
    };
    assert_eq!(ct.total_minutes(), 570);
    assert_eq!(ct.to_string(), "09:30");
}

#[test]
fn rejects_all_ambiguous_ub_and_malformed_expressions() {
    // Parse-time rejections.
    let invalid_cases = [
        // Empty / too long
        "",
        "   ",
        // Mixing `~` and `H`
        "~ H * * *",
        "H ~ * * *",
        // Mixing field-level `~` or `H` with trailing window modifiers
        "~ 9 * * * +30m",
        "0~30 9 * * * ~10m",
        "H 9 * * * +30m",
        "H/15 * * * * ~5m",
        // Disjoint multi-hour random range
        "0~30 9~11 * * *",
        "15 9~11 * * *",
        // `~` on dom / month / dow
        "0 9 1~15 * *",
        "0 9 * 1~6 *",
        "0 9 * * 1~5",
        // `~` or `H` inside comma lists or combined with `/`
        "0,10~20 * * * *",
        "0,H * * * *",
        "0~30/5 * * * *",
        "0~10~20 * * * *",
        // Invalid hash / cron ranges / impossible dates
        "H(30-10) * * * *",
        "H(bad) * * * *",
        "H/0 * * * *",
        "Hx * * * *",
        "30~10 9 * * *",
        "20-10 * * * *",
        "60 * * * *",
        "* 24 * * *",
        "0 9 32 * *",
        "0 9 * 13 *",
        "0 9 * * 8",
        "0 9 1, * *",
        "0 9 31 2 *",
        "0 9 31 4,6,9,11 *",
        "0 9 * * mon#6",
        "0 9 * * bad#1",
        "0 9 0W * *",
        // Wrong cron token count
        "0 9 * *",
        "0 9 * * * +1h extra",
        // Invalid window modifiers
        "0 9 * * * 30m",
        "0 9 * * * -10m",
        "0 9 * * * +25h",
        "0 9 * * * ~13h",
        "0 9 * * * -12h+13h",
        // Conflicting range + trailing modifier
        "@hourly :15..:45 ~5m",
        "@daily 09:00..11:00 +1h",
        "@every 30m..1h +10m",
        "@in 20m..40m ~5m",
        // Inverted ranges & bad macro args
        "@hourly :45..:15",
        "@hourly 15",
        "@hourly :60",
        "@hourly :15 +10m extra",
        "@daily 25:00",
        "@daily 9:00",
        "@daily 09:00 +1h extra",
        "@weekly fri-mon",
        "@weekly ,mon",
        "@monthly 0",
        "@monthly 32",
        "@monthly abc",
        "@monthly ,1",
        "@every",
        "@every 2h..1h",
        "@every 10m ~10m",
        "@every 10m ~15m",
        "@every 10m -10m+5m",
        "@every 0s",
        "@every 1h2h",
        "@every 1w",
        "@every 400d",
        "@every 365d +10d",
        "@every 10m +5m extra",
        "@in 40m..20m",
        // Invalid `@at`
        "@at",
        "@at 2026-02-30",
        "@at 2026-13-01",
        "@at not-a-date",
        "@at 2026-12-23T25:00",
        "@at 2026-12-23T09:00:00Z +1h extra",
        "@at 2026-12-23T09:00:00+99:99",
        // Timezone rules
        "@every 10m tz=UTC",
        "@in 10m tz=UTC",
        "@at 2026-12-23T09:00:00Z tz=UTC",
        "@daily tz=",
        "@daily tz=Mars/Olympus",
        "@daily tz=UTC tz=UTC",
        "tz=UTC @daily",
        "@unknown",
    ];

    for raw in invalid_cases {
        assert!(
            ScheduleExpr::parse(raw).is_err(),
            "expected parse error for `{raw}`"
        );
    }

    let too_long_spaces = format!("@daily{}", " ".repeat(MAX_EXPR_LEN + 1));
    assert!(matches!(
        ScheduleExpr::parse(&too_long_spaces),
        Err(ScheduleExprError::TooLong { .. })
    ));
    let truly_long = format!("@daily {}", "a".repeat(MAX_EXPR_LEN));
    assert!(matches!(
        ScheduleExpr::parse(&truly_long),
        Err(ScheduleExprError::TooLong { .. })
    ));

    // Eval-time timezone conflicts.
    let e_tz = ScheduleExpr::parse("@daily 09:00 tz=Asia/Shanghai").unwrap();
    assert!(matches!(
        e_tz.next_window(
            ts("2026-12-22T00:00:00Z"),
            &EvalOptions {
                timezone: Some("UTC"),
                hash_seed: None,
            }
        ),
        Err(ScheduleExprError::ConflictingTimezone { .. })
    ));

    let e_every = ScheduleExpr::parse("@every 10m").unwrap();
    assert!(matches!(
        e_every.next_window(
            ts("2026-12-22T00:00:00Z"),
            &EvalOptions {
                timezone: Some("UTC"),
                hash_seed: None,
            }
        ),
        Err(ScheduleExprError::ConflictingTimezone { .. })
    ));

    let e_at_z = ScheduleExpr::parse("@at 2026-12-23T09:00:00Z").unwrap();
    assert!(matches!(
        e_at_z.next_window(
            ts("2026-12-22T00:00:00Z"),
            &EvalOptions {
                timezone: Some("UTC"),
                hash_seed: None,
            }
        ),
        Err(ScheduleExprError::ConflictingTimezone { .. })
    ));

    let e_plain = ScheduleExpr::parse("@daily 09:00").unwrap();
    assert!(matches!(
        e_plain.next_window(
            ts("2026-12-22T00:00:00Z"),
            &EvalOptions {
                timezone: Some("Mars/Olympus"),
                hash_seed: None,
            }
        ),
        Err(ScheduleExprError::InvalidTimezone { .. })
    ));
}

#[test]
fn covers_additional_edge_paths_and_helpers() {
    // FromStr and is_fuzzy / total_secs helpers across all variants.
    let parsed: ScheduleExpr = "0 9 * * * -10m+30m".parse().unwrap();
    assert!(parsed.is_fuzzy());
    if let ScheduleSpec::Cron { window, .. } = parsed.spec() {
        assert_eq!(window.total_secs(), 40 * 60);
    } else {
        panic!("expected cron spec");
    }
    assert!(ScheduleExpr::parse("@hourly :15..:45").unwrap().is_fuzzy());
    assert!(!ScheduleExpr::parse("@hourly :15..:15").unwrap().is_fuzzy());
    assert!(
        ScheduleExpr::parse("@daily 09:00..11:00")
            .unwrap()
            .is_fuzzy()
    );
    assert!(!ScheduleExpr::parse("@daily 09:00").unwrap().is_fuzzy());
    assert!(ScheduleExpr::parse("@daily 09:00 +1h").unwrap().is_fuzzy());
    assert!(ScheduleExpr::parse("@monthly").unwrap().is_fuzzy());
    assert!(!ScheduleExpr::parse("@monthly 1 09:00").unwrap().is_fuzzy());
    assert!(
        !ScheduleExpr::parse("@at 2026-12-23T09:00:30")
            .unwrap()
            .is_fuzzy()
    );
    assert!(
        ScheduleExpr::parse("@at 2026-12-23T09:00:30 +10m")
            .unwrap()
            .is_fuzzy()
    );
    assert!(
        !ScheduleExpr::parse("@at 2026-12-23T09:00:00Z")
            .unwrap()
            .is_fuzzy()
    );

    // Cron `?` wildcard on dom/dow and `CronField::is_wildcard` / `CronFieldKind::bounds`.
    let q_cron = ScheduleExpr::parse("* * ? * ?").unwrap();
    if let ScheduleSpec::Cron { cron, .. } = q_cron.spec() {
        assert!(cron.minute.is_wildcard());
        assert!(cron.hour.is_wildcard());
        assert!(cron.dom.is_wildcard());
        assert!(cron.dow.is_wildcard());
    }
    assert_eq!(CronFieldKind::DayOfMonth.bounds(), (1, 31));
    assert_eq!(CronFieldKind::Month.bounds(), (1, 12));
    assert_eq!(CronFieldKind::DayOfWeek.bounds(), (0, 6));

    // `@hourly` midnight rollover and `@monthly` year rollover across December.
    let hourly = ScheduleExpr::parse("@hourly").unwrap();
    let h_wins = hourly
        .next_windows(ts("2026-12-22T23:30:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(h_wins[0].start, ts("2026-12-22T23:00:00Z"));
    assert_eq!(h_wins[1].start, ts("2026-12-23T00:00:00Z"));

    let monthly = ScheduleExpr::parse("@monthly").unwrap();
    let m_wins = monthly
        .next_windows(ts("2026-12-15T00:00:00Z"), 2, &EvalOptions::default())
        .unwrap();
    assert_eq!(m_wins[0].start, ts("2026-12-01T00:00:00Z"));
    assert_eq!(m_wins[1].start, ts("2027-01-01T00:00:00Z"));

    // `@at` civil datetime with seconds.
    let at_sec = eval_utc("@at 2026-12-23T09:30:45 +15s", "2026-12-22T00:00:00Z");
    assert_eq!(at_sec.start, ts("2026-12-23T09:30:45Z"));
    assert_eq!(at_sec.end, ts("2026-12-23T09:31:00Z"));

    // Additional malformed syntax & overflow cases.
    for raw in [
        "999 * * * *",
        "0 9 1,,2 * *",
        "0 9 * * 1,,2",
        "1,,2 * * * *",
        "0 9 * bad *",
        "@hourly :ab",
        "@daily 0900",
        "@at 2026-1-1T09:00",
        "@at 2026-12-23T9:30",
        "@at 2026-12-23T09:30:99",
        "@at 2026-12-23T09:00:00:00",
        "@at 2026-12-23 +1h extra extra",
        "@every 10",
        "@every +",
        "@every ~",
        "@every 999999999999999999999s",
        "@every 99999999999999999d",
        "@every 1h +",
        "@every 1h -+5m",
        "@every 1h -5m+",
        "@monthly 999",
        "0 9 * * * tz=UTC",
    ] {
        if raw == "0 9 * * * tz=UTC" {
            let e = ScheduleExpr::parse(raw).unwrap();
            assert_eq!(e.timezone(), Some("UTC"));
            assert!(
                e.next_window(ts("2026-12-22T00:00:00Z"), &EvalOptions::default())
                    .unwrap()
                    .is_some()
            );
        } else {
            assert!(
                ScheduleExpr::parse(raw).is_err(),
                "expected parse error for `{raw}`"
            );
        }
    }
}
