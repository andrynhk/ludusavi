#![cfg(feature = "app")]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use sha1::Digest;

const ID: &str = "gen-20260101T000000Z-desktop";

fn sha1(content: &str) -> String {
    format!("{:x}", sha1::Sha1::digest(content))
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ludusavi"))
        .env("HOME", root)
        .arg("--config")
        .arg(root)
        .arg("--no-manifest-update")
        .args(args)
        .arg("--path")
        .arg(root.join("backups"))
        .arg("Game")
        .output()
        .unwrap()
}

/// Write a folder with a mapping and one file, returning the mapping's content.
fn write_backup(folder: &Path, save: &Path, content: &str) -> String {
    let save = save.to_str().unwrap().replace('\\', "/");
    let (drive, path) = save.split_once('/').unwrap();
    let mapping = serde_json::json!({
        "name": "Game",
        "drives": { "drive-0": drive },
        "backups": [{
            "name": ".",
            "when": "2026-01-01T00:00:00Z",
            "files": { &save: { "hash": sha1(content), "size": content.len() } },
        }],
    });
    let mapping = serde_yaml::to_string(&mapping).unwrap();

    let stored = folder.join("drive-0").join(path);
    fs::create_dir_all(stored.parent().unwrap()).unwrap();
    fs::write(stored, content).unwrap();
    fs::write(folder.join("mapping.yaml"), &mapping).unwrap();
    mapping
}

#[test]
fn can_restore_a_record_but_not_edit_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let save = root.join("saves/save.dat");
    let game = root.join("backups/Game");
    let record = game.join(ID);
    fs::write(root.join("manifest.yaml"), "{}").unwrap();
    fs::create_dir_all(save.parent().unwrap()).unwrap();
    fs::write(&save, "live").unwrap();

    // On Windows, `canonicalize` returns a verbatim path, which we don't want in the mapping.
    let save_key = Path::new(save.to_str().unwrap().trim_start_matches(r"\\?\"));
    let legacy = write_backup(&game, save_key, "legacy");
    let mapping = write_backup(&record, save_key, "record");
    fs::write(
        record.join("record.yaml"),
        format!(
            "formatVersion: 1\nid: {ID}\ngame: Game\nmapping:\n  hash: {}\n  size: {}\n",
            sha1(&mapping),
            mapping.len()
        ),
    )
    .unwrap();

    let restore = |id: &[&str]| {
        run(
            &root,
            &[&["restore", "--force", "--no-cloud-sync", "--api"], id].concat(),
        )
    };

    let output = run(&root, &["backups", "--api"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: Vec<_> = json["games"]["Game"]["backups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(vec![ID, "."], names);

    let output = restore(&["--backup", ID]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!("record", fs::read_to_string(&save).unwrap());

    let output = restore(&[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!("legacy", fs::read_to_string(&save).unwrap());

    // Neither an unknown nor a damaged record falls back to the legacy history.
    fs::write(&save, "live").unwrap();
    let output = restore(&["--backup", "gen-unknown"]);
    assert_eq!(Some(1), output.status.code(), "{output:?}");
    assert_eq!("live", fs::read_to_string(&save).unwrap());

    let output = run(&root, &["backups", "edit", "--backup", ID, "--lock"]);
    assert_eq!(Some(1), output.status.code(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(ID), "{output:?}");

    fs::write(record.join("mapping.yaml"), &mapping[..mapping.len() - 5]).unwrap();
    let output = restore(&["--backup", ID]);
    assert_eq!(Some(1), output.status.code(), "{output:?}");
    assert_eq!("live", fs::read_to_string(&save).unwrap());

    assert_eq!(legacy, fs::read_to_string(game.join("mapping.yaml")).unwrap());
}
