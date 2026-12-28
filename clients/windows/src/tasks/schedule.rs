//! When a task should run, read from plain words. Times are Unix milliseconds;
//! `offset` is local time minus UTC, in seconds.

pub const DAY: i64 = 86_400_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    /// None runs as soon as its turn comes.
    pub run_at: Option<i64>,
    pub daily: bool,
}

/// "5", "5pm", "17:30", "5:30 p.m." as minutes after midnight.
fn clock(words: &[&str]) -> Option<(i64, usize)> {
    let first = words.first()?.trim_end_matches([',', '.', '!']);
    let mut text = first.replace('.', "");
    let mut used = 1;
    if !text.ends_with("am")
        && !text.ends_with("pm")
        && let Some(next) = words.get(1)
    {
        let next = next.trim_end_matches([',', '!']).replace('.', "");
        if next == "am" || next == "pm" {
            text.push_str(&next);
            used = 2;
        }
    }
    let (digits, half) = if let Some(t) = text.strip_suffix("am") {
        (t, Some(0))
    } else if let Some(t) = text.strip_suffix("pm") {
        (t, Some(12))
    } else {
        (text.as_str(), None)
    };
    let (hour, minute) = match digits.split_once(':') {
        Some((h, m)) if m.len() == 2 => (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?),
        Some(_) => return None,
        // A bare number is only a time with am or pm: "at 5 places" is not.
        None => {
            half?;
            (digits.parse::<i64>().ok()?, 0)
        }
    };
    let hour = match half {
        Some(add) if (1..=12).contains(&hour) => hour % 12 + add,
        None if (0..24).contains(&hour) => hour,
        _ => return None,
    };
    (0..60).contains(&minute).then_some((hour * 60 + minute, used))
}

/// The time phrase starting at `words[0]`, and how many words it takes.
fn phrase(words: &[&str], now: i64, offset: i64) -> Option<(Schedule, usize)> {
    let word = |i: usize| words.get(i).map_or("", |w| w.trim_end_matches([',', '.', '!']));
    let local = now + offset * 1000;
    let midnight = local - local.rem_euclid(DAY);
    let at = |day: i64, minutes: i64| midnight + day * DAY + minutes * 60_000 - offset * 1000;
    let next = |minutes: i64| {
        if at(0, minutes) > now {
            at(0, minutes)
        } else {
            at(1, minutes)
        }
    };
    let once = |t: i64| Schedule {
        run_at: Some(t),
        daily: false,
    };
    if word(0) == "in" {
        let amount = match word(1) {
            "a" | "an" | "one" => 1,
            n => n.parse::<i64>().ok().filter(|n| (1..=10_000).contains(n))?,
        };
        let unit = match word(2) {
            "minute" | "minutes" | "min" | "mins" => 60_000,
            "hour" | "hours" => 3_600_000,
            "day" | "days" => DAY,
            _ => return None,
        };
        return Some((once(now + amount * unit), 3));
    }
    let (daily, from) = match (word(0), word(1)) {
        ("every", "day") => (true, 2),
        ("daily", _) => (true, 1),
        _ => (false, 0),
    };
    let tomorrow = word(from) == "tomorrow";
    let from = from + usize::from(tomorrow);
    if word(from) != "at" {
        return None;
    }
    let (minutes, used) = clock(&words[(from + 1).min(words.len())..])?;
    let run_at = if tomorrow { at(1, minutes) } else { next(minutes) };
    Some((
        Schedule {
            run_at: Some(run_at),
            daily,
        },
        from + 1 + used,
    ))
}

/// Takes a time phrase off the start or end of an instruction.
pub fn split(text: &str, now: i64, offset: i64) -> (String, Schedule) {
    let words: Vec<&str> = text.split_whitespace().collect();
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let lower: Vec<&str> = lower.iter().map(String::as_str).collect();
    for start in 0..words.len() {
        let Some((schedule, used)) = phrase(&lower[start..], now, offset) else {
            continue;
        };
        let end = start + used;
        if start != 0 && end != words.len() {
            continue;
        }
        let rest = if start == 0 {
            words[end..].join(" ")
        } else {
            words[..start].join(" ")
        };
        let rest = rest.trim().trim_end_matches(',').to_string();
        if !rest.is_empty() {
            return (rest, schedule);
        }
    }
    (text.trim().to_string(), Schedule::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1970-01-10, 10:00 local, one hour east of UTC.
    const NOW: i64 = 9 * DAY + 9 * 3_600_000;
    fn at(day: i64, hour: i64, minute: i64) -> Option<i64> {
        Some(day * DAY + (hour - 1) * 3_600_000 + minute * 60_000)
    }

    #[test]
    fn times_are_read_from_either_end() {
        let read = |t: &str| split(t, NOW, 3_600);
        assert_eq!(read("call Ada at 5pm").1.run_at, at(9, 17, 0));
        assert_eq!(read("call Ada at 5pm").0, "call Ada");
        assert_eq!(read("at 9:15, stretch").1.run_at, at(10, 9, 15));
        assert_eq!(read("check news tomorrow at 8 a.m.").1.run_at, at(10, 8, 0));
        assert_eq!(read("in 20 minutes drink water").1.run_at, Some(NOW + 1_200_000));
        let daily = read("summarise the news every day at 07:00");
        assert_eq!(daily.0, "summarise the news");
        assert_eq!((daily.1.run_at, daily.1.daily), (at(10, 7, 0), true));
    }

    #[test]
    fn ordinary_numbers_are_not_times() {
        for text in [
            "look at 5 places to visit",
            "research life in 2050",
            "compare prices at 25:00",
            "at 5pm",
        ] {
            assert_eq!(split(text, NOW, 0).1, Schedule::default(), "{text}");
        }
    }
}
