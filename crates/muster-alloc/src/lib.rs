//! Memory allocator of the static Linux binary.
//!
//! musl's own allocator is slow, above all with several threads, so the static
//! build uses jemalloc. jemalloc keeps freed memory for reuse, so every block is
//! wiped when it is freed: a secret buffer that grew leaves no old copy behind.
//! `.cargo/config.toml` holds jemalloc's build settings.
//!
//! This is a crate of its own because Muster forbids `unsafe` code and
//! jemalloc's run-time settings need it.
#![cfg(all(target_env = "musl", target_pointer_width = "64"))]

use std::ffi::CStr;
use std::ptr::null_mut;

use tikv_jemallocator::Jemalloc;
use zeroizing_alloc::ZeroAlloc;

pub type Allocator = ZeroAlloc<Jemalloc>;
pub const ALLOCATOR: Allocator = ZeroAlloc(Jemalloc);

/// Give freed memory back to the system at once instead of keeping it for the
/// next allocation. For servers, which sit idle after a large request: call it
/// when they start. A command that ends soon is faster without it.
pub fn return_freed_memory_at_once() {
    // Arenas created later take the default. Of the four that can exist now
    // (`narenas:4`), writing to one that does not only returns an error.
    set_decay(c"arenas.dirty_decay_ms");
    set_decay(c"arena.0.dirty_decay_ms");
    set_decay(c"arena.1.dirty_decay_ms");
    set_decay(c"arena.2.dirty_decay_ms");
    set_decay(c"arena.3.dirty_decay_ms");
}

fn set_decay(name: &CStr) {
    let mut now = 0isize;
    // SAFETY: jemalloc reads one `ssize_t` for these names, and only during
    // the call.
    unsafe {
        tikv_jemalloc_sys::mallctl(
            name.as_ptr(),
            null_mut(),
            null_mut(),
            (&raw mut now).cast(),
            size_of::<isize>(),
        );
    }
}
