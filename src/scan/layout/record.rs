//! Self-contained backup records (<https://github.com/mtkennerly/ludusavi/issues/335>).
//!
//! A record is a folder inside of a game's backup folder:
//!
//! ```text
//! <game>/
//!   mapping.yaml       legacy history, which never mentions records
//!   gen-<...>/
//!     record.yaml      format version, ID, game, and a fingerprint of mapping.yaml
//!     mapping.yaml     the usual schema, with exactly one full backup
//!     drive-<...>/...  or a ZIP file, as named by the mapping
//! ```
//!
//! Records are immutable and only used when requested by ID.
//! Ludusavi can read them, but does not create them yet.

use std::collections::BTreeSet;

use sha1::Digest;

use super::{Backup, GameLayout, IndividualMapping, IndividualMappingFile, MappingState, SOLO};
use crate::{
    path::StrictPath,
    prelude::{AnyError, Error},
    resource::config::BackupFormat,
    scan::{BackupId, registry},
};

/// This must not start with `backup-` or `drive-`,
/// because legacy cleanup deletes any such entries that it doesn't recognize.
const PREFIX: &str = "gen-";
const FORMAT_VERSION: u32 = 1;
const MANIFEST: &str = "record.yaml";

/// Read on its own first, since other versions may have different fields.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordVersion {
    format_version: u32,
}

/// All fields are required, so that a truncated file is rejected.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
struct RecordManifest {
    id: String,
    game: String,
    /// Fingerprint of the record's `mapping.yaml`.
    /// Truncated YAML can still be valid YAML, so parsing it does not prove that it's complete.
    mapping: RecordFingerprint,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
struct RecordFingerprint {
    hash: String,
    size: u64,
}

impl RecordManifest {
    fn load(folder: &StrictPath) -> Result<Self, AnyError> {
        check_no_symlinks(folder, MANIFEST)?;
        let content = folder
            .joined(MANIFEST)
            .try_read()
            .map_err(|e| format!("{MANIFEST}: {e}"))?;
        let RecordVersion { format_version } =
            serde_yaml::from_str(&content).map_err(|e| format!("{MANIFEST}: {e}"))?;
        if format_version != FORMAT_VERSION {
            return Err(format!("{MANIFEST}: unsupported format version {format_version}").into());
        }
        Ok(serde_yaml::from_str(&content).map_err(|e| format!("{MANIFEST}: {e}"))?)
    }
}

/// Whether this can be a file/folder name directly inside of the record.
fn is_plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', ':'])
}

/// A record must hold its own data, so that a copy of its folder is complete.
/// The path is relative to the record.
fn check_no_symlinks(folder: &StrictPath, path: &str) -> Result<(), AnyError> {
    let mut current = folder.as_std_path_buf()?;
    for part in path.split(['/', '\\']).filter(|x| !matches!(*x, "" | ".")) {
        current.push(part);
        if std::fs::symlink_metadata(&current).is_ok_and(|x| x.is_symlink()) {
            return Err(format!("{path}: symbolic links are not allowed").into());
        }
    }
    Ok(())
}

fn check_fingerprint(what: &str, expected: (&str, u64), actual: (&str, u64)) -> Result<(), AnyError> {
    if expected.1 != actual.1 {
        return Err(format!("{what}: expected {} bytes, but found {}", expected.1, actual.1).into());
    }
    if expected.0 != actual.0 {
        return Err(format!("{what}: checksum mismatch").into());
    }
    Ok(())
}

/// Find every folder that looks like a record within a game's backup folder.
fn find_all(game_folder: &StrictPath) -> Vec<(String, Result<RecordManifest, AnyError>)> {
    let Ok(entries) = game_folder.read_dir() else {
        return vec![];
    };

    let mut names: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|x| x.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(PREFIX))
        .collect();
    names.sort();

    names
        .into_iter()
        .map(|name| {
            let manifest = RecordManifest::load(&game_folder.joined(&name));
            (name, manifest)
        })
        .collect()
}

/// Find the folders for a specific record ID.
/// This includes copies under another folder name (such as from a file sync conflict)
/// and folders with the right name but an unreadable manifest.
fn find(game_folder: &StrictPath, id: &str) -> Vec<(StrictPath, Result<RecordManifest, AnyError>)> {
    find_all(game_folder)
        .into_iter()
        .filter(|(name, manifest)| match manifest {
            Ok(manifest) => manifest.id == id,
            Err(_) => name == id,
        })
        .map(|(name, manifest)| (game_folder.joined(&name), manifest))
        .collect()
}

impl GameLayout {
    pub(super) fn is_record_id(id: &str) -> bool {
        id.starts_with(PREFIX)
    }

    pub fn is_record(&self) -> bool {
        matches!(self.mapping_state, MappingState::Record { .. })
    }

    /// Get the layout that owns a backup: either this one or a separate, read-only one for a record.
    /// A record's layout is only returned if all of its content is intact.
    pub fn select(self, id: &BackupId) -> Result<Self, Error> {
        match self.record_id(id) {
            Some(id) => self.load_record(id, true),
            None => Ok(self),
        }
    }

    /// Summarize the usable records, named by their IDs.
    /// To keep this fast, it checks their metadata, but doesn't read all of their files.
    pub fn list_records(&self) -> Vec<Backup> {
        let ids: BTreeSet<_> = find_all(&self.path)
            .into_iter()
            .filter_map(|(name, manifest)| match manifest {
                Ok(manifest) => Some(manifest.id),
                Err(e) => {
                    log::warn!("[{}] ignoring backup record: {name} | {e}", self.mapping.name);
                    None
                }
            })
            .collect();

        let mut records: Vec<_> = ids
            .into_iter()
            .filter(|id| self.record_id(&BackupId::Named(id.clone())).is_some())
            .filter_map(|id| {
                let mut full = self.load_record(&id, false).ok()?.mapping.backups.pop_front()?;
                full.name = id;
                Some(Backup::Full(full))
            })
            .collect();
        records.sort_by_key(|x| *x.when());
        records
    }

    /// Fails if the ID belongs to a record, since those are immutable.
    pub fn check_editable(&self, id: &BackupId) -> Result<(), Error> {
        let record = match &self.mapping_state {
            MappingState::Record { id } => Some(id.as_str()),
            _ => self.record_id(id).filter(|id| !find(&self.path, id).is_empty()),
        };
        match record {
            Some(id) => Err(Error::BackupRecordIsReadOnly { id: id.to_string() }),
            None => Ok(()),
        }
    }

    /// The legacy history has priority in case it somehow used such a name already.
    fn record_id<'a>(&self, id: &'a BackupId) -> Option<&'a str> {
        match id {
            BackupId::Named(id) if Self::is_record_id(id) && !self.mapping.has_backup(id) => Some(id),
            _ => None,
        }
    }

    fn load_record(&self, id: &str, check_content: bool) -> Result<Self, Error> {
        let invalid = |folder: &StrictPath, why: AnyError| {
            log::error!("[{}] invalid backup record: {folder:?} | {why}", self.mapping.name);
            Error::InvalidBackupRecord {
                path: folder.clone(),
                why: why.to_string(),
            }
        };

        let mut candidates: Vec<(StrictPath, RecordManifest)> = vec![];
        for (folder, manifest) in find(&self.path, id) {
            let manifest = manifest.map_err(|e| invalid(&folder, e))?;
            if let Some((other, first)) = candidates.first()
                && *first != manifest
            {
                let why = format!("same ID as {}, but different contents", other.render());
                return Err(invalid(&folder, why.into()));
            }
            candidates.push((folder, manifest));
        }

        // Any others are copies of the same record, so one intact copy is enough.
        let mut error = None;
        for (folder, manifest) in candidates {
            let loaded = Self::load_record_from(&folder, manifest, &self.mapping.name).and_then(|layout| {
                if check_content {
                    layout.check_record_content()?;
                }
                Ok(layout)
            });
            match loaded {
                Ok(layout) => return Ok(layout),
                Err(e) => {
                    let e = invalid(&folder, e);
                    error.get_or_insert(e);
                }
            }
        }
        Err(error.unwrap_or(Error::CliInvalidBackupId))
    }

    fn load_record_from(folder: &StrictPath, manifest: RecordManifest, game: &str) -> Result<Self, AnyError> {
        if manifest.game != game {
            return Err(format!("belongs to another game: {}", manifest.game).into());
        }

        check_no_symlinks(folder, "mapping.yaml")?;

        // Parse the same bytes that we check.
        let content = Self::mapping_file(folder)
            .try_read()
            .map_err(|e| format!("mapping.yaml: {e}"))?;
        check_fingerprint(
            "mapping.yaml",
            (&manifest.mapping.hash, manifest.mapping.size),
            (&crate::prelude::sha1(content.clone()), content.len() as u64),
        )?;
        let mapping = IndividualMapping::load_from_string(&content).map_err(|e| format!("mapping.yaml: {e}"))?;

        let layout = Self {
            path: folder.clone(),
            mapping,
            mapping_state: MappingState::Record { id: manifest.id },
        };
        layout.check_record_mapping(game)?;
        Ok(layout)
    }

    /// Check that the mapping describes one full backup and doesn't refer to anything outside of the record.
    fn check_record_mapping(&self, game: &str) -> Result<(), AnyError> {
        if self.mapping.name != game {
            return Err(format!("mapping.yaml: belongs to another game: {}", self.mapping.name).into());
        }

        let (1, Some(full)) = (self.mapping.backups.len(), self.mapping.backups.front()) else {
            return Err("mapping.yaml: must have exactly one full backup".into());
        };
        if !full.children.is_empty() {
            return Err("mapping.yaml: must not have differential backups".into());
        }
        if full.files.is_empty() && full.registry.hash.is_none() {
            return Err("mapping.yaml: backup is empty".into());
        }
        if full.name != SOLO && !is_plain_name(&full.name) {
            return Err(format!("mapping.yaml: invalid backup name: {}", full.name).into());
        }

        // The mapping is looked up by drive, so each one needs a single folder.
        if self.mapping.reversed_drives().len() != self.mapping.drives.len() {
            return Err("mapping.yaml: multiple folders for the same drive".into());
        }
        if let Some(folder) = self.mapping.drives.keys().find(|x| !is_plain_name(x)) {
            return Err(format!("mapping.yaml: invalid drive folder: {folder}").into());
        }

        for file in full.files.keys() {
            let path = StrictPath::new(file);
            if !path.is_absolute() || file.split(['/', '\\']).any(|x| x == "..") {
                return Err(format!("mapping.yaml: invalid file path: {file}").into());
            }
            let (drive, _) = path.split_drive();
            if !self.mapping.drives.values().any(|x| *x == drive) {
                return Err(format!("mapping.yaml: no folder for drive of file: {file}").into());
            }
        }

        Ok(())
    }

    /// Check the size and hash of everything stored in the record.
    pub(super) fn check_record_content(&self) -> Result<(), AnyError> {
        let full = self.mapping.backups.front().ok_or("Backup is missing")?;
        let folder = self.path.joined(&full.name);
        check_no_symlinks(&self.path, &full.name)?;
        let mut archive = match full.format() {
            BackupFormat::Simple => None,
            BackupFormat::Zip => {
                let context = |e: AnyError| format!("{}: {e}", full.name);
                let handle = folder.open().map_err(|e| context(e.into()))?;
                Some(zip::ZipArchive::new(handle).map_err(|e| context(e.into()))?)
            }
        };

        for (file, IndividualMappingFile { hash, size }) in &full.files {
            let original = StrictPath::new(file);
            let mut digest = sha1::Sha1::new();
            let stored = match &mut archive {
                None => {
                    let file = self.mapping.game_file_immutable(&self.path, &original, &full.name);
                    check_no_symlinks(&self.path, file.raw())?;
                    Self::digest_file(&file, &mut digest)
                }
                Some(archive) => Self::digest_zip_member(
                    archive,
                    &self.mapping.game_file_for_zip_immutable(&original),
                    &mut digest,
                ),
            }
            .map_err(|e| format!("{file}: {e}"))?;
            check_fingerprint(file, (hash, *size), (&format!("{:x}", digest.finalize()), stored))?;
        }

        if let Some(expected) = &full.registry.hash {
            // Use the same precedence as when restoring. The mapping doesn't track the size.
            for format in registry::Format::ALL {
                let name = format.filename();
                let mut digest = sha1::Sha1::new();
                let stored = match &mut archive {
                    None => {
                        let file = folder.joined(name);
                        if !file.exists() {
                            continue;
                        }
                        check_no_symlinks(&folder, name)?;
                        Self::digest_file(&file, &mut digest)
                    }
                    Some(archive) => {
                        if archive.index_for_name(name).is_none() {
                            continue;
                        }
                        Self::digest_zip_member(archive, name, &mut digest)
                    }
                }
                .map_err(|e| format!("{name}: {e}"))?;
                return check_fingerprint(name, (expected, stored), (&format!("{:x}", digest.finalize()), stored));
            }
            return Err("registry backup is missing".into());
        }

        Ok(())
    }

    fn digest_file(file: &StrictPath, digest: &mut sha1::Sha1) -> Result<u64, AnyError> {
        if !file.is_file() {
            return Err("not found or not a regular file".into());
        }
        Ok(std::io::copy(&mut file.open()?, digest)?)
    }

    fn digest_zip_member(
        archive: &mut zip::ZipArchive<std::fs::File>,
        name: &str,
        digest: &mut sha1::Sha1,
    ) -> Result<u64, AnyError> {
        let member = archive.by_name(name)?;
        let size = member.size();
        Self::read_zip_member(member, digest)?;
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        io::Write,
    };

    use pretty_assertions::assert_eq;
    use velcro::btree_map;

    use super::*;
    use crate::{
        prelude::sha1,
        resource::config::{BackupFormats, RedirectConfig, RedirectKind, Retention},
        scan::{
            ScanChange, ScanInfo, ScannedFile,
            layout::{BackupLayout, FullBackup, IndividualMappingRegistry},
        },
        testing::s,
    };

    const GAME: &str = "game";
    const FORMATS: [BackupFormat; 2] = [BackupFormat::Simple, BackupFormat::Zip];

    fn id(id: &str) -> BackupId {
        BackupId::Named(s(id))
    }

    fn when(day: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 1, day, 0, 0, 0).unwrap()
    }

    fn write(file: &StrictPath, content: &str) {
        file.create_parent_dir().unwrap();
        file.write_with_content(content).unwrap();
    }

    fn snapshot(path: &StrictPath) -> BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
        walkdir::WalkDir::new(path.as_std_path_buf().unwrap())
            .into_iter()
            .map(|entry| {
                let path = entry.unwrap().into_path();
                let content = path.is_file().then(|| std::fs::read(&path).unwrap());
                (path, content)
            })
            .collect()
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: StrictPath,
        /// Live save file.
        save: StrictPath,
        /// The game's backup folder.
        folder: StrictPath,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = StrictPath::from(tmp.path());
            Self {
                _tmp: tmp,
                save: root.joined("saves/save.dat"),
                folder: root.joined("backups").joined(GAME),
                root,
            }
        }

        fn drives(&self) -> BTreeMap<String, String> {
            btree_map! { s("drive-0"): self.save.split_drive().0 }
        }

        fn layout(&self) -> GameLayout {
            BackupLayout::new(self.root.joined("backups")).game_layout(GAME)
        }

        /// Add to the legacy history.
        fn back_up(&self, content: &str, day: u32, chosen: BackupFormat, retention: Retention) {
            write(&self.save, content);
            let scan = ScanInfo {
                game_name: s(GAME),
                found_files: HashMap::from([(
                    self.save.clone(),
                    ScannedFile {
                        size: self.save.size(),
                        hash: self.save.sha1(),
                        change: ScanChange::Different,
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            };
            let formats = BackupFormats {
                chosen,
                ..Default::default()
            };
            let info = self
                .layout()
                .back_up(&scan, &when(day), &formats, retention, false)
                .unwrap();
            assert!(info.successful(), "{info:?}");
        }

        /// Write a valid record containing the save file.
        fn record(&self, id: &str, content: &str, format: BackupFormat) -> StrictPath {
            let folder = self.folder.joined(id);
            self.record_in(&folder, id, &[(self.save.render(), content)], self.drives(), format);
            folder
        }

        fn record_in(
            &self,
            folder: &StrictPath,
            id: &str,
            files: &[(String, &str)],
            drives: BTreeMap<String, String>,
            format: BackupFormat,
        ) {
            let mapping = IndividualMapping {
                name: s(GAME),
                drives,
                backups: VecDeque::from([FullBackup {
                    name: match format {
                        BackupFormat::Simple => s(SOLO),
                        BackupFormat::Zip => s("backup-20260101T000000Z.zip"),
                    },
                    when: when(1),
                    files: files
                        .iter()
                        .map(|(file, content)| {
                            let info = IndividualMappingFile {
                                hash: sha1(s(content)),
                                size: content.len() as u64,
                            };
                            (file.clone(), info)
                        })
                        .collect(),
                    ..Default::default()
                }]),
            };
            let name = &mapping.backups[0].name;

            folder.create_dirs().unwrap();
            match format {
                BackupFormat::Simple => {
                    for (file, content) in files {
                        write(
                            &mapping.game_file_immutable(folder, &StrictPath::new(file), name),
                            content,
                        );
                    }
                }
                BackupFormat::Zip => {
                    let mut zip = zip::ZipWriter::new(folder.joined(name).create().unwrap());
                    for (file, content) in files {
                        // Uncompressed, so that tests can find and change the content.
                        let options =
                            zip::write::FileOptions::<()>::default().compression_method(zip::CompressionMethod::Stored);
                        zip.start_file(mapping.game_file_for_zip_immutable(&StrictPath::new(file)), options)
                            .unwrap();
                        zip.write_all(content.as_bytes()).unwrap();
                    }
                    zip.finish().unwrap();
                }
            }
            publish(folder, id, &mapping);
        }

        /// Why the record can't be used.
        fn rejection(&self, id: &str) -> String {
            assert!(!BackupLayout::new(self.root.joined("backups")).validate_game(GAME, super::tests::id(id)));
            match self.layout().select(&super::tests::id(id)) {
                Err(Error::InvalidBackupRecord { why, .. }) => why,
                other => panic!("unexpected: {other:?}"),
            }
        }

        fn restore(&self, id: &BackupId, redirects: &[RedirectConfig]) -> ScanInfo {
            let mut layout = self.layout().select(id).unwrap();
            assert!(layout.validate(id.clone()));
            let scan = scan(&mut layout, id, redirects);
            let info = layout.restore(&scan, &Default::default());
            assert!(info.successful(), "{info:?}");
            scan
        }

        fn assert_restores(&self, id: &BackupId, content: &str) {
            write(&self.save, "live");
            assert_eq!(1, self.restore(id, &[]).found_files.len());
            assert_eq!(Some(s(content)), self.save.read());
        }
    }

    fn scan(layout: &mut GameLayout, id: &BackupId, redirects: &[RedirectConfig]) -> ScanInfo {
        layout.scan_for_restoration(
            GAME,
            id,
            redirects,
            false,
            &Default::default(),
            &Default::default(),
            None,
        )
    }

    fn publish(folder: &StrictPath, id: &str, mapping: &IndividualMapping) {
        let content = mapping.serialize();
        write(&folder.joined("mapping.yaml"), &content);
        write(
            &folder.joined(MANIFEST),
            &format!(
                "formatVersion: 1\nid: {id}\ngame: {}\nmapping:\n  size: {}\n  hash: {}\n",
                mapping.name,
                content.len(),
                sha1(content.clone()),
            ),
        );
    }

    #[test]
    fn restores_only_by_id_without_touching_anything_in_the_backup_folder() {
        for format in FORMATS {
            let fx = Fixture::new();
            fx.back_up("legacy", 2, format, Retention::new(2, 0));
            fx.record("gen-a", "record", format);
            let before = snapshot(&fx.folder);

            fx.assert_restores(&id("gen-a"), "record");
            fx.assert_restores(&BackupId::Latest, "legacy");
            assert_eq!(1, fx.layout().get_backups().len());
            assert_eq!(
                Err(Error::CliInvalidBackupId),
                fx.layout().select(&id("gen-b")).map(|_| ())
            );

            // A record's own layout has no notion of a latest backup or a fallback.
            let mut layout = fx.layout().select(&id("gen-a")).unwrap();
            for other in [BackupId::Latest, id("gen-b"), id(SOLO)] {
                assert!(!layout.validate(other.clone()));
                let scan = scan(&mut layout, &other, &[]);
                assert_eq!((None, 0), (scan.backup, scan.found_files.len()));
            }

            assert_eq!(before, snapshot(&fx.folder), "{format:?}");
        }
    }

    #[test]
    fn works_without_legacy_history() {
        let fx = Fixture::new();
        fx.record("gen-a", "record", BackupFormat::Simple);
        fx.assert_restores(&id("gen-a"), "record");
        assert_eq!(None, fx.layout().find_by_id(&BackupId::Latest));
        assert!(!fx.folder.joined("mapping.yaml").exists());
    }

    #[test]
    fn records_with_the_same_timestamp_and_inner_name_are_independent() {
        for format in FORMATS {
            let fx = Fixture::new();
            fx.record("gen-a", "from a", format);
            fx.record("gen-b", "from b", format);
            fx.assert_restores(&id("gen-a"), "from a");
            fx.assert_restores(&id("gen-b"), "from b");
        }
    }

    #[test]
    fn records_can_use_conflicting_drive_mappings() {
        for format in FORMATS {
            let fx = Fixture::new();
            let target = fx.root.joined("target");
            // The same folder name stands for a different drive in each record.
            for (id, drive) in [("gen-a", "Q:"), ("gen-b", "R:")] {
                fx.record_in(
                    &fx.folder.joined(id),
                    id,
                    &[(format!("{drive}/save.dat"), id)],
                    btree_map! { s("drive-0"): s(drive) },
                    format,
                );
            }
            let redirects = ["Q", "R"].map(|drive| RedirectConfig {
                kind: RedirectKind::Restore,
                source: StrictPath::new(format!("{drive}:/")),
                target: target.joined(drive),
            });

            for name in ["gen-a", "gen-b"] {
                fx.restore(&id(name), &redirects);
            }
            assert_eq!(Some(s("gen-a")), target.joined("Q/save.dat").read());
            assert_eq!(Some(s("gen-b")), target.joined("R/save.dat").read());
        }
    }

    #[test]
    fn rejects_truncated_records_at_every_length() {
        let fx = Fixture::new();
        let folder = fx.folder.joined("gen-a");
        let other = fx.root.joined("saves/z.dat");
        let files = [(fx.save.render(), "one"), (other.render(), "two")];
        fx.record_in(&folder, "gen-a", &files, fx.drives(), BackupFormat::Simple);

        for name in ["mapping.yaml", MANIFEST] {
            let file = folder.joined(name);
            let content = file.read().unwrap();
            // Without the final newline, a manifest still has all of its data.
            for length in 0..content.trim_end().len() {
                write(&file, &content[..length]);
                fx.rejection("gen-a");
            }
            file.remove().unwrap();
            fx.rejection("gen-a");
            write(&file, &content);
        }
        assert_eq!(2, fx.restore(&id("gen-a"), &[]).found_files.len());

        // For reference: this is why it's not enough to parse the mapping.
        let content = folder.joined("mapping.yaml").read().unwrap();
        let truncated = &content[..content.find(&other.render()).unwrap()];
        let parsed = IndividualMapping::load_from_string(truncated.trim_end_matches([' ', '"', '?'])).unwrap();
        assert_eq!(1, parsed.backups[0].files.len());
    }

    #[test]
    fn rejects_damaged_content() {
        for format in FORMATS {
            let fx = Fixture::new();
            let folder = fx.record("gen-a", "content", format);
            let stored = match format {
                BackupFormat::Simple => fx
                    .layout()
                    .select(&id("gen-a"))
                    .unwrap()
                    .mapping
                    .game_file_immutable(&folder, &fx.save, SOLO),
                BackupFormat::Zip => folder.joined("backup-20260101T000000Z.zip"),
            }
            .as_std_path_buf()
            .unwrap();
            let good = std::fs::read(&stored).unwrap();

            let position = good.windows(7).position(|x| x == b"content").unwrap();
            let mut same_size = good.clone();
            same_size[position] ^= 1;

            // Selected before the damage occurs.
            let mut layout = fx.layout().select(&id("gen-a")).unwrap();
            write(&fx.save, "live");
            let scan = scan(&mut layout, &id("gen-a"), &[]);

            for bad in [&same_size, &good[..good.len() - 1].to_vec()] {
                std::fs::write(&stored, bad).unwrap();
                fx.rejection("gen-a");
                assert!(!layout.validate(id("gen-a")));
                assert!(layout.restore(&scan, &Default::default()).discarded);
                assert_eq!(Some(s("live")), fx.save.read());
            }

            std::fs::remove_file(&stored).unwrap();
            fx.rejection("gen-a");
            std::fs::write(&stored, &good).unwrap();
            fx.assert_restores(&id("gen-a"), "content");
        }
    }

    #[test]
    fn rejects_zip_with_consistent_metadata_but_different_content() {
        let fx = Fixture::new();
        let folder = fx.record("gen-a", "content", BackupFormat::Zip);
        let other = fx.record("gen-b", "CONTENT", BackupFormat::Zip);
        // Unlike flipping a byte, this has a correct CRC.
        let name = "backup-20260101T000000Z.zip";
        std::fs::copy(
            other.joined(name).as_std_path_buf().unwrap(),
            folder.joined(name).as_std_path_buf().unwrap(),
        )
        .unwrap();
        assert!(fx.rejection("gen-a").contains("checksum mismatch"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_even_if_the_content_matches() {
        for (format, links) in [
            (
                BackupFormat::Simple,
                vec![MANIFEST, "mapping.yaml", "drive-0", "<save>"],
            ),
            (
                BackupFormat::Zip,
                vec![MANIFEST, "mapping.yaml", "backup-20260101T000000Z.zip"],
            ),
        ] {
            for link in links {
                let fx = Fixture::new();
                let folder = fx.record("gen-a", "content", format);
                fx.record("gen-b", "sibling", format);
                let path = match link {
                    "<save>" => format!("drive-0/{}", fx.save.split_drive().1),
                    link => s(link),
                };
                let inside = folder.as_std_path_buf().unwrap().join(path);
                let outside = fx.root.as_std_path_buf().unwrap().join("outside");
                std::fs::rename(&inside, &outside).unwrap();
                std::os::unix::fs::symlink(&outside, &inside).unwrap();

                let why = fx.rejection("gen-a");
                assert!(why.contains("symbolic links"), "{link}: {why}");
                // An unusable record doesn't affect others.
                fx.assert_restores(&id("gen-b"), "sibling");
            }
        }
    }

    #[test]
    fn lists_usable_records_separately_from_legacy_history() {
        for format in FORMATS {
            let fx = Fixture::new();
            fx.back_up("legacy", 2, format, Retention::new(2, 0));
            assert!(fx.layout().list_records().is_empty());

            fx.record("gen-b", "b", format);
            fx.record("gen-a", "a", format);
            // An identical copy isn't another backup.
            let files = [(fx.save.render(), "a")];
            fx.record_in(&fx.folder.joined("gen-a copy"), "gen-a", &files, fx.drives(), format);
            // Neither incomplete nor ambiguous records can be restored.
            write(&fx.record("gen-c", "c", format).joined("mapping.yaml"), "");
            write(&fx.record("gen-d", "d", format).joined(MANIFEST), "");
            fx.record("gen-e", "e", format);
            let files = [(fx.save.render(), "E")];
            fx.record_in(&fx.folder.joined("gen-e copy"), "gen-e", &files, fx.drives(), format);
            let before = snapshot(&fx.folder);

            let records = fx.layout().list_records();
            assert_eq!(
                vec![(id("gen-a"), when(1)), (id("gen-b"), when(1))],
                records.iter().map(|x| (x.id(), *x.when())).collect::<Vec<_>>()
            );
            for record in records {
                assert!(fx.layout().select(&record.id()).unwrap().is_record());
            }
            assert_eq!(1, fx.layout().get_backups().len());
            assert_eq!(before, snapshot(&fx.folder));
        }
    }

    #[test]
    fn checks_registry_content() {
        let fx = Fixture::new();
        let folder = fx.folder.joined("gen-a");
        let content = "Windows Registry Editor Version 5.00\n";
        let mapping = IndividualMapping {
            name: s(GAME),
            backups: VecDeque::from([FullBackup {
                name: s(SOLO),
                registry: IndividualMappingRegistry {
                    hash: Some(sha1(s(content))),
                },
                ..Default::default()
            }]),
            ..Default::default()
        };
        publish(&folder, "gen-a", &mapping);
        fx.rejection("gen-a");
        write(&folder.joined("registry.reg"), &content.replace('5', "6"));
        fx.rejection("gen-a");
        write(&folder.joined("registry.reg"), content);
        assert!(fx.layout().select(&id("gen-a")).is_ok());
    }

    #[test]
    fn duplicate_ids_must_have_the_same_content() {
        let fx = Fixture::new();
        let original = fx.record("gen-a", "content", BackupFormat::Simple);
        let copy = fx.folder.joined("gen-a (conflicted copy)");
        let record = |content| {
            let files = [(fx.save.render(), content)];
            fx.record_in(&copy, "gen-a", &files, fx.drives(), BackupFormat::Simple);
        };

        record("another");
        assert!(fx.rejection("gen-a").contains("different contents"));

        // Identical copies are fine, even if only one of them is intact.
        record("content");
        fx.assert_restores(&id("gen-a"), "content");
        original.joined("drive-0").remove().unwrap();
        fx.assert_restores(&id("gen-a"), "content");

        // We can't tell whether an unreadable record had the same content.
        write(&original.joined(MANIFEST), "");
        fx.rejection("gen-a");
    }

    #[test]
    fn rejects_unsupported_manifests() {
        let fx = Fixture::new();
        let manifest = fx.record("gen-a", "content", BackupFormat::Simple).joined(MANIFEST);
        let good = manifest.read().unwrap();

        for (old, new, expected) in [
            ("formatVersion: 1", "formatVersion: 2", "unsupported format version 2"),
            ("formatVersion: 1\n", "", "formatVersion"),
            ("id: gen-a\n", "", "id"),
            ("game: game", "game: Another", "belongs to another game"),
        ] {
            assert!(good.contains(old));
            write(&manifest, &good.replace(old, new));
            let why = fx.rejection("gen-a");
            assert!(why.contains(expected), "{why}");
        }

        // The folder name alone doesn't identify a record.
        write(&manifest, &good.replace("id: gen-a", "id: gen-b"));
        assert_eq!(
            Err(Error::CliInvalidBackupId),
            fx.layout().select(&id("gen-a")).map(|_| ())
        );
    }

    #[test]
    fn rejects_mappings_that_are_not_one_self_contained_full_backup() {
        type Change = fn(&mut IndividualMapping);
        let changes: &[(&str, Change)] = &[
            ("another game", |x| x.name = s("Another")),
            ("exactly one", |x| x.backups.clear()),
            ("exactly one", |x| x.backups.push_back(x.backups[0].clone())),
            ("differential", |x| x.backups[0].children.push_back(Default::default())),
            ("empty", |x| x.backups[0].files.clear()),
            ("invalid backup name", |x| x.backups[0].name = s("../gen-b")),
            ("same drive", |x| {
                let drive = x.drives["drive-0"].clone();
                x.drives.insert(s("drive-1"), drive);
            }),
            ("invalid drive folder", |x| {
                x.drives.insert(s("../drive-1"), s("Q:"));
            }),
            ("no folder for drive", |x| x.drives.clear()),
            ("invalid file path", |x| {
                x.backups[0].files.insert(s("relative"), Default::default());
            }),
            ("invalid file path", |x| {
                x.backups[0].files.insert(s("/a/../../b"), Default::default());
            }),
        ];

        let fx = Fixture::new();
        let folder = fx.record("gen-a", "content", BackupFormat::Simple);
        let good = IndividualMapping::load(&folder.joined("mapping.yaml")).unwrap();
        for (expected, change) in changes {
            let mut mapping = good.clone();
            change(&mut mapping);
            publish(&folder, "gen-a", &mapping);
            // Keep the manifest valid to isolate the mapping's own problems.
            let manifest = folder.joined(MANIFEST);
            write(
                &manifest,
                &manifest.read().unwrap().replace("game: Another", "game: game"),
            );
            let why = fx.rejection("gen-a");
            assert!(why.contains(expected), "{expected}: {why}");
        }
    }

    #[test]
    fn records_are_read_only() {
        let fx = Fixture::new();
        fx.back_up("legacy", 2, BackupFormat::Simple, Retention::new(2, 0));
        fx.record("gen-a", "record", BackupFormat::Simple);
        let before = snapshot(&fx.folder);
        let refused = Err(Error::BackupRecordIsReadOnly { id: s("gen-a") });

        let mut legacy = fx.layout();
        let mut record = fx.layout().select(&id("gen-a")).unwrap();
        for layout in [&mut legacy, &mut record] {
            assert_eq!(refused, layout.check_editable(&id("gen-a")));
            assert_eq!(
                refused,
                layout.save_backup_edit(&id("gen-a"), Some(true), Some("comment"))
            );
        }
        assert_eq!(Ok(()), legacy.check_editable(&BackupId::Latest));

        record.set_backup_locked(&id("gen-a"), true);
        record.set_backup_comment(&BackupId::Latest, "comment");
        assert!(!record.mapping.backups[0].locked);
        assert_eq!(None, record.mapping.backups[0].comment);
        assert_eq!(refused, record.save());
        assert_eq!(Ok(()), record.migrate_backups(true));
        assert!(matches!(
            record.mapping_error_before_backup(),
            Some(Error::BackupRecordIsReadOnly { .. })
        ));

        assert_eq!(before, snapshot(&fx.folder));
    }

    #[test]
    fn records_survive_later_legacy_backups() {
        for format in FORMATS {
            // The first limit reuses the special `.` backup in the simple format.
            for limit in [1, 2] {
                let fx = Fixture::new();
                fx.record("gen-a", "record", format);
                let before = snapshot(&fx.folder.joined("gen-a"));
                for (day, content) in [(2, "v2"), (3, "v3"), (4, "v4")] {
                    fx.back_up(content, day, format, Retention::new(limit, 0));
                }

                assert_eq!(before, snapshot(&fx.folder.joined("gen-a")));
                let mapping = fx.folder.joined("mapping.yaml").read().unwrap();
                assert!(!mapping.contains(PREFIX), "{mapping}");
                assert_eq!(limit as usize, fx.layout().get_backups().len());
                fx.assert_restores(&BackupId::Latest, "v4");
                fx.assert_restores(&id("gen-a"), "record");
            }
        }
    }
}
