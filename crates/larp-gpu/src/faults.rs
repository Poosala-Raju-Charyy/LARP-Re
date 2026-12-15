//! Diagnostics-only fault injection (`LARP_FAULT`).
//!
//! A fault is armed by `LARP_FAULT=<kind>[@<target>]` in a `diagnostics`
//! build. Unset or empty: nothing is injected. An unknown kind, or a target
//! the kind has no hook for, is inert too — with one warning from [`spec`] —
//! so a typo'd target cannot look like a successful run with no fault. The
//! fault fires at the next matching hook and every hook is inert afterwards,
//! so a run produces **exactly one** `larp-fault:` line.
//!
//! The kinds, their hooks, targets, and the code each reports are listed in
//! `docs/diagnostics-faults.md`; the codes here are that document's contract.
//! Terminal faults report the line and end the process with the fault's code
//! ([`crate::host::fault_exit`]); recoverable faults report the line and make
//! the existing failure path take over (an `E_OUTOFMEMORY`, a damaged blob,
//! a refused descriptor run), with no further work of that operation.
//!
//! A target matches case-insensitively and only when the spec names one;
//! `@*` is the same as no target. Each kind's targets are its
//! [`Kind::targets`] list — the stable hook names (`submit`, `land`,
//! `relay`, `readback`, `heap`, `resource`, `host-heap`, `dynamic`, and a
//! blob's `compute`/`graphics`/`mesh`); any other target is rejected.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The variable that arms a fault.
pub const ENV: &str = "LARP_FAULT";
/// Every report line starts with this; nothing else in the log does.
pub const PREFIX: &str = "larp-fault: ";

/// One injectable failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The next checked submission or relay landing reports the host device
    /// removed. Terminal.
    DeviceRemoval,
    /// The next matching allocation fails with `E_OUTOFMEMORY` (or, for a
    /// host heap, falls back to committed buffers). Recoverable.
    AllocationOom,
    /// The next matching warm pipeline blob is treated as damaged, so the
    /// existing validation path compiles the pipeline without it. Recoverable.
    CorruptWarmBlob,
    /// The next matching wait for the card ends at the wait instead of
    /// hanging it. Terminal.
    FenceHang,
    /// The next dynamic descriptor run is refused as if the heap were full.
    /// Recoverable.
    DescriptorExhaustion,
}

impl Kind {
    /// Every kind, for tests and the documentation check.
    pub const ALL: [Kind; 5] = [
        Kind::DeviceRemoval,
        Kind::AllocationOom,
        Kind::CorruptWarmBlob,
        Kind::FenceHang,
        Kind::DescriptorExhaustion,
    ];

    /// The name `LARP_FAULT` takes.
    pub fn name(self) -> &'static str {
        match self {
            Kind::DeviceRemoval => "device-removal",
            Kind::AllocationOom => "alloc-oom",
            Kind::CorruptWarmBlob => "corrupt-warm-blob",
            Kind::FenceHang => "fence-hang",
            Kind::DescriptorExhaustion => "descriptor-exhaustion",
        }
    }

    /// The documented code: the process exit code of a terminal fault, and
    /// the stable diagnostic code printed for every fault.
    pub fn code(self) -> i32 {
        match self {
            Kind::DeviceRemoval => 70,
            Kind::AllocationOom => 71,
            Kind::CorruptWarmBlob => 72,
            Kind::FenceHang => 73,
            Kind::DescriptorExhaustion => 74,
        }
    }

    /// The stable target names a fault of this kind can be armed at: the
    /// finite set in `docs/diagnostics-faults.md`. No target (or `@*`) means
    /// every target listed here; any other target can never fire, so
    /// [`Spec::parse`] rejects it.
    pub fn targets(self) -> &'static [&'static str] {
        match self {
            Kind::DeviceRemoval => &["submit", "land"],
            Kind::AllocationOom => &["heap", "resource", "host-heap"],
            Kind::CorruptWarmBlob => &["compute", "graphics", "mesh"],
            Kind::FenceHang => &["submit", "relay", "readback"],
            Kind::DescriptorExhaustion => &["dynamic"],
        }
    }

    /// The kind named `name` (case-insensitively, `_` as `-`).
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// A parsed `LARP_FAULT` value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    kind: Kind,
    /// `None`: every target.
    target: Option<String>,
}

impl Spec {
    /// Parses `<kind>[@<target>]`; `None` when empty, not a known kind, or
    /// naming a target the kind has no hook for ([`Kind::targets`]). The
    /// last case is rejected rather than accepted inertly, so [`spec`]
    /// warns about it like any other unknown value.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (kind, target) = match raw.split_once('@') {
            Some((kind, target)) => (kind, Some(target.trim())),
            None => (raw, None),
        };
        let kind = Kind::parse(kind)?;
        let target = target
            .filter(|target| !target.is_empty() && *target != "*")
            .map(str::to_ascii_lowercase);
        if target
            .as_deref()
            .is_some_and(|target| !kind.targets().contains(&target))
        {
            return None;
        }
        Some(Self { kind, target })
    }

    #[cfg(test)]
    pub fn kind(&self) -> Kind {
        self.kind
    }

    #[cfg(test)]
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// Whether this spec arms `kind` at the hook named `target`.
    pub fn matches(&self, kind: Kind, target: &str) -> bool {
        self.kind == kind && self.target.as_deref().is_none_or(|wanted| wanted.eq_ignore_ascii_case(target.trim()))
    }
}

/// A fault that has fired: what to report and the code it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fired {
    kind: Kind,
    target: String,
    detail: String,
}

impl Fired {
    fn new(kind: Kind, target: &str, detail: String) -> Self {
        // The contract is one line: no value may break it.
        let clean = |text: &str| text.replace(['\r', '\n'], " ");
        Self { kind, target: clean(target), detail: clean(&detail) }
    }

    #[cfg(test)]
    pub fn kind(&self) -> Kind {
        self.kind
    }

    #[cfg(test)]
    pub fn target(&self) -> &str {
        &self.target
    }

    /// The documented code: the exit code of a terminal fault, and the
    /// stable code every report line names.
    pub fn code(&self) -> i32 {
        self.kind.code()
    }

    /// The one report line, without a line ending.
    pub fn line(&self) -> String {
        format!("{PREFIX}{} (code {}, target {}): {}", self.kind.name(), self.code(), self.target, self.detail)
    }
}

static SPEC: OnceLock<Option<Spec>> = OnceLock::new();
/// A fault fires once per run: the one line and the one failure.
static FIRED: AtomicBool = AtomicBool::new(false);

/// The armed spec, read from `LARP_FAULT` once. `None` when unset, empty,
/// an unknown kind, or a target the kind has no hook for; a non-empty
/// unknown value warns once here.
pub fn spec() -> Option<&'static Spec> {
    SPEC.get_or_init(|| match std::env::var(ENV) {
        Ok(raw) => {
            let spec = Spec::parse(&raw);
            if spec.is_none() && !raw.trim().is_empty() {
                tracing::warn!(value = %raw, "LARP_FAULT: not a known fault or target, nothing is injected");
            }
            spec
        }
        Err(_) => None,
    })
    .as_ref()
}

/// Fires the armed fault for `kind` at `target`, if it is this one and has
/// not fired yet. `detail` is built only when the fault fires, so an
/// unarmed run does no work for it.
pub fn hit(kind: Kind, target: &str, detail: impl FnOnce() -> String) -> Option<Fired> {
    let (kind, target) = decided(kind, target)?;
    Some(Fired::new(kind, &target, detail()))
}

/// Writes the fault's one report line. Call once per [`Fired`].
///
/// Straight to stderr (the launcher's log), not through the tracing filter:
/// a fault report must never be filtered out, and nothing may come before
/// its prefix on the line.
pub fn report(fired: &Fired) {
    eprintln!("{}", fired.line());
}

/// Fires the armed fault for `kind` at `target` and writes its one report
/// line, if it is this one and has not fired yet. Returns whether it fired.
/// `detail` is built only when the fault fires.
pub fn trip(kind: Kind, target: &str, detail: impl FnOnce() -> String) -> bool {
    match hit(kind, target, detail) {
        Some(fired) => {
            report(&fired);
            true
        }
        None => false,
    }
}

/// Decides and consumes the fault, without building the detail.
fn decided(kind: Kind, target: &str) -> Option<(Kind, String)> {
    #[cfg(test)]
    if let Some(decision) = test_decide(kind, target) {
        return decision;
    }
    let spec = spec()?;
    if !spec.matches(kind, target) {
        return None;
    }
    if FIRED.swap(true, Ordering::SeqCst) {
        return None;
    }
    Some((kind, target.to_owned()))
}

#[cfg(test)]
thread_local! {
    /// Tests run in parallel: a test arms its fault here instead of in the
    /// process environment. `None` outside a test override; `Some(None)` is
    /// an explicitly inert override (used to prove unset is inert).
    static TEST: std::cell::RefCell<Option<Option<(Spec, bool)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_decide(kind: Kind, target: &str) -> Option<Option<(Kind, String)>> {
    TEST.with(|cell| {
        let mut cell = cell.borrow_mut();
        let override_ = cell.as_mut()?;
        let Some((spec, fired)) = override_ else {
            return Some(None);
        };
        if *fired || !spec.matches(kind, target) {
            return Some(None);
        }
        *fired = true;
        Some(Some((kind, target.to_owned())))
    })
}

/// A test's armed fault, cleared when dropped.
#[cfg(test)]
pub(crate) struct TestSpec;

#[cfg(test)]
impl Drop for TestSpec {
    fn drop(&mut self) {
        TEST.with(|cell| *cell.borrow_mut() = None);
    }
}

/// Arms `raw` on this test thread (`None`: explicitly inert).
#[cfg(test)]
pub(crate) fn test_spec(raw: Option<&str>) -> TestSpec {
    let spec = raw.map(|raw| Spec::parse(raw).expect("a test fault spec parses"));
    TEST.with(|cell| *cell.borrow_mut() = Some(spec.map(|spec| (spec, false))));
    TestSpec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_parses_and_has_a_unique_documented_code() {
        let mut codes = Kind::ALL.map(Kind::code);
        codes.sort_unstable();
        assert_eq!(codes, [70, 71, 72, 73, 74]);
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.name()), Some(kind));
            assert_eq!(Kind::parse(&kind.name().to_ascii_uppercase()), Some(kind));
            let spec = Spec::parse(kind.name()).unwrap();
            assert_eq!((spec.kind(), spec.target()), (kind, None));
        }
        assert_eq!(Kind::parse("alloc_oom"), Some(Kind::AllocationOom));
        assert_eq!(Kind::parse("nope"), None);
        assert_eq!(Spec::parse(""), None);
        assert_eq!(Spec::parse("  "), None);
        assert_eq!(Spec::parse("nope@submit"), None);
    }

    #[test]
    fn targets_match_exactly_or_any() {
        let all = Spec::parse("device-removal").unwrap();
        assert!(all.matches(Kind::DeviceRemoval, "submit"));
        assert!(all.matches(Kind::DeviceRemoval, "land"));
        assert!(!all.matches(Kind::FenceHang, "submit"));

        let star = Spec::parse("device-removal@*").unwrap();
        assert_eq!(star.target(), None);
        assert!(star.matches(Kind::DeviceRemoval, "submit"));

        let one = Spec::parse("device-removal@SUBMIT").unwrap();
        assert_eq!(one.target(), Some("submit"));
        assert!(one.matches(Kind::DeviceRemoval, "submit"));
        assert!(!one.matches(Kind::DeviceRemoval, "land"));

        // Whitespace around the target is not part of it.
        assert!(Spec::parse("fence-hang@ submit ").unwrap().matches(Kind::FenceHang, "submit"));
    }

    #[test]
    fn targets_are_validated_against_the_kind() {
        // A typo'd target can never match a hook: reject it (so `spec()`
        // warns) instead of silently accepting a spec that cannot fire.
        assert_eq!(Spec::parse("alloc-oom@host-hepa"), None);
        for kind in Kind::ALL {
            for target in kind.targets() {
                let spec = Spec::parse(&format!("{}@{target}", kind.name())).unwrap();
                assert_eq!(spec.target(), Some(*target), "{}", kind.name());
                assert!(spec.matches(kind, target), "{}", kind.name());
            }
            // A target with no hook for this kind — including another
            // kind's target, where the two do not share one — is unknown.
            for other in Kind::ALL {
                for foreign in other.targets() {
                    if !kind.targets().contains(foreign) {
                        assert_eq!(
                            Spec::parse(&format!("{}@{foreign}", kind.name())),
                            None,
                            "{}@{foreign}",
                            kind.name()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_report_is_exactly_one_line_and_names_the_code() {
        for kind in Kind::ALL {
            let fired = Fired::new(kind, "sub\nmit", "a\r\ndetail".to_owned());
            let line = fired.line();
            assert_eq!(line.lines().count(), 1, "{line:?}");
            assert!(!line.contains('\n') && !line.contains('\r'), "{line:?}");
            assert!(line.starts_with(PREFIX), "{line:?}");
            assert!(line.contains(kind.name()), "{line:?}");
            assert!(line.contains(&format!("code {}", kind.code())), "{line:?}");
            assert!(line.contains("target sub mit"), "{line:?}");
            assert!(line.ends_with("a  detail"), "{line:?}");
            assert_eq!(fired.code(), kind.code());
        }
    }

    #[test]
    fn unset_is_inert_and_builds_no_detail() {
        let _spec = test_spec(None);
        static DETAILS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        DETAILS.store(0, Ordering::SeqCst);
        assert!(hit(Kind::DeviceRemoval, "submit", || {
            DETAILS.fetch_add(1, Ordering::SeqCst);
            "detail".to_owned()
        })
        .is_none());
        assert_eq!(DETAILS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn armed_fault_fires_once_and_never_runs_what_follows() {
        let _spec = test_spec(Some("fence-hang@submit"));
        let mut host_work = 0;
        match hit(Kind::FenceHang, "submit", || "the card".to_owned()) {
            Some(fired) => {
                assert_eq!(fired.kind(), Kind::FenceHang);
                assert_eq!(fired.target(), "submit");
                assert_eq!(fired.code(), 73);
                assert_eq!(fired.line().lines().count(), 1);
            }
            None => host_work += 1,
        }
        assert_eq!(host_work, 0, "the wait must not run after the fault");
        // Exactly one: the hook is inert afterwards.
        assert!(hit(Kind::FenceHang, "submit", || "again".to_owned()).is_none());
        // Other kinds and targets were never armed.
        assert!(hit(Kind::FenceHang, "relay", || "again".to_owned()).is_none());
        assert!(hit(Kind::DeviceRemoval, "submit", || "again".to_owned()).is_none());
    }

    /// The descriptor hook is the one recoverable fault whose real call site
    /// can be reached without a device: it must refuse once, then let the
    /// heap take slots again.
    #[test]
    fn descriptor_exhaustion_refuses_the_real_hook_once() {
        let _spec = test_spec(Some("descriptor-exhaustion@dynamic"));
        assert!(crate::descriptor::host::fault_refuses(3));
        assert!(!crate::descriptor::host::fault_refuses(3));
    }

    /// Every kind fires at its documented hook and carries its documented
    /// code, with one line.
    #[test]
    fn every_kind_fires_at_its_documented_hook() {
        let hooks = [
            (Kind::DeviceRemoval, "submit"),
            (Kind::AllocationOom, "heap"),
            (Kind::CorruptWarmBlob, "graphics"),
            (Kind::FenceHang, "submit"),
            (Kind::DescriptorExhaustion, "dynamic"),
        ];
        for (kind, target) in hooks {
            let raw = format!("{}@{target}", kind.name());
            let _spec = test_spec(Some(&raw));
            let fired = hit(kind, target, || "detail".to_owned()).expect("the armed kind fires");
            assert_eq!(fired.code(), kind.code(), "{}", kind.name());
            assert_eq!(fired.target(), target);
            assert_eq!(fired.line().lines().count(), 1);
            assert!(hit(kind, target, || "again".to_owned()).is_none());
        }
    }

    #[test]
    fn a_targeted_fault_leaves_other_targets_inert() {
        let _spec = test_spec(Some("alloc-oom@heap"));
        assert!(hit(Kind::AllocationOom, "resource", || "x".to_owned()).is_none());
        assert!(hit(Kind::AllocationOom, "heap", || "x".to_owned()).is_some());
    }
}
