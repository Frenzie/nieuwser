//! The e-ink build: a Slint platform that renders with the software renderer straight into
//! the reader's framebuffer, asks the kernel to refresh what changed, and reads touch and
//! buttons from the Linux input devices. The screen can also be a buffer in memory, which is
//! how this runs on a desktop.

mod input;
mod panel;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::File;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RenderingRotation, RepaintBufferType,
    Rgb565Pixel, SoftwareRenderer, TargetPixel,
};
use slint::platform::{EventLoopProxy, Key, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{EventLoopError, LogicalPosition, PhysicalSize, PlatformError};

use input::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, Button, Decoder, EV_ABS, Event, Orientation, Touch,
};
use panel::{Panel, Update};

/// The ioctl that asks for an axis's range; the axis number is added to it.
const EVIOCGABS: u32 = 0x8018_4540;

/// How long a change may keep animating before it is drawn anyway. E-ink cannot show motion,
/// so a frame is only drawn once the interface has settled.
const SETTLE_LIMIT: Duration = Duration::from_millis(500);
/// Every so many page-sized updates one flashes the whole screen to clear ghosting.
const PAGES_PER_FLASH: u32 = 6;

#[derive(Clone, Copy, Default)]
#[repr(transparent)]
struct Gray8(u8);

fn luma(red: u8, green: u8, blue: u8) -> u32 {
    (red as u32 * 77 + green as u32 * 151 + blue as u32 * 28) >> 8
}

impl TargetPixel for Gray8 {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let under = self.0 as u32 * (255 - color.alpha as u32) / 255;
        self.0 = (luma(color.red, color.green, color.blue) + under).min(255) as u8;
    }

    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self(luma(red, green, blue) as u8)
    }
}

/// A 32-bit pixel. i.MX boards store blue first, MediaTek boards red first.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Color32<const RED_FIRST: bool>([u8; 4]);

impl<const RED_FIRST: bool> TargetPixel for Color32<RED_FIRST> {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let keep = 255 - color.alpha as u32;
        let over = Self::from_rgb(color.red, color.green, color.blue).0;
        for (under, over) in self.0.iter_mut().zip(over).take(3) {
            *under = (over as u32 + *under as u32 * keep / 255).min(255) as u8;
        }
    }

    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        if RED_FIRST {
            Self([red, green, blue, 255])
        } else {
            Self([blue, green, red, 255])
        }
    }
}

struct InputDevice {
    file: File,
    name: String,
    touch: bool,
    decoder: Decoder,
}

/// Whether `NIEUWSER_EINK_LOG` asks for the input devices, their events, and the screen
/// updates to be printed.
fn logging() -> bool {
    static LOGGING: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("NIEUWSER_EINK_LOG").is_some());
    *LOGGING
}

/// The window's size in pixels when the screen is shown at `rotation`.
fn window_size(panel: &Panel, rotation: u32) -> (u32, u32) {
    if panel.turns(rotation) % 2 == 1 {
        (panel.height, panel.width)
    } else {
        (panel.width, panel.height)
    }
}

/// Points a touch decoder at the screen as it is shown at `rotation`.
fn orient(orientation: &mut Orientation, panel: &Panel, rotation: u32) {
    let layout = panel.layout(rotation);
    let (width, height) = window_size(panel, rotation);
    orientation.swap_axes = layout.swap_axes;
    orientation.mirror_x = layout.mirror_x;
    orientation.mirror_y = layout.mirror_y;
    orientation.screen_width = width as i32;
    orientation.screen_height = height as i32;
}

/// Opens every input device: the touch screen, and the ones with the buttons and sensors.
fn open_inputs(panel: &Panel, rotation: u32) -> Vec<InputDevice> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let mut inputs = Vec::new();
    for path in paths {
        let is_event = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("event"));
        let options = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        let Some(file) = is_event.then_some(options.ok()).flatten() else {
            continue;
        };
        let maximum = |axis: u16| {
            let mut info = std::mem::MaybeUninit::<libc::input_absinfo>::zeroed();
            // SAFETY: EVIOCGABS fills an input_absinfo, which is plain data.
            unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    (EVIOCGABS + axis as u32) as _,
                    info.as_mut_ptr(),
                );
                info.assume_init().maximum
            }
        };
        let (max_x, max_y) = (maximum(ABS_MT_POSITION_X), maximum(ABS_MT_POSITION_Y));
        let mut orientation = Orientation {
            max_x,
            max_y,
            ..Default::default()
        };
        orient(&mut orientation, panel, rotation);
        let event = path.file_name().unwrap_or_default().to_string_lossy();
        let name = std::fs::read_to_string(format!("/sys/class/input/{event}/device/name"))
            .map_or_else(|_| event.to_string(), |name| name.trim().to_owned());
        if logging() {
            eprintln!("nieuwser: input {event} \"{name}\", touch range {max_x}x{max_y}");
        }
        inputs.push(InputDevice {
            file,
            name,
            // Other devices with axes are motion sensors.
            touch: max_x > 0 && max_y > 0,
            decoder: Decoder::new(orientation),
        });
    }
    inputs
}

/// Draws the window into the screen's pixels and returns the rectangles that changed.
fn render<T: TargetPixel>(panel: &mut Panel, renderer: &SoftwareRenderer) -> Vec<Dirty> {
    let row = panel.stride as usize / size_of::<T>();
    renderer
        .render(panel.pixels::<T>(), row)
        .iter()
        .map(|(origin, size)| (origin.x, origin.y, size.width, size.height))
        .collect()
}

type Dirty = (i32, i32, u32, u32);

struct Screen {
    panel: Panel,
    /// Quarter turns clockwise at which the window is drawn into the framebuffer.
    turns: u32,
    pages: u32,
    drawn: bool,
}

impl Screen {
    /// Draws the window and refreshes the part of the screen that changed.
    fn draw(&mut self, renderer: &SoftwareRenderer) {
        let panel = &mut self.panel;
        renderer.set_rendering_rotation(match self.turns {
            1 => RenderingRotation::Rotate90,
            2 => RenderingRotation::Rotate180,
            3 => RenderingRotation::Rotate270,
            _ => RenderingRotation::NoRotation,
        });
        let dirty = match panel.bpp {
            8 => render::<Gray8>(panel, renderer),
            16 => render::<Rgb565Pixel>(panel, renderer),
            _ if panel.red_first => render::<Color32<true>>(panel, renderer),
            _ => render::<Color32<false>>(panel, renderer),
        };
        let Some(&(mut left, mut top, _, _)) = dirty.first() else {
            return;
        };
        let (mut right, mut bottom) = (0, 0);
        for (x, y, width, height) in dirty {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + width as i32);
            bottom = bottom.max(y + height as i32);
        }
        let (width, height) = ((right - left) as u32, (bottom - top) as u32);

        let whole = panel.width as u64 * panel.height as u64;
        let update = if !self.drawn {
            Update::Full
        } else if width as u64 * height as u64 * 10 < whole * 6 {
            Update::Partial
        } else {
            self.pages += 1;
            if self.pages.is_multiple_of(PAGES_PER_FLASH) {
                Update::Full
            } else {
                Update::Page
            }
        };
        self.drawn = true;
        if update == Update::Full {
            panel.refresh(0, 0, panel.width, panel.height, update);
        } else {
            panel.refresh(left as u32, top as u32, width, height, update);
        }
    }
}

type Task = Box<dyn FnOnce() + Send>;

struct Shared {
    tasks: Mutex<VecDeque<Task>>,
    quit: AtomicBool,
    wake_write: RawFd,
}

impl Shared {
    fn wake(&self) {
        // SAFETY: writes one byte from a live buffer to a pipe this process owns.
        unsafe { libc::write(self.wake_write, [1u8].as_ptr().cast(), 1) };
    }
}

struct Proxy(Arc<Shared>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        self.0.quit.store(true, Ordering::SeqCst);
        self.0.wake();
        Ok(())
    }

    fn invoke_from_event_loop(&self, event: Task) -> Result<(), EventLoopError> {
        self.0.tasks.lock().unwrap().push_back(event);
        self.0.wake();
        Ok(())
    }
}

// Set by SIGTERM and SIGINT, so the launcher can stop the app and still get the framebuffer
// mode restored.
static TERMINATED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_terminate(_signal: libc::c_int) {
    TERMINATED.store(true, Ordering::SeqCst);
    // SAFETY: write is async-signal-safe.
    unsafe { libc::write(SIGNAL_WAKE.load(Ordering::SeqCst), [1u8].as_ptr().cast(), 1) };
}

struct Platform {
    window: Rc<MinimalSoftwareWindow>,
    screen: RefCell<Screen>,
    inputs: RefCell<Vec<InputDevice>>,
    shared: Arc<Shared>,
    wake_read: RawFd,
    scale: f32,
    /// The rotation the screen is shown at, in the framebuffer's numbering.
    rotation: Cell<u32>,
    /// Whether the rotation was fixed by `NIEUWSER_EINK_ROTATION`.
    rotation_locked: bool,
    started: Instant,
    unsettled_since: Cell<Option<Instant>>,
}

impl Platform {
    fn draw(&self) {
        if self.window.has_active_animations() {
            let since = self.unsettled_since.get().unwrap_or_else(Instant::now);
            self.unsettled_since.set(Some(since));
            if since.elapsed() < SETTLE_LIMIT {
                return;
            }
        }
        self.unsettled_since.set(None);
        self.window
            .draw_if_needed(|renderer| self.screen.borrow_mut().draw(renderer));
    }

    /// Turns the picture, touch, and page buttons to suit the reader being held differently.
    /// The framebuffer keeps its rotation; the window is drawn turned into it.
    fn rotate(&self, rotation: u32) {
        self.rotation.set(rotation);
        let mut screen = self.screen.borrow_mut();
        screen.turns = screen.panel.turns(rotation);
        // Flash, or the old picture ghosts through the new one.
        screen.drawn = false;
        for input in self.inputs.borrow_mut().iter_mut() {
            orient(&mut input.decoder.orientation, &screen.panel, rotation);
        }
        let (width, height) = window_size(&screen.panel, rotation);
        drop(screen);
        self.window.set_size(PhysicalSize::new(width, height));
        self.window.request_redraw();
    }

    fn dispatch(&self, event: Event) {
        let position =
            |x: i32, y: i32| LogicalPosition::new(x as f32 / self.scale, y as f32 / self.scale);
        let button = PointerEventButton::Left;
        let send = |event| self.window.dispatch_event(event);
        match event {
            Event::Touch(Touch::Down(x, y)) => {
                let position = position(x, y);
                send(WindowEvent::PointerMoved { position });
                send(WindowEvent::PointerPressed { position, button });
            }
            Event::Touch(Touch::Move(x, y)) => send(WindowEvent::PointerMoved {
                position: position(x, y),
            }),
            // Leaving afterwards clears hover highlights, which a finger never ends itself.
            Event::Touch(Touch::Up(x, y)) => {
                let position = position(x, y);
                send(WindowEvent::PointerReleased { position, button });
                send(WindowEvent::PointerExited);
            }
            // The first version has no suspend: sleeping means going back to the reader's
            // own software, which knows how.
            Event::Button(Button::Power | Button::SleepCover, pressed) => {
                if pressed {
                    self.shared.quit.store(true, Ordering::SeqCst);
                }
            }
            Event::Tilt(tilt) => {
                let rotation = self.screen.borrow().panel.rotation_for(tilt);
                if let Some(rotation) = rotation.filter(|_| !self.rotation_locked)
                    && rotation != self.rotation.get()
                {
                    self.rotate(rotation);
                }
            }
            Event::Button(button, pressed) => {
                // Held the other way up, the upper button is the other one.
                let layout = self.screen.borrow().panel.layout(self.rotation.get());
                let text: slint::SharedString = match (button, layout.swap_page_buttons) {
                    (Button::PageBack, false) | (Button::PageForward, true) => Key::PageUp,
                    (Button::PageForward, false) | (Button::PageBack, true) => Key::PageDown,
                    _ => Key::Escape,
                }
                .into();
                send(if pressed {
                    WindowEvent::KeyPressed { text }
                } else {
                    WindowEvent::KeyReleased { text }
                });
            }
        }
    }

    /// Sleeps until input, a wake-up, or the timeout, then handles the input.
    fn wait(&self, timeout: Option<Duration>) {
        let mut inputs = self.inputs.borrow_mut();
        let mut fds = vec![libc::pollfd {
            fd: self.wake_read,
            events: libc::POLLIN,
            revents: 0,
        }];
        fds.extend(inputs.iter().map(|input| libc::pollfd {
            fd: input.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        let timeout = timeout.map_or(-1, |timeout| timeout.as_millis().min(60_000) as i32);
        // SAFETY: `fds` is a live array of the length given.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } <= 0 {
            return;
        }

        if fds[0].revents != 0 {
            let mut drain = [0u8; 64];
            // SAFETY: reads into a live buffer from a non-blocking pipe.
            while unsafe { libc::read(self.wake_read, drain.as_mut_ptr().cast(), drain.len()) } > 0
            {
            }
        }
        let mut events = Vec::new();
        for (input, poll) in inputs.iter_mut().zip(&fds[1..]) {
            if poll.revents == 0 {
                continue;
            }
            loop {
                let mut raw = std::mem::MaybeUninit::<[libc::input_event; 32]>::uninit();
                // SAFETY: reads whole input_event structs, which are plain data, into a
                // buffer of that size; only the part the kernel filled is looked at.
                let (raw, length) = unsafe {
                    let length = libc::read(
                        input.file.as_raw_fd(),
                        raw.as_mut_ptr().cast(),
                        size_of_val(&raw),
                    );
                    (raw.assume_init(), length)
                };
                if length <= 0 {
                    break;
                }
                let count = length as usize / size_of::<libc::input_event>();
                for event in &raw[..count] {
                    if event.type_ == EV_ABS && !input.touch {
                        continue;
                    }
                    let decoded = input.decoder.feed(event.type_, event.code, event.value);
                    if logging() {
                        let (kind, code, value) = (event.type_, event.code, event.value);
                        eprintln!("nieuwser: {} {kind} {code:#x} {value}", input.name);
                        if let Some(decoded) = decoded {
                            eprintln!("nieuwser: -> {decoded:?}");
                        }
                    }
                    events.extend(decoded);
                }
            }
        }
        drop(inputs);
        for event in events {
            self.dispatch(event);
        }
    }
}

impl slint::platform::Platform for Platform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.started.elapsed()
    }

    // A blinking cursor would refresh the panel twice a second.
    fn cursor_flash_cycle(&self) -> Duration {
        Duration::ZERO
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.shared.clone())))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        self.shared.quit.store(false, Ordering::SeqCst);
        // Key events only reach an active window.
        self.window
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        loop {
            slint::platform::update_timers_and_animations();
            loop {
                let Some(task) = self.shared.tasks.lock().unwrap().pop_front() else {
                    break;
                };
                task();
            }
            if self.shared.quit.load(Ordering::SeqCst) || TERMINATED.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.draw();
            let timeout = if self.window.has_active_animations() {
                Some(Duration::from_millis(50))
            } else {
                slint::platform::duration_until_next_timer_update()
            };
            self.wait(timeout);
        }
    }
}

/// Makes this the platform Slint uses. Call before creating the window.
pub fn install() -> Result<()> {
    let panel = Panel::open()?;
    // Starts the way the reader's software left the screen, which is how it is being held.
    let locked = std::env::var("NIEUWSER_EINK_ROTATION")
        .ok()
        .and_then(|rotation| rotation.parse::<u32>().ok())
        .filter(|rotation| *rotation < 4);
    let rotation = locked.unwrap_or(panel.rotation);
    let inputs = if panel.has_touch() {
        open_inputs(&panel, rotation)
    } else {
        Vec::new()
    };
    let scale = std::env::var("NIEUWSER_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<f32>().ok())
        // 150 dpi is where the interface's sizes are comfortable to read and touch.
        .unwrap_or((panel.dpi as f32 / 150.0 * 4.0).round() / 4.0)
        .clamp(1.0, 4.0);

    let mut pipe = [0; 2];
    // SAFETY: pipe2 fills the two-element array it is given.
    let result = unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    anyhow::ensure!(result == 0, "could not create the wake-up pipe");
    SIGNAL_WAKE.store(pipe[1], Ordering::SeqCst);
    let handler = on_terminate as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only touches atomics and calls write.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }

    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let (width, height) = window_size(&panel, rotation);
    window.set_size(PhysicalSize::new(width, height));
    let screen = Screen {
        turns: panel.turns(rotation),
        panel,
        pages: 0,
        drawn: false,
    };
    let platform = Platform {
        window: window.clone(),
        screen: RefCell::new(screen),
        inputs: RefCell::new(inputs),
        shared: Arc::new(Shared {
            tasks: Mutex::new(VecDeque::new()),
            quit: AtomicBool::new(false),
            wake_write: pipe[1],
        }),
        wake_read: pipe[0],
        scale,
        rotation: Cell::new(rotation),
        rotation_locked: locked.is_some(),
        started: Instant::now(),
        unsettled_since: Cell::new(None),
    };
    slint::platform::set_platform(Box::new(platform))
        .map_err(|error| anyhow::anyhow!("could not install the e-ink platform: {error}"))?;
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    Ok(())
}

/// Registers the fonts shipped next to the program as the interface font. E-readers have no
/// font the system font lookup could find.
pub fn register_fonts(fonts: &mut slint::fontique_012::fontique::Collection) {
    use slint::fontique_012::fontique::{Blob, GenericFamily};

    let directory = std::env::var_os("NIEUWSER_FONT_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(std::env::current_exe().ok()?.parent()?.join("fonts")));
    let Some(Ok(entries)) = directory.map(std::fs::read_dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let mut families = Vec::new();
    for path in paths {
        let is_font = path
            .extension()
            .is_some_and(|extension| extension == "ttf" || extension == "otf");
        let Some(data) = is_font.then(|| std::fs::read(&path).ok()).flatten() else {
            continue;
        };
        for (family, _) in fonts.register_fonts(Blob::new(Arc::new(data)), None) {
            if !families.contains(&family) {
                families.push(family);
            }
        }
    }
    if families.is_empty() {
        return;
    }
    for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi] {
        fonts.set_generic_families(generic, families.iter().copied());
    }
}

/// The C library of the Kobo toolchain (glibc 2.15) is one release too old to have this, and
/// the TLS library's processor detection calls it.
#[cfg(target_arch = "arm")]
#[unsafe(no_mangle)]
extern "C" fn getauxval(kind: libc::c_ulong) -> libc::c_ulong {
    let mut entry = [0 as libc::c_ulong; 2];
    let size = size_of_val(&entry);
    // SAFETY: reads pairs of words, which is what the kernel serves here, into a buffer of
    // that size.
    unsafe {
        let fd = libc::open(c"/proc/self/auxv".as_ptr(), libc::O_RDONLY);
        if fd < 0 {
            return 0;
        }
        let mut value = 0;
        while libc::read(fd, entry.as_mut_ptr().cast(), size) == size as isize {
            if entry[0] == kind {
                value = entry[1];
                break;
            }
        }
        libc::close(fd);
        value
    }
}
