//! Dates and times as Claude writes them for date fields.

/// A date, a time of day, or both.
#[derive(Debug, PartialEq)]
pub struct Moment {
    /// Year, month and day.
    pub date: Option<(u32, u32, u32)>,
    /// Hour from 0 to 23, minute and second.
    pub time: Option<(u32, u32, u32)>,
}

impl Moment {
    /// `2026-03-04`, `14:30`, `14:30:05`, or a date and a time with a `T` or a space between.
    pub fn parse(text: &str) -> Option<Moment> {
        let text = text.trim();
        let (date, time) = match text.split_once(['T', 't', ' ']) {
            Some((date, time)) => (Some(date), Some(time)),
            None if text.contains(':') => (None, Some(text)),
            None => (Some(text), None),
        };
        Some(Moment {
            date: match date {
                Some(d) => Some(numbers(d, '-').and_then(real_date)?),
                None => None,
            },
            time: match time {
                Some(t) => Some(numbers(t.trim(), ':').and_then(real_time)?),
                None => None,
            },
        })
    }
}

fn numbers(text: &str, between: char) -> Option<Vec<u32>> {
    text.split(between).map(|n| n.parse().ok()).collect()
}

fn real_date(parts: Vec<u32>) -> Option<(u32, u32, u32)> {
    let [year, month, day] = parts[..] else { return None };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        2 => 28 + u32::from(leap),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    ((1..=9999).contains(&year) && (1..=12).contains(&month) && (1..=last).contains(&day)).then_some((year, month, day))
}

fn real_time(parts: Vec<u32>) -> Option<(u32, u32, u32)> {
    let (hour, minute, second) = match parts[..] {
        [hour, minute] => (hour, minute, 0),
        [hour, minute, second] => (hour, minute, second),
        _ => return None,
    };
    (hour < 24 && minute < 60 && second < 60).then_some((hour, minute, second))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_times() {
        let of = |text| Moment::parse(text).map(|m| (m.date, m.time));
        assert_eq!(of("2026-03-04"), Some((Some((2026, 3, 4)), None)));
        assert_eq!(of(" 14:30 "), Some((None, Some((14, 30, 0)))));
        assert_eq!(of("2026-03-04T09:05:07"), Some((Some((2026, 3, 4)), Some((9, 5, 7)))));
        assert_eq!(of("2024-02-29 00:00"), Some((Some((2024, 2, 29)), Some((0, 0, 0)))));
        for bad in ["", "tomorrow", "2026-13-01", "2026-02-29", "03/04/2026", "25:00", "12", "2026-03-04T"] {
            assert_eq!(of(bad), None, "{bad:?}");
        }
    }
}
