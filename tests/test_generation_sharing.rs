//! Generations written before the shared blob store (`generations/<n>/files`)
//! become hard links to it over later syncs. No name or byte of a generation
//! changes on the way.
#![cfg(all(debug_assertions, unix))]

use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::MusterEnv;

fn state(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster")
}

fn generation(env: &MusterEnv, n: u64) -> PathBuf {
    state(env).join("generations").join(n.to_string())
}

fn metadata(env: &MusterEnv, n: u64) -> Value {
    serde_json::from_slice(&fs::read(generation(env, n).join("generation.json")).unwrap()).unwrap()
}

/// Four generations: a shared file, one that changes every time, a private
/// one and an executable one.
fn fixture() -> MusterEnv {
    let env = MusterEnv::new();
    let config = env.config_dir();
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(env.path().join("sample")).unwrap();
    fs::write(config.join("shared.txt"), "shared bytes\n").unwrap();
    fs::write(config.join("private.txt"), "private bytes\n").unwrap();
    fs::write(config.join("tool.sh"), "#!/bin/sh\n").unwrap();
    fs::write(
        config.join("muster.toml"),
        "version = 1\n[agents]\nenabled = []\n\
         [files.\"sample/a\"]\nsource = 'shared.txt'\n\
         [files.\"sample/b\"]\nsource = 'shared.txt'\n\
         [files.\"sample/changing\"]\nsource = 'changing.txt'\n\
         [files.\"sample/private\"]\nsource = 'private.txt'\nprivate = true\n\
         [files.\"sample/tool\"]\nsource = 'tool.sh'\nexecutable = true\n",
    )
    .unwrap();
    for n in 1..=4 {
        fs::write(config.join("changing.txt"), format!("version {n}\n")).unwrap();
        sync(&env);
    }
    for n in 1..=4 {
        make_old(&env, n);
    }
    fs::remove_dir_all(state(&env).join("generation-blobs")).unwrap();
    let _ = fs::remove_file(state(&env).join("generations-shared"));
    env
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Rewrite generation `n` as Muster 0.2.16 and older wrote it.
fn make_old(env: &MusterEnv, n: u64) {
    let dir = generation(env, n);
    let mut meta = metadata(env, n);
    for (i, record) in meta["files"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .enumerate()
    {
        let bytes = fs::read(dir.join(record["snapshot"].as_str().unwrap())).unwrap();
        write_private(&dir.join(format!("files/{i}")), &bytes);
        let record = record.as_object_mut().unwrap();
        record.insert("snapshot".into(), format!("files/{i}").into());
        record.remove("sha256");
        record.remove("len");
    }
    write_private(
        &dir.join("generation.json"),
        serde_json::to_string_pretty(&meta).unwrap().as_bytes(),
    );
}

/// Every file and link of the first four generations: bytes, mode and name. A
/// link that was about to replace a copy when a sync was killed is not part of
/// them.
fn tree(env: &MusterEnv) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (Vec<u8>, u32)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else if !path.ends_with(".sharing") {
                let bytes = if meta.is_symlink() {
                    fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes()
                } else {
                    fs::read(&path).unwrap()
                };
                out.insert(
                    path.strip_prefix(root).unwrap().into(),
                    (bytes, meta.mode()),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    for n in 1..=4 {
        walk(&env.path(), &generation(env, n), &mut out);
    }
    out
}

/// How many separate files hold the snapshots of the first four generations.
fn stored(env: &MusterEnv) -> usize {
    (1..=4)
        .flat_map(|n| fs::read_dir(generation(env, n).join("files")).unwrap())
        .map(|entry| entry.unwrap().metadata().unwrap().ino())
        .collect::<BTreeSet<_>>()
        .len()
}

/// Every blob is private and holds the bytes its name promises.
fn check_blobs(env: &MusterEnv) -> usize {
    let blobs = state(env).join("generation-blobs");
    let Ok(entries) = fs::read_dir(blobs) else {
        return 0;
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = fs::read(entry.path()).unwrap();
            assert_eq!(*entry.file_name(), *muster::hash::sha256_hex(&bytes));
            assert_eq!(entry.metadata().unwrap().mode() & 0o7777, 0o600);
        })
        .count()
}

fn sync(env: &MusterEnv) {
    env.run_isolated(&["--yes", "sync"]).assert().success();
}

/// Sync until every generation was gone through. The time budget decides how
/// many syncs that takes, never whether it gets there.
fn finish(env: &MusterEnv) {
    for _ in 0..100 {
        sync(env);
        if fs::read_to_string(state(env).join("generations-shared")).is_ok_and(|n| n == "4") {
            return;
        }
    }
    panic!("old generations were never finished");
}

/// Bytes and mode of every managed file after rolling back to `n`.
fn roll_back(env: &MusterEnv, n: u64) -> BTreeMap<String, (Vec<u8>, u32)> {
    env.run_isolated(&["--yes", "rollback", &n.to_string()])
        .assert()
        .success();
    fs::read_dir(env.path().join("sample"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                (
                    fs::read(entry.path()).unwrap(),
                    entry.metadata().unwrap().mode(),
                ),
            )
        })
        .collect()
}

#[test]
fn old_generations_share_files_and_roll_back_to_the_same_bytes() {
    let untouched = fixture();
    let env = fixture();
    let before = tree(&env);
    assert_eq!(stored(&env), 20);
    finish(&env);
    // Shared, private, tool and four versions of the changing file.
    assert_eq!(stored(&env), 7);
    assert_eq!(check_blobs(&env), 7);
    assert_eq!(tree(&env), before);

    for n in 1..=4 {
        assert_eq!(roll_back(&env, n), roll_back(&untouched, n));
    }
    // Nothing Muster does afterwards writes through a link.
    fs::write(env.config_dir().join("shared.txt"), "other bytes\n").unwrap();
    sync(&env);
    assert_eq!(tree(&env), before);
    check_blobs(&env);
}

#[test]
fn a_crash_at_any_step_changes_no_generation_and_the_next_sync_resumes() {
    for point in [
        "share-blob-linked",
        "share-link-made",
        "share-copy-replaced",
        "share-before-cursor",
    ] {
        let env = fixture();
        let before = tree(&env);
        // Crash again and again: later runs start from what the crash left. A
        // run that spends its time budget before `point` ends normally.
        let mut crashes = 0;
        for _ in 0..50 {
            let code = env
                .run_isolated(&["--yes", "sync"])
                .env("MUSTER_TEST_SYNC_CRASH", point)
                .output()
                .unwrap()
                .status
                .code();
            assert!(matches!(code, Some(0 | 86)), "{point}: {code:?}");
            assert_eq!(tree(&env), before, "{point}");
            check_blobs(&env);
            crashes += usize::from(code == Some(86));
            if crashes == 4 {
                break;
            }
        }
        assert!(crashes > 0, "{point} was never reached");
        finish(&env);
        assert_eq!(tree(&env), before, "{point}");
        // Also counts a link left behind, which would be one more name only.
        assert_eq!((stored(&env), check_blobs(&env)), (7, 7), "{point}");
        for n in 1..=4 {
            assert!(!generation(&env, n).join("files/.sharing").exists());
        }
    }
}

#[test]
fn what_cannot_be_shared_stays_and_the_rest_goes_on() {
    // What happens to generation 2, and how many files are left in the end.
    type Damage = fn(&MusterEnv, &Path);
    let cases: [(Damage, usize); 7] = [
        (|_, dir| fs::remove_file(dir.join("files/1")).unwrap(), 7),
        (|_, dir| write_private(&dir.join("files/1"), b"sha"), 8),
        (
            |_, dir| write_private(&dir.join("generation.json"), b"{"),
            7,
        ),
        (
            |_, dir| {
                let open = fs::Permissions::from_mode(0o644);
                fs::set_permissions(dir.join("files/1"), open).unwrap();
            },
            8,
        ),
        (
            |env, dir| {
                fs::remove_file(dir.join("files/1")).unwrap();
                symlink(generation(env, 3).join("files/1"), dir.join("files/1")).unwrap();
            },
            // `metadata` of a directory entry does not follow the link.
            8,
        ),
        (
            |env, _| {
                let blobs = state(env).join("generation-blobs");
                fs::create_dir(&blobs).unwrap();
                let hash = muster::hash::sha256_hex(b"private bytes\n");
                write_private(&blobs.join(hash), b"cut");
            },
            // All four private copies stay.
            10,
        ),
        (
            // Someone else's hard link: replacing one name would free nothing.
            |env, dir| fs::hard_link(dir.join("files/1"), env.path().join("mine")).unwrap(),
            8,
        ),
    ];
    for (i, (damage, left)) in cases.into_iter().enumerate() {
        let env = fixture();
        damage(&env, &generation(&env, 2));
        let before = tree(&env);
        finish(&env);
        assert_eq!(tree(&env), before, "case {i}");
        assert_eq!(stored(&env), left, "case {i}");
    }
}

/// The cursor's temporary name may already be taken, even by a link to a
/// snapshot: it is replaced, never written through.
#[test]
fn a_leftover_cursor_file_is_not_written_through() {
    let env = fixture();
    let copy = generation(&env, 1).join("files/0");
    let bytes = fs::read(&copy).unwrap();
    fs::hard_link(&copy, state(&env).join("generations-shared.partial")).unwrap();
    finish(&env);
    assert_eq!(fs::read(&copy).unwrap(), bytes);
}

#[test]
fn commands_that_only_read_share_nothing() {
    let env = fixture();
    for args in [
        &["sync", "--dry-run"][..],
        &["plan"],
        &["status"],
        &["history"],
        &["rollback", "1", "--dry-run"],
    ] {
        env.run_isolated(args).assert().success();
        assert_eq!(stored(&env), 20, "{args:?}");
        assert!(!state(&env).join("generation-blobs").exists(), "{args:?}");
        assert!(!state(&env).join("generations-shared").exists());
    }
}
