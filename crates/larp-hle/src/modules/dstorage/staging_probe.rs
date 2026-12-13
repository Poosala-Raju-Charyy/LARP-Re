use std::cell::RefCell;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Event {
    Allocated(usize),
    Dropped(usize),
}

pub(super) type Hook = dyn Fn(Event) + Send + Sync + 'static;

thread_local! {
    static HOOK: RefCell<Option<Arc<Hook>>> = const { RefCell::new(None) };
}

pub(super) fn install(hook: Arc<Hook>) {
    HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

pub(super) fn buffer_dropped(bytes: usize) {
    let hook = HOOK.with(|slot| slot.borrow().clone());
    if let Some(hook) = hook {
        hook(Event::Dropped(bytes));
    }
}

pub(super) struct FileReadProbeGuard {
    bytes: usize,
    hook: Option<Arc<Hook>>,
    active: bool,
}

impl FileReadProbeGuard {
    pub(super) fn new(bytes: usize) -> Self {
        let hook = HOOK.with(|slot| slot.borrow().clone());
        Self {
            bytes,
            hook,
            active: false,
        }
    }

    pub(super) fn allocated(&mut self) {
        if let Some(hook) = &self.hook {
            self.active = true;
            hook(Event::Allocated(self.bytes));
        }
    }

    pub(super) fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for FileReadProbeGuard {
    fn drop(&mut self) {
        if self.active {
            if let Some(hook) = &self.hook {
                hook(Event::Dropped(self.bytes));
            }
        }
    }
}
