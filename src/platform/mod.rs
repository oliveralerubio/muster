//! The seam between Muster and the machine it runs on: files, environment
//! variables, the clock and git.
//!
//! With the `native` feature (the command-line program) every item here is
//! the standard library itself (`fs` *is* `std::fs`) or a one-line call into
//! it, so the CLI behaves exactly as if it called `std` directly. Without it
//! (the WebAssembly build, which has no operating system) the same names are
//! served by an in-memory filesystem, a per-machine environment, the
//! JavaScript clock and an in-memory git ([`memgit`]), so the engine, vault,
//! team and revocation code run unchanged on top of them.
//!
//! Code that the WebAssembly build compiles reaches the filesystem only
//! through this module: `crate::platform::fs` instead of `std::fs`, and the
//! path helpers below instead of `Path::exists`, `Path::is_dir`, ...

use std::path::{Path, PathBuf};

#[cfg(feature = "native")]
pub use std::fs;

#[cfg(not(feature = "native"))]
pub mod fs;

#[cfg(not(feature = "native"))]
pub mod memgit;

pub mod env;
pub mod process;
pub mod time;

pub(crate) fn is_absolute(path: &Path) -> bool {
    #[cfg(feature = "native")]
    {
        path.is_absolute()
    }
    // wasm32-unknown-unknown has no OS root. Our in-memory filesystem uses POSIX paths.
    #[cfg(not(feature = "native"))]
    {
        path.as_os_str().as_encoded_bytes().starts_with(b"/")
    }
}

/// `std::path::absolute`.
#[cfg(feature = "native")]
pub fn absolute<P: AsRef<Path>>(path: P) -> std::io::Result<PathBuf> {
    std::path::absolute(path)
}

/// `std::path::absolute` with `/` as the working directory (POSIX rules:
/// `.` components dropped, `..` kept).
#[cfg(not(feature = "native"))]
pub fn absolute<P: AsRef<Path>>(path: P) -> std::io::Result<PathBuf> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot make an empty path absolute",
        ));
    }
    let mut out = PathBuf::from("/");
    out.extend(path.components().filter(|c| {
        !matches!(
            c,
            std::path::Component::RootDir | std::path::Component::CurDir
        )
    }));
    Ok(out)
}

/// `Path::exists`.
pub fn exists<P: AsRef<Path> + ?Sized>(path: &P) -> bool {
    fs::metadata(path.as_ref()).is_ok()
}

/// `Path::try_exists`.
pub fn try_exists<P: AsRef<Path> + ?Sized>(path: &P) -> std::io::Result<bool> {
    fs::exists(path.as_ref())
}

/// `Path::is_dir`.
pub fn is_dir<P: AsRef<Path> + ?Sized>(path: &P) -> bool {
    fs::metadata(path.as_ref()).is_ok_and(|m| m.is_dir())
}

/// `Path::is_file`.
pub fn is_file<P: AsRef<Path> + ?Sized>(path: &P) -> bool {
    fs::metadata(path.as_ref()).is_ok_and(|m| m.is_file())
}

/// `Path::is_symlink`.
pub fn is_symlink<P: AsRef<Path> + ?Sized>(path: &P) -> bool {
    fs::symlink_metadata(path.as_ref()).is_ok_and(|m| m.file_type().is_symlink())
}

/// `Path::canonicalize`.
pub fn canonicalize<P: AsRef<Path> + ?Sized>(path: &P) -> std::io::Result<PathBuf> {
    fs::canonicalize(path.as_ref())
}

/// `Path::metadata`.
pub fn metadata<P: AsRef<Path> + ?Sized>(path: &P) -> std::io::Result<fs::Metadata> {
    fs::metadata(path.as_ref())
}

/// `Path::symlink_metadata`.
pub fn symlink_metadata<P: AsRef<Path> + ?Sized>(path: &P) -> std::io::Result<fs::Metadata> {
    fs::symlink_metadata(path.as_ref())
}
