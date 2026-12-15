//! Native PlayStation HID IMU (gyroscope + accelerometer) decoding,
//! calibration, and unit normalization for DualSense / DualSense Edge and
//! DualShock 4 over USB and Bluetooth.
//!
//! # Coordinate Convention & Units
//!
//! Output samples use **SDL3's right-handed gamepad sensor convention**
//! (`SDL_sensor.h`) so this native HID backend and [`super::sdl`] share a
//! single normalized sensor contract:
//!
//! - Controller held in natural orientation in front of the player:
//!   - `-X .. +X`: left .. right
//!   - `-Y .. +Y`: bottom .. top
//!   - `-Z .. +Z`: farther .. closer (toward player)
//! - `gyro_rad_s: [f32; 3]` (`[pitch, yaw, roll]` in rad/s, positive
//!   counter-clockwise when looking from the positive axis toward the origin):
//!   - `+X`: pitch up (tilting the far/bumper edge up)
//!   - `+Y`: yaw left (turning counter-clockwise when viewed from above)
//!   - `+Z`: roll counter-clockwise (tilting right side up, left side down)
//! - `accel_m_s2: [f32; 3]` (`[x, y, z]` in m/s², `1 g = 9.80665 m/s²`,
//!   including gravity so a flat face-up controller at rest reads
//!   `[0, +9.80665, 0]`).
//!
//! Sony's DualSense and DualShock 4 hardware IMU axes already match this
//! right-handed frame directly (no axis swaps or sign inversions are needed;
//! see SDL3 `SDL_hidapi_ps5.c` and `SDL_hidapi_ps4.c`).
//!
//! # Input Report IMU Layouts (offsets from byte 0 = report ID)
//!
//! All sensor values are little-endian signed 16-bit integers (`i16`) stored as
//! `[gyro_x, gyro_y, gyro_z, accel_x, accel_y, accel_z]` (12 bytes total):
//!
//! | Controller | Transport | Report ID | Gyro bytes (`X/Y/Z`) | Accel bytes (`X/Y/Z`) | Min len |
//! |------------|-----------|-----------|----------------------|-----------------------|---------|
//! | DualSense / Edge | USB | `0x01` | `16..18`, `18..20`, `20..22` | `22..24`, `24..26`, `26..28` | `28` |
//! | DualSense / Edge | Bluetooth (full) | `0x31` | `17..19`, `19..21`, `21..23` | `23..25`, `25..27`, `27..29` | `29` |
//! | DualSense / Edge | Bluetooth (short) | `0x01` | none (returns `None`) | none | — |
//! | DualShock 4 | USB / wireless dongle | `0x01` | `13..15`, `15..17`, `17..19` | `19..21`, `21..23`, `23..25` | `25` |
//! | DualShock 4 | Bluetooth (full) | `0x11` | `15..17`, `17..19`, `19..21` | `21..23`, `23..25`, `25..27` | `27` |
//! | DualShock 4 | Bluetooth (short) | `0x01` | none (returns `None`) | none | — |
//!
//! # Calibration Feature Reports & Math
//!
//! Feature reports contain 17 little-endian `i16` values at bytes `1..35`:
//!
//! - **DualSense / Edge (`0x05`, USB & Bluetooth):**
//!   - `[1..7]`: `gyro_pitch_bias`, `gyro_yaw_bias`, `gyro_roll_bias`
//!   - `[7..19]`: `gyro_pitch_plus`, `gyro_pitch_minus`, `gyro_yaw_plus`,
//!     `gyro_yaw_minus`, `gyro_roll_plus`, `gyro_roll_minus` (interleaved)
//!   - `[19..23]`: `gyro_speed_plus`, `gyro_speed_minus` (deg/s)
//!   - `[23..35]`: `acc_x_plus`, `acc_x_minus`, `acc_y_plus`, `acc_y_minus`,
//!     `acc_z_plus`, `acc_z_minus`
//!   - Over Bluetooth, the 41-byte report ends with an IEEE CRC-32 at bytes
//!     `37..41` seeded with `0xA3` (`PS_FEATURE_CRC32_SEED`) over bytes `0..37`.
//! - **DualShock 4 USB wired (`0x02`, `dongle = false`):**
//!   - Same interleaved `[7..19]` layout as DualSense (`pitch+`, `pitch-`,
//!     `yaw+`, `yaw-`, `roll+`, `roll-`), 37 bytes, no CRC.
//! - **DualShock 4 Bluetooth (`0x05`) & USB wireless dongle (`0x02`, `dongle = true`):**
//!   - Grouped plus-then-minus layout at `[7..19]`: `gyro_pitch_plus`,
//!     `gyro_yaw_plus`, `gyro_roll_plus`, `gyro_pitch_minus`,
//!     `gyro_yaw_minus`, `gyro_roll_minus`.
//!   - Over Bluetooth (`0x05`), the 41-byte report ends with the same `0xA3`
//!     IEEE CRC-32 at bytes `37..41`.
//!
//! Calibration normalization (matching SDL3 `SDL_hidapi_ps5.c` /
//! `SDL_hidapi_ps4.c` and Linux `drivers/hid/hid-playstation.c`):
//!
//! - Gyro axis `i`:
//!   - `speed_2x = gyro_speed_plus + gyro_speed_minus` (deg/s)
//!   - `denom = |plus - bias| + |minus - bias|` (requiring `plus > bias > minus`)
//!   - `scale_rad_s = (speed_2x / denom) * (PI / 180.0)`
//!   - `gyro_rad_s[i] = (raw_gyro[i] - bias) * scale_rad_s`
//!   - Nominal fallback (no valid factory calibration): `bias = 0`,
//!     `scale = (1 / 16) * (PI / 180.0)` rad/s per LSB (±2000 deg/s full scale).
//! - Accelerometer axis `i`:
//!   - `range_2g = acc_plus - acc_minus` (requiring `range_2g > 0`)
//!   - `bias = acc_plus - range_2g / 2`
//!   - `scale_m_s2 = (2.0 / range_2g) * 9.80665`
//!   - `accel_m_s2[i] = (raw_accel[i] - bias) * scale_m_s2`
//!   - Nominal fallback: `bias = 0`, `scale = (1 / 8192) * 9.80665` m/s² per LSB
//!     (±4 g full scale).
//!
//! Any missing, truncated, wrong-report-ID, bad-CRC, all-zero, zero-denominator,
//! out-of-range (`|bias| > 1024` or sensitivity deviating by >50% from nominal),
//! or non-finite calibration falls back cleanly to nominal scales and never
//! produces `NaN` or `Inf`.

use super::playstation::{Sony, crc32};

/// Standard gravity in m/s² (matches SDL3 `SDL_STANDARD_GRAVITY`).
pub const STANDARD_GRAVITY: f32 = 9.80665;

/// Nominal Sony gyroscope sensitivity: `1 / 16` deg/s per LSB (±2000 deg/s).
pub(super) const NOMINAL_GYRO_DEG_S_PER_LSB: f32 = 1.0 / 16.0;
/// Nominal Sony gyroscope scale in rad/s per LSB.
pub(super) const NOMINAL_GYRO_RAD_S_PER_LSB: f32 =
    NOMINAL_GYRO_DEG_S_PER_LSB * (std::f32::consts::PI / 180.0);

/// Nominal Sony accelerometer sensitivity: `1 / 8192` g per LSB (±4 g).
pub(super) const NOMINAL_ACCEL_G_PER_LSB: f32 = 1.0 / 8192.0;
/// Nominal Sony accelerometer scale in m/s² per LSB.
pub(super) const NOMINAL_ACCEL_M_S2_PER_LSB: f32 = NOMINAL_ACCEL_G_PER_LSB * STANDARD_GRAVITY;

/// Maximum accepted factory zero-rate / zero-g bias in raw LSB counts
/// (matches SDL3's `abs(bias) <= 1024`).
const MAX_CALIBRATION_BIAS: i32 = 1024;
/// Maximum accepted relative error between factory and nominal sensitivity
/// (±50%, matching SDL3's `fabsf(1.0f - ratio) <= 0.5f`).
const MAX_SENSITIVITY_RATIO_ERROR: f32 = 0.5;

/// IEEE CRC-32 seed byte prepended to Sony Bluetooth feature reports
/// (`PS_FEATURE_CRC32_SEED` in Linux `hid-playstation.c`).
const FEATURE_CRC32_SEED: u8 = 0xA3;
/// Exact payload length of Sony Bluetooth calibration feature reports (`0x05`)
/// including the trailing 4-byte CRC-32 at bytes `37..41`.
const BT_CALIBRATION_REPORT_LEN: usize = 41;
/// Minimum byte length carrying the report ID (`[0]`) and all 17 `i16`
/// calibration values (`[1..35]`).
const MIN_CALIBRATION_REPORT_LEN: usize = 35;

/// DualSense / DualSense Edge USB (`0x01`) IMU byte offset (`16..28`).
const DS_USB_IMU_OFFSET: usize = 16;
/// DualSense / DualSense Edge Bluetooth full (`0x31`) IMU byte offset (`17..29`).
const DS_BT_IMU_OFFSET: usize = 17;
/// DualShock 4 USB / wireless dongle (`0x01`) IMU byte offset (`13..25`).
const DS4_USB_IMU_OFFSET: usize = 13;
/// DualShock 4 Bluetooth full (`0x11`) IMU byte offset (`15..27`).
const DS4_BT_IMU_OFFSET: usize = 15;
/// Byte span of `[gyro_x, gyro_y, gyro_z, accel_x, accel_y, accel_z]` (`6 * i16`).
const IMU_BLOCK_LEN: usize = 12;

/// Normalized 6-axis motion sample in SDL3's right-handed sensor frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotionSample {
    /// Angular velocity `[pitch (+X), yaw (+Y), roll (+Z)]` in rad/s.
    pub gyro_rad_s: [f32; 3],
    /// Linear acceleration `[right (+X), up (+Y), toward-player (+Z)]` in m/s².
    pub accel_m_s2: [f32; 3],
    /// Monotonically increasing per-connection sample counter (1-based).
    pub sequence: u64,
}

/// Uncalibrated 6-axis IMU reading decoded directly from a Sony HID report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RawImu {
    /// `[pitch, yaw, roll]` raw signed 16-bit gyroscope counts.
    pub gyro: [i16; 3],
    /// `[x, y, z]` raw signed 16-bit accelerometer counts.
    pub accel: [i16; 3],
}

#[inline]
fn read_i16_le(bytes: &[u8], offset: usize) -> i16 {
    i16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline]
fn read_raw_imu_at(report: &[u8], offset: usize) -> Option<RawImu> {
    if report.len() < offset + IMU_BLOCK_LEN {
        return None;
    }
    Some(RawImu {
        gyro: [
            read_i16_le(report, offset),
            read_i16_le(report, offset + 2),
            read_i16_le(report, offset + 4),
        ],
        accel: [
            read_i16_le(report, offset + 6),
            read_i16_le(report, offset + 8),
            read_i16_le(report, offset + 10),
        ],
    })
}

/// Parses raw IMU counts from a DualSense / DualSense Edge USB input report
/// (report ID `0x01`, `bluetooth = false`).
///
/// Layout (`hid-playstation.c` `struct dualsense_input_report` at `&report[1]`):
/// - `16..18`: gyro X (pitch), `18..20`: gyro Y (yaw), `20..22`: gyro Z (roll)
/// - `22..24`: accel X, `24..26`: accel Y, `26..28`: accel Z
pub(super) fn parse_dualsense_usb_imu(report: &[u8]) -> Option<RawImu> {
    if report.first() != Some(&0x01) {
        return None;
    }
    read_raw_imu_at(report, DS_USB_IMU_OFFSET)
}

/// Parses raw IMU counts from a DualSense / DualSense Edge full Bluetooth input
/// report (report ID `0x31`, `bluetooth = true`).
///
/// Layout (1-byte Bluetooth header at `report[1]`, then
/// `struct dualsense_input_report` at `&report[2]`):
/// - `17..19`: gyro X (pitch), `19..21`: gyro Y (yaw), `21..23`: gyro Z (roll)
/// - `23..25`: accel X, `25..27`: accel Y, `27..29`: accel Z
pub(super) fn parse_dualsense_bt_imu(report: &[u8]) -> Option<RawImu> {
    if report.first() != Some(&0x31) {
        return None;
    }
    read_raw_imu_at(report, DS_BT_IMU_OFFSET)
}

/// Parses raw IMU counts from a DualShock 4 USB / wireless-dongle input report
/// (report ID `0x01`, `bluetooth = false`).
///
/// Layout (`hid-playstation.c` `struct dualshock4_input_report_common` at
/// `&report[1]`):
/// - `13..15`: gyro X (pitch), `15..17`: gyro Y (yaw), `17..19`: gyro Z (roll)
/// - `19..21`: accel X, `21..23`: accel Y, `23..25`: accel Z
pub(super) fn parse_dualshock4_usb_imu(report: &[u8]) -> Option<RawImu> {
    if report.first() != Some(&0x01) {
        return None;
    }
    read_raw_imu_at(report, DS4_USB_IMU_OFFSET)
}

/// Parses raw IMU counts from a DualShock 4 full Bluetooth input report
/// (report ID `0x11`, `bluetooth = true`).
///
/// Layout (2-byte Bluetooth header at `report[1..3]`, then
/// `struct dualshock4_input_report_common` at `&report[3]`):
/// - `15..17`: gyro X (pitch), `17..19`: gyro Y (yaw), `19..21`: gyro Z (roll)
/// - `21..23`: accel X, `23..25`: accel Y, `25..27`: accel Z
pub(super) fn parse_dualshock4_bt_imu(report: &[u8]) -> Option<RawImu> {
    // Padded Bluetooth packets can lack HID state even when the IMU bytes fit.
    if report.first() != Some(&0x11) || report.get(1)? & 0x80 == 0 {
        return None;
    }
    read_raw_imu_at(report, DS4_BT_IMU_OFFSET)
}

/// Dispatches raw IMU extraction across all supported Sony HID input report
/// variants. Short Bluetooth `0x01` reports (both DualSense and DualShock 4)
/// carry no IMU data and always return `None`.
pub(super) fn parse_raw_imu(pad: Sony, report: &[u8], bluetooth: bool) -> Option<RawImu> {
    let report_id = *report.first()?;
    match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => parse_dualsense_usb_imu(report),
        (Sony::DualSense, 0x31, true) => parse_dualsense_bt_imu(report),
        // Short Bluetooth report: carries sticks/buttons/triggers only, no IMU.
        (Sony::DualSense, 0x01, true) => None,
        (Sony::DualShock4, 0x01, false) => parse_dualshock4_usb_imu(report),
        (Sony::DualShock4, 0x11, true) => parse_dualshock4_bt_imu(report),
        // Short Bluetooth report: carries sticks/buttons/triggers only, no IMU.
        (Sony::DualShock4, 0x01, true) => None,
        _ => None,
    }
}

/// Per-axis affine calibration: `(raw - bias) * scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AxisCalibration {
    bias: f32,
    scale: f32,
}

/// Decoded 6-axis IMU calibration producing normalized SDL3 units (`rad/s` and
/// `m/s²`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Calibration {
    gyro: [AxisCalibration; 3],
    accel: [AxisCalibration; 3],
    hardware: bool,
}

impl Default for Calibration {
    fn default() -> Self {
        Self::nominal()
    }
}

impl Calibration {
    /// Nominal fallback calibration (zero bias, `1/16 deg/s/LSB` gyro,
    /// `1/8192 g/LSB` accel) used whenever factory calibration is absent or
    /// fails validation.
    pub(super) const fn nominal() -> Self {
        Self {
            gyro: [AxisCalibration {
                bias: 0.0,
                scale: NOMINAL_GYRO_RAD_S_PER_LSB,
            }; 3],
            accel: [AxisCalibration {
                bias: 0.0,
                scale: NOMINAL_ACCEL_M_S2_PER_LSB,
            }; 3],
            hardware: false,
        }
    }

    /// Whether factory hardware calibration was validated and applied (as
    /// opposed to the nominal fallback).
    pub(super) const fn is_hardware_calibrated(&self) -> bool {
        self.hardware
    }

    /// Parses a calibration feature report for `(pad, bluetooth, dongle)`,
    /// falling back cleanly to [`Self::nominal`] if the report is missing,
    /// truncated, corrupt, all-zero, or out of range.
    pub(super) fn from_feature_report(
        pad: Sony,
        report: &[u8],
        bluetooth: bool,
        dongle: bool,
    ) -> Self {
        parse_calibration(pad, report, bluetooth, dongle).unwrap_or_else(Self::nominal)
    }

    /// Applies calibration and unit conversion to a raw 6-axis IMU reading.
    /// Guaranteed never to return `NaN` or `Inf`.
    pub(super) fn apply(&self, raw: RawImu, sequence: u64) -> MotionSample {
        let gyro_rad_s = std::array::from_fn(|i| {
            let v = (f32::from(raw.gyro[i]) - self.gyro[i].bias) * self.gyro[i].scale;
            if v.is_finite() { v } else { 0.0 }
        });
        let accel_m_s2 = std::array::from_fn(|i| {
            let v = (f32::from(raw.accel[i]) - self.accel[i].bias) * self.accel[i].scale;
            if v.is_finite() { v } else { 0.0 }
        });
        MotionSample {
            gyro_rad_s,
            accel_m_s2,
            sequence,
        }
    }
}

/// Raw fields extracted from a Sony calibration feature report.
#[derive(Clone, Copy, Debug)]
struct RawCalibrationFields {
    gyro_bias: [i16; 3],
    gyro_plus: [i16; 3],
    gyro_minus: [i16; 3],
    gyro_speed_plus: i16,
    gyro_speed_minus: i16,
    accel_plus: [i16; 3],
    accel_minus: [i16; 3],
}

/// Validates Bluetooth feature report CRC-32 (`0xA3` seed over `report[..37]`,
/// compared against little-endian `u32` at `report[37..41]`).
fn verify_bt_feature_crc(report: &[u8]) -> bool {
    if report.len() < BT_CALIBRATION_REPORT_LEN {
        return false;
    }
    let expected = crc32(&[&[FEATURE_CRC32_SEED], &report[..37]]);
    let got = u32::from_le_bytes([report[37], report[38], report[39], report[40]]);
    expected == got
}

/// Extracts calibration fields in the interleaved layout used by DualSense
/// `0x05` (USB & BT) and DualShock 4 wired USB `0x02`:
/// `[7..19] = (pitch+, pitch-, yaw+, yaw-, roll+, roll-)`.
fn extract_interleaved_fields(report: &[u8]) -> Option<RawCalibrationFields> {
    if report.len() < MIN_CALIBRATION_REPORT_LEN {
        return None;
    }
    Some(RawCalibrationFields {
        gyro_bias: [
            read_i16_le(report, 1),
            read_i16_le(report, 3),
            read_i16_le(report, 5),
        ],
        gyro_plus: [
            read_i16_le(report, 7),
            read_i16_le(report, 11),
            read_i16_le(report, 15),
        ],
        gyro_minus: [
            read_i16_le(report, 9),
            read_i16_le(report, 13),
            read_i16_le(report, 17),
        ],
        gyro_speed_plus: read_i16_le(report, 19),
        gyro_speed_minus: read_i16_le(report, 21),
        accel_plus: [
            read_i16_le(report, 23),
            read_i16_le(report, 27),
            read_i16_le(report, 31),
        ],
        accel_minus: [
            read_i16_le(report, 25),
            read_i16_le(report, 29),
            read_i16_le(report, 33),
        ],
    })
}

/// Extracts calibration fields in the grouped layout used by DualShock 4
/// Bluetooth `0x05` and the DualShock 4 wireless dongle `0x02`:
/// `[7..19] = (pitch+, yaw+, roll+, pitch-, yaw-, roll-)`.
fn extract_ds4_bt_fields(report: &[u8]) -> Option<RawCalibrationFields> {
    if report.len() < MIN_CALIBRATION_REPORT_LEN {
        return None;
    }
    Some(RawCalibrationFields {
        gyro_bias: [
            read_i16_le(report, 1),
            read_i16_le(report, 3),
            read_i16_le(report, 5),
        ],
        gyro_plus: [
            read_i16_le(report, 7),
            read_i16_le(report, 9),
            read_i16_le(report, 11),
        ],
        gyro_minus: [
            read_i16_le(report, 13),
            read_i16_le(report, 15),
            read_i16_le(report, 17),
        ],
        gyro_speed_plus: read_i16_le(report, 19),
        gyro_speed_minus: read_i16_le(report, 21),
        accel_plus: [
            read_i16_le(report, 23),
            read_i16_le(report, 27),
            read_i16_le(report, 31),
        ],
        accel_minus: [
            read_i16_le(report, 25),
            read_i16_le(report, 29),
            read_i16_le(report, 33),
        ],
    })
}

fn build_calibration(fields: RawCalibrationFields) -> Option<Calibration> {
    let speed_2x = i32::from(fields.gyro_speed_plus) + i32::from(fields.gyro_speed_minus);
    if speed_2x <= 0 {
        return None;
    }

    let mut gyro = [AxisCalibration {
        bias: 0.0,
        scale: NOMINAL_GYRO_RAD_S_PER_LSB,
    }; 3];
    for i in 0..3 {
        let bias = i32::from(fields.gyro_bias[i]);
        let plus = i32::from(fields.gyro_plus[i]);
        let minus = i32::from(fields.gyro_minus[i]);
        if bias.abs() > MAX_CALIBRATION_BIAS || plus <= bias || minus >= bias {
            return None;
        }
        let denom = (plus - bias).abs() + (minus - bias).abs();
        if denom <= 0 {
            return None;
        }
        let deg_s_per_lsb = (speed_2x as f32) / (denom as f32);
        let ratio = deg_s_per_lsb / NOMINAL_GYRO_DEG_S_PER_LSB;
        if !ratio.is_finite() || (1.0 - ratio).abs() > MAX_SENSITIVITY_RATIO_ERROR {
            return None;
        }
        let scale = deg_s_per_lsb * (std::f32::consts::PI / 180.0);
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        gyro[i] = AxisCalibration {
            bias: bias as f32,
            scale,
        };
    }

    let mut accel = [AxisCalibration {
        bias: 0.0,
        scale: NOMINAL_ACCEL_M_S2_PER_LSB,
    }; 3];
    for i in 0..3 {
        let plus = i32::from(fields.accel_plus[i]);
        let minus = i32::from(fields.accel_minus[i]);
        let range_2g = plus - minus;
        if range_2g <= 0 {
            return None;
        }
        let bias = plus - range_2g / 2;
        if bias.abs() > MAX_CALIBRATION_BIAS {
            return None;
        }
        let g_per_lsb = 2.0 / (range_2g as f32);
        let ratio = g_per_lsb / NOMINAL_ACCEL_G_PER_LSB;
        if !ratio.is_finite() || (1.0 - ratio).abs() > MAX_SENSITIVITY_RATIO_ERROR {
            return None;
        }
        let scale = g_per_lsb * STANDARD_GRAVITY;
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        accel[i] = AxisCalibration {
            bias: bias as f32,
            scale,
        };
    }

    Some(Calibration {
        gyro,
        accel,
        hardware: true,
    })
}

/// Parses DualSense / DualSense Edge calibration feature report `0x05`.
/// Over Bluetooth, verifies the 4-byte `0xA3`-seeded IEEE CRC-32 at `37..41`.
pub(super) fn parse_dualsense_calibration(report: &[u8], bluetooth: bool) -> Option<Calibration> {
    if report.first() != Some(&0x05) {
        return None;
    }
    if bluetooth && !verify_bt_feature_crc(report) {
        return None;
    }
    build_calibration(extract_interleaved_fields(report)?)
}

/// Parses DualShock 4 USB / wireless-dongle calibration feature report `0x02`.
/// Wired USB uses interleaved `(plus, minus)` gyro pairs; Sony's wireless
/// adapter (`dongle = true`) uses the Bluetooth grouped `(plus..., minus...)`
/// gyro order (matching SDL3 `SDL_hidapi_ps4.c`).
pub(super) fn parse_dualshock4_usb_calibration(report: &[u8], dongle: bool) -> Option<Calibration> {
    if report.first() != Some(&0x02) {
        return None;
    }
    let fields = if dongle {
        extract_ds4_bt_fields(report)?
    } else {
        extract_interleaved_fields(report)?
    };
    build_calibration(fields)
}

/// Parses DualShock 4 Bluetooth calibration feature report `0x05` (41 bytes,
/// grouped gyro plus/minus order, `0xA3`-seeded IEEE CRC-32 at `37..41`).
pub(super) fn parse_dualshock4_bt_calibration(report: &[u8]) -> Option<Calibration> {
    if report.first() != Some(&0x05) {
        return None;
    }
    if !verify_bt_feature_crc(report) {
        return None;
    }
    build_calibration(extract_ds4_bt_fields(report)?)
}

/// Parses a calibration feature report for the given controller and transport.
/// Returns `None` if the report is missing, truncated, wrong report ID, fails
/// Bluetooth CRC verification, or contains invalid/out-of-range calibration.
pub(super) fn parse_calibration(
    pad: Sony,
    report: &[u8],
    bluetooth: bool,
    dongle: bool,
) -> Option<Calibration> {
    match (pad, bluetooth) {
        (Sony::DualSense, bt) => parse_dualsense_calibration(report, bt),
        (Sony::DualShock4, false) => parse_dualshock4_usb_calibration(report, dongle),
        (Sony::DualShock4, true) => parse_dualshock4_bt_calibration(report),
    }
}

/// Per-connection stateful IMU decoder holding active transport identity,
/// validated calibration, and monotonic sample sequence counter.
#[derive(Clone, Copy, Debug)]
pub(super) struct ImuDecoder {
    pad: Sony,
    bluetooth: bool,
    dongle: bool,
    calibration: Calibration,
    sequence: u64,
}

impl ImuDecoder {
    /// Creates a new decoder for `(pad, bluetooth, dongle)` initialized to safe
    /// nominal calibration until a factory feature report is loaded.
    pub(super) const fn new(pad: Sony, bluetooth: bool, dongle: bool) -> Self {
        Self {
            pad,
            bluetooth,
            dongle,
            calibration: Calibration::nominal(),
            sequence: 0,
        }
    }

    /// Resets calibration to nominal and parses `feature_report` for the
    /// current transport. Returns `true` if factory hardware calibration was
    /// validated and applied, or `false` if nominal scales are active.
    pub(super) fn load_calibration(&mut self, feature_report: &[u8]) -> bool {
        self.calibration = Calibration::from_feature_report(
            self.pad,
            feature_report,
            self.bluetooth,
            self.dongle,
        );
        self.calibration.is_hardware_calibrated()
    }

    /// Resets calibration back to nominal (used on disconnect or when a DS4
    /// wireless dongle reports no paired controller).
    pub(super) fn reset_calibration(&mut self) {
        self.calibration = Calibration::nominal();
    }

    /// Re-initializes the decoder for a reconnected pad (e.g., USB <->
    /// Bluetooth transition), clearing any previous calibration before loading
    /// the new transport's calibration report if provided.
    #[cfg(test)]
    pub(super) fn reconnect(
        &mut self,
        pad: Sony,
        bluetooth: bool,
        dongle: bool,
        feature_report: Option<&[u8]>,
    ) -> bool {
        self.pad = pad;
        self.bluetooth = bluetooth;
        self.dongle = dongle;
        self.calibration = Calibration::nominal();
        self.sequence = 0;
        match feature_report {
            Some(report) => self.load_calibration(report),
            None => false,
        }
    }

    /// Decodes and normalizes one HID input report into a [`MotionSample`], or
    /// returns `None` for non-IMU / short / truncated / mismatched reports.
    pub(super) fn decode(&mut self, input_report: &[u8]) -> Option<MotionSample> {
        let raw = parse_raw_imu(self.pad, input_report, self.bluetooth)?;
        self.sequence = self.sequence.wrapping_add(1).max(1);
        Some(self.calibration.apply(raw, self.sequence))
    }

    #[cfg(test)]
    pub(super) const fn is_hardware_calibrated(&self) -> bool {
        self.calibration.is_hardware_calibrated()
    }
}

/// Maximum attempts for DualShock 4 calibration feature-report reads (matching
/// SDL3 `SDL_HIDAPI_DriverPS4_LoadOfficialCalibrationData`, which retries up to
/// 5 times because official DS4 controllers—especially via the Sony wireless
/// dongle—can transiently return an all-zero payload right after connection).
#[cfg(any(windows, test))]
pub(super) const DS4_CALIBRATION_MAX_ATTEMPTS: usize = 5;

/// Short delay between DualShock 4 calibration retry attempts (matching SDL3's
/// `SDL_Delay(2)`).
#[cfg(windows)]
pub(super) const DS4_CALIBRATION_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(2);

/// Returns `true` if a calibration feature report carries no non-zero
/// calibration payload bytes after the leading report ID byte (`buffer[0]`).
///
/// On Windows, `HidD_GetFeature` requires writing the report ID into
/// `buffer[0]` beforehand, so a transient all-zero hardware response leaves
/// `buffer[0] == report_id` while `buffer[1..35]` is all zeros. Checking
/// `buffer[1..min(len, 35)]` detects `[0x00, 0, ...]`, `[0x02, 0, ...]`, and
/// Bluetooth `[0x05, 0, ...]` (even if trailing CRC bytes at `37..41` are
/// non-zero).
#[cfg(any(windows, test))]
pub(super) fn is_calibration_payload_zero(report: &[u8]) -> bool {
    if report.len() <= 1 {
        return true;
    }
    let end = report.len().min(MIN_CALIBRATION_REPORT_LEN);
    report[1..end].iter().all(|&b| b == 0)
}

/// Outcome of reading DualShock 4 calibration with retries.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ds4CalibrationOutcome {
    /// `true` if the pad answered `0x02` at least once (pad is alive and, over
    /// Bluetooth, switched into full `0x11` reports).
    pub answered: bool,
    /// `true` if factory hardware calibration was validated and loaded; `false`
    /// means nominal calibration fallback is active.
    pub calibrated: bool,
    /// Number of attempts performed (`1..=max_attempts`).
    pub attempts: usize,
}

/// Runs the DualShock 4 feature-report calibration sequence with up to
/// `max_attempts` tries, calling `delay()` between attempts when retrying.
///
/// - Resets `imu` calibration to nominal up front so stale calibration never
///   carries over across reconnects.
/// - Wired USB / wireless dongle (`bluetooth == false`): reads feature report
///   `0x02` and retries if the read fails transiently or returns an all-zero
///   calibration payload.
/// - Bluetooth (`bluetooth == true`): repeats feature report `0x02` (advanced
///   mode) and `0x05` (BT calibration) together on every attempt, matching
///   SDL3 `SDL_HIDAPI_DriverPS4_LoadOfficialCalibrationData`, retrying when
///   either read fails or `0x05` carries an all-zero calibration payload.
/// - Once a non-zero calibration payload arrives, parses it via
///   [`ImuDecoder::load_calibration`] and returns (falling back to nominal if
///   the non-zero data is genuinely corrupt/out-of-range).
/// - Preserves connection liveness: `answered` is `true` if `0x02` succeeded at
///   least once, so exhausting retries on all-zero payloads or missing `0x05`
///   keeps the pad active on nominal calibration.
#[cfg(any(windows, test))]
pub(super) fn load_ds4_calibration_with_retries(
    imu: &mut ImuDecoder,
    bluetooth: bool,
    buffer: &mut [u8],
    max_attempts: usize,
    mut read_feature: impl FnMut(u8, &mut [u8]) -> bool,
    mut delay: impl FnMut(),
) -> Ds4CalibrationOutcome {
    imu.reset_calibration();
    let mut answered = false;

    for attempt in 0..max_attempts {
        let attempts = attempt + 1;
        if read_feature(0x02, buffer) {
            answered = true;
            let got_calib = if bluetooth {
                read_feature(0x05, buffer)
            } else {
                true
            };
            if got_calib && !is_calibration_payload_zero(buffer) {
                let calibrated = imu.load_calibration(buffer);
                return Ds4CalibrationOutcome {
                    answered: true,
                    calibrated,
                    attempts,
                };
            }
        }
        if attempts < max_attempts {
            delay();
        }
    }

    Ds4CalibrationOutcome {
        answered,
        calibrated: false,
        attempts: max_attempts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_i16_le(buf: &mut [u8], offset: usize, value: i16) {
        buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn sign_bt_feature(report: &mut [u8]) {
        assert!(report.len() >= BT_CALIBRATION_REPORT_LEN);
        let crc = crc32(&[&[FEATURE_CRC32_SEED], &report[..37]]);
        report[37..41].copy_from_slice(&crc.to_le_bytes());
    }

    /// Builds a calibration feature report with the given fields and layout.
    /// `grouped_gyro`: `false` for DualSense `0x05` / DS4 USB `0x02`
    /// (interleaved `plus, minus` per axis); `true` for DS4 BT `0x05` / DS4
    /// dongle `0x02` (`pitch+, yaw+, roll+, pitch-, yaw-, roll-`).
    fn build_calibration_report(
        report_id: u8,
        len: usize,
        grouped_gyro: bool,
        with_bt_crc: bool,
        fields: RawCalibrationFields,
    ) -> Vec<u8> {
        let mut r = vec![0u8; len];
        r[0] = report_id;
        put_i16_le(&mut r, 1, fields.gyro_bias[0]);
        put_i16_le(&mut r, 3, fields.gyro_bias[1]);
        put_i16_le(&mut r, 5, fields.gyro_bias[2]);
        if grouped_gyro {
            put_i16_le(&mut r, 7, fields.gyro_plus[0]);
            put_i16_le(&mut r, 9, fields.gyro_plus[1]);
            put_i16_le(&mut r, 11, fields.gyro_plus[2]);
            put_i16_le(&mut r, 13, fields.gyro_minus[0]);
            put_i16_le(&mut r, 15, fields.gyro_minus[1]);
            put_i16_le(&mut r, 17, fields.gyro_minus[2]);
        } else {
            put_i16_le(&mut r, 7, fields.gyro_plus[0]);
            put_i16_le(&mut r, 9, fields.gyro_minus[0]);
            put_i16_le(&mut r, 11, fields.gyro_plus[1]);
            put_i16_le(&mut r, 13, fields.gyro_minus[1]);
            put_i16_le(&mut r, 15, fields.gyro_plus[2]);
            put_i16_le(&mut r, 17, fields.gyro_minus[2]);
        }
        put_i16_le(&mut r, 19, fields.gyro_speed_plus);
        put_i16_le(&mut r, 21, fields.gyro_speed_minus);
        put_i16_le(&mut r, 23, fields.accel_plus[0]);
        put_i16_le(&mut r, 25, fields.accel_minus[0]);
        put_i16_le(&mut r, 27, fields.accel_plus[1]);
        put_i16_le(&mut r, 29, fields.accel_minus[1]);
        put_i16_le(&mut r, 31, fields.accel_plus[2]);
        put_i16_le(&mut r, 33, fields.accel_minus[2]);
        if with_bt_crc {
            sign_bt_feature(&mut r);
        }
        r
    }

    /// Realistic factory calibration with distinct per-axis biases and
    /// slightly asymmetric sensitivities across all 6 axes.
    fn sample_factory_fields() -> RawCalibrationFields {
        RawCalibrationFields {
            gyro_bias: [12, -18, 7],
            // speed_2x = 1080 deg/s.
            // Pitch denom = 18000 -> 0.06 deg/s/LSB (ratio 0.96)
            // Yaw   denom = 16200 -> 0.06667 deg/s/LSB (ratio 1.0667)
            // Roll  denom = 17280 -> 0.0625 deg/s/LSB (ratio 1.00)
            gyro_plus: [9012, 8082, 8647],
            gyro_minus: [-8988, -8118, -8633],
            gyro_speed_plus: 540,
            gyro_speed_minus: 540,
            // Accel:
            // X: range_2g = 16000, bias = +100
            // Y: range_2g = 16400, bias = -40
            // Z: range_2g = 16800, bias = +25
            accel_plus: [8100, 8160, 8425],
            accel_minus: [-7900, -8240, -8375],
        }
    }

    fn build_input_report(
        report_id: u8,
        len: usize,
        imu_offset: usize,
        gyro: [i16; 3],
        accel: [i16; 3],
    ) -> Vec<u8> {
        let mut r = vec![0u8; len];
        r[0] = report_id;
        if report_id == 0x11 {
            r[1] = 0x80;
        }
        put_i16_le(&mut r, imu_offset, gyro[0]);
        put_i16_le(&mut r, imu_offset + 2, gyro[1]);
        put_i16_le(&mut r, imu_offset + 4, gyro[2]);
        put_i16_le(&mut r, imu_offset + 6, accel[0]);
        put_i16_le(&mut r, imu_offset + 8, accel[1]);
        put_i16_le(&mut r, imu_offset + 10, accel[2]);
        r
    }

    fn assert_vec3_close(got: [f32; 3], expected: [f32; 3], eps: f32) {
        for i in 0..3 {
            assert!(
                (got[i] - expected[i]).abs() <= eps,
                "axis {i}: got {}, expected {} (diff {}, eps {})",
                got[i],
                expected[i],
                (got[i] - expected[i]).abs(),
                eps
            );
        }
    }

    #[test]
    fn parses_all_four_supported_input_report_variants_at_exact_offsets() {
        let gyro = [1234, -5678, 9012];
        let accel = [-4096, 8192, 2048];
        let expected = RawImu { gyro, accel };

        // DualSense / DualSense Edge USB 0x01: gyro 16..22, accel 22..28.
        let ds_usb = build_input_report(0x01, 64, 16, gyro, accel);
        assert_eq!(parse_raw_imu(Sony::DualSense, &ds_usb, false), Some(expected));

        // DualSense / DualSense Edge Bluetooth full 0x31: gyro 17..23, accel 23..29.
        let ds_bt = build_input_report(0x31, 78, 17, gyro, accel);
        assert_eq!(parse_raw_imu(Sony::DualSense, &ds_bt, true), Some(expected));

        // DualShock 4 USB / wireless dongle 0x01: gyro 13..19, accel 19..25.
        let ds4_usb = build_input_report(0x01, 64, 13, gyro, accel);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &ds4_usb, false), Some(expected));

        // DualShock 4 Bluetooth full 0x11: gyro 15..21, accel 21..27 (547-byte Windows buffer).
        let ds4_bt = build_input_report(0x11, 547, 15, gyro, accel);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &ds4_bt, true), Some(expected));
    }

    #[test]
    fn ds4_bt_without_hid_data_skips_motion_and_preserves_sequence() {
        let mut decoder = ImuDecoder::new(Sony::DualShock4, true, false);
        let mut report = build_input_report(0x11, 547, 15, [16, 0, 0], [0, 8192, 0]);
        assert_eq!(decoder.decode(&report).map(|s| s.sequence), Some(1));

        for flags in [0x00, 0x7f] {
            report[1] = flags;
            assert_eq!(decoder.decode(&report), None);
        }

        report[1] = 0xc0;
        assert_eq!(decoder.decode(&report).map(|s| s.sequence), Some(2));
    }

    #[test]
    fn rejects_short_bt_malformed_truncated_and_mismatched_reports_without_panicking() {
        // Short Bluetooth 0x01 reports carry no IMU on both DualSense and DualShock 4.
        let ds_bt_short_10 = [0x01u8; 10];
        let ds_bt_short_78 = [0x01u8; 78];
        assert_eq!(parse_raw_imu(Sony::DualSense, &ds_bt_short_10, true), None);
        assert_eq!(parse_raw_imu(Sony::DualSense, &ds_bt_short_78, true), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &ds_bt_short_10, true), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &ds_bt_short_78, true), None);

        // Empty reports.
        assert_eq!(parse_raw_imu(Sony::DualSense, &[], false), None);
        assert_eq!(parse_raw_imu(Sony::DualSense, &[], true), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &[], false), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &[], true), None);

        // Truncated by 1 byte below each variant's exact minimum IMU span.
        assert_eq!(parse_raw_imu(Sony::DualSense, &[0x01; 27], false), None);
        assert!(parse_raw_imu(Sony::DualSense, &[0x01; 28], false).is_some());

        assert_eq!(parse_raw_imu(Sony::DualSense, &[0x31; 28], true), None);
        assert!(parse_raw_imu(Sony::DualSense, &[0x31; 29], true).is_some());

        assert_eq!(parse_raw_imu(Sony::DualShock4, &[0x01; 24], false), None);
        assert!(parse_raw_imu(Sony::DualShock4, &[0x01; 25], false).is_some());

        let ds4_bt = build_input_report(0x11, 27, 15, [0; 3], [0; 3]);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &ds4_bt[..26], true), None);
        assert!(parse_raw_imu(Sony::DualShock4, &ds4_bt, true).is_some());

        // Wrong report IDs or swapped transport / pad types.
        assert_eq!(parse_raw_imu(Sony::DualSense, &[0x31; 78], false), None);
        assert_eq!(parse_raw_imu(Sony::DualSense, &[0x11; 78], true), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &[0x11; 78], false), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &[0x31; 78], true), None);
        assert_eq!(parse_raw_imu(Sony::DualShock4, &[0x05; 64], false), None);
    }

    #[test]
    fn parses_calibration_for_dualsense_0x05_ds4_usb_0x02_and_ds4_bt_0x05() {
        let fields = sample_factory_fields();

        // DualSense USB 0x05 (41 bytes padded to 64-byte Windows feature buffer).
        let ds_usb_feat = build_calibration_report(0x05, 64, false, false, fields);
        let ds_usb_cal = parse_calibration(Sony::DualSense, &ds_usb_feat, false, false)
            .expect("DualSense USB 0x05 calibration should parse");
        assert!(ds_usb_cal.is_hardware_calibrated());

        // DualSense BT 0x05 (41-byte report with 0xA3 CRC-32 at 37..41, inside 64-byte buffer).
        let ds_bt_feat = build_calibration_report(0x05, 64, false, true, fields);
        let ds_bt_cal = parse_calibration(Sony::DualSense, &ds_bt_feat, true, false)
            .expect("DualSense BT 0x05 calibration should parse");
        assert_eq!(ds_usb_cal, ds_bt_cal);

        // DS4 wired USB 0x02 (37 bytes, interleaved gyro order).
        let ds4_usb_feat = build_calibration_report(0x02, 37, false, false, fields);
        let ds4_usb_cal = parse_calibration(Sony::DualShock4, &ds4_usb_feat, false, false)
            .expect("DS4 USB 0x02 calibration should parse");
        assert_eq!(ds4_usb_cal, ds_usb_cal);

        // DS4 wireless dongle USB 0x02 (37 bytes, grouped gyro order).
        let ds4_dongle_feat = build_calibration_report(0x02, 37, true, false, fields);
        let ds4_dongle_cal = parse_calibration(Sony::DualShock4, &ds4_dongle_feat, false, true)
            .expect("DS4 dongle 0x02 calibration should parse");
        assert_eq!(ds4_dongle_cal, ds4_usb_cal);

        // DS4 BT 0x05 (41 bytes, grouped gyro order, 0xA3 CRC-32 at 37..41).
        let ds4_bt_feat = build_calibration_report(0x05, 41, true, true, fields);
        let ds4_bt_cal = parse_calibration(Sony::DualShock4, &ds4_bt_feat, true, false)
            .expect("DS4 BT 0x05 calibration should parse");
        assert_eq!(ds4_bt_cal, ds4_usb_cal);

        // Confirm that DS4 BT grouped ordering actually differs from USB interleaved
        // ordering: parsing DS4 BT bytes with USB interleaved layout must not
        // produce the same calibration (in fact `yaw_plus < bias` rejects it).
        let mut wrong_id_as_usb = ds4_bt_feat.clone();
        wrong_id_as_usb[0] = 0x02;
        assert_ne!(
            parse_calibration(Sony::DualShock4, &wrong_id_as_usb, false, false),
            Some(ds4_usb_cal)
        );
    }

    #[test]
    fn invalid_absent_zero_denom_and_corrupt_calibration_fall_back_to_nominal() {
        let nominal = Calibration::nominal();
        assert!(!nominal.is_hardware_calibrated());

        // Absent / empty / truncated.
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &[], false, false),
            nominal
        );
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &[0x05; 34], false, false),
            nominal
        );
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &[0x05; 40], true, false),
            nominal
        );
        assert_eq!(
            Calibration::from_feature_report(Sony::DualShock4, &[0x02; 34], false, false),
            nominal
        );
        assert_eq!(
            Calibration::from_feature_report(Sony::DualShock4, &[0x05; 40], true, false),
            nominal
        );

        // Wrong report ID.
        let valid_ds = build_calibration_report(0x05, 41, false, false, sample_factory_fields());
        let mut wrong_id = valid_ds.clone();
        wrong_id[0] = 0x09;
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &wrong_id, false, false),
            nominal
        );

        // All-zero payload (e.g. uninitialized dongle / clone pad).
        let mut all_zero_usb = vec![0u8; 41];
        all_zero_usb[0] = 0x05;
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &all_zero_usb, false, false),
            nominal
        );
        let mut all_zero_ds4 = vec![0u8; 37];
        all_zero_ds4[0] = 0x02;
        assert_eq!(
            Calibration::from_feature_report(Sony::DualShock4, &all_zero_ds4, false, false),
            nominal
        );

        // Zero gyro denominator (plus == bias && minus == bias).
        let mut zero_gyro_denom = sample_factory_fields();
        zero_gyro_denom.gyro_plus[1] = zero_gyro_denom.gyro_bias[1];
        zero_gyro_denom.gyro_minus[1] = zero_gyro_denom.gyro_bias[1];
        let r = build_calibration_report(0x05, 41, false, false, zero_gyro_denom);
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &r, false, false),
            nominal
        );

        // Zero accel denominator (plus == minus).
        let mut zero_accel_denom = sample_factory_fields();
        zero_accel_denom.accel_plus[2] = 500;
        zero_accel_denom.accel_minus[2] = 500;
        let r = build_calibration_report(0x02, 37, false, false, zero_accel_denom);
        assert_eq!(
            Calibration::from_feature_report(Sony::DualShock4, &r, false, false),
            nominal
        );

        // Out-of-range bias (> 1024) and out-of-range sensitivity (> ±50% from nominal).
        let mut bad_bias = sample_factory_fields();
        bad_bias.gyro_bias[0] = 2000;
        let r = build_calibration_report(0x05, 41, false, false, bad_bias);
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &r, false, false),
            nominal
        );

        let mut bad_scale = sample_factory_fields();
        bad_scale.gyro_speed_plus = 100;
        bad_scale.gyro_speed_minus = 100;
        let r = build_calibration_report(0x05, 41, false, false, bad_scale);
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &r, false, false),
            nominal
        );

        // Corrupt Bluetooth CRC-32 on DualSense 0x05 and DS4 BT 0x05.
        let mut corrupt_ds_bt =
            build_calibration_report(0x05, 41, false, true, sample_factory_fields());
        corrupt_ds_bt[37] ^= 0xFF;
        assert_eq!(
            Calibration::from_feature_report(Sony::DualSense, &corrupt_ds_bt, true, false),
            nominal
        );

        let mut corrupt_ds4_bt =
            build_calibration_report(0x05, 41, true, true, sample_factory_fields());
        corrupt_ds4_bt[40] ^= 0x01;
        assert_eq!(
            Calibration::from_feature_report(Sony::DualShock4, &corrupt_ds4_bt, true, false),
            nominal
        );

        // Extreme raw values under nominal calibration are always finite and match nominal units.
        let extreme = nominal.apply(
            RawImu {
                gyro: [16, -32, i16::MIN],
                accel: [0, 8192, i16::MAX],
            },
            1,
        );
        assert!(extreme.gyro_rad_s.iter().all(|v| v.is_finite()));
        assert!(extreme.accel_m_s2.iter().all(|v| v.is_finite()));
        assert!((extreme.gyro_rad_s[0] - 1.0f32.to_radians()).abs() < 1e-6);
        assert!((extreme.gyro_rad_s[1] - (-2.0f32).to_radians()).abs() < 1e-6);
        assert!((extreme.accel_m_s2[1] - STANDARD_GRAVITY).abs() < 1e-5);
    }

    #[test]
    fn equivalent_physical_motion_matches_across_usb_and_bluetooth_for_dualsense_and_ds4() {
        let fields = sample_factory_fields();

        // Physical motion:
        // - Gyro: +90 deg/s pitch (+X), -45 deg/s yaw (-Y), +30 deg/s roll (+Z)
        //   Using `sample_factory_fields`:
        //   pitch scale = 0.06 deg/s/LSB, bias = 12  -> raw = 12 + 90 / 0.06 = 1512
        //   yaw   scale = 1/15 deg/s/LSB, bias = -18 -> raw = -18 + (-45) * 15 = -693
        //   roll  scale = 0.0625 deg/s/LSB, bias = 7 -> raw = 7 + 30 * 16 = 487
        // - Accel: 0 g on X, +1.0 g on Y (resting face-up), -0.5 g on Z
        //   X: bias = +100, 1g = 8000 -> raw = 100
        //   Y: bias = -40,  1g = 8200 -> raw = 8160
        //   Z: bias = +25,  1g = 8400 -> raw = 25 - 4200 = -4175
        let raw_gyro = [1512, -693, 487];
        let raw_accel = [100, 8160, -4175];

        let expected_gyro = [
            90.0f32.to_radians(),
            (-45.0f32).to_radians(),
            30.0f32.to_radians(),
        ];
        let expected_accel = [0.0, STANDARD_GRAVITY, -0.5 * STANDARD_GRAVITY];

        // DualSense USB vs DualSense BT.
        let mut ds_usb = ImuDecoder::new(Sony::DualSense, false, false);
        assert!(ds_usb.load_calibration(&build_calibration_report(
            0x05, 64, false, false, fields
        )));
        let ds_usb_sample = ds_usb
            .decode(&build_input_report(0x01, 64, 16, raw_gyro, raw_accel))
            .unwrap();

        let mut ds_bt = ImuDecoder::new(Sony::DualSense, true, false);
        assert!(ds_bt.load_calibration(&build_calibration_report(
            0x05, 64, false, true, fields
        )));
        let ds_bt_sample = ds_bt
            .decode(&build_input_report(0x31, 78, 17, raw_gyro, raw_accel))
            .unwrap();

        assert_vec3_close(ds_usb_sample.gyro_rad_s, expected_gyro, 1e-5);
        assert_vec3_close(ds_usb_sample.accel_m_s2, expected_accel, 1e-4);
        assert_eq!(ds_usb_sample.gyro_rad_s, ds_bt_sample.gyro_rad_s);
        assert_eq!(ds_usb_sample.accel_m_s2, ds_bt_sample.accel_m_s2);

        // DualShock 4 USB vs DualShock 4 BT vs DualShock 4 wireless dongle.
        let mut ds4_usb = ImuDecoder::new(Sony::DualShock4, false, false);
        assert!(ds4_usb.load_calibration(&build_calibration_report(
            0x02, 37, false, false, fields
        )));
        let ds4_usb_sample = ds4_usb
            .decode(&build_input_report(0x01, 64, 13, raw_gyro, raw_accel))
            .unwrap();

        let mut ds4_bt = ImuDecoder::new(Sony::DualShock4, true, false);
        assert!(ds4_bt.load_calibration(&build_calibration_report(
            0x05, 41, true, true, fields
        )));
        let ds4_bt_sample = ds4_bt
            .decode(&build_input_report(0x11, 78, 15, raw_gyro, raw_accel))
            .unwrap();

        let mut ds4_dongle = ImuDecoder::new(Sony::DualShock4, false, true);
        assert!(ds4_dongle.load_calibration(&build_calibration_report(
            0x02, 37, true, false, fields
        )));
        let ds4_dongle_sample = ds4_dongle
            .decode(&build_input_report(0x01, 64, 13, raw_gyro, raw_accel))
            .unwrap();

        assert_vec3_close(ds4_usb_sample.gyro_rad_s, expected_gyro, 1e-5);
        assert_vec3_close(ds4_usb_sample.accel_m_s2, expected_accel, 1e-4);
        assert_eq!(ds4_usb_sample.gyro_rad_s, ds4_bt_sample.gyro_rad_s);
        assert_eq!(ds4_usb_sample.accel_m_s2, ds4_bt_sample.accel_m_s2);
        assert_eq!(ds4_usb_sample.gyro_rad_s, ds4_dongle_sample.gyro_rad_s);
        assert_eq!(ds4_usb_sample.accel_m_s2, ds4_dongle_sample.accel_m_s2);

        // DualSense and DualShock 4 produce identical normalized motion too.
        assert_eq!(ds_usb_sample.gyro_rad_s, ds4_usb_sample.gyro_rad_s);
        assert_eq!(ds_usb_sample.accel_m_s2, ds4_usb_sample.accel_m_s2);
    }

    #[test]
    fn usb_to_bluetooth_reconnect_resets_calibration_and_sequence_cleanly() {
        let fields_a = sample_factory_fields();
        let fields_b = RawCalibrationFields {
            gyro_bias: [-50, 40, -30],
            // Exact nominal gyro sensitivity (1/16 deg/s/LSB, speed_2x = 1080, denom = 17280).
            gyro_plus: [8590, 8680, 8610],
            gyro_minus: [-8690, -8600, -8670],
            gyro_speed_plus: 540,
            gyro_speed_minus: 540,
            accel_plus: [8192, 8192, 8192],
            accel_minus: [-8192, -8192, -8192],
        };

        // 1. Connect DualSense over USB with factory calibration A.
        let mut decoder = ImuDecoder::new(Sony::DualSense, false, false);
        assert!(decoder.load_calibration(&build_calibration_report(
            0x05, 64, false, false, fields_a
        )));
        assert!(decoder.is_hardware_calibrated());
        let usb_sample = decoder
            .decode(&build_input_report(0x01, 64, 16, [12, -18, 7], [100, 8160, 25]))
            .unwrap();
        assert_eq!(usb_sample.sequence, 1);
        assert_vec3_close(usb_sample.gyro_rad_s, [0.0, 0.0, 0.0], 1e-6);

        // 2. Disconnect and reconnect over Bluetooth WITHOUT valid calibration:
        //    must reset to nominal scales (must NOT retain USB calibration A).
        assert!(!decoder.reconnect(Sony::DualSense, true, false, None));
        assert!(!decoder.is_hardware_calibrated());
        // Old USB report 0x01 over Bluetooth is now a short BT report -> None.
        assert_eq!(
            decoder.decode(&build_input_report(0x01, 64, 16, [12, -18, 7], [100, 8160, 25])),
            None
        );
        // Full BT 0x31 report with raw gyro [16, 0, 0] reads as +1 deg/s (nominal),
        // NOT bias-shifted by old USB calibration A's bias = 12.
        let bt_nominal = decoder
            .decode(&build_input_report(0x31, 78, 17, [16, 0, 0], [0, 8192, 0]))
            .unwrap();
        assert_eq!(bt_nominal.sequence, 1);
        assert_vec3_close(bt_nominal.gyro_rad_s, [1.0f32.to_radians(), 0.0, 0.0], 1e-6);

        // 3. Reconnect over Bluetooth WITH calibration B (different biases/scales):
        //    raw gyro equal to B's bias must read 0 rad/s.
        let bt_feat_b = build_calibration_report(0x05, 41, false, true, fields_b);
        assert!(decoder.reconnect(Sony::DualSense, true, false, Some(&bt_feat_b)));
        assert!(decoder.is_hardware_calibrated());
        let bt_cal_b = decoder
            .decode(&build_input_report(
                0x31,
                78,
                17,
                [-50, 40, -30],
                [0, 8192, 0],
            ))
            .unwrap();
        assert_eq!(bt_cal_b.sequence, 1);
        assert_vec3_close(bt_cal_b.gyro_rad_s, [0.0, 0.0, 0.0], 1e-6);
        assert_vec3_close(bt_cal_b.accel_m_s2, [0.0, STANDARD_GRAVITY, 0.0], 1e-5);

        // 4. Reconnect back to USB with a corrupt calibration report:
        //    must reset cleanly to nominal instead of keeping BT calibration B.
        let corrupt_usb = vec![0x05u8; 41];
        assert!(!decoder.reconnect(Sony::DualSense, false, false, Some(&corrupt_usb)));
        assert!(!decoder.is_hardware_calibrated());
        let usb_nominal = decoder
            .decode(&build_input_report(0x01, 64, 16, [0, 16, 0], [0, 8192, 0]))
            .unwrap();
        assert_eq!(usb_nominal.sequence, 1);
        assert_vec3_close(
            usb_nominal.gyro_rad_s,
            [0.0, 1.0f32.to_radians(), 0.0],
            1e-6,
        );
    }

    #[test]
    fn calibration_payload_zero_check_ignores_report_id_and_trailing_bt_crc() {
        assert!(is_calibration_payload_zero(&[]));
        assert!(is_calibration_payload_zero(&[0x00]));
        assert!(is_calibration_payload_zero(&[0x02]));
        assert!(is_calibration_payload_zero(&[0x00; 37]));

        // Windows HidD_GetFeature leaves buffer[0] == report_id on all-zero hardware response.
        let mut ds4_usb_zero = vec![0u8; 64];
        ds4_usb_zero[0] = 0x02;
        assert!(is_calibration_payload_zero(&ds4_usb_zero));

        // Bluetooth 0x05 with all-zero calibration fields [1..35] is still zero even
        // when the trailing CRC-32 bytes [37..41] are populated.
        let mut ds4_bt_zero = vec![0u8; 41];
        ds4_bt_zero[0] = 0x05;
        sign_bt_feature(&mut ds4_bt_zero);
        assert!(ds4_bt_zero[37..41].iter().any(|&b| b != 0));
        assert!(is_calibration_payload_zero(&ds4_bt_zero));

        // Any non-zero byte inside calibration fields [1..35] marks payload non-zero.
        let mut non_zero = vec![0u8; 37];
        non_zero[0] = 0x02;
        non_zero[34] = 1;
        assert!(!is_calibration_payload_zero(&non_zero));
    }

    #[test]
    fn ds4_usb_retries_all_zero_payloads_until_valid_calibration_arrives() {
        let valid = build_calibration_report(0x02, 37, false, false, sample_factory_fields());
        let mut imu = ImuDecoder::new(Sony::DualShock4, false, false);
        let mut buf = vec![0u8; 64];
        let mut calls = Vec::new();
        let mut delays = 0usize;

        let outcome = load_ds4_calibration_with_retries(
            &mut imu,
            false,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                calls.push(id);
                out.fill(0);
                out[0] = id;
                // First 3 attempts return all-zero payload with report ID preserved;
                // attempt 4 returns valid factory calibration.
                if calls.len() == 4 {
                    out[..valid.len()].copy_from_slice(&valid);
                }
                true
            },
            || delays += 1,
        );

        assert_eq!(
            outcome,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: true,
                attempts: 4,
            }
        );
        assert_eq!(calls, [0x02, 0x02, 0x02, 0x02]);
        assert_eq!(delays, 3);
        assert!(imu.is_hardware_calibrated());
    }

    #[test]
    fn ds4_usb_retries_transient_feature_read_failure_until_valid_calibration() {
        let valid = build_calibration_report(0x02, 37, false, false, sample_factory_fields());
        let mut imu = ImuDecoder::new(Sony::DualShock4, false, false);
        let mut buf = vec![0u8; 64];
        let mut call_idx = 0usize;
        let mut delays = 0usize;

        let outcome = load_ds4_calibration_with_retries(
            &mut imu,
            false,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                call_idx += 1;
                out.fill(0);
                out[0] = id;
                if call_idx <= 2 {
                    return false;
                }
                out[..valid.len()].copy_from_slice(&valid);
                true
            },
            || delays += 1,
        );

        assert_eq!(
            outcome,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: true,
                attempts: 3,
            }
        );
        assert_eq!(delays, 2);
        assert!(imu.is_hardware_calibrated());
    }

    #[test]
    fn ds4_bluetooth_repeats_0x02_and_0x05_together_on_each_retry() {
        let valid_bt = build_calibration_report(0x05, 41, true, true, sample_factory_fields());
        let mut imu = ImuDecoder::new(Sony::DualShock4, true, false);
        let mut buf = vec![0u8; 64];
        let mut seq = Vec::new();
        let mut bt_05_reads = 0usize;
        let mut delays = 0usize;

        let outcome = load_ds4_calibration_with_retries(
            &mut imu,
            true,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                seq.push(id);
                out.fill(0);
                out[0] = id;
                if id == 0x02 {
                    return true;
                }
                bt_05_reads += 1;
                match bt_05_reads {
                    // Attempt 1: 0x05 returns all-zero payload (even with valid CRC).
                    1 => {
                        sign_bt_feature(out);
                        true
                    }
                    // Attempt 2: transient 0x05 read failure.
                    2 => false,
                    // Attempt 3: valid BT 0x05 calibration report.
                    _ => {
                        out[..valid_bt.len()].copy_from_slice(&valid_bt);
                        true
                    }
                }
            },
            || delays += 1,
        );

        assert_eq!(
            outcome,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: true,
                attempts: 3,
            }
        );
        // Both 0x02 and 0x05 must be re-issued together on every retry attempt.
        assert_eq!(seq, [0x02, 0x05, 0x02, 0x05, 0x02, 0x05]);
        assert_eq!(delays, 2);
        assert!(imu.is_hardware_calibrated());
    }

    #[test]
    fn ds4_exhausted_retries_fall_back_to_nominal_while_preserving_liveness() {
        // 1. USB: 5 all-zero 0x02 payloads -> pad answered, falls back to nominal.
        let mut imu = ImuDecoder::new(Sony::DualShock4, false, false);
        // Preload hardware calibration to verify retry exhaustion resets stale calibration.
        let prev = build_calibration_report(0x02, 37, false, false, sample_factory_fields());
        assert!(imu.load_calibration(&prev));
        assert!(imu.is_hardware_calibrated());

        let mut buf = vec![0u8; 64];
        let mut delays = 0usize;
        let usb_zero = load_ds4_calibration_with_retries(
            &mut imu,
            false,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                out.fill(0);
                out[0] = id;
                true
            },
            || delays += 1,
        );
        assert_eq!(
            usb_zero,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: false,
                attempts: DS4_CALIBRATION_MAX_ATTEMPTS,
            }
        );
        assert_eq!(delays, DS4_CALIBRATION_MAX_ATTEMPTS - 1);
        assert!(!imu.is_hardware_calibrated());

        // 2. Bluetooth: 0x02 succeeds on every attempt, 0x05 fails on all 5 ->
        //    pad stays connected (answered = true) on nominal calibration.
        let mut bt_imu = ImuDecoder::new(Sony::DualShock4, true, false);
        let mut bt_seq = Vec::new();
        let mut bt_delays = 0usize;
        let bt_fail_05 = load_ds4_calibration_with_retries(
            &mut bt_imu,
            true,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                bt_seq.push(id);
                out.fill(0);
                out[0] = id;
                id == 0x02
            },
            || bt_delays += 1,
        );
        assert_eq!(
            bt_fail_05,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: false,
                attempts: DS4_CALIBRATION_MAX_ATTEMPTS,
            }
        );
        assert_eq!(bt_seq, [0x02, 0x05, 0x02, 0x05, 0x02, 0x05, 0x02, 0x05, 0x02, 0x05]);
        assert_eq!(bt_delays, DS4_CALIBRATION_MAX_ATTEMPTS - 1);
        assert!(!bt_imu.is_hardware_calibrated());

        // 3. Unresponsive pad: all 5 attempts fail 0x02 -> answered = false.
        let mut dead_imu = ImuDecoder::new(Sony::DualShock4, false, false);
        let mut dead_delays = 0usize;
        let dead = load_ds4_calibration_with_retries(
            &mut dead_imu,
            false,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |_, _| false,
            || dead_delays += 1,
        );
        assert_eq!(
            dead,
            Ds4CalibrationOutcome {
                answered: false,
                calibrated: false,
                attempts: DS4_CALIBRATION_MAX_ATTEMPTS,
            }
        );
        assert_eq!(dead_delays, DS4_CALIBRATION_MAX_ATTEMPTS - 1);
        assert!(!dead_imu.is_hardware_calibrated());
    }

    #[test]
    fn ds4_dongle_reconnect_retries_all_zero_0x02_and_loads_dongle_layout() {
        let fields = sample_factory_fields();
        let dongle_cal = build_calibration_report(0x02, 37, true, false, fields);
        let mut imu = ImuDecoder::new(Sony::DualShock4, false, true);

        // Simulate dongle empty reset followed by newly paired pad transiently
        // returning all-zero 0x02 payloads before valid dongle-layout calibration.
        imu.reset_calibration();
        let mut buf = vec![0u8; 64];
        let mut attempts_seen = 0usize;
        let mut delays = 0usize;

        let outcome = load_ds4_calibration_with_retries(
            &mut imu,
            false,
            &mut buf,
            DS4_CALIBRATION_MAX_ATTEMPTS,
            |id, out| {
                assert_eq!(id, 0x02);
                attempts_seen += 1;
                out.fill(0);
                out[0] = id;
                if attempts_seen >= 3 {
                    out[..dongle_cal.len()].copy_from_slice(&dongle_cal);
                }
                true
            },
            || delays += 1,
        );

        assert_eq!(
            outcome,
            Ds4CalibrationOutcome {
                answered: true,
                calibrated: true,
                attempts: 3,
            }
        );
        assert_eq!(delays, 2);
        assert!(imu.is_hardware_calibrated());

        // Verify decoded sample uses the freshly loaded dongle calibration (bias = [12, -18, 7]).
        let sample = imu
            .decode(&build_input_report(0x01, 64, 13, [12, -18, 7], [100, 8160, 25]))
            .unwrap();
        assert_vec3_close(sample.gyro_rad_s, [0.0, 0.0, 0.0], 1e-6);
        assert_vec3_close(sample.accel_m_s2, [0.0, STANDARD_GRAVITY, 0.0], 1e-4);
    }
}
