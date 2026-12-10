//! Numbers as every interface writes them: `12.4k` tokens, `$0.0123`,
//! `3.4s`, `1 line`.

use std::time::Duration;

/// A token count: exact below a thousand, then `12.4k`, `165k`, `2.5M`.
pub fn tokens(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let mut shown = String::new();
    for (suffix, size) in [("k", 1e3), ("M", 1e6), ("B", 1e9)] {
        // Lossy only above 2^53 tokens, which nothing reaches.
        let value = count as f64 / size;
        shown = if value < 99.95 {
            format!("{value:.1}{suffix}")
        } else {
            format!("{value:.0}{suffix}")
        };
        // `999.96k` would round to `1000k`; the next unit says it shorter.
        if value < 999.5 {
            break;
        }
    }
    shown
}

/// Dollars with two decimals, and up to six when a smaller amount needs
/// them for three significant digits, so a cheap call does not read as
/// free: `$0.0123`, `$0.08`, `$12.50`.
pub fn cost(usd: f64) -> String {
    let mut decimals = 2;
    while decimals < 6 && usd > 0.0 && usd * 10f64.powi(decimals) < 99.5 {
        decimals += 1;
    }
    let digits = usize::try_from(decimals).unwrap_or(2);
    let mut text = format!("{usd:.digits$}");
    while text.ends_with('0')
        && text
            .rsplit_once('.')
            .is_some_and(|(_, tail)| tail.len() > 2)
    {
        text.pop();
    }
    format!("${text}")
}

/// How long something took: `0.4s` and `3.4s` below ten seconds, then
/// `42s`, `1m 05s`, `2h 05m`.
pub fn duration(time: Duration) -> String {
    let tenths = time.as_millis().saturating_add(50) / 100;
    if tenths < 100 {
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else {
        whole(time.as_millis().saturating_add(500) / 1000)
    }
}

/// Time that is still passing, in whole seconds as a clock counts them:
/// `6s`, `1m 05s`, `2h 05m`.
pub fn clock(time: Duration) -> String {
    whole(u128::from(time.as_secs()))
}

fn whole(seconds: u128) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3_600, seconds % 3_600 / 60),
    }
}

/// `1 line`, `120 lines`.
pub fn counted(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_shorten_at_a_thousand_and_lose_the_decimal_at_a_hundred() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_000), "1.0k");
        assert_eq!(tokens(12_449), "12.4k");
        assert_eq!(tokens(99_949), "99.9k");
        assert_eq!(tokens(99_950), "100k");
        assert_eq!(tokens(165_000), "165k");
        assert_eq!(tokens(999_499), "999k");
        assert_eq!(tokens(999_500), "1.0M");
        assert_eq!(tokens(999_960), "1.0M");
        assert_eq!(tokens(2_500_000), "2.5M");
        assert_eq!(tokens(7_000_000_000), "7.0B");
    }

    #[test]
    fn a_cost_keeps_three_digits_below_a_dollar_and_two_decimals_above() {
        assert_eq!(cost(0.0), "$0.00");
        assert_eq!(cost(0.0123), "$0.0123");
        assert_eq!(cost(0.012), "$0.012");
        assert_eq!(cost(0.0012), "$0.0012");
        assert_eq!(cost(0.000_004), "$0.000004");
        assert_eq!(cost(0.000_000_4), "$0.00");
        assert_eq!(cost(0.08), "$0.08");
        assert_eq!(cost(0.084), "$0.084");
        assert_eq!(cost(0.5), "$0.50");
        assert_eq!(cost(1.2345), "$1.23");
        assert_eq!(cost(12.5), "$12.50");
    }

    #[test]
    fn durations_are_tenths_then_seconds_then_minutes_then_hours() {
        assert_eq!(duration(Duration::from_millis(440)), "0.4s");
        assert_eq!(duration(Duration::from_millis(3_440)), "3.4s");
        assert_eq!(duration(Duration::from_millis(9_960)), "10s");
        assert_eq!(duration(Duration::from_secs(42)), "42s");
        assert_eq!(duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(duration(Duration::from_secs(7_500)), "2h 05m");
        assert_eq!(clock(Duration::from_millis(6_900)), "6s");
        assert_eq!(clock(Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn one_thing_is_counted_in_the_singular() {
        assert_eq!(counted(1, "line", "lines"), "1 line");
        assert_eq!(counted(0, "line", "lines"), "0 lines");
        assert_eq!(counted(120, "line", "lines"), "120 lines");
    }
}
