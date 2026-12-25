//! Generations written before the shared blob store (`generations/<n>/files`)
//! are moved to it by later syncs, without ever losing a rollback point.
#![cfg(all(debug_assertions, unix))]

use crate::support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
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
    let _ = fs::remove_file(state(&env).join("generations-migrated"));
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

/// Everything a rollback to `n` depends on: the metadata except where the
/// bytes are stored, and the bytes.
fn contents(env: &MusterEnv, n: u64) -> (Value, BTreeMap<String, Vec<u8>>) {
    let mut meta = metadata(env, n);
    let mut bytes = BTreeMap::new();
    for (path, record) in meta["files"].as_object_mut().unwrap() {
        let record = record.as_object_mut().unwrap();
        let snapshot = record.remove("snapshot").unwrap();
        record.remove("sha256");
        record.remove("len");
        let snapshot = generation(env, n).join(snapshot.as_str().unwrap());
        bytes.insert(path.clone(), fs::read(snapshot).unwrap());
    }
    (meta, bytes)
}

fn copies(env: &MusterEnv, n: u64) -> usize {
    fs::read_dir(generation(env, n).join("files"))
        .unwrap()
        .count()
}

fn sync(env: &MusterEnv) {
    env.run_isolated(&["--yes", "sync"]).assert().success();
}

/// Sync until every generation but the newest was looked at. The time budget
/// decides how many syncs that takes, never whether it gets there.
fn migrate(env: &MusterEnv) {
    for _ in 0..50 {
        sync(env);
        if fs::read_to_string(state(env).join("generations-migrated")).is_ok_and(|n| n == "3") {
            return;
        }
    }
    panic!("old generations were never finished");
}

fn assert_private_tree(path: &Path) {
    let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
    if path.is_dir() {
        assert_eq!(mode, 0o700, "{}", path.display());
        for child in fs::read_dir(path).unwrap() {
            assert_private_tree(&child.unwrap().path());
        }
    } else {
        assert_eq!(mode, 0o600, "{}", path.display());
    }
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
                    entry.metadata().unwrap().permissions().mode(),
                ),
            )
        })
        .collect()
}

#[test]
fn old_generations_share_blobs_and_roll_back_to_the_same_files() {
    let untouched = fixture();
    let env = fixture();
    let before: Vec<_> = (1..=4).map(|n| contents(&env, n)).collect();
    migrate(&env);

    for n in 1..=4 {
        assert_eq!(contents(&env, n), before[n as usize - 1], "generation {n}");
        // The newest one may be in use by a command that takes no lock.
        assert_eq!(copies(&env, n), if n == 4 { 5 } else { 0 });
    }
    // Shared, private, tool and three versions of the changing file.
    let blobs = state(&env).join("generation-blobs");
    assert_eq!(fs::read_dir(&blobs).unwrap().count(), 6);
    assert_private_tree(&blobs);
    assert_private_tree(&state(&env).join("generations"));

    for n in 1..=3 {
        assert_eq!(roll_back(&env, n), roll_back(&untouched, n));
    }
}

#[test]
fn a_crash_at_any_step_keeps_every_generation_and_the_next_sync_resumes() {
    for point in [
        "migrate-blob-written",
        "migrate-blob-published",
        "migrate-metadata-written",
        "migrate-metadata-published",
        "migrate-copy-removed",
        "migrate-before-cursor",
    ] {
        let env = fixture();
        let before: Vec<_> = (1..=4).map(|n| contents(&env, n)).collect();
        let check = || {
            for n in 1..=4 {
                assert_eq!(contents(&env, n), before[n as usize - 1], "{point}: {n}");
            }
            assert_private_tree(&state(&env).join("generation-blobs"));
            assert_private_tree(&state(&env).join("generations"));
        };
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
            check();
            crashes += usize::from(code == Some(86));
            assert!(matches!(code, Some(0 | 86)), "{point}: {code:?}");
            if crashes == 4 || state(&env).join("generations-migrated").exists() {
                break;
            }
        }
        assert!(crashes > 0, "{point} was never reached");
        migrate(&env);
        check();
        for n in 1..=3 {
            assert_eq!(copies(&env, n), 0, "{point}: {n}");
        }
        let names: Vec<_> = fs::read_dir(state(&env).join("generation-blobs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|name| name.len() == 64), "{names:?}");
    }
}

#[test]
fn a_damaged_generation_stays_as_it_is_and_the_others_go_on() {
    type Damage = fn(&Path);
    let cases: [Damage; 4] = [
        |dir| fs::remove_file(dir.join("files/1")).unwrap(),
        // Cut in the middle of a character: rollback cannot load it either.
        |dir| write_private(&dir.join("files/1"), &"é".as_bytes()[..1]),
        |dir| {
            let meta = fs::read(dir.join("generation.json")).unwrap();
            write_private(&dir.join("generation.json"), &meta[..meta.len() / 2]);
        },
        |dir| {
            let meta = fs::read_to_string(dir.join("generation.json")).unwrap();
            let outside = meta.replace("files/1", "files/../../3/files/1");
            write_private(&dir.join("generation.json"), outside.as_bytes());
        },
    ];
    fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(tree(&path));
            } else {
                out.insert(path.clone(), fs::read(path).unwrap());
            }
        }
        out
    }
    for (i, damage) in cases.into_iter().enumerate() {
        let env = fixture();
        damage(&generation(&env, 2));
        let before = tree(&generation(&env, 2));
        migrate(&env);
        assert_eq!(tree(&generation(&env, 2)), before, "case {i}");
        assert_eq!(copies(&env, 1), 0, "case {i}");
        assert_eq!(copies(&env, 3), 0, "case {i}");
    }
}

#[test]
fn a_damaged_blob_is_replaced_before_the_copy_goes() {
    let env = fixture();
    let before = contents(&env, 1);
    let blobs = state(&env).join("generation-blobs");
    fs::create_dir(&blobs).unwrap();
    let hash = muster::hash::sha256_hex(b"private bytes\n");
    fs::write(blobs.join(&hash), "cut").unwrap();
    migrate(&env);
    assert_eq!(contents(&env, 1), before);
    assert_eq!(fs::read(blobs.join(hash)).unwrap(), b"private bytes\n");
    assert_private_tree(&state(&env).join("generations"));
}

#[test]
fn commands_that_only_read_never_migrate() {
    let env = fixture();
    for args in [
        &["sync", "--dry-run"][..],
        &["plan"],
        &["status"],
        &["history"],
        &["rollback", "1", "--dry-run"],
    ] {
        env.run_isolated(args).assert().success();
        assert!(!state(&env).join("generation-blobs").exists(), "{args:?}");
        assert!(!state(&env).join("generations-migrated").exists());
        assert!((1..=4).all(|n| copies(&env, n) == 5), "{args:?}");
    }
}
