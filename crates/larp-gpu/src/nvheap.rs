//! NVIDIA's shader heap for this executable, as the app read it from the
//! driver profile at the start, kept for the device-removal report: with the
//! heap at the driver's 512 MiB a removal minutes into play is the known one
//! (#2925), and the report is where a reader looks for the cause.

use std::sync::OnceLock;

/// The heap in MiB as read at the start (`None` inside: the profile sets
/// none, the driver's 512 MiB). Not set: nobody read it (no NVIDIA driver).
static HEAP: OnceLock<Option<u32>> = OnceLock::new();

/// The size from which the heap is not the suspect.
const ROOMY_MB: u32 = 1024;

/// The card memory, MiB, from which the larger heap is advised (as the
/// first-start advice has it).
const LARGE_CARD_MB: u64 = 11000;

/// Told once by the app when it has read the driver profile.
pub fn shader_heap_is(mb: Option<u32>) {
    let _ = HEAP.set(mb);
}

/// The line for a device removal: none when the heap was not read or is at
/// least [`ROOMY_MB`]; else what it is and the size to set for a card with
/// `card_mb` of memory.
fn note(heap: Option<Option<u32>>, card_mb: u64) -> Option<String> {
    let mb = heap?;
    if mb.is_some_and(|mb| mb >= ROOMY_MB) {
        return None;
    }
    let is = mb.map_or_else(|| "the driver's default 512 MiB".to_owned(), |mb| format!("{mb} MiB"));
    let advised = if card_mb < LARGE_CARD_MB { 1024 } else { 2048 };
    Some(format!(
        "device removal with NVIDIA's shader heap at {is}: a known cause of 0x887A0005 minutes \
         into play; `larp nv-profile --mb {advised}` as Administrator raises it (takes effect at \
         the next start)"
    ))
}

/// Called once when the host device is found removed, with the card's
/// memory in bytes: says [`note`] in the log, if there is one.
pub(crate) fn note_removal(card_bytes: u64) {
    if let Some(line) = note(HEAP.get().copied(), card_bytes >> 20) {
        tracing::error!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heap_nobody_read_says_nothing() {
        assert_eq!(note(None, 8192), None);
    }

    #[test]
    fn a_roomy_heap_says_nothing() {
        assert_eq!(note(Some(Some(1024)), 8192), None);
        assert_eq!(note(Some(Some(2048)), 24576), None);
    }

    #[test]
    fn the_default_heap_is_named_with_the_size_for_the_card() {
        let small = note(Some(None), 8192).unwrap();
        assert!(small.contains("default 512 MiB") && small.contains("--mb 1024"), "{small}");
        let large = note(Some(None), 24576).unwrap();
        assert!(large.contains("--mb 2048"), "{large}");
    }

    #[test]
    fn a_heap_set_too_small_is_named_by_its_size() {
        let line = note(Some(Some(768)), 12288).unwrap();
        assert!(line.contains("at 768 MiB") && line.contains("--mb 2048"), "{line}");
    }
}
