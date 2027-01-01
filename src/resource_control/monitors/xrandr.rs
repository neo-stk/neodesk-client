//! Reading `xrandr --query` and `xset q` for the monitor rule on Linux
//! (neodeskapp/neodesk#707), and the arguments that change an output.
//!
use super::plan::{Screen, Size};

/// An output of `xrandr --query`, with what puts it back as it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub screen: Screen,
    /// The arguments after `--output NAME` that give it its mode, place
    /// and turn again; empty when it is off
    pub layout: Vec<String>,
}

fn size(text: &str) -> Option<Size> {
    let (w, h) = text.split_once('x')?;
    // Interlaced modes end in i
    let h = h.trim_end_matches('i');
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// "1920x1080+1920+0" as size and place
fn geometry(text: &str) -> Option<(Size, (i32, i32))> {
    let (wh, rest) = text.split_once('+')?;
    let (x, y) = rest.split_once('+')?;
    Some((size(wh)?, (x.parse().ok()?, y.parse().ok()?)))
}

/// The connected outputs. An output is on when it has a place on the
/// screen; its size is that of its current mode (not turned), its sizes
/// those of its mode lines.
pub fn outputs(query: &str) -> Vec<Output> {
    let mut out: Vec<Output> = Vec::new();
    let mut current: Option<(Output, Option<String>)> = None;
    let finish = |current: Option<(Output, Option<String>)>, out: &mut Vec<Output>| {
        if let Some((mut output, mode)) = current {
            if let Some(mode) = mode {
                // The size is the mode's, as --mode takes it
                if let Some(found) = size(&mode) {
                    output.screen.size = found;
                }
                output.layout.insert(0, mode);
                output.layout.insert(0, "--mode".to_owned());
            } else if output.screen.on {
                output.layout.insert(0, "--auto".to_owned());
            }
            if !output.screen.on {
                output.layout.clear();
            }
            out.push(output);
        }
    };
    for line in query.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') {
            finish(current.take(), &mut out);
            let words: Vec<&str> = line.split_whitespace().collect();
            // A disconnected output that still has a place on the screen
            // is still part of the desktop
            let connected = words.get(1) == Some(&"connected");
            let placed_off_line = words.get(1) == Some(&"disconnected")
                && words.get(2).and_then(|w| geometry(w)).is_some();
            if words.len() < 2 || !(connected || placed_off_line) {
                continue;
            }
            let primary = words.get(2) == Some(&"primary");
            let rest = &words[if primary { 3 } else { 2 }..];
            let placed = rest.first().and_then(|w| geometry(w));
            let mut layout = Vec::new();
            let (on, shown) = match placed {
                Some(((w, h), (x, y))) => {
                    layout.push("--pos".to_owned());
                    layout.push(format!("{x}x{y}"));
                    // The turn comes before the bracket of possible ones
                    let rotation = rest
                        .get(1)
                        .filter(|w| ["normal", "left", "right", "inverted"].contains(w))
                        .copied()
                        .unwrap_or("normal");
                    layout.push("--rotate".to_owned());
                    layout.push(rotation.to_owned());
                    if primary {
                        layout.push("--primary".to_owned());
                    }
                    (true, (w, h))
                }
                None => (false, (0, 0)),
            };
            current = Some((
                Output {
                    screen: Screen {
                        id: words[0].to_owned(),
                        primary,
                        on,
                        size: shown,
                        sizes: Vec::new(),
                    },
                    layout,
                },
                None,
            ));
            continue;
        }
        let Some((output, mode)) = current.as_mut() else {
            continue;
        };
        let mut words = line.split_whitespace();
        let Some(Some(found)) = words.next().map(size) else {
            continue;
        };
        if !output.screen.sizes.contains(&found) {
            output.screen.sizes.push(found);
        }
        // The current mode has a * after its rate
        if mode.is_none() && words.any(|w| w.contains('*')) {
            *mode = line.split_whitespace().next().map(str::to_owned);
        }
    }
    finish(current.take(), &mut out);
    out
}

/// The arguments that change outputs: off, back on as they were, or to
/// another mode. A resized output keeps its place.
pub fn off_args(id: &str) -> Vec<String> {
    vec!["--output".into(), id.into(), "--off".into()]
}

pub fn on_args(id: &str, layout: Option<&str>) -> Vec<String> {
    let mut args = vec!["--output".to_owned(), id.to_owned()];
    match layout.filter(|l| !l.trim().is_empty()) {
        Some(layout) => args.extend(layout.split_whitespace().map(str::to_owned)),
        None => args.push("--auto".to_owned()),
    }
    args
}

pub fn mode_args(id: &str, (w, h): Size) -> Vec<String> {
    vec![
        "--output".into(),
        id.into(),
        "--mode".into(),
        format!("{w}x{h}"),
    ]
}

/// The DPMS state of `xset q`: enabled, and the standby, suspend and off
/// timeouts in seconds. None when the server has no DPMS.
pub fn dpms(xset_q: &str) -> Option<(bool, [u32; 3])> {
    let mut timeouts = None;
    let mut enabled = None;
    for line in xset_q.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let [standby, s, suspend, u, off, o] = words.as_slice() {
            if *standby == "Standby:" && *suspend == "Suspend:" && *off == "Off:" {
                timeouts = Some([s.parse().ok()?, u.parse().ok()?, o.parse().ok()?]);
            }
        }
        let line = line.trim();
        if line == "DPMS is Enabled" {
            enabled = Some(true);
        } else if line == "DPMS is Disabled" {
            enabled = Some(false);
        }
    }
    Some((enabled?, timeouts?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = "Screen 0: minimum 8 x 8, current 4480 x 1440, maximum 32767 x 32767
DP-1 connected primary 2560x1440+0+0 (normal left inverted right x axis y axis) 597mm x 336mm
   2560x1440     59.95*+
   1920x1080     60.00    50.00    59.94
   1920x1080i    60.00
   1280x720      60.00
HDMI-1 connected 1080x1920+2560+0 left (normal left inverted right x axis y axis) 527mm x 296mm
   1920x1080     60.00*+  50.00
   1280x720      60.00
HDMI-2 disconnected (normal left inverted right x axis y axis)
VGA-1 disconnected 1024x768+0+1440 (normal left inverted right x axis y axis) 0mm x 0mm
   1024x768      60.00*
DP-2 connected (normal left inverted right x axis y axis)
   1920x1080     60.00 +
";

    #[test]
    fn outputs_are_read_with_their_place_turn_and_modes() {
        let list = outputs(TWO);
        assert_eq!(list.len(), 4, "{list:?}");
        let dp1 = &list[0];
        assert_eq!(dp1.screen.id, "DP-1");
        assert!(dp1.screen.primary && dp1.screen.on);
        assert_eq!(dp1.screen.size, (2560, 1440));
        assert_eq!(dp1.screen.sizes, vec![(2560, 1440), (1920, 1080), (1280, 720)]);
        assert_eq!(
            dp1.layout.join(" "),
            "--mode 2560x1440 --pos 0x0 --rotate normal --primary"
        );
        let hdmi = &list[1];
        assert_eq!(hdmi.screen.size, (1920, 1080), "the mode, not turned");
        assert!(!hdmi.screen.primary);
        assert_eq!(
            hdmi.layout.join(" "),
            "--mode 1920x1080 --pos 2560x0 --rotate left"
        );
        let ghost = &list[2];
        assert_eq!(ghost.screen.id, "VGA-1");
        assert!(ghost.screen.on, "unplugged but still on the desktop");
        let off = &list[3];
        assert_eq!(off.screen.id, "DP-2");
        assert!(!off.screen.on);
        assert_eq!(off.screen.size, (0, 0));
        assert!(off.layout.is_empty());
    }

    #[test]
    fn an_output_goes_on_with_its_saved_layout_or_an_automatic_one() {
        assert_eq!(
            on_args("HDMI-1", Some("--mode 1920x1080 --pos 2560x0 --rotate left")).join(" "),
            "--output HDMI-1 --mode 1920x1080 --pos 2560x0 --rotate left"
        );
        assert_eq!(on_args("HDMI-1", None).join(" "), "--output HDMI-1 --auto");
    }

    #[test]
    fn dpms_is_read_from_xset() {
        let q = "Keyboard Control:\n  auto repeat:  on\nDPMS (Energy Star):\n  Standby: 600    Suspend: 900    Off: 1200\n  DPMS is Enabled\n  Monitor is On\n";
        assert_eq!(dpms(q), Some((true, [600, 900, 1200])));
        let q = "DPMS (Energy Star):\n  Standby: 0    Suspend: 0    Off: 0\n  DPMS is Disabled\n";
        assert_eq!(dpms(q), Some((false, [0, 0, 0])));
        assert_eq!(dpms("Server does not have the DPMS Extension\n"), None);
    }
}
