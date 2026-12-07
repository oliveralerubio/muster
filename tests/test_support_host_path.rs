//! The test PATH keeps the runner's tools but none of its agent CLIs.

use crate::support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn host_tools_skip_agents_and_mise_but_keep_their_neighbours() {
    let root = tempfile::tempdir().unwrap();
    // A system directory where an agent sits next to git and sh.
    let system = root.path().join("usr-bin");
    // A later directory: a second git (shadowed) and a mise shim for node.
    let later = root.path().join("later");
    let dest = root.path().join("dest");
    for dir in [&system, &later, &dest] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for name in ["git", "sh"] {
        executable(&system.join(name), "#!/bin/sh\n");
    }
    for agent in support::agent_binaries() {
        executable(&system.join(agent), "#!/bin/sh\necho 9.9.9\n");
        executable(&later.join(agent), "#!/bin/sh\necho 9.9.9\n");
    }
    executable(&later.join("git"), "#!/bin/sh\n");
    executable(&later.join("mise"), "#!/bin/sh\n");
    std::os::unix::fs::symlink(later.join("mise"), later.join("node")).unwrap();
    std::fs::write(system.join("README"), "not executable").unwrap();

    let path = std::env::join_paths([&system, &later]).unwrap();
    let linked = support::link_host_tools(&path, &dest);

    assert_eq!(linked, ["git", "mise", "sh"]);
    assert_eq!(
        std::fs::read_link(dest.join("git")).unwrap(),
        system.join("git")
    );
    for agent in support::agent_binaries() {
        assert!(
            !dest.join(agent).exists(),
            "{agent} leaked onto the test PATH"
        );
    }
}

#[test]
fn a_git_wrapper_script_gives_way_to_the_real_git() {
    let root = tempfile::tempdir().unwrap();
    let wrappers = root.path().join("wrappers");
    let system = root.path().join("system");
    let dest = root.path().join("dest");
    for dir in [&wrappers, &system, &dest] {
        std::fs::create_dir_all(dir).unwrap();
    }
    executable(
        &wrappers.join("git"),
        "#!/bin/sh\nexec /usr/bin/git \"$@\"\n",
    );
    executable(&wrappers.join("curl"), "#!/bin/sh\n");
    executable(&system.join("git"), "\x7fELF");
    executable(&system.join("curl"), "\x7fELF");

    let path = std::env::join_paths([&wrappers, &system]).unwrap();
    assert_eq!(support::link_host_tools(&path, &dest), ["curl", "git"]);
    assert_eq!(
        std::fs::read_link(dest.join("git")).unwrap(),
        system.join("git")
    );
    // Only git: other wrappers may set up the tool they run.
    assert_eq!(
        std::fs::read_link(dest.join("curl")).unwrap(),
        wrappers.join("curl")
    );
}

#[test]
fn host_tools_from_a_relative_path_entry_still_resolve() {
    // Cargo runs integration tests from the package root.
    let root = tempfile::tempdir_in(".").unwrap();
    let name = root.path().file_name().unwrap().to_owned();
    let relative = Path::new(".").join(&name).join("bin");
    let dest = root.path().join("dest");
    std::fs::create_dir_all(&relative).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    executable(&relative.join("git"), "#!/bin/sh\necho ran\n");

    support::link_host_tools(relative.as_os_str(), &dest);

    let out = std::process::Command::new(dest.join("git"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n");
}

#[test]
fn simulated_machine_detects_no_host_agent() {
    let env = support::MusterEnv::new();
    let (out, envelope) = env.run_json(&["--format", "json", "--yes", "init"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(
        envelope.result()["detected_agents"],
        serde_json::json!([]),
        "{}",
        envelope.raw
    );
}
