//! Nintendo Switch Pro-style pads read straight from HID: the Switch Pro
//! Controller and the many pads that present as one when put in their
//! "Switch" mode, the GameSir Nova among them (`057e:2009`). Like the
//! PlayStation pads they are not XInput devices, so without a remapper
//! (Steam Input, BetterJoy) XInput never lists them.
//!
//! A scan thread looks for new pads every [`SCAN`]; each pad has a reader
//! thread that keeps its latest state until the pad goes away. On open the
//! reader does what the console does: over USB the `0x80` handshake (which
//! also stops the pad's 10 s timeout back to the short reports), then the
//! "set input report mode" sub-command asking for the standard `0x30`
//! report, which carries every button and both sticks at full resolution.
//! That report is the only one read. Over Bluetooth the pad starts with
//! short `0x3F` reports until it is asked for `0x30`, so the same request
//! goes out there too. A pad that never sends `0x30` is closed after a few
//! seconds and tried again on the next scan.
//!
//! Buttons are mapped by position, as SDL and the PlayStation reader do:
//! the Switch's `B` (south) is the console pad's `A`, its `A` (east) is
//! `B`, `Y` (west) is `X` and `X` (north) is `Y`. `-` is View, `+` is Menu.
//! Home, Capture and the SL/SR rail buttons have no console equivalent.
//! The ZL/ZR triggers are digital on these pads and read as 0 or 1.
//!
//! Sticks: once standard reports flow, the reader asks the pad for its stored
//! stick calibration (SPI flash: the user's at `0x8010`/`0x801B`, else the
//! factory's at `0x603D`) and scales each axis with its own centre and
//! travel on either side of it. A pad that does not answer, or whose flash is
//! blank, keeps the usual 12-bit centre and span, [`CENTRE`] and [`SPAN`].
//! `LARP_SWITCH_CALIBRATION=0` (or `off`/`false`/`no`) skips the request.
//! `LARP_SWITCH_DEADZONE=<0..0.5>`
//! adds a radial dead zone (default 0, none). Not done: motion and HD rumble.
//!
//! The reader is off unless `LARP_SWITCH` is set to an on word (`1`, `on`,
//! `true`, or `yes`), until more pads and USB have been tried
//! (`docs/switch-pad-validation.md`). `LARP_SWITCH_IDS=vid:pid[,vid:pid]`
//! (hex) adds pads that speak this protocol under other ids.
//!
//! With `SDL3.dll` beside the executable SDL reads these pads itself
//! (its HIDAPI driver knows them); this reader is for the run without it,
//! where the pads come from XInput and HID.

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

const NINTENDO: u16 = 0x057E;
/// Pro Controller; also what a GameSir Nova (and most third-party pads)
/// shows as in Switch mode.
const PRO_CONTROLLER: u16 = 0x2009;

/// A stick's 12-bit rest value and how far it travels either side of it
/// on a pad with the usual calibration.
const CENTRE: f32 = 2048.0;
const SPAN: f32 = 1500.0;

/// Pads this module reads, by vendor and product id.
pub(super) fn known(vendor: u16, product: u16) -> bool {
    (vendor, product) == (NINTENDO, PRO_CONTROLLER) || extra_ids().contains(&(vendor, product))
}

/// `LARP_SWITCH_IDS`: more `vid:pid` pairs in hex, read once.
fn extra_ids() -> &'static [(u16, u16)] {
    static IDS: std::sync::LazyLock<Vec<(u16, u16)>> = std::sync::LazyLock::new(|| {
        std::env::var("LARP_SWITCH_IDS")
            .map(|list| parse_ids(&list))
            .unwrap_or_default()
    });
    &IDS
}

fn parse_ids(list: &str) -> Vec<(u16, u16)> {
    list.split(',')
        .filter_map(|pair| {
            let (vendor, product) = pair.trim().split_once(':')?;
            let hex = |s: &str| u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
            Some((hex(vendor)?, hex(product)?))
        })
        .collect()
}

/// The pad a HID device path names by its vendor and product id:
/// `vid_057e&pid_2009` on USB, `vid&0002057e_pid&2009` on Bluetooth.
pub(super) fn in_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let hex = |key: &str| -> Option<u16> {
        let at = path.find(key)? + key.len();
        u16::from_str_radix(path.get(at..at + 4)?, 16).ok()
    };
    let Some(vendor) = hex("vid_").or_else(|| hex("vid&0002")) else {
        return false;
    };
    let Some(product) = hex("pid_").or_else(|| hex("pid&")) else {
        return false;
    };
    known(vendor, product)
}

/// `LARP_SWITCH`: an on word reads Switch pads; unset or off words keep the reader disabled.
#[cfg(windows)]
pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| asked(std::env::var("LARP_SWITCH").ok().as_deref()));
    *ENABLED
}

/// Whether a `LARP_SWITCH` value turns the reader on.
fn asked(value: Option<&str>) -> bool {
    value.and_then(larp_core::switch::on_off).unwrap_or(false)
}

/// The report id of the standard full input report.
const STANDARD: u8 = 0x30;

/// Button bytes of the standard report (right, shared, left), their masks
/// and our bits. The D-pad is the left byte's low nibble; ZL and ZR (0x80
/// in the left and right bytes) are triggers, read apart.
const BUTTONS: [(usize, u8, u32); 14] = [
    (0, 0x01, X), // Y, west
    (0, 0x02, Y), // X, north
    (0, 0x04, A), // B, south
    (0, 0x08, B), // A, east
    (0, 0x40, RIGHT_SHOULDER),
    (1, 0x01, VIEW), // minus
    (1, 0x02, MENU), // plus
    (1, 0x04, RIGHT_STICK),
    (1, 0x08, LEFT_STICK),
    (2, 0x01, DOWN),
    (2, 0x02, UP),
    (2, 0x04, RIGHT),
    (2, 0x08, LEFT),
    (2, 0x40, LEFT_SHOULDER),
];

/// The 12-bit x and y packed in three bytes.
fn unpack(bytes: &[u8]) -> (u16, u16) {
    let x = u16::from(bytes[0]) | (u16::from(bytes[1]) & 0x0F) << 8;
    let y = u16::from(bytes[1]) >> 4 | u16::from(bytes[2]) << 4;
    (x, y)
}

/// One stick axis: its rest value and how far it travels each side of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Axis {
    centre: f32,
    above: f32,
    below: f32,
}

impl Axis {
    const USUAL: Axis = Axis {
        centre: CENTRE,
        above: SPAN,
        below: SPAN,
    };

    /// The raw 12-bit value as -1 to 1, up (the larger value) positive.
    fn scale(self, raw: u16) -> f32 {
        let d = f32::from(raw) - self.centre;
        (d / if d >= 0.0 { self.above } else { self.below }).clamp(-1.0, 1.0)
    }
}

/// Both sticks' calibration, x then y of each.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Calibration {
    left: [Axis; 2],
    right: [Axis; 2],
}

impl Default for Calibration {
    fn default() -> Self {
        Calibration {
            left: [Axis::USUAL; 2],
            right: [Axis::USUAL; 2],
        }
    }
}

/// Where the pad keeps its stick calibration (SPI flash). The user's, a
/// 2-byte magic then 9 bytes, wins over the factory's, 9 bytes per stick,
/// the left one first.
const USER_LEFT: u32 = 0x8010;
const USER_RIGHT: u32 = 0x801B;
const FACTORY: u32 = 0x603D;
const USER_MAGIC: [u8; 2] = [0xB2, 0xA1];

/// The reads that fetch all of it: `(address, length)`.
pub(super) const CALIBRATION_READS: [(u32, u8); 3] =
    [(USER_LEFT, 11), (USER_RIGHT, 11), (FACTORY, 18)];

/// One stick's 9 calibration bytes: three x/y pairs. The left stick stores
/// travel above the centre, the centre, travel below; the right one the
/// centre, travel below, travel above. `None` for blank flash (all 0xFF) or
/// values that make no sense (no travel, a centre far from the middle).
fn parse_stick_calibration(data: &[u8], right: bool) -> Option<[Axis; 2]> {
    let data = data.get(..9)?;
    let pair = |i: usize| unpack(&data[i * 3..i * 3 + 3]);
    let (first, second, third) = (pair(0), pair(1), pair(2));
    let (centre, above, below) = if right {
        (first, third, second)
    } else {
        (second, first, third)
    };
    let axis = |centre: u16, above: u16, below: u16| {
        let ok = above > 0 && below > 0 && (1024..=3072).contains(&centre);
        ok.then_some(Axis {
            centre: f32::from(centre),
            above: f32::from(above),
            below: f32::from(below),
        })
    };
    Some([
        axis(centre.0, above.0, below.0)?,
        axis(centre.1, above.1, below.1)?,
    ])
}

/// What the pad has said about its sticks so far.
#[derive(Default)]
pub(super) struct Stored {
    user: [Option<[Axis; 2]>; 2],
    factory: [Option<[Axis; 2]>; 2],
}

impl Stored {
    /// Takes one SPI read's reply. True when it changed what is known.
    pub(super) fn apply(&mut self, address: u32, data: &[u8]) -> bool {
        let before = (self.user, self.factory);
        match address {
            USER_LEFT | USER_RIGHT if data.starts_with(&USER_MAGIC) => {
                let right = address == USER_RIGHT;
                self.user[usize::from(right)] = parse_stick_calibration(&data[2..], right);
            }
            FACTORY => {
                self.factory[0] = parse_stick_calibration(data, false);
                self.factory[1] = data.get(9..).and_then(|d| parse_stick_calibration(d, true));
            }
            _ => {}
        }
        (self.user, self.factory) != before
    }

    /// The calibration to use: each stick's own (user, else factory, else usual).
    pub(super) fn calibration(&self) -> Calibration {
        let pick = |i: usize| self.user[i].or(self.factory[i]).unwrap_or([Axis::USUAL; 2]);
        Calibration {
            left: pick(0),
            right: pick(1),
        }
    }

    /// Where each stick's calibration came from, for the log.
    pub(super) fn sources(&self) -> [&'static str; 2] {
        let name = |i: usize| match (self.user[i], self.factory[i]) {
            (Some(_), _) => "user",
            (None, Some(_)) => "factory",
            _ => "default",
        };
        [name(0), name(1)]
    }
}

/// `LARP_SWITCH_DEADZONE`: the radius, 0 to 0.5, of the dead zone of each
/// stick (0, none, when unset or not a number).
fn deadzone() -> f32 {
    static DEADZONE: std::sync::LazyLock<f32> = std::sync::LazyLock::new(|| {
        std::env::var("LARP_SWITCH_DEADZONE")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map_or(0.0, |v| v.clamp(0.0, 0.5))
    });
    *DEADZONE
}

/// `LARP_SWITCH_CALIBRATION`: off words skip the calibration request; default is on.
#[cfg(windows)]
fn read_calibration() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        larp_core::switch::asked("LARP_SWITCH_CALIBRATION").unwrap_or(true)
    });
    *ON
}

/// A stick with a radial dead zone of radius `zone`: nothing inside it,
/// then a ramp from 0 at its edge to 1 at full travel.
fn radial_deadzone((x, y): (f32, f32), zone: f32) -> (f32, f32) {
    let magnitude = x.hypot(y);
    if zone <= 0.0 {
        return (x, y);
    }
    if magnitude <= zone {
        return (0.0, 0.0);
    }
    let scaled = ((magnitude - zone) / (1.0 - zone)).min(1.0);
    (x / magnitude * scaled, y / magnitude * scaled)
}

/// The pad in one input report with the usual calibration and no dead
/// zone, `None` for a report of another kind or a short one.
#[cfg(test)]
pub(super) fn parse(report: &[u8]) -> Option<PadState> {
    parse_with(report, &Calibration::default(), 0.0)
}

/// The pad in one input report, `None` for a report of another kind or a
/// short one. Report layout (id first): `[0]` 0x30, `[1]` timer, `[2]`
/// battery and connection, `[3..6]` buttons, `[6..9]` left stick,
/// `[9..12]` right stick.
pub(super) fn parse_with(report: &[u8], calibration: &Calibration, zone: f32) -> Option<PadState> {
    if report.len() < 12 || report[0] != STANDARD {
        return None;
    }
    let bytes = &report[3..6];
    let stick = |bytes: &[u8], axes: &[Axis; 2]| {
        let (x, y) = unpack(bytes);
        radial_deadzone((axes[0].scale(x), axes[1].scale(y)), zone)
    };
    let (left_x, left_y) = stick(&report[6..9], &calibration.left);
    let (right_x, right_y) = stick(&report[9..12], &calibration.right);
    let trigger = |byte: usize| if bytes[byte] & 0x80 != 0 { 1.0 } else { 0.0 };
    Some(PadState {
        buttons: BUTTONS
            .iter()
            .filter(|&&(byte, mask, _)| bytes[byte] & mask != 0)
            .fold(0, |all, &(_, _, bit)| all | bit),
        left_trigger: trigger(2),
        right_trigger: trigger(0),
        left_x,
        left_y,
        right_x,
        right_y,
    })
}

/// Output report 0x01, sub-command 0x10: read `length` bytes of the pad's
/// SPI flash at `address`.
pub(super) fn spi_read(counter: u8, address: u32, length: u8, output: usize) -> Vec<u8> {
    let mut report = subcommand(counter, 0x10, 0, output.max(16));
    report[11..15].copy_from_slice(&address.to_le_bytes());
    report[15] = length;
    report
}

/// An SPI read's answer in an input report 0x21: `(address, data)`. The
/// ack byte `[13]` is 0x90 for a read, `[14]` echoes the sub-command,
/// `[15..19]` the address, `[19]` the length, `[20..]` the data.
pub(super) fn parse_spi_reply(report: &[u8]) -> Option<(u32, &[u8])> {
    if report.len() < 20 || report[0] != 0x21 || report[13] != 0x90 || report[14] != 0x10 {
        return None;
    }
    let address = u32::from_le_bytes(report[15..19].try_into().ok()?);
    let length = usize::from(report[19]);
    Some((address, report.get(20..20 + length)?))
}

/// Output report 0x01: a neutral rumble frame, then one sub-command.
/// `length` is the device's output report length (49 on these pads), the
/// report being padded with zeros to it.
pub(super) fn subcommand(counter: u8, id: u8, argument: u8, length: usize) -> Vec<u8> {
    let mut report = vec![0u8; length.max(12)];
    report[0] = 0x01;
    report[1] = counter & 0x0F;
    // Neutral rumble for both sides: no amplitude.
    report[2..10].copy_from_slice(&[0x00, 0x01, 0x40, 0x40, 0x00, 0x01, 0x40, 0x40]);
    report[10] = id;
    report[11] = argument;
    report
}

/// Output report 0x80, the USB handshake family (`0x02` handshake, `0x04`
/// no timeout), padded to `length`.
pub(super) fn usb_command(command: u8, length: usize) -> Vec<u8> {
    let mut report = vec![0u8; length.max(2)];
    report[0] = 0x80;
    report[1] = command;
    report
}

#[cfg(windows)]
pub(super) use host::pads_into;

/// Ids of Switch pads are kept apart from the PlayStation reader's, whose
/// count starts at 0 (and from `u64::MAX`, the "no pad" mark).
pub(super) const ID_BASE: u64 = 1 << 62;

#[cfg(windows)]
mod host {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetPreparsedData, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;

    use super::{
        CALIBRATION_READS, Calibration, ID_BASE, PadState, Stored, deadzone, enabled, in_path,
        known, parse_spi_reply, parse_with, read_calibration, spi_read, subcommand, usb_command,
    };
    use crate::modules::gameinput::playstation::hid_paths;

    /// How often to look for newly connected pads.
    const SCAN: Duration = Duration::from_secs(2);
    /// Silence this long on an open pad and it is taken as gone: a
    /// Switch pad on USB or Bluetooth sends at least 60 reports a second.
    const QUIET_MS: u32 = 1500;
    /// How long a new pad has to start sending standard reports.
    const START: Duration = Duration::from_secs(3);
    const WRITE_MS: u32 = 100;
    /// A calibration read with no answer is sent again after this long
    /// (a Bluetooth link can lose one), up to `ATTEMPTS` times in all.
    const RETRY: Duration = Duration::from_millis(250);
    const ATTEMPTS: u32 = 5;

    struct Pad {
        id: u64,
        path: Vec<u16>,
        state: Option<PadState>,
    }

    static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());

    fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
        PADS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends open pads' latest states and connection ids (all at or above
    /// [`ID_BASE`]), oldest first, to the caller's reusable buffer. The first
    /// call starts looking for them.
    pub(in super::super) fn pads_into(out: &mut Vec<(u64, PadState)>) {
        if !enabled() {
            return;
        }
        static STARTED: LazyLock<()> = LazyLock::new(|| {
            std::thread::spawn(|| {
                loop {
                    scan();
                    std::thread::sleep(SCAN);
                }
            });
        });
        LazyLock::force(&STARTED);
        out.extend(lock().iter().filter_map(|pad| Some((pad.id, pad.state?))));
    }

    /// The device's input and output report lengths, `None` when it
    /// declares no input report.
    fn report_lengths(handle: HANDLE) -> Option<(usize, usize)> {
        let mut data = 0;
        // SAFETY: the device is open and the output is writable.
        if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
            return None;
        }
        let mut caps = HIDP_CAPS::default();
        // SAFETY: `data` was obtained above and is released after its last use.
        let status = unsafe { HidP_GetCaps(data, &mut caps) };
        unsafe { HidD_FreePreparsedData(data) };
        (status == HIDP_STATUS_SUCCESS && caps.InputReportByteLength != 0).then_some((
            usize::from(caps.InputReportByteLength),
            usize::from(caps.OutputReportByteLength),
        ))
    }

    fn open(path: &[u16]) -> Option<(HANDLE, usize, usize)> {
        let mut name = path.to_vec();
        name.push(0);
        // SAFETY: a terminated path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: an open device and room for its attributes.
        if unsafe { HidD_GetAttributes(handle, &mut attributes) }
            && known(attributes.VendorID, attributes.ProductID)
            && let Some((input, output)) = report_lengths(handle)
        {
            return Some((handle, input, output));
        }
        // SAFETY: just opened.
        unsafe { CloseHandle(handle) };
        None
    }

    /// Writes one output report, waiting at most [`WRITE_MS`].
    fn write(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
        // SAFETY: plain data; only the event is set.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        let mut put = 0;
        // SAFETY: the report and `overlapped` outlive the write: every way
        // out below waits for it to end first.
        let started = unsafe {
            WriteFile(
                handle,
                report.as_ptr(),
                report.len() as u32,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        // SAFETY: plain query.
        if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            return false;
        }
        // SAFETY: the write started above.
        if unsafe { GetOverlappedResultEx(handle, &overlapped, &mut put, WRITE_MS, 0) } != 0 {
            return true;
        }
        // SAFETY: cancel the write and wait for it to end.
        unsafe {
            CancelIoEx(handle, &overlapped);
            GetOverlappedResult(handle, &overlapped, &mut put, 1);
        }
        false
    }

    /// Opens the pads not open yet, each with a reader thread.
    fn scan() {
        static NEXT_ID: AtomicU64 = AtomicU64::new(ID_BASE);
        for path in hid_paths() {
            if !in_path(&String::from_utf16_lossy(&path)) {
                continue;
            }
            if lock().iter().any(|pad| pad.path == path) {
                continue;
            }
            let Some((handle, input, output)) = open(&path) else {
                continue;
            };
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            lock().push(Pad {
                id,
                path: path.clone(),
                state: None,
            });
            tracing::info!(id, "Switch pad connected");
            let raw = handle as usize;
            if let Err(error) = std::thread::Builder::new()
                .name("Switch pad reader".into())
                .spawn(move || read(raw as HANDLE, id, input, output))
            {
                lock().retain(|pad| pad.id != id);
                // SAFETY: just opened, and no reader has it.
                unsafe { CloseHandle(handle) };
                tracing::warn!(%error, "could not start a Switch pad reader");
            }
        }
    }

    /// Asks the pad for standard reports: the USB handshake (a Bluetooth
    /// pad ignores it), then input report mode 0x30 and player light 1.
    fn start(handle: HANDLE, event: HANDLE, output: usize) {
        for command in [0x02, 0x04] {
            write(handle, event, &usb_command(command, output));
        }
        write(handle, event, &subcommand(0, 0x03, 0x30, output));
        write(handle, event, &subcommand(1, 0x30, 0x01, output));
    }

    fn read(handle: HANDLE, id: u64, input: usize, output: usize) {
        let set = |state: Option<PadState>| {
            if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
                pad.state = state;
            }
        };
        // SAFETY: unnamed manual-reset events; no security attributes.
        let (event, wrote) = unsafe {
            (
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            )
        };
        let mut buffer = vec![0u8; input];
        let began = Instant::now();
        let mut standard = false;
        let mut asked: Option<Instant> = None;
        let mut stored = Stored::default();
        // The calibration reads not answered yet, when they were last sent
        // and how often; `counter` numbers the sub-commands after `start`'s.
        let mut pending: Vec<(u32, u8)> = Vec::new();
        let (mut sent, mut attempts, mut counter) = (None::<Instant>, 0, 1u8);
        let mut calibration = Calibration::default();
        let zone = deadzone();
        let why = 'pad: loop {
            if event.is_null() || wrote.is_null() {
                break 'pad "no event";
            }
            // Until standard reports flow, ask for them every few seconds.
            if !standard && asked.is_none_or(|at| at.elapsed() >= START) {
                if began.elapsed() >= START * 4 {
                    break 'pad "no standard reports";
                }
                start(handle, wrote, output);
                asked = Some(Instant::now());
            }
            // SAFETY: plain data; only the event is set.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut got = 0;
            // SAFETY: the buffer and `overlapped` outlive the read: every
            // way out below waits for it to end first.
            let started = unsafe {
                ReadFile(
                    handle,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                break 'pad "read failed";
            }
            // SAFETY: the read started above.
            let done = unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, QUIET_MS, 0) };
            if done == 0 {
                // SAFETY: plain query.
                let timed_out = unsafe { GetLastError() } == WAIT_TIMEOUT;
                // SAFETY: cancel the read and wait for it to end, so nothing
                // writes into the buffer once we go on.
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut got, 1);
                }
                set(None);
                if timed_out && !standard {
                    continue;
                }
                break 'pad if timed_out { "silent" } else { "read failed" };
            }
            if got == 0 {
                break 'pad "read nothing";
            }
            let report = &buffer[..got as usize];
            if let Some((address, data)) = parse_spi_reply(report) {
                pending.retain(|&(asked, _)| asked != address);
                if stored.apply(address, data) {
                    calibration = stored.calibration();
                    let [left, right] = stored.sources();
                    tracing::info!(
                        id,
                        left,
                        right,
                        ?calibration,
                        "Switch pad stick calibration"
                    );
                }
            }
            if let Some(state) = parse_with(report, &calibration, zone) {
                if !standard && read_calibration() {
                    // Standard reports flow: ask for the stored calibration.
                    pending = CALIBRATION_READS.to_vec();
                }
                standard = true;
                set(Some(state));
            }
            if !pending.is_empty()
                && attempts < ATTEMPTS
                && sent.is_none_or(|at| at.elapsed() >= RETRY)
            {
                for &(address, length) in &pending {
                    counter = (counter + 1) & 0x0F;
                    write(handle, wrote, &spi_read(counter, address, length, output));
                }
                sent = Some(Instant::now());
                attempts += 1;
            }
        };
        tracing::info!(why, "Switch pad disconnected");
        lock().retain(|pad| pad.id != id);
        // SAFETY: ours, and nothing uses them any more.
        unsafe {
            for event in [event, wrote] {
                if !event.is_null() {
                    CloseHandle(event);
                }
            }
            CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Snapshot native Switch pads for the hardware-only integration test.
    #[cfg(windows)]
    fn pads() -> Vec<(u64, PadState)> {
        let mut out = Vec::new();
        pads_into(&mut out);
        out
    }

    /// A standard report with the three button bytes and the raw 12-bit
    /// sticks (left x, y, right x, y).
    fn report(buttons: [u8; 3], sticks: [u16; 4]) -> Vec<u8> {
        let pack = |x: u16, y: u16| {
            [
                x as u8,
                (x >> 8) as u8 & 0x0F | (y as u8 & 0x0F) << 4,
                (y >> 4) as u8,
            ]
        };
        let mut r = vec![0x30, 0, 0x90];
        r.extend(buttons);
        r.extend(pack(sticks[0], sticks[1]));
        r.extend(pack(sticks[2], sticks[3]));
        r.resize(49, 0);
        r
    }

    const REST: [u16; 4] = [2048; 4];

    #[test]
    fn a_pad_at_rest_reads_as_nothing_pressed() {
        let pad = parse(&report([0; 3], REST)).unwrap();
        assert_eq!(pad.buttons, 0);
        assert!(!pad.pressed());
    }

    #[test]
    fn face_buttons_are_mapped_by_position() {
        let pad = |b| parse(&report([b, 0, 0], REST)).unwrap().buttons;
        assert_eq!(pad(0x04), A); // Switch B, south
        assert_eq!(pad(0x08), B); // Switch A, east
        assert_eq!(pad(0x01), X); // Switch Y, west
        assert_eq!(pad(0x02), Y); // Switch X, north
    }

    #[test]
    fn menu_sticks_shoulders_and_dpad_read() {
        let shared = |b| parse(&report([0, b, 0], REST)).unwrap().buttons;
        assert_eq!(shared(0x01), VIEW);
        assert_eq!(shared(0x02), MENU);
        assert_eq!(shared(0x04), RIGHT_STICK);
        assert_eq!(shared(0x08), LEFT_STICK);
        // Home and Capture have no console equivalent.
        assert_eq!(shared(0x10 | 0x20), 0);
        let left = |b| parse(&report([0, 0, b], REST)).unwrap().buttons;
        assert_eq!(left(0x01), DOWN);
        assert_eq!(left(0x02), UP);
        assert_eq!(left(0x04), RIGHT);
        assert_eq!(left(0x08), LEFT);
        assert_eq!(left(0x40), LEFT_SHOULDER);
        assert_eq!(left(0x03), DOWN | UP);
        assert_eq!(
            parse(&report([0x40, 0, 0], REST)).unwrap().buttons,
            RIGHT_SHOULDER
        );
        // The rail buttons of a Joy-Con are nothing here.
        assert_eq!(parse(&report([0x30, 0, 0x30], REST)).unwrap().buttons, 0);
    }

    #[test]
    fn zl_and_zr_are_triggers_not_buttons() {
        let pad = parse(&report([0x80, 0, 0x80], REST)).unwrap();
        assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 1.0));
        assert_eq!(pad.buttons, 0);
        let pad = parse(&report([0x80, 0, 0], REST)).unwrap();
        assert_eq!((pad.left_trigger, pad.right_trigger), (0.0, 1.0));
    }

    #[test]
    fn sticks_run_from_minus_one_to_one_with_up_positive() {
        let pad = parse(&report(
            [0; 3],
            [2048 + 1500, 2048 + 750, 2048 - 1500, 2048 - 750],
        ))
        .unwrap();
        assert_eq!((pad.left_x, pad.left_y), (1.0, 0.5));
        assert_eq!((pad.right_x, pad.right_y), (-1.0, -0.5));
        // Past the usual span clamps.
        let pad = parse(&report([0; 3], [4095, 0, 4095, 0])).unwrap();
        assert_eq!((pad.left_x, pad.left_y), (1.0, -1.0));
    }

    #[test]
    fn other_or_short_reports_are_not_a_pad() {
        // The short Bluetooth report and a sub-command reply.
        let mut r = report([0x04, 0, 0], REST);
        r[0] = 0x3F;
        assert!(parse(&r).is_none());
        r[0] = 0x21;
        assert!(parse(&r).is_none());
        assert!(parse(&[0x30; 11]).is_none());
        assert!(parse(&[]).is_none());
    }

    #[test]
    fn a_switch_pad_is_found_by_its_device_path() {
        let usb =
            r"\\?\HID#VID_057E&PID_2009#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bluetooth = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002057e_pid&2009#9&2b3c4d&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert!(in_path(usb));
        assert!(in_path(bluetooth));
        // A DualSense, an Xbox pad and a path without ids.
        assert!(!in_path(r"\\?\HID#VID_054C&PID_0CE6#x"));
        assert!(!in_path(r"\\?\HID#VID_045E&PID_02FD#x"));
        assert!(!in_path("nothing"));
    }

    #[test]
    fn extra_ids_parse_as_hex_pairs() {
        assert_eq!(
            parse_ids("3537:100b, 0x057e:0x2017"),
            [(0x3537, 0x100B), (0x057E, 0x2017)]
        );
        assert_eq!(parse_ids("zz:1,,4:"), []);
        assert!(known(NINTENDO, PRO_CONTROLLER));
        assert!(!known(NINTENDO, 0x2006));
    }

    #[test]
    fn output_reports_carry_the_sub_command() {
        let r = subcommand(0x13, 0x03, 0x30, 49);
        assert_eq!(r.len(), 49);
        assert_eq!(&r[..2], [0x01, 0x03]); // counter wraps to a nibble
        assert_eq!(&r[2..6], [0x00, 0x01, 0x40, 0x40]);
        assert_eq!(&r[10..12], [0x03, 0x30]);
        let r = usb_command(0x02, 64);
        assert_eq!((r.len(), r[0], r[1]), (64, 0x80, 0x02));
    }

    /// Three 12-bit x/y pairs as the pad stores them: 9 bytes.
    fn pairs(p: [(u16, u16); 3]) -> Vec<u8> {
        p.iter()
            .flat_map(|&(x, y)| {
                [
                    x as u8,
                    (x >> 8) as u8 & 0x0F | (y as u8 & 0x0F) << 4,
                    (y >> 4) as u8,
                ]
            })
            .collect()
    }

    #[test]
    fn the_reader_uses_shared_boolean_words_and_stays_off_by_default() {
        assert!(!asked(None));
        assert!(!asked(Some("")));
        assert!(!asked(Some("maybe")));
        for on in ["1", "on", "true", "yes"] {
            assert!(asked(Some(on)), "{on}");
        }
        for off in ["0", "off", "false", "no"] {
            assert!(!asked(Some(off)), "{off}");
        }
    }

    #[test]
    fn spi_read_requests_carry_address_and_length() {
        let r = spi_read(5, 0x603D, 18, 49);
        assert_eq!((r[0], r[1], r[10]), (0x01, 5, 0x10));
        assert_eq!(&r[11..15], &[0x3D, 0x60, 0x00, 0x00]);
        assert_eq!((r[15], r.len()), (18, 49));
        assert_eq!(
            spi_read(0, 0x8010, 11, 0).len(),
            16,
            "short output lengths are padded"
        );
    }

    #[test]
    fn spi_replies_give_address_and_data() {
        let mut r = vec![0u8; 49];
        r[0] = 0x21;
        r[13] = 0x90;
        r[14] = 0x10;
        r[15..19].copy_from_slice(&0x8010u32.to_le_bytes());
        r[19] = 3;
        r[20..23].copy_from_slice(&[1, 2, 3]);
        assert_eq!(parse_spi_reply(&r), Some((0x8010, &[1u8, 2, 3][..])));
        r[13] = 0x80; // not a read ack
        assert_eq!(parse_spi_reply(&r), None);
        assert_eq!(parse_spi_reply(&r[..10]), None);
        let mut cut = vec![0u8; 21];
        cut[0] = 0x21;
        cut[13] = 0x90;
        cut[14] = 0x10;
        cut[19] = 9; // says 9 bytes, has 1
        assert_eq!(parse_spi_reply(&cut), None);
    }

    #[test]
    fn left_and_right_calibration_have_their_own_byte_order() {
        // above 1400/1300, centre 2000/2100, below 1500/1600
        let left = pairs([(1400, 1300), (2000, 2100), (1500, 1600)]);
        let [x, y] = parse_stick_calibration(&left, false).unwrap();
        assert_eq!(
            x,
            Axis {
                centre: 2000.0,
                above: 1400.0,
                below: 1500.0
            }
        );
        assert_eq!(
            y,
            Axis {
                centre: 2100.0,
                above: 1300.0,
                below: 1600.0
            }
        );
        // the right one: centre, below, above
        let right = pairs([(2000, 2100), (1500, 1600), (1400, 1300)]);
        assert_eq!(parse_stick_calibration(&right, true), Some([x, y]));
    }

    #[test]
    fn blank_or_nonsense_calibration_is_refused() {
        assert_eq!(
            parse_stick_calibration(&[0xFF; 9], false),
            None,
            "blank flash"
        );
        assert_eq!(parse_stick_calibration(&[0x00; 9], true), None, "no travel");
        assert_eq!(parse_stick_calibration(&[1; 8], false), None, "short");
        let far = pairs([(1400, 1300), (200, 2100), (1500, 1600)]);
        assert_eq!(
            parse_stick_calibration(&far, false),
            None,
            "centre near the edge"
        );
    }

    #[test]
    fn stored_calibration_prefers_user_then_factory_then_usual() {
        let factory = pairs([(1400, 1400), (2000, 2000), (1500, 1500)]);
        let user = pairs([(1000, 1000), (2100, 2100), (1100, 1100)]);
        let mut s = Stored::default();
        assert_eq!(s.calibration(), Calibration::default());
        assert_eq!(s.sources(), ["default", "default"]);
        // Factory for both sticks in one 18-byte read (right stick = bytes 9..).
        let mut both = factory.clone();
        both.extend(pairs([(2000, 2000), (1500, 1500), (1400, 1400)]));
        assert!(s.apply(FACTORY, &both));
        assert_eq!(s.sources(), ["factory", "factory"]);
        assert!(!s.apply(FACTORY, &both), "the same reply changes nothing");
        // A user calibration for the left stick wins there only.
        let mut left = USER_MAGIC.to_vec();
        left.extend(&user);
        assert!(s.apply(USER_LEFT, &left));
        assert_eq!(s.sources(), ["user", "factory"]);
        assert_eq!(s.calibration().left[0].centre, 2100.0);
        assert_eq!(s.calibration().right[0].centre, 2000.0);
        // Unset user flash (no magic) is ignored.
        assert!(!s.apply(USER_RIGHT, &[0xFF; 11]));
        assert_eq!(s.sources(), ["user", "factory"]);
    }

    #[test]
    fn calibration_scales_each_side_of_the_centre_on_its_own() {
        let axis = Axis {
            centre: 2000.0,
            above: 1000.0,
            below: 500.0,
        };
        assert_eq!(axis.scale(2000), 0.0);
        assert_eq!(axis.scale(2500), 0.5);
        assert_eq!(axis.scale(1750), -0.5);
        assert_eq!(axis.scale(4000), 1.0, "clamped");
        assert_eq!(axis.scale(0), -1.0, "clamped");
        // Through a report: a centre of 2100 reads as rest, not as drift.
        let cal = Calibration {
            left: [Axis {
                centre: 2100.0,
                above: 1400.0,
                below: 1500.0,
            }; 2],
            ..Calibration::default()
        };
        let r = report([0; 3], [2100, 2100, 2048, 2048]);
        let rest = parse_with(&r, &cal, 0.0).unwrap();
        assert_eq!(
            (rest.left_x, rest.left_y, rest.right_x, rest.right_y),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_ne!(
            parse(&r).unwrap().left_x,
            0.0,
            "the usual centre would read it as drift"
        );
    }

    #[test]
    fn radial_deadzone_zeroes_the_centre_and_keeps_the_edge() {
        assert_eq!(
            radial_deadzone((0.3, 0.4), 0.0),
            (0.3, 0.4),
            "no zone, no change"
        );
        assert_eq!(radial_deadzone((0.05, -0.05), 0.2), (0.0, 0.0));
        let (x, y) = radial_deadzone((1.0, 0.0), 0.2);
        assert!((x - 1.0).abs() < 1e-6 && y == 0.0, "full travel stays full");
        let (x, _) = radial_deadzone((0.6, 0.0), 0.2);
        assert!((x - 0.5).abs() < 1e-6, "a ramp from the edge of the zone");
        let (x, y) = radial_deadzone((0.0, -0.6), 0.2);
        assert!(
            x == 0.0 && (y + 0.5).abs() < 1e-6,
            "sign and direction kept"
        );
    }

    /// Reads a real, connected Switch pad and prints button presses, stick/trigger ranges,
    /// and the buttons seen. Connection and calibration-source lines are in the app log.
    /// 6 s of samples, or `SWITCH_PROBE_SECONDS`.
    /// `LARP_SWITCH_DEADZONE` applies as in the game. Run it with the pad connected
    /// and `LARP_SWITCH=1`:
    /// `cargo test -p larp-hle live_switch_pad -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a Switch pad connected; see docs/switch-pad-validation.md"]
    fn live_switch_pad() {
        use std::time::{Duration, Instant};
        let seconds = std::env::var("SWITCH_PROBE_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(6);
        // Up to 20 s for the pad to start reporting, then the sampling time.
        assert!(enabled(), "set LARP_SWITCH=1");
        let give_up = Instant::now() + Duration::from_secs(20);
        while pads().is_empty() {
            assert!(
                Instant::now() < give_up,
                "no Switch pad sent standard reports within 20 s"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // Let the calibration reply arrive before the first sample.
        std::thread::sleep(Duration::from_millis(500));
        eprintln!("SAMPLING for {seconds} s");
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut lo = [f32::MAX; 6];
        let mut hi = [f32::MIN; 6];
        let (mut buttons, mut samples, mut gone) = (0u32, 0u32, 0u32);
        // Each press is echoed as it happens, so the tester sees it register.
        let echo = [
            (A, "A"),
            (B, "B"),
            (X, "X"),
            (Y, "Y"),
            (UP, "D-pad up"),
            (DOWN, "D-pad down"),
            (LEFT, "D-pad left"),
            (RIGHT, "D-pad right"),
            (LEFT_SHOULDER, "L"),
            (RIGHT_SHOULDER, "R"),
            (MENU, "+"),
            (VIEW, "-"),
            (LEFT_STICK, "left stick click"),
            (RIGHT_STICK, "right stick click"),
        ];
        let (mut held, mut zl, mut zr) = (0u32, false, false);
        while Instant::now() < end {
            match pads().first() {
                Some((_, s)) => {
                    for (bit, name) in echo {
                        if s.buttons & bit != 0 && held & bit == 0 {
                            eprintln!("PRESSED {name}");
                        }
                    }
                    held = s.buttons;
                    for (down, value, name) in [
                        (&mut zl, s.left_trigger, "ZL"),
                        (&mut zr, s.right_trigger, "ZR"),
                    ] {
                        if value > 0.5 && !*down {
                            eprintln!("PRESSED {name}");
                        }
                        *down = value > 0.5;
                    }
                    let v = [
                        s.left_x,
                        s.left_y,
                        s.right_x,
                        s.right_y,
                        s.left_trigger,
                        s.right_trigger,
                    ];
                    for i in 0..6 {
                        lo[i] = lo[i].min(v[i]);
                        hi[i] = hi[i].max(v[i]);
                    }
                    buttons |= s.buttons;
                    samples += 1;
                }
                None => gone += 1,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(samples > 0, "the pad stopped reporting");
        eprintln!("SAMPLES {samples} (without a pad: {gone})");
        let names = ["left x", "left y", "right x", "right y", "ZL", "ZR"];
        for (i, name) in names.iter().enumerate() {
            eprintln!("RANGE {name:>7}: {:+.3} .. {:+.3}", lo[i], hi[i]);
        }
        eprintln!("BUTTONS seen: {buttons:#06x}");
    }
}
