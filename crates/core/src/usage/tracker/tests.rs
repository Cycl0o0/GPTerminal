use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use super::*;
use crate::env::MapEnv;
use crate::settings::Overrides;
use crate::system::Timestamp;

const DECEMBER_9: &str = "2026-12-09T08:30:00Z";

const VENDOR: EndpointKind = EndpointKind::Vendor;
const OTHER: EndpointKind = EndpointKind::Other;

fn clock_at(text: &str) -> Clock {
    Clock::fixed(Timestamp::parse(text).unwrap())
}

fn settings(yaml: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(paths.config_file(), yaml).unwrap();
    Settings::load(&paths, &MapEnv::new(), &Overrides::default()).unwrap()
}

fn tokens(input: u64, output: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        ..TokenUsage::default()
    }
}

fn on_disk(paths: &Paths) -> UsageData {
    serde_json::from_slice(&std::fs::read(paths.usage_file()).unwrap()).unwrap()
}

#[test]
fn a_call_is_priced_attributed_and_written_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.set_command("chat");
    tracker.record("gpt-6.2-sol", tokens(120_000, 45_000), VENDOR);

    let data = on_disk(&paths);
    assert_eq!(data.month, "2026-12");
    assert_eq!(data.calls, 1);
    assert_eq!(data.input_tokens, 120_000);
    assert_eq!(data.output_tokens, 45_000);
    assert!((data.total_cost - 0.69).abs() < 1e-9);
    assert!((data.daily_costs["2026-12-09"] - 0.69).abs() < 1e-9);
    assert_eq!(data.command_usage["chat"].count, 1);
    assert_eq!(data.model_usage["gpt-6.2-sol"].output_tokens, 45_000);
    assert_eq!(tracker.usage(), data);
    assert!(tracker.take_notices().is_empty());
}

#[test]
fn the_file_is_private_and_keeps_the_3x_field_names() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("state"));
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.record("gpt-4o-mini", tokens(1_000, 1_000), VENDOR);

    let text = std::fs::read_to_string(paths.usage_file()).unwrap();
    for field in [
        "\"month\"",
        "\"total_cost\"",
        "\"input_tokens\"",
        "\"output_tokens\"",
        "\"calls\"",
        "\"image_cost\"",
        "\"images_generated\"",
        "\"daily_costs\"",
    ] {
        assert!(text.contains(field), "{field} is missing from {text}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(paths.usage_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn a_command_set_later_takes_over_the_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    tracker.set_command("resume");
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    tracker.set_command("agent");
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);

    let data = tracker.usage();
    assert_eq!(data.calls, 3);
    assert_eq!(data.command_usage.len(), 2);
    assert_eq!(data.command_usage["resume"].count, 1);
    assert_eq!(data.command_usage["agent"].count, 1);
}

#[test]
fn the_calls_of_another_process_survive_a_long_running_one() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let long_running = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    long_running.set_command("code");
    long_running.record("gpt-6.2-sol", tokens(0, 200_000), VENDOR);

    // A second invocation records while the first is still alive. 3.x's
    // first process then overwrote the file from its own stale copy.
    let other = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    other.set_command("chat");
    other.record("gpt-6.2-sol", tokens(0, 200_000), VENDOR);
    long_running.record("gpt-6.2-sol", tokens(0, 200_000), VENDOR);

    let data = on_disk(&paths);
    assert_eq!(data.calls, 3);
    assert!((data.total_cost - 6.0).abs() < 1e-9);
    assert_eq!(data.command_usage["code"].count, 2);
    assert_eq!(data.command_usage["chat"].count, 1);
    assert_eq!(long_running.usage(), other.usage());
}

#[test]
fn concurrent_trackers_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
                for _ in 0..25 {
                    tracker.record("gpt-6-luna", tokens(1_000, 100), VENDOR);
                }
            });
        }
    });
    let data = on_disk(&paths);
    assert_eq!(data.calls, 100);
    assert_eq!(data.input_tokens, 100_000);
    assert_eq!(data.output_tokens, 10_000);
    assert_eq!(data.model_usage["gpt-6-luna"].count, 100);
}

#[test]
fn an_unpriced_model_is_counted_but_never_reaches_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(
        &paths,
        &settings("cost_limit: 0.01\n"),
        clock_at(DECEMBER_9),
    );
    for _ in 0..3 {
        tracker.record("qwen3-coder:30b", tokens(5_000_000, 5_000_000), VENDOR);
    }
    let data = tracker.usage();
    assert_eq!(data.calls, 3);
    assert_eq!(data.unpriced_calls, 3);
    assert_eq!(data.total_cost, 0.0);
    assert_eq!(data.total_tokens(), 30_000_000);
    assert_eq!(tracker.check_budget(), Ok(()));
    assert!(tracker.take_notices().is_empty());
}

#[test]
fn a_listed_model_served_elsewhere_is_unpriced_until_the_user_prices_it() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(
        &paths,
        &settings("cost_limit: 0.01\nmodel_prices:\n  gpt-4o: {input: 1, output: 3}\n"),
        clock_at(DECEMBER_9),
    );
    // A local server answering to a vendor's model name.
    tracker.record("gpt-6.2-sol", tokens(5_000_000, 5_000_000), OTHER);
    tracker.record_audio("whisper-1", Duration::from_secs(3_600), OTHER);
    let data = tracker.usage();
    assert_eq!(data.calls, 2);
    assert_eq!(data.unpriced_calls, 2);
    assert_eq!(data.total_cost, 0.0);
    assert!(data.model_usage["gpt-6.2-sol"].has_unpriced());
    assert_eq!(tracker.check_budget(), Ok(()));

    tracker.record("gpt-4o", tokens(1_000_000, 1_000_000), OTHER);
    let data = tracker.usage();
    assert_eq!(data.unpriced_calls, 2);
    assert!((data.total_cost - 4.0).abs() < 1e-9);
    assert!(tracker.check_budget().is_err());
}

#[test]
fn a_configured_price_is_used_for_the_cost() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(
        &paths,
        &settings("model_prices:\n  local-coder: {input: 1, output: 3}\n"),
        clock_at(DECEMBER_9),
    );
    tracker.record("local-coder", tokens(1_000_000, 1_000_000), VENDOR);
    let data = tracker.usage();
    assert_eq!(data.unpriced_calls, 0);
    assert!((data.total_cost - 4.0).abs() < 1e-9);
}

#[test]
fn a_gemini_resource_name_is_the_same_model_as_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.record("models/gemini-4-neon", tokens(100_000, 0), VENDOR);
    tracker.record("gemini-4-neon", tokens(100_000, 0), VENDOR);
    let data = tracker.usage();
    assert_eq!(data.model_usage.len(), 1);
    assert_eq!(data.model_usage["gemini-4-neon"].count, 2);
    assert!((data.total_cost - 0.6).abs() < 1e-9);
}

#[test]
fn the_limit_refuses_with_the_3x_message() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &settings("cost_limit: 2\n"), clock_at(DECEMBER_9));
    assert_eq!(tracker.check_budget(), Ok(()));
    tracker.record("gpt-6.2-sol", tokens(0, 100_000), VENDOR);
    assert_eq!(tracker.check_budget(), Ok(()));
    tracker.record("gpt-6.2-sol", tokens(0, 100_000), VENDOR);

    let refusal = tracker.check_budget().unwrap_err();
    assert_eq!(refusal.limit, 2.0);
    assert_eq!(
        refusal.to_string(),
        "monthly cost limit reached ($2.0000 / $2.00). Adjust with: gpterminal config set cost_limit <amount>"
    );
}

#[test]
fn the_limit_counts_what_other_processes_spent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let limited = settings("cost_limit: 1\n");
    let waiting = UsageTracker::new(&paths, &limited, clock_at(DECEMBER_9));
    assert_eq!(waiting.check_budget(), Ok(()));

    let spender = UsageTracker::new(&paths, &limited, clock_at(DECEMBER_9));
    spender.record("gpt-6.2-astra", tokens(1_000_000, 0), VENDOR);
    assert!(waiting.check_budget().is_err());
}

#[test]
fn without_a_limit_nothing_is_refused_or_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.record("gpt-6.2-astra", tokens(50_000_000, 50_000_000), VENDOR);
    assert_eq!(tracker.check_budget(), Ok(()));
    assert!(tracker.take_notices().is_empty());
}

#[test]
fn the_warning_is_given_once_not_after_every_call() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(
        &paths,
        &settings("cost_limit: 2\nwarn_threshold: 80\n"),
        clock_at(DECEMBER_9),
    );
    tracker.record("gpt-6.2-sol", tokens(0, 140_000), VENDOR);
    assert!(tracker.take_notices().is_empty());

    tracker.record("gpt-6.2-sol", tokens(0, 24_000), VENDOR);
    let notices = tracker.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].to_string(),
        "usage at 82% of the monthly limit ($1.6400 / $2.00)"
    );

    // 3.x repeated the warning on every agent step from here on.
    for _ in 0..5 {
        tracker.record("gpt-6.2-sol", tokens(1_000, 0), VENDOR);
    }
    assert!(tracker.take_notices().is_empty());
}

#[test]
fn a_new_month_lifts_the_limit_without_a_request_getting_through() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // 2026-12-31T23:00:00Z.
    let seconds = Arc::new(AtomicI64::new(1_798_758_000));
    let source = Arc::clone(&seconds);
    let clock = Clock::from_fn(move || {
        Timestamp::from_unix_seconds(source.load(Ordering::SeqCst)).unwrap()
    });
    assert_eq!(clock.local_now().date_and_clock(), "2026-12-31 23:00");
    let tracker = UsageTracker::new(
        &paths,
        &settings("cost_limit: 1\nwarn_threshold: 50\n"),
        clock,
    );
    tracker.record("gpt-6.2-astra", tokens(0, 200_000), VENDOR);
    assert!(tracker.check_budget().is_err());
    assert_eq!(tracker.take_notices().len(), 1);

    // Two hours later it is January. 3.x only rolled the month over inside
    // a record, which the limit no longer let happen.
    seconds.fetch_add(2 * 60 * 60, Ordering::SeqCst);
    assert_eq!(tracker.check_budget(), Ok(()));
    let january = tracker.usage();
    assert_eq!(january.month, "2027-01");
    assert_eq!(january.calls, 0);
    assert_eq!(january.previous_months.len(), 1);
    assert_eq!(january.previous_months[0].month, "2026-12");
    assert_eq!(january.previous_months[0].total_cost, 8.0);

    // The warning is due again in the new month.
    tracker.record("gpt-6.2-astra", tokens(100_000, 0), VENDOR);
    let notices = tracker.take_notices();
    assert_eq!(notices.len(), 1);
    assert!(matches!(notices[0], UsageNotice::NearLimit { .. }));
    assert_eq!(on_disk(&paths).month, "2027-01");
}

#[test]
fn the_month_and_day_are_local_not_utc() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let clock = clock_at("2026-12-31T23:30:00Z").with_utc_offset(2);
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock);
    tracker.record("gpt-6-luna", tokens(1_000_000, 0), VENDOR);
    let data = tracker.usage();
    assert_eq!(data.month, "2027-01");
    assert!(data.daily_costs.contains_key("2027-01-01"));
}

#[test]
fn images_are_counted_and_their_cost_is_kept_apart() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.set_command("imagine");
    tracker.record("gpt-image-2.6-flare", tokens(50, 4_000), VENDOR);
    tracker.record_images(2);

    let data = on_disk(&paths);
    assert_eq!(data.images_generated, 2);
    assert!((data.image_cost - 0.12025).abs() < 1e-9);
    assert_eq!(data.image_cost, data.total_cost);
    assert_eq!(data.calls, 1);
    assert_eq!(data.command_usage["imagine"].count, 1);
}

#[test]
fn a_3x_file_is_continued_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(
        paths.usage_file(),
        r#"{"month":"2026-12","total_cost":1.5,"input_tokens":1000,"output_tokens":500,"calls":7,"image_cost":0.084,"images_generated":2,"daily_costs":{"2026-12-01":1.5},"command_usage":{"chat":{"count":7,"input_tokens":1000,"output_tokens":500,"cost":1.5}}}"#,
    )
    .unwrap();
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.set_command("chat");
    tracker.record("gpt-4o", tokens(1_000_000, 0), VENDOR);

    let data = on_disk(&paths);
    assert_eq!(data.calls, 8);
    assert_eq!(data.images_generated, 2);
    assert_eq!(data.image_cost, 0.084);
    assert!((data.total_cost - 4.0).abs() < 1e-9);
    assert_eq!(data.daily_costs["2026-12-01"], 1.5);
    assert_eq!(data.daily_costs["2026-12-09"], 2.5);
    assert_eq!(data.command_usage["chat"].count, 8);
}

#[test]
fn a_stale_month_on_disk_reads_as_an_empty_current_month() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(
        paths.usage_file(),
        r#"{"month":"2026-11","total_cost":9.5,"input_tokens":10,"output_tokens":5,"calls":3,"image_cost":0,"images_generated":0}"#,
    )
    .unwrap();
    let tracker = UsageTracker::new(&paths, &settings("cost_limit: 5\n"), clock_at(DECEMBER_9));
    assert_eq!(tracker.check_budget(), Ok(()));
    let data = tracker.usage();
    assert_eq!(data.month, "2026-12");
    assert_eq!(data.total_cost, 0.0);
    assert_eq!(data.previous_months[0].total_cost, 9.5);
    // Reading alone does not rewrite the file.
    assert_eq!(on_disk(&paths).month, "2026-11");
}

/// Where a file that did not parse on December 9 at 08:30 is kept.
fn set_aside(paths: &Paths) -> std::path::PathBuf {
    paths
        .usage_file()
        .with_file_name("usage.json.unreadable-20261209-083000")
}

#[test]
fn a_file_that_does_not_parse_is_reported_once_and_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // One field serde rejects: the month's $5 cannot be told from garbage.
    let broken = br#"{"month":"2026-12","total_cost":5.0,"calls":3,"daily_costs":null}"#;
    std::fs::write(paths.usage_file(), broken).unwrap();
    let tracker = UsageTracker::new(&paths, &settings("cost_limit: 1\n"), clock_at(DECEMBER_9));

    // The spending is unknown, not zero: the check lets the request
    // through, and says why once.
    assert_eq!(tracker.check_budget(), Ok(()));
    assert_eq!(tracker.usage().calls, 0);
    let notices = tracker.take_notices();
    assert_eq!(notices.len(), 1);
    let UsageNotice::Unreadable {
        path,
        kept_as: None,
        ..
    } = &notices[0]
    else {
        panic!("{notices:?}");
    };
    assert_eq!(path, &paths.usage_file());
    let text = notices[0].to_string();
    assert!(text.starts_with("cannot read "), "{text}");
    assert!(
        text.ends_with("the monthly limit cannot count what it recorded"),
        "{text}"
    );
    // Looking does not touch the file.
    assert_eq!(std::fs::read(paths.usage_file()).unwrap(), broken);
    assert!(!set_aside(&paths).exists());

    // The first call to record moves it aside whole and starts a new file.
    // 3.x started the new month over it.
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    assert_eq!(std::fs::read(set_aside(&paths)).unwrap(), broken);
    let fresh = on_disk(&paths);
    assert_eq!(fresh.calls, 1);
    assert_eq!(fresh.month, "2026-12");
    let notices = tracker.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(matches!(
        &notices[0],
        UsageNotice::Unreadable { kept_as: Some(kept), .. } if *kept == set_aside(&paths)
    ));
    let text = notices[0].to_string();
    assert!(
        text.ends_with("usage.json.unreadable-20261209-083000 and a new file was started"),
        "{text}"
    );

    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    assert_eq!(on_disk(&paths).calls, 2);
    assert!(tracker.take_notices().is_empty());
}

#[test]
fn a_truncated_or_empty_file_is_set_aside_like_any_other() {
    for broken in [&b"{ \"month\": "[..], b"", b"null", b"[1, 2]"] {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        std::fs::write(paths.usage_file(), broken).unwrap();
        let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
        tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
        assert_eq!(std::fs::read(set_aside(&paths)).unwrap(), broken);
        assert_eq!(on_disk(&paths).calls, 1);
        // One notice for one event, with the place the file went to.
        let notices = tracker.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(matches!(
            notices[0],
            UsageNotice::Unreadable {
                kept_as: Some(_),
                ..
            }
        ));
    }
}

#[test]
fn a_file_that_turns_unreadable_does_not_lift_a_limit_this_process_has_seen() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(&paths, &settings("cost_limit: 1\n"), clock_at(DECEMBER_9));
    tracker.record("gpt-6.2-astra", tokens(0, 50_000), VENDOR);
    assert!(tracker.check_budget().is_err());

    // Another program leaves the file half-written.
    std::fs::write(paths.usage_file(), b"{ \"month\": \"2026-12\", \"total_c").unwrap();
    let refusal = tracker.check_budget().unwrap_err();
    assert_eq!(refusal.spent, 2.0);

    // Counting goes on from the last figures read, in a new file.
    tracker.record("gpt-6.2-astra", tokens(0, 25_000), VENDOR);
    let month = on_disk(&paths);
    assert_eq!(month.calls, 2);
    assert_eq!(month.total_cost, 3.0);
    assert!(set_aside(&paths).is_file());
    assert_eq!(tracker.check_budget().unwrap_err().spent, 3.0);
}

#[cfg(unix)]
#[test]
fn an_unparsable_file_that_cannot_be_moved_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let broken = b"not json at all";
    std::fs::write(paths.usage_file(), broken).unwrap();
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    // The lock file exists before the directory stops taking new names.
    tracker.record_images(0);
    std::fs::write(paths.usage_file(), broken).unwrap();
    std::fs::remove_file(set_aside(&paths)).unwrap();
    tracker.take_notices();
    let read_only = std::fs::Permissions::from_mode(0o500);
    let writable = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir.path(), read_only).unwrap();
    if std::fs::write(dir.path().join("probe"), b"").is_ok() {
        // Running as root: the directory cannot be made read-only.
        std::fs::set_permissions(dir.path(), writable).unwrap();
        return;
    }

    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    std::fs::set_permissions(dir.path(), writable.clone()).unwrap();
    assert_eq!(std::fs::read(paths.usage_file()).unwrap(), broken);
    assert_eq!(tracker.usage().calls, 2);
    let unsaved = tracker
        .take_notices()
        .into_iter()
        .filter(|notice| matches!(notice, UsageNotice::NotSaved { .. }))
        .count();
    assert_eq!(unsaved, 1);

    // Once the directory can be written again, the file is moved aside and
    // the calls held back are written with the next one.
    tracker.record("gpt-6-luna", tokens(10, 10), VENDOR);
    assert_eq!(std::fs::read(set_aside(&paths)).unwrap(), broken);
    assert_eq!(on_disk(&paths).calls, 3);
}

#[test]
fn calls_held_back_are_added_to_what_others_wrote_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // A directory in the file's place: nothing can be read or written.
    std::fs::create_dir(paths.usage_file()).unwrap();
    let held_back = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    held_back.set_command("code");
    held_back.record("gpt-6-luna", tokens(1_000, 0), VENDOR);
    held_back.record_images(2);
    assert_eq!(held_back.usage().calls, 1);

    // The obstacle goes away and another process records first.
    std::fs::remove_dir(paths.usage_file()).unwrap();
    let other = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    other.set_command("chat");
    other.record("gpt-6-luna", tokens(5_000, 0), VENDOR);

    // Writing its own copy over the file here would drop the other call.
    held_back.record("gpt-6-luna", tokens(1_000, 0), VENDOR);
    let month = on_disk(&paths);
    assert_eq!(month.calls, 3);
    assert_eq!(month.input_tokens, 7_000);
    assert_eq!(month.images_generated, 2);
    assert_eq!(month.command_usage["code"].count, 2);
    assert_eq!(month.command_usage["chat"].count, 1);
    assert_eq!(held_back.usage(), month);
}

#[test]
fn two_time_zones_at_the_end_of_a_month_share_one_month() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(
        paths.usage_file(),
        r#"{"month":"2026-12","total_cost":0.9,"input_tokens":10,"output_tokens":5,"calls":1000,"image_cost":0,"images_generated":0}"#,
    )
    .unwrap();
    let limited = settings("cost_limit: 1\n");
    // 23:30 UTC on December 31: already January two hours further east.
    let east = UsageTracker::new(
        &paths,
        &limited,
        clock_at("2026-12-31T23:30:00Z").with_utc_offset(2),
    );
    let utc = UsageTracker::new(&paths, &limited, clock_at("2026-12-31T23:30:00Z"));

    east.record("gpt-6.2-astra", tokens(0, 10_000), VENDOR);
    utc.record("gpt-6.2-astra", tokens(0, 100_000), VENDOR);
    east.record("gpt-6.2-astra", tokens(0, 10_000), VENDOR);

    // Were each record to reset the month to the recorder's own, the file
    // would end as a January of one call, and the December summary of a
    // thousand calls would be replaced by one of a single call.
    let month = on_disk(&paths);
    assert_eq!(month.month, "2027-01");
    assert_eq!(month.calls, 3);
    assert!((month.total_cost - 4.8).abs() < 1e-9);
    assert_eq!(month.previous_months.len(), 1);
    assert_eq!(month.previous_months[0].month, "2026-12");
    assert_eq!(month.previous_months[0].calls, 1000);
    assert_eq!(month.previous_months[0].total_cost, 0.9);
    // Both see the same month, and the limit holds for both.
    assert_eq!(utc.usage(), east.usage());
    assert!(utc.check_budget().is_err());
    assert!(east.check_budget().is_err());
}

#[test]
fn audio_is_charged_by_the_minute_and_attributed_like_any_call() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let tracker = UsageTracker::new(
        &paths,
        &settings("cost_limit: 0.05\nmodel_prices:\n  whisper-1: {input: 0, output: 0}\n"),
        clock_at(DECEMBER_9),
    );
    tracker.set_command("s2t");
    // 3.x recorded no transcription at all, so dictation never reached the
    // limit.
    tracker.record_audio("gpt-transcribe", Duration::from_secs(600), VENDOR);
    tracker.record_audio(" gpt-live-transcribe ", Duration::from_secs(60), VENDOR);
    tracker.record_audio("whisper-1", Duration::from_secs(3_600), VENDOR);
    tracker.record_audio("parakeet-local", Duration::from_secs(30), VENDOR);

    let month = on_disk(&paths);
    assert_eq!(month.calls, 4);
    assert_eq!(month.audio_seconds, 4_290.0);
    assert!((month.total_cost - (0.045 + 0.017)).abs() < 1e-9);
    assert!((month.daily_costs["2026-12-09"] - 0.062).abs() < 1e-9);
    assert_eq!(month.unpriced_calls, 1);
    assert_eq!(month.command_usage["s2t"].count, 4);
    assert_eq!(month.model_usage["gpt-live-transcribe"].audio_seconds, 60.0);
    assert_eq!(month.model_usage["whisper-1"].cost, 0.0);
    assert!(!month.model_usage["whisper-1"].has_unpriced());
    assert!(month.model_usage["parakeet-local"].has_unpriced());
    assert!(tracker.check_budget().is_err());
}

#[test]
fn a_price_that_changes_with_the_new_year_is_charged_by_the_day_of_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // 22:00 UTC on December 31; two hours later the 2027 card applies.
    let seconds = Arc::new(AtomicI64::new(1_798_754_400));
    let source = Arc::clone(&seconds);
    let clock = Clock::from_fn(move || {
        Timestamp::from_unix_seconds(source.load(Ordering::SeqCst)).unwrap()
    });
    assert_eq!(clock.local_now().date_and_clock(), "2026-12-31 22:00");
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock);

    tracker.record("gemini-3.8-flash", tokens(1_000_000, 0), VENDOR);
    assert!((tracker.usage().total_cost - 0.75).abs() < 1e-9);
    tracker.record("gemini-4-argon", tokens(1_000_000, 0), VENDOR);
    assert!((tracker.usage().total_cost - 4.75).abs() < 1e-9);

    seconds.fetch_add(2 * 60 * 60, Ordering::SeqCst);
    tracker.record("gemini-3.8-flash", tokens(1_000_000, 0), VENDOR);
    let january = tracker.usage();
    assert_eq!(january.month, "2027-01");
    assert!((january.total_cost - 1.50).abs() < 1e-9);
}

#[test]
fn absurd_token_counts_are_recorded_without_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(
        paths.usage_file(),
        r#"{"month":"2026-12","total_cost":0,"input_tokens":18446744073709551615,"output_tokens":7,"calls":1,"image_cost":0,"images_generated":18446744073709551615}"#,
    )
    .unwrap();
    let tracker = UsageTracker::new(&paths, &Settings::default(), clock_at(DECEMBER_9));
    tracker.set_command("chat");
    // What a broken or hostile endpoint can put in a usage block.
    let absurd = TokenUsage {
        input: u64::MAX,
        cached_input: 1,
        cache_write: u64::MAX,
        output: u64::MAX,
    };
    tracker.record("gpt-6-luna", absurd, VENDOR);
    tracker.record("unpriced-model", absurd, VENDOR);
    tracker.record_images(3);

    let month = on_disk(&paths);
    assert_eq!(month.calls, 3);
    assert_eq!(month.input_tokens, u64::MAX);
    assert_eq!(month.output_tokens, u64::MAX);
    assert_eq!(month.total_tokens(), u64::MAX);
    assert_eq!(month.images_generated, u64::MAX);
    assert_eq!(month.command_usage["chat"].input_tokens, u64::MAX);
    assert!(month.total_cost.is_finite());
}

#[test]
fn calls_that_cannot_be_saved_are_reported_and_still_counted() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // A directory where the file should be: it can be neither read nor
    // replaced, on any operating system.
    std::fs::create_dir(paths.usage_file()).unwrap();
    let tracker = UsageTracker::new(&paths, &settings("cost_limit: 1\n"), clock_at(DECEMBER_9));
    tracker.record("gpt-6.2-astra", tokens(100_000, 0), VENDOR);
    tracker.record("gpt-6.2-astra", tokens(100_000, 0), VENDOR);

    let notices = tracker.take_notices();
    let unsaved: Vec<_> = notices
        .iter()
        .filter(|notice| matches!(notice, UsageNotice::NotSaved { .. }))
        .collect();
    assert_eq!(unsaved.len(), 1, "{notices:?}");
    assert!(unsaved[0].to_string().starts_with("cannot save usage to "));

    // The limit still holds for this process.
    assert_eq!(tracker.usage().calls, 2);
    tracker.record("gpt-6.2-astra", tokens(100_000, 0), VENDOR);
    assert!(tracker.check_budget().is_err());
}
