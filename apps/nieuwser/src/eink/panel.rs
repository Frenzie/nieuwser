//! The e-ink screen: the Linux framebuffer, mapped into memory, and the driver call that
//! makes the panel show what was drawn there. Kobo kernels have two such drivers in current
//! readers: `mxc_epdc_fb` on i.MX boards (Libra 2) and `hwtcon` on MediaTek boards (Clara BW).
//! Drawing happens in whatever depth and rotation the reader's own software left behind, so
//! there is no mode to restore afterwards.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

/// The kinds of screen update, slowest and cleanest last.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // `Fast` is for highlights; nothing asks for it yet.
pub enum Update {
    /// Black and white only, no flash.
    Fast,
    /// Whatever the driver thinks fits the pixels that changed.
    Partial,
    /// Clean grays for a page of text, without a flash.
    Page,
    /// A flash that clears ghosting.
    Full,
}

const FBIOGET_VSCREENINFO: u32 = 0x4600;
const FBIOGET_FSCREENINFO: u32 = 0x4602;
const MXCFB_SEND_UPDATE_V2: u32 = 0x4048_462e;
const HWTCON_SEND_UPDATE: u32 = 0x4024_462e;
const HWTCON_WAIT_FOR_UPDATE_SUBMISSION: u32 = 0x4004_4637;

const UPDATE_MODE_PARTIAL: u32 = 0;
const UPDATE_MODE_FULL: u32 = 1;
const WAVEFORM_DU: u32 = 1;
const WAVEFORM_GC16: u32 = 2;
const WAVEFORM_AUTO: u32 = 257;
const MXCFB_WAVEFORM_GLR16: u32 = 6;
const HWTCON_WAVEFORM_GLR16: u32 = 4;
const TEMP_USE_AMBIENT: i32 = 0x1000;

#[repr(C)]
#[derive(Default)]
struct Bitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

/// `struct fb_var_screeninfo`.
#[repr(C)]
#[derive(Default)]
struct VarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: Bitfield,
    green: Bitfield,
    blue: Bitfield,
    transp: Bitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    timings: [u32; 7],
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

/// `struct fb_fix_screeninfo`.
#[repr(C)]
#[derive(Default)]
struct FixScreenInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    kind: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

#[repr(C)]
#[derive(Debug, PartialEq)]
struct Rect {
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

impl Rect {
    /// The rectangle grown to multiples of `grid` and cut off at the screen's edges.
    fn on_grid(
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        grid: u32,
        max_x: u32,
        max_y: u32,
    ) -> Self {
        let right = (left + width).next_multiple_of(grid).min(max_x);
        let bottom = (top + height).next_multiple_of(grid).min(max_y);
        let (left, top) = (left / grid * grid, top / grid * grid);
        Self {
            top,
            left,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// `struct mxcfb_update_data`, the version Kobo kernels take since the Mark 7 boards.
#[repr(C)]
struct MxcfbUpdate {
    region: Rect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    temp: i32,
    flags: u32,
    dither_mode: i32,
    quant_bit: i32,
    alt_buffer: [u32; 7],
}

/// `struct hwtcon_update_data`.
#[repr(C)]
struct HwtconUpdate {
    region: Rect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    flags: u32,
    dither_mode: i32,
}

// The ioctl numbers above encode these sizes.
const _: () = assert!(size_of::<VarScreenInfo>() == 160);
const _: () = assert!(size_of::<MxcfbUpdate>() == 0x48);
const _: () = assert!(size_of::<HwtconUpdate>() == 0x24);

enum Driver {
    Mxcfb(File),
    Hwtcon(File),
    /// No panel: the pixels live here, and can be written to a PGM file after each update.
    Memory {
        pixels: Vec<u8>,
        dump: Option<PathBuf>,
        log: bool,
    },
}

/// What differs between readers and cannot be asked from the kernel: how the touch panel and
/// the page buttons lie relative to the framebuffer's rotation. The reader's own software
/// turns the screen to follow how the reader is held, and leaves it that way. The scheme is
/// the one Plato uses, and agrees with FBInk's tables.
struct Model {
    name: &'static str,
    /// The framebuffer rotation of portrait mode with the Kobo logo at the bottom.
    portrait: u32,
    /// The rotation at which both touch axes are mirrored.
    mirror_both: u32,
    /// The rotation to show when the motion sensor reports the reader held with its top
    /// edge down, up, to the right, and to the left; `None` without such a sensor.
    tilts: Option<[u32; 4]>,
}

/// How to turn touch coordinates and page buttons into the screen's, at one rotation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Layout {
    pub swap_axes: bool,
    /// Applied after swapping.
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub swap_page_buttons: bool,
}

impl Model {
    fn layout(&self, rotation: u32) -> Layout {
        let turned = |quarters: u32| (self.mirror_both + quarters) % 4 == rotation;
        let from_portrait = (rotation + 4 - self.portrait) % 4;
        Layout {
            swap_axes: rotation % 2 == 1,
            mirror_x: turned(0) || turned(1),
            mirror_y: turned(0) || turned(3),
            swap_page_buttons: from_portrait == 2 || from_portrait == 3,
        }
    }

    /// How many quarter turns clockwise the window has to be drawn at to read upright at
    /// rotation `to` when the framebuffer is at rotation `from`.
    fn turns(&self, from: u32, to: u32) -> u32 {
        // A spot on the glass has a position in either orientation, known from the touch
        // layout; the turn is the one that takes the second position to the first.
        const MAX: i32 = 3;
        let at = |rotation, (mut x, mut y): (i32, i32)| {
            let layout = self.layout(rotation);
            if layout.swap_axes {
                (x, y) = (y, x);
            }
            if layout.mirror_x {
                x = MAX - x;
            }
            if layout.mirror_y {
                y = MAX - y;
            }
            (x, y)
        };
        let turned = |turns, (x, y): (i32, i32)| match turns {
            1 => (MAX - y, x),
            2 => (MAX - x, MAX - y),
            3 => (y, MAX - x),
            _ => (x, y),
        };
        (0..4)
            .find(|&turns| {
                [(0, 0), (1, 0)]
                    .iter()
                    .all(|&spot| turned(turns, at(to, spot)) == at(from, spot))
            })
            .unwrap_or(0)
    }
}

/// Looks the reader up by the model number that ends the serial line in `.kobo/version`.
fn model() -> Model {
    let version = std::fs::read_to_string("/mnt/onboard/.kobo/version").unwrap_or_default();
    let digits = version.trim().len().saturating_sub(3);
    match version.trim().get(digits..) {
        Some("388") => Model {
            name: "Kobo Libra 2",
            portrait: 1,
            mirror_both: 3,
            tilts: Some([3, 1, 0, 2]),
        },
        // The most common arrangement; checked on a Clara BW / Tolino Shine 5.
        _ => Model {
            name: "Kobo",
            portrait: 3,
            mirror_both: 2,
            tilts: None,
        },
    }
}

pub struct Panel {
    driver: Driver,
    pixels: *mut u8,
    mapped: usize,
    pub width: u32,
    pub height: u32,
    /// Bytes per row, which can be more than the width needs.
    pub stride: u32,
    pub bpp: u32,
    /// Whether 32-bit pixels start with red rather than blue.
    pub red_first: bool,
    pub dpi: u32,
    model: Model,
    /// The framebuffer's rotation, which stays as the reader's software left it.
    pub rotation: u32,
    marker: u32,
}

impl Panel {
    /// Opens the reader's screen, or a screen in memory when `NIEUWSER_EINK_SIZE` (such as
    /// `1264x1680`) or `NIEUWSER_EINK_DUMP` (a PGM file to write) is set.
    pub fn open() -> Result<Self> {
        let size = std::env::var("NIEUWSER_EINK_SIZE").ok();
        let dump = std::env::var_os("NIEUWSER_EINK_DUMP").map(PathBuf::from);
        if size.is_some() || dump.is_some() {
            return Self::in_memory(size.as_deref().unwrap_or("1264x1680"), dump);
        }
        Self::framebuffer()
    }

    fn in_memory(size: &str, dump: Option<PathBuf>) -> Result<Self> {
        let (width, height): (u32, u32) = size
            .split_once('x')
            .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
            .with_context(|| format!("NIEUWSER_EINK_SIZE must look like 1264x1680, not {size}"))?;
        let mut pixels = vec![255; (width * height) as usize];
        Ok(Self {
            pixels: pixels.as_mut_ptr(),
            mapped: 0,
            driver: Driver::Memory {
                pixels,
                dump,
                log: std::env::var_os("NIEUWSER_EINK_LOG").is_some(),
            },
            width,
            height,
            stride: width,
            bpp: 8,
            red_first: false,
            dpi: 300,
            // Stands in for a reader held upright.
            model: Model {
                name: "",
                portrait: 1,
                mirror_both: 3,
                tilts: None,
            },
            rotation: 1,
            marker: 0,
        })
    }

    fn framebuffer() -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .open("/dev/fb0")
            .context("could not open /dev/fb0")?;
        let mut var = VarScreenInfo::default();
        let mut fix = FixScreenInfo::default();
        // SAFETY: both calls fill a struct of the layout the kernel defines for them.
        let result = unsafe {
            libc::ioctl(file.as_raw_fd(), FBIOGET_VSCREENINFO as _, &mut var)
                | libc::ioctl(file.as_raw_fd(), FBIOGET_FSCREENINFO as _, &mut fix)
        };
        ensure!(result == 0, "could not read the framebuffer's mode");

        let layout_known = match var.bits_per_pixel {
            8 => true,
            16 => var.red.offset == 11,
            32 => var.red.offset == 16 || var.red.offset == 0,
            _ => false,
        };
        ensure!(
            layout_known,
            "unsupported framebuffer format: {} bits per pixel with red at bit {}",
            var.bits_per_pixel,
            var.red.offset
        );

        let mapped = fix.smem_len as usize;
        ensure!(
            mapped >= fix.line_length as usize * var.yres as usize,
            "the framebuffer is smaller than its mode says"
        );
        // SAFETY: maps the whole framebuffer; the mapping is released in `drop`.
        let pixels = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        ensure!(pixels != libc::MAP_FAILED, "could not map the framebuffer");

        let id = String::from_utf8_lossy(&fix.id);
        let id = id.trim_end_matches('\0');
        let driver = match id {
            "hwtcon" => Driver::Hwtcon(file),
            "mxc_epdc_fb" => Driver::Mxcfb(file),
            _ => bail!("unsupported e-ink driver: {id}"),
        };
        let model = model();
        // The kernel does not know the panel's size in millimetres. Kobo's panels of at
        // least this width are all near 300 dpi, except the 10.3" Elipsa at 227.
        let dpi = match var.xres {
            1404 => 227,
            1000.. => 300,
            700.. => 212,
            _ => 167,
        };
        eprintln!(
            "nieuwser: {} with {id}, {}x{} at {} bpp, rotation {}",
            model.name, var.xres, var.yres, var.bits_per_pixel, var.rotate
        );
        Ok(Self {
            driver,
            pixels: pixels.cast(),
            mapped,
            width: var.xres,
            height: var.yres,
            stride: fix.line_length,
            bpp: var.bits_per_pixel,
            red_first: var.red.offset == 0,
            dpi,
            model,
            rotation: var.rotate,
            marker: 0,
        })
    }

    /// How touch and buttons map to the screen when it is shown at `rotation`.
    pub fn layout(&self, rotation: u32) -> Layout {
        self.model.layout(rotation)
    }

    /// The quarter turns clockwise to draw at so that the screen reads upright at `rotation`.
    pub fn turns(&self, rotation: u32) -> u32 {
        self.model.turns(self.rotation, rotation)
    }

    /// The rotation that suits how the motion sensor says the reader is held.
    pub fn rotation_for(&self, tilt: u8) -> Option<u32> {
        self.model.tilts?.get(tilt as usize).copied()
    }

    pub fn has_touch(&self) -> bool {
        !matches!(self.driver, Driver::Memory { .. })
    }

    /// The pixels as rows of `stride` bytes.
    pub fn pixels<T>(&mut self) -> &mut [T] {
        let length = self.stride as usize * self.height as usize / size_of::<T>();
        // SAFETY: the buffer is at least `stride * height` bytes, lives as long as `self`,
        // and is aligned for any pixel type: a page-aligned mapping, or bytes for the
        // screen in memory, which is always 8-bit.
        unsafe { std::slice::from_raw_parts_mut(self.pixels.cast::<T>(), length) }
    }

    /// Makes the panel show the given part of the framebuffer. The details follow what
    /// KOReader and FBInk found Kobo's own software to do.
    pub fn refresh(&mut self, left: u32, top: u32, width: u32, height: u32, update: Update) {
        // Some kernels crash on degenerate regions.
        if width <= 1 || height <= 1 {
            return;
        }
        // hwtcon sometimes cuts a region a pixel short, so it gets a coarser grid.
        let grid = match self.driver {
            Driver::Hwtcon(_) => 16,
            _ => 1,
        };
        let region = Rect::on_grid(left, top, width, height, grid, self.width, self.height);
        self.marker = self.marker.wrapping_add(1).max(1);
        let waveform = |page| match update {
            Update::Fast => WAVEFORM_DU,
            Update::Partial => WAVEFORM_AUTO,
            Update::Page => page,
            Update::Full => WAVEFORM_GC16,
        };
        let update_mode = |full| {
            if full {
                UPDATE_MODE_FULL
            } else {
                UPDATE_MODE_PARTIAL
            }
        };
        // SAFETY: each ioctl reads a struct of the layout its driver defines.
        let result = match &self.driver {
            Driver::Mxcfb(file) => unsafe {
                // Powers the panel's controller up ahead of the update, on the boards that
                // have this switch (Libra 2 among them).
                let _ = std::fs::write("/sys/class/graphics/fb0/power_state", "1,0");
                let data = MxcfbUpdate {
                    region,
                    waveform_mode: waveform(MXCFB_WAVEFORM_GLR16),
                    update_mode: update_mode(update == Update::Full),
                    update_marker: self.marker,
                    temp: TEMP_USE_AMBIENT,
                    flags: 0,
                    dither_mode: 0,
                    quant_bit: 0,
                    alt_buffer: [0; 7],
                };
                libc::ioctl(file.as_raw_fd(), MXCFB_SEND_UPDATE_V2 as _, &data)
            },
            Driver::Hwtcon(file) => unsafe {
                let _ = std::fs::write("/proc/hwtcon/cmd", "fiti_power 1");
                let data = HwtconUpdate {
                    region,
                    waveform_mode: waveform(HWTCON_WAVEFORM_GLR16),
                    // Here the page waveform is a full update too, though it does not flash.
                    update_mode: update_mode(matches!(update, Update::Page | Update::Full)),
                    update_marker: self.marker,
                    flags: 0,
                    dither_mode: 0,
                };
                let result = libc::ioctl(file.as_raw_fd(), HWTCON_SEND_UPDATE as _, &data);
                libc::ioctl(
                    file.as_raw_fd(),
                    HWTCON_WAIT_FOR_UPDATE_SUBMISSION as _,
                    &self.marker,
                );
                result
            },
            Driver::Memory { pixels, dump, log } => {
                if *log {
                    eprintln!("nieuwser: {update:?} {width}x{height} at {left},{top}");
                }
                if let Some(path) = dump {
                    let mut image = format!("P5 {} {} 255\n", self.width, self.height).into_bytes();
                    image.extend_from_slice(pixels);
                    if let Err(error) = std::fs::write(path, image) {
                        eprintln!("nieuwser: could not write {}: {error}", path.display());
                    }
                }
                0
            }
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            eprintln!("nieuwser: screen refresh failed: {error}");
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        if self.mapped > 0 {
            // SAFETY: unmaps exactly what `framebuffer` mapped; nothing uses it afterwards.
            unsafe { libc::munmap(self.pixels.cast(), self.mapped) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_and_buttons_follow_the_rotation() {
        let libra = Model {
            name: "",
            portrait: 1,
            mirror_both: 3,
            tilts: None,
        };
        let upright = Layout {
            swap_axes: true,
            ..Default::default()
        };
        assert_eq!(libra.layout(1), upright);
        // Held the other way up, with the buttons on the other side.
        let flipped = Layout {
            swap_axes: true,
            mirror_x: true,
            mirror_y: true,
            swap_page_buttons: true,
        };
        assert_eq!(libra.layout(3), flipped);
        let landscape = Layout {
            mirror_x: true,
            swap_page_buttons: true,
            ..Default::default()
        };
        assert_eq!(libra.layout(0), landscape);

        // Drawing turned: landscape is a quarter turn to the left of upright, the other
        // portrait a half turn, and turns add up.
        assert_eq!(libra.turns(1, 1), 0);
        assert_eq!(libra.turns(1, 0), 3);
        assert_eq!(libra.turns(1, 3), 2);
        assert_eq!(libra.turns(3, 1), 2);
        assert_eq!(libra.turns(3, 0), 1);

        let common = Model {
            name: "",
            portrait: 3,
            mirror_both: 2,
            tilts: None,
        };
        let upright = Layout {
            swap_axes: true,
            mirror_x: true,
            ..Default::default()
        };
        assert_eq!(common.layout(3), upright);
    }

    #[test]
    fn refresh_regions_grow_to_the_grid_and_stay_on_screen() {
        let rect = |left, top, width, height| Rect {
            top,
            left,
            width,
            height,
        };
        assert_eq!(
            Rect::on_grid(138, 367, 36, 36, 16, 1072, 1448),
            rect(128, 352, 48, 64)
        );
        assert_eq!(
            Rect::on_grid(1060, 1440, 12, 8, 16, 1072, 1448),
            rect(1056, 1440, 16, 8)
        );
        assert_eq!(
            Rect::on_grid(138, 367, 36, 36, 1, 1264, 1680),
            rect(138, 367, 36, 36)
        );
    }
}
