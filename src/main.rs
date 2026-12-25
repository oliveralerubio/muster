#![forbid(unsafe_code)]

#[cfg(all(target_env = "musl", target_pointer_width = "64"))]
#[global_allocator]
static ALLOCATOR: muster_alloc::Allocator = muster_alloc::ALLOCATOR;

fn main() {
    // Before any thread starts: the environment is changed only here.
    muster::git::repair_empty_ssh_command();
    // SIGINT ends the process with the documented "interrupted" code. If the
    // handler cannot be installed the default signal behaviour still applies.
    let _ = ctrlc::set_handler(|| std::process::exit(130));
    std::process::exit(muster::cli::main(std::env::args_os()));
}
