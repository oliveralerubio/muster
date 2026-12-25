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

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout};
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    use super::ALLOCATOR;

    /// Whether all `len` bytes at `address` are `byte`. The kernel reads them,
    /// because Rust code may not read freed memory.
    fn all_are(memory: &File, address: *mut u8, len: usize, byte: u8) -> bool {
        let mut chunk = [0u8; 4096];
        (0..len).step_by(chunk.len()).all(|offset| {
            let part = &mut chunk[..(len - offset).min(4096)];
            memory
                .read_exact_at(part, (address as usize + offset) as u64)
                .unwrap();
            part.iter().all(|b| *b == byte)
        })
    }

    /// Without the wipe, jemalloc leaves a freed block as it was.
    #[test]
    fn freed_memory_is_wiped() {
        let memory = File::open("/proc/self/mem").unwrap();
        for size in [48, 200, 3000, 20_000, 300_000] {
            let layout = Layout::from_size_align(size, 8).unwrap();
            // SAFETY: each block is written within its size, and freed or
            // reallocated once with the layout it was allocated with.
            let (freed, grown_from) = unsafe {
                let freed = ALLOCATOR.alloc(layout);
                freed.write_bytes(0xA5, size);
                let old = ALLOCATOR.alloc(layout);
                old.write_bytes(0xA5, size);
                assert!(all_are(&memory, freed, size, 0xA5));
                assert!(all_are(&memory, old, size, 0xA5));
                ALLOCATOR.dealloc(freed, layout);
                let new = ALLOCATOR.realloc(old, layout, size * 4);
                assert_ne!(new, old);
                assert!(all_are(&memory, new, size, 0xA5));
                (freed, old)
            };
            assert!(all_are(&memory, freed, size, 0), "freed block of {size}");
            assert!(
                all_are(&memory, grown_from, size, 0),
                "old copy of a block of {size} that grew"
            );
        }
    }
}
