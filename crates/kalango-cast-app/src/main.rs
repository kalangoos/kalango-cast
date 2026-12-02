//! Kalango Cast's app: the studio window of the recording engine (`kalango-castd`).

mod add_source;
mod after_recording;
mod app;
mod audio;
mod broadcast;
mod caption_layer;
mod captions;
mod client;
mod control;
mod daemon;
mod director;
mod first_use;
mod groups;
mod iso;
mod layer_images;
mod levels;
mod model;
mod motion;
mod obsws;
mod performance;
mod planned;
mod recovery;
mod scene_editor;
mod scenes;
mod studio;
mod style;
mod ui;
mod voice;

fn main() -> gtk::glib::ExitCode {
    // other programs of the same user must not be able to read this process (the consent secret lives in its memory)
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    app::run()
}

/// Counts the allocations each thread makes, for the tests that prove a hot path makes none per piece.
#[cfg(test)]
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    fn count() {
        // a thread being torn down may not reach its counter: not counted, never a panic in the allocator
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }

    // SAFETY: every call is passed on to the system allocator unchanged; counting touches only a thread-local Cell that
    // needs no allocation (const-initialised, no destructor).
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: the caller's layout, as GlobalAlloc::alloc requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: as above.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count();
            // SAFETY: ptr and layout come from this allocator (which is the system's), as GlobalAlloc::realloc requires.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr and layout come from this allocator, as GlobalAlloc::dealloc requires.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// The allocations this thread made so far.
    pub fn allocations() -> u64 {
        COUNT.with(Cell::get)
    }
}
