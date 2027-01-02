//! What the monitor rule (neo-stk/neodesk#707) asks of the screens,
//! worked out without touching them: which screens go off or on again,
//! which change their size, where the brightness goes and when the
//! screens switch off. Each system's part only reads and changes screens.
//!
//! Safety: the primary screen always stays on and at least one screen
//! stays on, a screen never goes to a size it doesn't offer, and NeoDesk
//! puts back only what it changed itself and the person hasn't changed
//! since (a screen still at the size NeoDesk set, a brightness still at
//! NeoDesk's value).
//!
//! Standard library only, so it tests alone: `rustc --edition 2021 --test`.

/// Width and height in pixels.
pub type Size = (u32, u32);

/// How long nobody has to use the computer before a power schedule
/// switches the screens off, in seconds.
pub const IDLE_SECONDS: u64 = 60;

/// The monitor rule, as the server sends it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rule {
    /// The most screens on at once; None is no limit
    pub max_count: Option<usize>,
    /// The largest size a screen may run at; None is no limit
    pub resolution: Option<Size>,
    /// The highest brightness in percent; None is no limit
    pub brightness_percent: Option<u8>,
    /// When the screens switch off; None is never
    pub screens_off: Option<Window>,
}

/// A time of day when the screens switch off, from start up to end, in
/// minutes after midnight on the computer's clock. It may run over
/// midnight; a start equal to the end is the whole day.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub start: u16,
    pub end: u16,
}

fn minutes(text: &str) -> Option<u16> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: u16 = hours.parse().ok()?;
    let minutes: u16 = minutes.parse().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

impl Window {
    /// Reads `off:HH:MM-HH:MM`.
    pub fn parse(text: &str) -> Option<Self> {
        let (start, end) = text.trim().strip_prefix("off:")?.split_once('-')?;
        Some(Self {
            start: minutes(start)?,
            end: minutes(end)?,
        })
    }

    pub fn contains(&self, minute: u16) -> bool {
        if self.start == self.end {
            true
        } else if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }

    /// "22:00 to 06:00"
    pub fn text(&self) -> String {
        let hm = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
        format!("{} to {}", hm(self.start), hm(self.end))
    }
}

impl Rule {
    /// Reads the rule's fields. Values that allow everything are no limit:
    /// a count of 0, the resolution "any", a brightness of 0 or 100 and an
    /// empty schedule. Anything the server wouldn't send is an error.
    pub fn parse(
        max_count: i64,
        resolution: &str,
        brightness_percent: i64,
        power_schedule: &str,
    ) -> Result<Self, String> {
        let max_count = match max_count {
            0 => None,
            1..=64 => Some(max_count as usize),
            _ => return Err(format!("max_count {max_count} is out of range")),
        };
        let resolution = match resolution.trim() {
            "" | "any" => None,
            size => {
                let parsed = size
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                    .filter(|(w, h)| *w > 0 && *h > 0);
                Some(parsed.ok_or_else(|| format!("resolution {size:?} is not WIDTHxHEIGHT"))?)
            }
        };
        let brightness_percent = match brightness_percent {
            0 | 100 => None,
            1..=99 => Some(brightness_percent as u8),
            _ => return Err(format!("brightness_percent {brightness_percent} is out of range")),
        };
        let screens_off = match power_schedule.trim() {
            "" => None,
            text => Some(
                Window::parse(text)
                    .ok_or_else(|| format!("power_schedule {text:?} is not off:HH:MM-HH:MM"))?,
            ),
        };
        Ok(Self {
            max_count,
            resolution,
            brightness_percent,
            screens_off,
        })
    }

    pub fn limits(&self) -> bool {
        self != &Self::default()
    }
}

/// One screen as the system shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screen {
    /// The system's name of the screen, the same for as long as it is
    /// plugged in
    pub id: String,
    pub primary: bool,
    /// On and part of the desktop
    pub on: bool,
    /// The size it runs at; (0, 0) when it is off
    pub size: Size,
    /// The sizes it offers
    pub sizes: Vec<Size>,
}

/// Whether `size` stays within `cap`, turned as the screen is: a screen
/// on its side at 1080x1920 fits 1920x1080.
pub fn fits(size: Size, cap: Size) -> bool {
    let (long, short) = (size.0.max(size.1), size.0.min(size.1));
    long <= cap.0.max(cap.1) && short <= cap.0.min(cap.1)
}

/// Whether two sizes are the same mode, whichever way the screen is turned.
pub fn same(a: Size, b: Size) -> bool {
    a == b || (a.0 == b.1 && a.1 == b.0)
}

/// The largest of `sizes` that fits `cap`, by area, then width.
pub fn best_fit(sizes: &[Size], cap: Size) -> Option<Size> {
    sizes
        .iter()
        .copied()
        .filter(|size| size.0 > 0 && size.1 > 0 && fits(*size, cap))
        .max_by_key(|(w, h)| (u64::from(*w) * u64::from(*h), *w))
}

/// What NeoDesk changed on the screens, so that it can put it back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changed {
    /// Screens it switched off
    pub off: Vec<String>,
    /// Screens it gave another size: (screen, size before, size it set)
    pub sizes: Vec<(String, Size, Size)>,
}

impl Changed {
    pub fn is_empty(&self) -> bool {
        self.off.is_empty() && self.sizes.is_empty()
    }
}

/// What to do to the screens.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// Screens NeoDesk switched off that go on again
    pub switch_on: Vec<String>,
    pub switch_off: Vec<String>,
    /// (screen, size to set)
    pub resize: Vec<(String, Size)>,
    /// Screens that run above the cap and offer no size within it
    pub no_fit: Vec<String>,
    /// What NeoDesk has changed once the plan ran
    pub changed: Changed,
}

impl Plan {
    pub fn changes_something(&self) -> bool {
        !(self.switch_on.is_empty() && self.switch_off.is_empty() && self.resize.is_empty())
    }
}

/// The plan for `screens` under `rule`, given what NeoDesk `changed`
/// before. A rule that limits nothing puts back what NeoDesk changed.
pub fn plan(rule: &Rule, screens: &[Screen], changed: &Changed) -> Plan {
    let mut out = Plan::default();
    // Screens NeoDesk switched off that are still there and still off;
    // one the person switched on again is theirs now
    let ours_off: Vec<&Screen> = screens
        .iter()
        .filter(|s| !s.on && changed.off.contains(&s.id))
        .collect();
    // Primary first, then in the system's order; the screens that are on
    // before those NeoDesk switched off, so a rule never swaps screens
    let mut candidates: Vec<&Screen> = screens.iter().filter(|s| s.on && s.primary).collect();
    candidates.extend(screens.iter().filter(|s| s.on && !s.primary));
    candidates.extend(ours_off.iter().copied());
    let keep = rule.max_count.unwrap_or(usize::MAX).max(1);
    for (index, screen) in candidates.iter().enumerate() {
        let stays_on = index < keep;
        match (screen.on, stays_on) {
            (true, false) => {
                out.switch_off.push(screen.id.clone());
                out.changed.off.push(screen.id.clone());
            }
            (false, true) => out.switch_on.push(screen.id.clone()),
            (false, false) => out.changed.off.push(screen.id.clone()),
            (true, true) => {}
        }
    }
    for screen in screens {
        let earlier = changed.sizes.iter().find(|(id, _, _)| id == &screen.id);
        if !screen.on {
            // Not on now: keep the record of a screen NeoDesk switched off,
            // its size goes back when it is on again
            if let Some(entry) = earlier.filter(|_| out.changed.off.contains(&screen.id)) {
                out.changed.sizes.push(entry.clone());
            }
            continue;
        }
        if out.switch_off.contains(&screen.id) {
            if let Some(entry) = earlier {
                out.changed.sizes.push(entry.clone());
            }
            continue;
        }
        // The size the screen would have without the rule: the one before
        // NeoDesk's change while the screen still runs at NeoDesk's size
        // and still offers the one before
        let base = match earlier {
            Some((_, before, set))
                if same(*set, screen.size) && screen.sizes.iter().any(|s| same(*s, *before)) =>
            {
                *before
            }
            _ => screen.size,
        };
        let target = match rule.resolution {
            Some(cap) if !fits(base, cap) => match best_fit(&screen.sizes, cap) {
                Some(size) => size,
                None => {
                    out.no_fit.push(screen.id.clone());
                    screen.size
                }
            },
            _ => base,
        };
        if !same(target, screen.size) {
            out.resize.push((screen.id.clone(), target));
        }
        if !same(target, base) {
            out.changed.sizes.push((screen.id.clone(), base, target));
        }
    }
    out
}

/// One screen whose brightness NeoDesk can set, in percent.
#[derive(Clone, Debug, PartialEq)]
pub struct Light {
    pub id: String,
    pub percent: u8,
}

/// Where each brightness goes under `cap`, given what NeoDesk `changed`
/// before as (screen, brightness before, brightness it set): the changes
/// to make and the record after them. Without a cap NeoDesk's own values
/// go back to the ones before.
pub fn brightness(
    cap: Option<u8>,
    lights: &[Light],
    changed: &[(String, u8, u8)],
) -> (Vec<(String, u8)>, Vec<(String, u8, u8)>) {
    let mut set = Vec::new();
    let mut record = Vec::new();
    for light in lights {
        let base = match changed.iter().find(|(id, _, _)| id == &light.id) {
            Some((_, before, ours)) if *ours == light.percent => *before,
            _ => light.percent,
        };
        let target = cap.map_or(base, |cap| base.min(cap));
        if target != light.percent {
            set.push((light.id.clone(), target));
        }
        if target != base {
            record.push((light.id.clone(), base, target));
        }
    }
    (set, record)
}

/// Whether the screens switch off now: inside the window, after
/// IDLE_SECONDS without use, and once for each time nobody uses the
/// computer (`blanked_at_idle` is the idle time when NeoDesk last switched
/// them off; idle time that went down since means someone used it).
pub fn switch_off_now(
    window: Option<Window>,
    minute_of_day: u16,
    idle_seconds: u64,
    blanked_at_idle: Option<u64>,
) -> bool {
    let Some(window) = window else {
        return false;
    };
    window.contains(minute_of_day)
        && idle_seconds >= IDLE_SECONDS
        && blanked_at_idle.map_or(true, |at| idle_seconds < at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: &str, primary: bool, size: Size, sizes: &[Size]) -> Screen {
        Screen {
            id: id.to_owned(),
            primary,
            on: size != (0, 0),
            size,
            sizes: sizes.to_vec(),
        }
    }

    const SIZES: [Size; 4] = [(3840, 2160), (2560, 1440), (1920, 1080), (1280, 720)];

    #[test]
    fn the_rule_is_read_as_the_server_sends_it() {
        assert_eq!(Rule::parse(0, "any", 100, ""), Ok(Rule::default()));
        assert!(!Rule::parse(0, "", 0, " ").unwrap().limits());
        let rule = Rule::parse(2, "1920x1080", 70, "off:22:00-06:30").unwrap();
        assert_eq!(rule.max_count, Some(2));
        assert_eq!(rule.resolution, Some((1920, 1080)));
        assert_eq!(rule.brightness_percent, Some(70));
        assert_eq!(rule.screens_off, Some(Window { start: 1320, end: 390 }));
        assert!(rule.limits());
        for bad in [
            Rule::parse(-1, "any", 100, ""),
            Rule::parse(0, "big", 100, ""),
            Rule::parse(0, "0x1080", 100, ""),
            Rule::parse(0, "any", 101, ""),
            Rule::parse(0, "any", 100, "off:24:00-06:00"),
            Rule::parse(0, "any", 100, "on:22:00-06:00"),
            Rule::parse(0, "any", 100, "off:9:00-10:00"),
        ] {
            assert!(bad.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_window_runs_over_midnight_and_equal_ends_are_the_whole_day() {
        let night = Window::parse("off:22:00-06:00").unwrap();
        assert!(night.contains(22 * 60));
        assert!(night.contains(23 * 60 + 59));
        assert!(night.contains(0));
        assert!(night.contains(5 * 60 + 59));
        assert!(!night.contains(6 * 60));
        assert!(!night.contains(12 * 60));
        let lunch = Window::parse("off:12:00-13:00").unwrap();
        assert!(lunch.contains(12 * 60 + 30));
        assert!(!lunch.contains(13 * 60));
        assert!(!lunch.contains(11 * 60 + 59));
        assert!(Window::parse("off:08:00-08:00").unwrap().contains(3));
        assert_eq!(night.text(), "22:00 to 06:00");
    }

    #[test]
    fn sizes_fit_as_the_screen_is_turned() {
        assert!(fits((1920, 1080), (1920, 1080)));
        assert!(fits((1080, 1920), (1920, 1080)));
        assert!(fits((1680, 1050), (1920, 1080)));
        assert!(!fits((2560, 1440), (1920, 1080)));
        assert!(!fits((1920, 1200), (1920, 1080)));
        assert_eq!(best_fit(&SIZES, (1920, 1080)), Some((1920, 1080)));
        assert_eq!(best_fit(&[(1920, 1200), (1680, 1050), (1600, 1200)], (1920, 1080)), Some((1680, 1050)));
        assert_eq!(best_fit(&[(3840, 2160)], (1920, 1080)), None);
    }

    #[test]
    fn extra_screens_go_off_and_the_primary_stays_on() {
        let screens = [
            screen("B", false, (1920, 1080), &SIZES),
            screen("A", true, (1920, 1080), &SIZES),
            screen("C", false, (1920, 1080), &SIZES),
        ];
        let rule = Rule {
            max_count: Some(2),
            ..Rule::default()
        };
        let p = plan(&rule, &screens, &Changed::default());
        assert_eq!(p.switch_off, vec!["C"]);
        assert!(p.switch_on.is_empty());
        assert_eq!(p.changed.off, vec!["C"]);
        let one = Rule {
            max_count: Some(1),
            ..Rule::default()
        };
        let p = plan(&one, &screens, &Changed::default());
        assert_eq!(p.switch_off, vec!["B", "C"]);
        // The primary stays on even when it comes last in the list
        assert!(!p.switch_off.contains(&"A".to_owned()));
    }

    #[test]
    fn the_screens_neodesk_switched_off_go_on_when_the_rule_allows_them() {
        let screens = [
            screen("A", true, (1920, 1080), &SIZES),
            screen("B", false, (0, 0), &SIZES),
            screen("C", false, (0, 0), &SIZES),
        ];
        // C was off before NeoDesk: it stays the person's
        let changed = Changed {
            off: vec!["B".to_owned()],
            ..Changed::default()
        };
        let p = plan(&Rule::default(), &screens, &changed);
        assert_eq!(p.switch_on, vec!["B"]);
        assert!(p.switch_off.is_empty());
        assert!(p.changed.is_empty());
        // A rule that still allows only one keeps B off and remembers it
        let one = Rule {
            max_count: Some(1),
            ..Rule::default()
        };
        let p = plan(&one, &screens, &changed);
        assert!(!p.changes_something());
        assert_eq!(p.changed.off, vec!["B"]);
        // B unplugged: nothing to put back
        let p = plan(&Rule::default(), &screens[..1], &changed);
        assert!(!p.changes_something());
        assert!(p.changed.is_empty());
    }

    #[test]
    fn a_screen_the_person_switched_on_again_counts_as_on() {
        let screens = [
            screen("A", true, (1920, 1080), &SIZES),
            screen("B", false, (1920, 1080), &SIZES),
        ];
        let changed = Changed {
            off: vec!["B".to_owned()],
            ..Changed::default()
        };
        let one = Rule {
            max_count: Some(1),
            ..Rule::default()
        };
        let p = plan(&one, &screens, &changed);
        assert_eq!(p.switch_off, vec!["B"], "the rule holds");
        let p = plan(&Rule::default(), &screens, &changed);
        assert!(!p.changes_something());
        assert!(p.changed.is_empty());
    }

    #[test]
    fn screens_above_the_cap_get_the_largest_size_within_it_and_it_goes_back() {
        let screens = [
            screen("A", true, (3840, 2160), &SIZES),
            screen("B", false, (1280, 720), &SIZES),
        ];
        let cap = Rule {
            resolution: Some((1920, 1080)),
            ..Rule::default()
        };
        let p = plan(&cap, &screens, &Changed::default());
        assert_eq!(p.resize, vec![("A".to_owned(), (1920, 1080))]);
        assert_eq!(p.changed.sizes, vec![("A".to_owned(), (3840, 2160), (1920, 1080))]);
        // The rule holds: nothing more to do
        let now = [
            screen("A", true, (1920, 1080), &SIZES),
            screen("B", false, (1280, 720), &SIZES),
        ];
        let held = plan(&cap, &now, &p.changed);
        assert!(!held.changes_something());
        assert_eq!(held.changed, p.changed);
        // A higher cap brings it up as far as allowed
        let higher = Rule {
            resolution: Some((2560, 1440)),
            ..Rule::default()
        };
        let p2 = plan(&higher, &now, &p.changed);
        assert_eq!(p2.resize, vec![("A".to_owned(), (2560, 1440))]);
        assert_eq!(p2.changed.sizes, vec![("A".to_owned(), (3840, 2160), (2560, 1440))]);
        // Lifted: back to the size before
        let lifted = plan(&Rule::default(), &now, &p.changed);
        assert_eq!(lifted.resize, vec![("A".to_owned(), (3840, 2160))]);
        assert!(lifted.changed.is_empty());
    }

    #[test]
    fn a_size_the_person_chose_since_is_left_alone() {
        let changed = Changed {
            sizes: vec![("A".to_owned(), (3840, 2160), (1920, 1080))],
            ..Changed::default()
        };
        let now = [screen("A", true, (1280, 720), &SIZES)];
        let p = plan(&Rule::default(), &now, &changed);
        assert!(!p.changes_something());
        assert!(p.changed.is_empty());
        // Or the size before is gone (another screen on the same port)
        let other = [screen("A", true, (1920, 1080), &[(1920, 1080)])];
        let p = plan(&Rule::default(), &other, &changed);
        assert!(!p.changes_something());
    }

    #[test]
    fn a_screen_on_its_side_keeps_its_record() {
        // The system shows the size turned, its modes are not
        let changed = Changed {
            sizes: vec![("A".to_owned(), (2560, 1440), (1920, 1080))],
            ..Changed::default()
        };
        let now = [screen("A", true, (1080, 1920), &SIZES)];
        let cap = Rule {
            resolution: Some((1920, 1080)),
            ..Rule::default()
        };
        let held = plan(&cap, &now, &changed);
        assert!(!held.changes_something());
        assert_eq!(held.changed, changed);
        let lifted = plan(&Rule::default(), &now, &changed);
        assert_eq!(lifted.resize, vec![("A".to_owned(), (2560, 1440))]);
    }

    #[test]
    fn a_screen_without_a_size_within_the_cap_stays_as_it_is() {
        let screens = [screen("A", true, (3840, 2160), &[(3840, 2160)])];
        let cap = Rule {
            resolution: Some((1920, 1080)),
            ..Rule::default()
        };
        let p = plan(&cap, &screens, &Changed::default());
        assert!(!p.changes_something());
        assert_eq!(p.no_fit, vec!["A"]);
    }

    #[test]
    fn brightness_goes_down_to_the_cap_and_back_up_when_it_goes() {
        let lights = [
            Light {
                id: "panel".into(),
                percent: 90,
            },
            Light {
                id: "dim".into(),
                percent: 40,
            },
        ];
        let (set, record) = brightness(Some(70), &lights, &[]);
        assert_eq!(set, vec![("panel".to_owned(), 70)]);
        assert_eq!(record, vec![("panel".to_owned(), 90, 70)]);
        let now = [Light {
            id: "panel".into(),
            percent: 70,
        }];
        let (set, kept) = brightness(Some(70), &now, &record);
        assert!(set.is_empty());
        assert_eq!(kept, record);
        let (set, record_after) = brightness(None, &now, &record);
        assert_eq!(set, vec![("panel".to_owned(), 90)]);
        assert!(record_after.is_empty());
        // The person dimmed it further: theirs
        let dimmer = [Light {
            id: "panel".into(),
            percent: 30,
        }];
        let (set, record_after) = brightness(None, &dimmer, &record);
        assert!(set.is_empty() && record_after.is_empty());
    }

    #[test]
    fn screens_switch_off_once_per_idle_spell_inside_the_window() {
        let night = Window::parse("off:22:00-06:00");
        let at = |h: u16| h * 60;
        assert!(!switch_off_now(None, at(23), 600, None));
        assert!(!switch_off_now(night, at(12), 600, None));
        assert!(!switch_off_now(night, at(23), IDLE_SECONDS - 1, None), "someone is using it");
        assert!(switch_off_now(night, at(23), IDLE_SECONDS, None));
        // Still idle since NeoDesk switched them off: not again
        assert!(!switch_off_now(night, at(23), 300, Some(IDLE_SECONDS)));
        // Someone used it and left it again
        assert!(switch_off_now(night, at(23), IDLE_SECONDS, Some(300)));
    }
}
