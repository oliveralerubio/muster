//! Running other programs. Native: `std::process::Command`. WebAssembly:
//! there are no processes, except `git`, which the in-memory git answers
//! ([`super::memgit`]); any other program fails to start, exactly like a
//! program that is not installed.

#[cfg(feature = "native")]
pub use std::process::{id, Command};

/// `std::process::id`: the one simulated process of the WebAssembly build.
#[cfg(not(feature = "native"))]
pub fn id() -> u32 {
    1
}

#[cfg(not(feature = "native"))]
pub use memory::Command;

#[cfg(not(feature = "native"))]
mod memory {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::{Path, PathBuf};

    use crate::platform::memgit::Output;

    /// The subset of `std::process::Command` used to run `git`.
    #[derive(Debug)]
    pub struct Command {
        program: OsString,
        args: Vec<OsString>,
        dir: Option<PathBuf>,
    }

    impl Command {
        pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
            Self {
                program: program.as_ref().to_owned(),
                args: Vec::new(),
                dir: None,
            }
        }

        pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
            self.args.push(arg.as_ref().to_owned());
            self
        }

        pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, args: I) -> &mut Self {
            for arg in args {
                self.arg(arg);
            }
            self
        }

        pub fn current_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Self {
            self.dir = Some(dir.as_ref().to_path_buf());
            self
        }

        pub fn output(&mut self) -> io::Result<Output> {
            if self.program != "git" {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "operation not supported on this platform",
                ));
            }
            let mut args: Vec<String> = self
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let mut dir = self.dir.clone().unwrap_or_else(|| PathBuf::from("/"));
            if args.first().map(String::as_str) == Some("-C") && args.len() > 1 {
                dir = dir.join(args.remove(1));
                args.remove(0);
            }
            // `git init [options] <dir>`
            if args.first().map(String::as_str) == Some("init") {
                if let Some(i) = args.iter().skip(1).position(|a| !a.starts_with('-')) {
                    dir = dir.join(args.remove(i + 1));
                }
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            Ok(crate::platform::memgit::run(&dir, &refs))
        }
    }
}
