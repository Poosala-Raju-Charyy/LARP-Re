//! Deterministic zero-allocation proof and reproducible synthetic A/B parser
//! throughput benchmark for native PlayStation HID IMU decoding across all four
//! supported report variants:
//!
//! 1. DualShock 4 USB (`0x01`)
//! 2. DualShock 4 Bluetooth (`0x11`)
//! 3. DualSense USB (`0x01`)
//! 4. DualSense Bluetooth (`0x31`)
//!
//! Run the zero-allocation verification test (also runs in `cargo test --workspace`):
//! ```pwsh
//! cargo test -p larp-hle --test playstation_imu_perf
//! ```
//!
//! Run the reproducible `--release` A/B throughput + allocation benchmark:
//! ```pwsh
//! cargo test --release -p larp-hle --test playstation_imu_perf -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

use larp_hle::modules::gameinput::playstation_imu_bench::{Harness, Variant};

struct CountingAlloc;

thread_local! {
    // Each libtest thread owns its measurement. None disables counting.
    static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

fn record_allocation(size: usize) {
    if let Some((count, bytes)) = ALLOCATIONS.get() {
        ALLOCATIONS.set(Some((count.saturating_add(1), bytes.saturating_add(size))));
    }
}

// SAFETY: System handles every memory operation. The const, destructor-free
// TLS counter cannot allocate recursively or panic on arithmetic overflow.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        // SAFETY: the caller supplies a valid nonzero layout, forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        // SAFETY: the caller supplies a valid nonzero layout, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_allocation(new_size);
        // SAFETY: System owns the allocation and the caller guarantees a valid resize.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: System allocated ptr and the caller supplies its original layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocations<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    struct Reset(Option<(usize, usize)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            ALLOCATIONS.set(self.0);
        }
    }

    let _reset = Reset(ALLOCATIONS.replace(Some((0, 0))));
    let out = f();
    let (count, bytes) = ALLOCATIONS
        .get()
        .expect("measurement active until Reset drops");
    (out, count, bytes)
}

fn put_i16_le(buf: &mut [u8], offset: usize, value: i16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

/// Builds a valid factory calibration feature report for `variant`.
fn calibration_fixture(variant: Variant) -> [u8; 64] {
    let mut r = [0u8; 64];
    let (report_id, grouped_gyro, sign_bt_crc) = match variant {
        Variant::DualShock4Usb => (0x02u8, false, false),
        Variant::DualShock4Bluetooth => (0x05u8, true, true),
        Variant::DualSenseUsb => (0x05u8, false, false),
        Variant::DualSenseBluetooth => (0x05u8, false, true),
    };
    r[0] = report_id;
    // Biases: [12, -18, 7]
    put_i16_le(&mut r, 1, 12);
    put_i16_le(&mut r, 3, -18);
    put_i16_le(&mut r, 5, 7);
    // Plus / minus gyro calibration bounds.
    if grouped_gyro {
        put_i16_le(&mut r, 7, 9012);
        put_i16_le(&mut r, 9, 8082);
        put_i16_le(&mut r, 11, 8647);
        put_i16_le(&mut r, 13, -8988);
        put_i16_le(&mut r, 15, -8118);
        put_i16_le(&mut r, 17, -8633);
    } else {
        put_i16_le(&mut r, 7, 9012);
        put_i16_le(&mut r, 9, -8988);
        put_i16_le(&mut r, 11, 8082);
        put_i16_le(&mut r, 13, -8118);
        put_i16_le(&mut r, 15, 8647);
        put_i16_le(&mut r, 17, -8633);
    }
    // Speed plus / minus = 540 / 540 deg/s.
    put_i16_le(&mut r, 19, 540);
    put_i16_le(&mut r, 21, 540);
    // Accel plus / minus.
    put_i16_le(&mut r, 23, 8100);
    put_i16_le(&mut r, 25, -7900);
    put_i16_le(&mut r, 27, 8160);
    put_i16_le(&mut r, 29, -8240);
    put_i16_le(&mut r, 31, 8425);
    put_i16_le(&mut r, 33, -8375);

    if sign_bt_crc {
        let crc = Harness::sony_crc32(0xA3, &r[..37]);
        r[37..41].copy_from_slice(&crc.to_le_bytes());
    }
    r
}

const RING_LEN: usize = 64;
const MAX_REPORT_LEN: usize = 78;

/// Pre-built stack ring of synthetic reports with varying sticks, triggers,
/// buttons, and 6-axis IMU readings so the compiler cannot constant-fold input
/// payloads during tight loops.
struct ReportRing {
    reports: [[u8; MAX_REPORT_LEN]; RING_LEN],
    len: usize,
}

impl ReportRing {
    fn for_variant(variant: Variant) -> Self {
        let (report_id, len, sticks, triggers, buttons, imu) = match variant {
            Variant::DualShock4Usb => (0x01u8, 64usize, 1usize, 8usize, 5usize, 13usize),
            Variant::DualShock4Bluetooth => (0x11u8, 78usize, 3usize, 10usize, 7usize, 15usize),
            Variant::DualSenseUsb => (0x01u8, 64usize, 1usize, 5usize, 8usize, 16usize),
            Variant::DualSenseBluetooth => (0x31u8, 78usize, 2usize, 6usize, 9usize, 17usize),
        };
        let mut reports = [[0u8; MAX_REPORT_LEN]; RING_LEN];
        for (i, r) in reports.iter_mut().enumerate() {
            let n = i as i16;
            r[0] = report_id;
            if report_id == 0x11 {
                r[1] = 0x80;
            }
            r[sticks] = (i.wrapping_mul(7) & 0xFF) as u8;
            r[sticks + 1] = (255usize.wrapping_sub(i.wrapping_mul(5)) & 0xFF) as u8;
            r[sticks + 2] = (128usize.wrapping_add(i.wrapping_mul(3)) & 0xFF) as u8;
            r[sticks + 3] = (128usize.wrapping_sub(i.wrapping_mul(11)) & 0xFF) as u8;
            r[triggers] = (i.wrapping_mul(4) & 0xFF) as u8;
            r[triggers + 1] = (255usize.wrapping_sub(i.wrapping_mul(4)) & 0xFF) as u8;
            r[buttons] = ((i % 9) as u8) | if i & 1 != 0 { 0x20 } else { 0x10 };
            r[buttons + 1] = if i & 2 != 0 { 0x03 } else { 0x00 };
            r[buttons + 2] = if i & 4 != 0 { 0x02 } else { 0x00 };
            put_i16_le(r, imu, 1500i16.wrapping_add(n.wrapping_mul(17)));
            put_i16_le(r, imu + 2, (-700i16).wrapping_sub(n.wrapping_mul(13)));
            put_i16_le(r, imu + 4, 480i16.wrapping_add(n.wrapping_mul(9)));
            put_i16_le(r, imu + 6, 100i16.wrapping_add(n.wrapping_mul(5)));
            put_i16_le(r, imu + 8, 8160i16.wrapping_sub(n.wrapping_mul(3)));
            put_i16_le(r, imu + 10, (-4175i16).wrapping_add(n.wrapping_mul(7)));
        }
        Self { reports, len }
    }

    #[inline]
    fn get(&self, index: usize) -> &[u8] {
        &self.reports[index & (RING_LEN - 1)][..self.len]
    }
}

#[test]
fn another_threads_measurement_cannot_reset_the_current_probe() {
    const PROBE_BYTES: usize = 64 * 1024;
    let (worker, count, bytes) = measure_allocations(|| {
        let probe = black_box(Vec::<u8>::with_capacity(PROBE_BYTES));
        let worker = std::thread::spawn(|| measure_allocations(|| ())).join();
        black_box(probe);
        worker
    });
    assert_eq!(worker.expect("measurement thread panicked"), ((), 0, 0));
    assert!(
        count >= 1 && bytes >= PROBE_BYTES,
        "count={count}, bytes={bytes}"
    );
}

#[test]
fn zero_allocations_per_report_across_all_four_variants() {
    // Self-check: verify `CountingAlloc` catches a real heap allocation so the
    // zero-allocation assertions below cannot silently pass on an inactive hook.
    let (_, probe_count, probe_bytes) = measure_allocations(|| {
        let v = black_box(Vec::<u8>::with_capacity(64));
        black_box(v.capacity())
    });
    assert!(
        probe_count >= 1 && probe_bytes >= 64,
        "CountingAlloc self-check failed: count={probe_count}, bytes={probe_bytes}"
    );

    const ITERS_PER_VARIANT: usize = 10_000;

    for variant in Variant::ALL {
        let cal = calibration_fixture(variant);
        let mut harness = Harness::new(variant, &cal);
        let ring = ReportRing::for_variant(variant);

        // Baseline (A): pad-only parsing -> 0 allocs / 0 bytes.
        let (pad_ok, pad_allocs, pad_bytes) = measure_allocations(|| {
            let mut ok = 0usize;
            for i in 0..ITERS_PER_VARIANT {
                if black_box(harness.parse_pad_only(black_box(ring.get(i)))).is_some() {
                    ok += 1;
                }
            }
            ok
        });
        assert_eq!(pad_ok, ITERS_PER_VARIANT, "{}: pad-only parse count", variant.label());
        assert_eq!(
            (pad_allocs, pad_bytes),
            (0, 0),
            "{}: baseline parse_pad_only allocated ({pad_allocs} allocs, {pad_bytes} bytes)",
            variant.label()
        );

        // IMU-only decoding -> 0 allocs / 0 bytes.
        let (imu_ok, imu_allocs, imu_bytes) = measure_allocations(|| {
            let mut ok = 0usize;
            for i in 0..ITERS_PER_VARIANT {
                if let Some(sample) = black_box(harness.decode_imu_only(black_box(ring.get(i)))) {
                    assert!(sample.gyro_rad_s.iter().all(|v| v.is_finite()));
                    assert!(sample.accel_m_s2.iter().all(|v| v.is_finite()));
                    ok += 1;
                }
            }
            ok
        });
        assert_eq!(imu_ok, ITERS_PER_VARIANT, "{}: imu-only decode count", variant.label());
        assert_eq!(
            (imu_allocs, imu_bytes),
            (0, 0),
            "{}: decode_imu_only allocated ({imu_allocs} allocs, {imu_bytes} bytes)",
            variant.label()
        );

        // With IMU (B): combined pad + IMU decoding -> 0 allocs / 0 bytes.
        let (both_ok, both_allocs, both_bytes) = measure_allocations(|| {
            let mut ok = 0usize;
            for i in 0..ITERS_PER_VARIANT {
                if let Some((_, Some(_))) =
                    black_box(harness.parse_pad_and_imu(black_box(ring.get(i))))
                {
                    ok += 1;
                }
            }
            ok
        });
        assert_eq!(both_ok, ITERS_PER_VARIANT, "{}: pad+imu decode count", variant.label());
        assert_eq!(
            (both_allocs, both_bytes),
            (0, 0),
            "{}: parse_pad_and_imu allocated ({both_allocs} allocs, {both_bytes} bytes)",
            variant.label()
        );
    }

    // Also verify short BT 0x01 and truncated reports allocate 0 bytes.
    let short_bt = [0x01u8; 78];
    let truncated = [0x31u8; 10];
    for variant in [Variant::DualShock4Bluetooth, Variant::DualSenseBluetooth] {
        let cal = calibration_fixture(variant);
        let mut harness = Harness::new(variant, &cal);
        let (_, allocs, bytes) = measure_allocations(|| {
            for _ in 0..1_000 {
                assert!(black_box(harness.decode_imu_only(black_box(&short_bt))).is_none());
                assert!(black_box(harness.decode_imu_only(black_box(&truncated))).is_none());
            }
        });
        assert_eq!(
            (allocs, bytes),
            (0, 0),
            "{}: short/truncated BT handling allocated",
            variant.label()
        );
    }
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

#[test]
#[ignore = "benchmark: cargo test --release -p larp-hle --test playstation_imu_perf -- --ignored --nocapture"]
fn bench_playstation_imu_throughput_ab() {
    const WARMUP: usize = 50_000;
    const ITERS: usize = 1_000_000;
    const REPEATS: usize = 5;

    eprintln!(
        "\nSynthetic A/B PlayStation HID parser throughput ({ITERS} reports/pass, median of {REPEATS} passes):"
    );
    eprintln!(
        "{:<22} {:>14} {:>14} {:>12} {:>14} {:>12} {:>14}",
        "variant",
        "A pad (ns/rep)",
        "B pad+IMU (ns)",
        "B-A (ns)",
        "IMU-only (ns)",
        "B (M rep/s)",
        "allocs/rep"
    );
    eprintln!("{}", "-".repeat(108));

    for variant in Variant::ALL {
        let cal = calibration_fixture(variant);
        let mut harness = Harness::new(variant, &cal);
        let ring = ReportRing::for_variant(variant);

        for i in 0..WARMUP {
            black_box(harness.parse_pad_only(black_box(ring.get(i))));
            black_box(harness.decode_imu_only(black_box(ring.get(i))));
            black_box(harness.parse_pad_and_imu(black_box(ring.get(i))));
        }

        let mut a_ns = [0.0f64; REPEATS];
        let mut b_ns = [0.0f64; REPEATS];
        let mut imu_ns = [0.0f64; REPEATS];
        let mut total_allocs = 0usize;
        let mut total_bytes = 0usize;

        for r in 0..REPEATS {
            let (elapsed_a, allocs_a, bytes_a) = measure_allocations(|| {
                let start = Instant::now();
                for i in 0..ITERS {
                    black_box(harness.parse_pad_only(black_box(ring.get(i))));
                }
                start.elapsed()
            });
            a_ns[r] = elapsed_a.as_secs_f64() * 1e9 / ITERS as f64;
            total_allocs += allocs_a;
            total_bytes += bytes_a;

            let (elapsed_b, allocs_b, bytes_b) = measure_allocations(|| {
                let start = Instant::now();
                for i in 0..ITERS {
                    black_box(harness.parse_pad_and_imu(black_box(ring.get(i))));
                }
                start.elapsed()
            });
            b_ns[r] = elapsed_b.as_secs_f64() * 1e9 / ITERS as f64;
            total_allocs += allocs_b;
            total_bytes += bytes_b;

            let (elapsed_imu, allocs_imu, bytes_imu) = measure_allocations(|| {
                let start = Instant::now();
                for i in 0..ITERS {
                    black_box(harness.decode_imu_only(black_box(ring.get(i))));
                }
                start.elapsed()
            });
            imu_ns[r] = elapsed_imu.as_secs_f64() * 1e9 / ITERS as f64;
            total_allocs += allocs_imu;
            total_bytes += bytes_imu;
        }

        assert_eq!(
            (total_allocs, total_bytes),
            (0, 0),
            "{}: non-zero allocations during benchmark ({total_allocs} allocs, {total_bytes} bytes)",
            variant.label()
        );

        let a_med = median(&mut a_ns);
        let b_med = median(&mut b_ns);
        let imu_med = median(&mut imu_ns);
        let delta = b_med - a_med;
        let b_mreps = 1000.0 / b_med;
        let imu_mreps = 1000.0 / imu_med;

        eprintln!(
            "{:<22} {:>14.2} {:>14.2} {:>+12.2} {:>14.2} {:>12.2} {:>14}",
            variant.label(),
            a_med,
            b_med,
            delta,
            imu_med,
            b_mreps,
            format!("{total_allocs} ({total_bytes} B)"),
        );
        eprintln!(
            "  -> {} throughput: A={:.2} M rep/s | B={:.2} M rep/s | IMU-only={:.2} M rep/s",
            variant.label(),
            1000.0 / a_med,
            b_mreps,
            imu_mreps,
        );
    }
}
