//! Turns Linux input events from an e-reader's touch screen and buttons into pointer and key
//! events. Only the first finger is followed.

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_MSC: u16 = 4;
const MSC_RAW: u16 = 3;
/// The first of the four values Kobo's motion sensors send as `MSC_RAW`: held with the top
/// edge down, then up, to the right, and to the left.
const GSENSOR_PORTRAIT_DOWN: i32 = 0x17;
pub const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_TOUCH: u16 = 0x14a;
const KEY_H: u16 = 35;
const KEY_F1: u16 = 59;
const KEY_HOME: u16 = 102;
const KEY_POWER: u16 = 116;
const KEY_PAGE_BACK: u16 = 193;
const KEY_PAGE_FORWARD: u16 = 194;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Touch {
    Down(i32, i32),
    Move(i32, i32),
    Up(i32, i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Power,
    SleepCover,
    PageBack,
    PageForward,
    Home,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Touch(Touch),
    Button(Button, bool),
    /// How the reader is held: 0 to 3 for the top edge down, up, to the right, to the left.
    Tilt(u8),
}

/// How the panel's coordinates map to the upright screen.
#[derive(Clone, Copy, Debug, Default)]
pub struct Orientation {
    pub swap_axes: bool,
    pub mirror_x: bool,
    pub mirror_y: bool,
    /// The largest raw values, before swapping; 0 when the driver does not say.
    pub max_x: i32,
    pub max_y: i32,
    pub screen_width: i32,
    pub screen_height: i32,
}

impl Orientation {
    fn to_screen(self, x: i32, y: i32) -> (i32, i32) {
        let (mut x, mut y, mut max_x, mut max_y) = (x, y, self.max_x, self.max_y);
        if self.swap_axes {
            (x, y) = (y, x);
            (max_x, max_y) = (max_y, max_x);
        }
        if max_x <= 0 {
            max_x = self.screen_width - 1;
        }
        if max_y <= 0 {
            max_y = self.screen_height - 1;
        }
        if self.mirror_x {
            x = max_x - x;
        }
        if self.mirror_y {
            y = max_y - y;
        }
        // Some panels report a finer grid than the screen has pixels.
        let scale = |value: i32, max: i32, size: i32| {
            (value as i64 * (size - 1) as i64 / max.max(1) as i64).clamp(0, size as i64 - 1) as i32
        };
        (
            scale(x, max_x, self.screen_width),
            scale(y, max_y, self.screen_height),
        )
    }
}

/// Follows one contact through the multitouch protocols Kobo drivers use: slots where lifting
/// is tracking ID -1, drivers without slots where lifting is `BTN_TOUCH` 0 or touch-major 0,
/// and single-touch `ABS_X`/`ABS_Y` with pressure.
#[derive(Default)]
pub struct Decoder {
    pub orientation: Orientation,
    uses_slots: bool,
    /// The slot, or without slots the tracking ID, that following positions belong to.
    current: i32,
    primary: Option<i32>,
    x: i32,
    y: i32,
    moved: bool,
    lifted: bool,
    down: bool,
}

impl Decoder {
    pub fn new(orientation: Orientation) -> Self {
        Self {
            orientation,
            ..Default::default()
        }
    }

    fn follows_current(&mut self) -> bool {
        *self.primary.get_or_insert(self.current) == self.current
    }

    pub fn feed(&mut self, kind: u16, code: u16, value: i32) -> Option<Event> {
        match (kind, code) {
            (EV_ABS, ABS_MT_SLOT) => {
                self.uses_slots = true;
                self.current = value;
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                if value < 0 {
                    if self.primary == Some(self.current) {
                        self.lifted = true;
                    }
                } else if !self.uses_slots {
                    self.current = value;
                }
            }
            (EV_ABS, ABS_MT_POSITION_X | ABS_X) => {
                if self.follows_current() {
                    self.x = value;
                    self.moved = true;
                }
            }
            (EV_ABS, ABS_MT_POSITION_Y | ABS_Y) => {
                if self.follows_current() {
                    self.y = value;
                    self.moved = true;
                }
            }
            (EV_ABS, ABS_MT_TOUCH_MAJOR | ABS_PRESSURE) => {
                if value == 0 && self.primary == Some(self.current) {
                    self.lifted = true;
                }
            }
            (EV_KEY, BTN_TOUCH) => {
                if value == 0 {
                    self.lifted = true;
                }
            }
            (EV_KEY, code) => {
                let button = match code {
                    KEY_POWER => Button::Power,
                    KEY_F1 | KEY_H => Button::SleepCover,
                    KEY_PAGE_BACK => Button::PageBack,
                    KEY_PAGE_FORWARD => Button::PageForward,
                    KEY_HOME => Button::Home,
                    _ => return None,
                };
                // Value 2 is key repeat.
                if value < 2 {
                    return Some(Event::Button(button, value == 1));
                }
            }
            (EV_MSC, MSC_RAW) => {
                if (0..4).contains(&(value - GSENSOR_PORTRAIT_DOWN)) {
                    return Some(Event::Tilt((value - GSENSOR_PORTRAIT_DOWN) as u8));
                }
            }
            (EV_SYN, SYN_REPORT) => return self.report(),
            _ => {}
        }
        None
    }

    fn report(&mut self) -> Option<Event> {
        let (x, y) = self.orientation.to_screen(self.x, self.y);
        let moved = std::mem::take(&mut self.moved);
        if std::mem::take(&mut self.lifted) {
            self.primary = None;
            if !self.uses_slots {
                self.current = 0;
            }
            return std::mem::take(&mut self.down).then_some(Event::Touch(Touch::Up(x, y)));
        }
        if !moved {
            return None;
        }
        if self.down {
            Some(Event::Touch(Touch::Move(x, y)))
        } else {
            self.down = true;
            Some(Event::Touch(Touch::Down(x, y)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upright() -> Orientation {
        Orientation {
            screen_width: 1264,
            screen_height: 1680,
            ..Default::default()
        }
    }

    fn run(decoder: &mut Decoder, events: &[(u16, u16, i32)]) -> Vec<Event> {
        events
            .iter()
            .filter_map(|&(kind, code, value)| decoder.feed(kind, code, value))
            .collect()
    }

    #[test]
    fn slots_report_a_tap_and_ignore_a_second_finger() {
        let mut decoder = Decoder::new(upright());
        let events = run(
            &mut decoder,
            &[
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, 7),
                (EV_ABS, ABS_MT_POSITION_X, 100),
                (EV_ABS, ABS_MT_POSITION_Y, 200),
                (EV_SYN, SYN_REPORT, 0),
                (EV_ABS, ABS_MT_SLOT, 1),
                (EV_ABS, ABS_MT_TRACKING_ID, 8),
                (EV_ABS, ABS_MT_POSITION_X, 900),
                (EV_ABS, ABS_MT_POSITION_Y, 900),
                (EV_SYN, SYN_REPORT, 0),
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_POSITION_Y, 260),
                (EV_SYN, SYN_REPORT, 0),
                (EV_ABS, ABS_MT_SLOT, 1),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_SYN, SYN_REPORT, 0),
            ],
        );
        assert_eq!(
            events,
            [
                Event::Touch(Touch::Down(100, 200)),
                Event::Touch(Touch::Move(100, 260)),
                Event::Touch(Touch::Up(100, 260)),
            ]
        );
    }

    #[test]
    fn drivers_without_slots_lift_on_btn_touch() {
        let mut decoder = Decoder::new(upright());
        let tap = [
            (EV_ABS, ABS_MT_TRACKING_ID, 1),
            (EV_ABS, ABS_MT_POSITION_X, 50),
            (EV_ABS, ABS_MT_POSITION_Y, 60),
            (EV_KEY, BTN_TOUCH, 1),
            (EV_SYN, SYN_REPORT, 0),
            (EV_KEY, BTN_TOUCH, 0),
            (EV_SYN, SYN_REPORT, 0),
        ];
        let expected = [
            Event::Touch(Touch::Down(50, 60)),
            Event::Touch(Touch::Up(50, 60)),
        ];
        assert_eq!(run(&mut decoder, &tap), expected);
        // A second tap starts cleanly.
        assert_eq!(run(&mut decoder, &tap), expected);
    }

    #[test]
    fn touch_major_zero_lifts() {
        let mut decoder = Decoder::new(upright());
        let events = run(
            &mut decoder,
            &[
                (EV_ABS, ABS_MT_TRACKING_ID, 0),
                (EV_ABS, ABS_MT_TOUCH_MAJOR, 1),
                (EV_ABS, ABS_MT_POSITION_X, 10),
                (EV_ABS, ABS_MT_POSITION_Y, 20),
                (EV_SYN, SYN_REPORT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, 0),
                (EV_ABS, ABS_MT_TOUCH_MAJOR, 0),
                (EV_SYN, SYN_REPORT, 0),
            ],
        );
        assert_eq!(
            events,
            [
                Event::Touch(Touch::Down(10, 20)),
                Event::Touch(Touch::Up(10, 20)),
            ]
        );
    }

    #[test]
    fn swaps_mirrors_and_scales_to_the_screen() {
        // The Kobo default: axes swapped, then X mirrored.
        let orientation = Orientation {
            swap_axes: true,
            mirror_x: true,
            max_x: 1679,
            max_y: 1263,
            ..upright()
        };
        assert_eq!(orientation.to_screen(0, 0), (1263, 0));
        assert_eq!(orientation.to_screen(1679, 1263), (0, 1679));

        let fine = Orientation {
            max_x: 2527,
            max_y: 3359,
            ..upright()
        };
        assert_eq!(fine.to_screen(2527, 3359), (1263, 1679));
    }

    #[test]
    fn motion_sensor_reports_how_the_reader_is_held() {
        let mut decoder = Decoder::new(upright());
        let events = run(
            &mut decoder,
            &[
                (EV_MSC, MSC_RAW, 0x18),
                (EV_SYN, SYN_REPORT, 0),
                (EV_MSC, MSC_RAW, 0x1a),
                // Face up and face down say nothing about the rotation.
                (EV_MSC, MSC_RAW, 0x1b),
            ],
        );
        assert_eq!(events, [Event::Tilt(1), Event::Tilt(3)]);
    }

    #[test]
    fn buttons_report_press_and_release_but_not_repeat() {
        let mut decoder = Decoder::new(upright());
        let events = run(
            &mut decoder,
            &[
                (EV_KEY, KEY_PAGE_FORWARD, 1),
                (EV_KEY, KEY_PAGE_FORWARD, 2),
                (EV_KEY, KEY_PAGE_FORWARD, 0),
                (EV_KEY, KEY_POWER, 1),
            ],
        );
        assert_eq!(
            events,
            [
                Event::Button(Button::PageForward, true),
                Event::Button(Button::PageForward, false),
                Event::Button(Button::Power, true),
            ]
        );
    }
}
