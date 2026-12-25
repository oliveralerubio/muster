#![forbid(unsafe_code)]

/// The static Linux build replaces musl's allocator, which is slow with several
/// threads. jemalloc keeps freed memory for reuse longer than musl does, so
/// every block is wiped when it is freed: a secret buffer that grew leaves no
/// old copy behind.
#[cfg(all(target_env = "musl", target_pointer_width = "64"))]
#[global_allocator]
static ALLOCATOR: zeroizing_alloc::ZeroAlloc<tikv_jemallocator::Jemalloc> =
    zeroizing_alloc::ZeroAlloc(tikv_jemallocator::Jemalloc);

fn main() {
    // Before any thread starts: the environment is changed only here.
    muster::git::repair_empty_ssh_command();
    // SIGINT ends the process with the documented "interrupted" code. If the
    // handler cannot be installed the default signal behaviour still applies.
    let _ = ctrlc::set_handler(|| std::process::exit(130));
    std::process::exit(muster::cli::main(std::env::args_os()));
}
