use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Component, Path};
use std::time::UNIX_EPOCH;

use crate::opus;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

const CACHE_NAME: &str = "library-cache.json";

pub struct Config<'a> {
    pub root: &'a Path,
    pub dir: &'a Path,
    pub subdir: &'a str,
    pub album: &'a str,
    pub artist: &'a str,
    pub dry: bool,
    pub audit: bool,
}

#[derive(Debug)]
pub struct Report {
    pub tracks: usize,
    pub missing: Vec<String>,
    pub changed: usize,
    pub fast: usize,
    pub indexed: usize,
    /// In dry mode, whether the proposed playlist differs from the current file.
    pub playlist_changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (metadata.ino() != 0).then(|| Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Stamp {
    pub(crate) size: u64,
    modified_ns: i128,
    pub(crate) identity: Option<FileIdentity>,
}

impl Stamp {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Result<Self> {
        let modified_ns = match metadata.modified()?.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        Ok(Self {
            size: metadata.len(),
            modified_ns,
            identity: FileIdentity::from_metadata(metadata),
        })
    }

    fn matches_cache(self, cached: Self) -> bool {
        self.identity.is_some() && self == cached
    }
}

#[derive(Deserialize, Serialize)]
struct CachedTrack {
    stamp: Stamp,
    number: usize,
    unidentified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<opus::Hint>,
}

#[derive(Deserialize, Serialize)]
struct Cache {
    root: String,
    album: String,
    artist: String,
    total: usize,
    tracks: BTreeMap<String, CachedTrack>,
}

/// Reconcile an existing music directory and its local state.
///
/// The caller checks the mount and serializes runs with other library writers.
/// Dry audit reads embedded IDs. Checking album and track tags uses the
/// potentially writing tag API, so that part runs only with dry mode off.
pub fn reconcile(cfg: &Config<'_>, ids: &[String]) -> Result<Report> {
    reconcile_inner(
        cfg,
        ids,
        Mode::Sync,
        crate::tags::video_id,
        |path, _, _, number, total| crate::tags::tag_library(cfg, path, number, total),
    )
}

/// Build the local cache only if every file already has the desired tags.
/// This entry point never edits the playlist, the map or any recording.
pub fn index(cfg: &Config<'_>, ids: &[String]) -> Result<Report> {
    ensure!(!cfg.dry, "indexing requires a writable cache");
    reconcile_inner(
        cfg,
        ids,
        Mode::Index,
        crate::tags::video_id,
        crate::tags::needs_tag,
    )
}

#[derive(PartialEq, Eq)]
enum Mode {
    Sync,
    Index,
    #[cfg(test)]
    Mock,
}

#[cfg(test)]
fn reconcile_with(
    cfg: &Config<'_>,
    ids: &[String],
    video_id: impl FnMut(&Path) -> Result<Option<String>>,
    tag: impl FnMut(&Path, &str, &str, usize, usize) -> Result<bool>,
) -> Result<Report> {
    reconcile_inner(cfg, ids, Mode::Mock, video_id, tag)
}

fn reconcile_inner(
    cfg: &Config<'_>,
    ids: &[String],
    mode: Mode,
    mut video_id: impl FnMut(&Path) -> Result<Option<String>>,
    mut tag: impl FnMut(&Path, &str, &str, usize, usize) -> Result<bool>,
) -> Result<Report> {
    let subdir = relative(cfg.subdir)?;
    let dest = cfg.root.join(subdir);
    let playlist_path = cfg.root.join(format!("{}.m3u", cfg.subdir));
    let map_path = cfg.dir.join("idmap.tsv");
    let replacements_path = cfg.dir.join("replacements.tsv");
    let cache_path = cfg.dir.join(CACHE_NAME);

    check_directory(cfg.root)?;
    check_directory(cfg.dir)?;
    check_directory(&dest)?;
    let native = matches!(mode, Mode::Sync | Mode::Index);
    if mode == Mode::Sync {
        crate::tags::recover(cfg)?;
        opus::recover(cfg)?;
    }
    let old_map = read_optional(&map_path)?;
    let old_playlist = read_optional(&playlist_path)?;
    let old_replacements = read_optional(&replacements_path)?;
    let old_cache = read_optional(&cache_path)?;
    let root = cfg.root.to_str().context("music root must be UTF-8")?;
    let cache = old_cache
        .as_deref()
        .and_then(|contents| serde_json::from_str::<Cache>(contents).ok())
        .filter(|cache| cache.root == root);

    let mut idmap = parse_tsv(old_map.as_deref(), "idmap.tsv")?;
    let replacements = parse_tsv(old_replacements.as_deref(), "replacements.tsv")?;
    if native {
        ensure!(
            !ids.is_empty()
                && ids
                    .iter()
                    .chain(idmap.keys())
                    .chain(replacements.keys())
                    .all(|id| crate::likes::valid_id(id)),
            "empty source or invalid media IDs"
        );
    }
    let mut known = HashSet::new();
    for rel in idmap.values() {
        ensure!(known.insert(rel.clone()), "duplicate path in idmap.tsv");
    }

    let mut scanned = BTreeMap::new();
    scan(cfg.root, &dest, &mut scanned)?;
    let mut files = scanned.clone();
    // The old playlist also records extras and replacements that have no map entry.
    for rel in known.iter().map(String::as_str).chain(
        old_playlist
            .as_deref()
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#')),
    ) {
        if !files.contains_key(rel) {
            let stamp = track_stamp(cfg.root, rel)?
                .with_context(|| format!("previously recorded audio file is missing: {rel}"))?;
            files.insert(rel.to_owned(), stamp);
        }
    }
    for rel in replacements.values() {
        if files.contains_key(rel) {
            continue;
        }
        if let Some(stamp) = track_stamp(cfg.root, rel)? {
            files.insert(rel.clone(), stamp);
        }
    }

    let mut map_contents = old_map.clone().unwrap_or_default();
    let mut unidentified = HashSet::new();
    let mut probed = 0;
    let mut added = 0;
    for (rel, stamp) in &scanned {
        let path = cfg.root.join(rel);
        if known.contains(rel) {
            if cfg.dry && cfg.audit {
                video_id(&path)?;
                probed += 1;
            }
            continue;
        }
        let cached = cache.as_ref().and_then(|cache| cache.tracks.get(rel));
        if !cfg.audit
            && cached.is_some_and(|entry| stamp.matches_cache(entry.stamp) && entry.unidentified)
        {
            unidentified.insert(rel.as_str());
            continue;
        }
        probed += 1;
        if let Some(id) = video_id(&path)? {
            ensure!(
                valid_id(&id) && (!native || crate::likes::valid_id(&id)),
                "invalid video ID in audio tag"
            );
            ensure!(!idmap.contains_key(&id), "duplicate video ID in audio tags");
            if !map_contents.is_empty() && !map_contents.ends_with('\n') {
                map_contents.push('\n');
            }
            map_contents.push_str(&format!("{id}\t{rel}\n"));
            idmap.insert(id, rel.clone());
            added += 1;
        } else {
            unidentified.insert(rel.as_str());
        }
    }

    let mut missing = Vec::new();
    let mut ordered = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut selected = HashSet::new();
    let mut replaced = 0;
    for id in ids {
        if !seen_ids.insert(id) {
            continue;
        }
        let direct = idmap.get(id);
        let rel = direct.or_else(|| replacements.get(id));
        if let Some(rel) = rel.filter(|rel| files.contains_key(*rel)) {
            if selected.insert(rel.as_str()) {
                ordered.push(rel.as_str());
                replaced += usize::from(direct.is_none());
            }
        } else {
            missing.push(id.clone());
        }
    }
    let from_playlist = ordered.len();
    ordered.extend(
        scanned
            .keys()
            .map(String::as_str)
            .filter(|rel| !selected.contains(rel)),
    );

    let mut playlist = String::new();
    for rel in &ordered {
        playlist.push_str(rel);
        playlist.push('\n');
    }
    let mut report = Report {
        tracks: ordered.len(),
        missing,
        changed: 0,
        fast: 0,
        indexed: 0,
        playlist_changed: old_playlist.as_deref() != Some(&playlist),
    };

    let tag_cache = cache.as_ref().filter(|cache| {
        !cfg.audit
            && mode != Mode::Index
            && cache.album == cfg.album
            && cache.artist == cfg.artist
            && cache.total == ordered.len()
    });
    let cached_tag = |rel: &str, number: usize, stamp: Stamp| {
        tag_cache
            .and_then(|cache| cache.tracks.get(rel))
            .is_some_and(|entry| entry.number == number && stamp.matches_cache(entry.stamp))
    };
    let check_state = || -> Result<()> {
        check_directory(cfg.dir)?;
        ensure!(
            read_optional(&map_path)? == old_map
                && read_optional(&playlist_path)? == old_playlist
                && read_optional(&replacements_path)? == old_replacements
                && read_optional(&cache_path)? == old_cache,
            "library state changed during reconciliation"
        );
        Ok(())
    };

    if cfg.dry && cfg.audit {
        for rel in ordered.iter().filter(|rel| !scanned.contains_key(**rel)) {
            video_id(&cfg.root.join(rel))?;
            probed += 1;
        }
    }
    if mode == Mode::Index {
        ensure!(
            added == 0 && !report.playlist_changed,
            "index refused a changed map or playlist"
        );
    }
    // A verified, entirely warm scan needs no second/third walk of the share.
    // Nothing is published or modified on this path.
    if mode == Mode::Sync
        && !cfg.dry
        && !report.playlist_changed
        && added == 0
        && probed == 0
        && ordered
            .iter()
            .enumerate()
            .all(|(i, rel)| cached_tag(rel, i + 1, files[*rel]))
    {
        return Ok(report);
    }
    // Complete all reads and revalidate the inventory before touching any tags.
    check_inventory(cfg.root, &dest, &files)?;
    check_state()?;
    if cfg.dry {
        let cached_tags = ordered
            .iter()
            .enumerate()
            .filter(|(index, rel)| cached_tag(rel, index + 1, files[**rel]))
            .count();
        eprintln!(
            "library dry-run: input={} unique={} duplicate_slots={} idmap={} added={} \
             replacements={} used={} scanned={} id_reads={} extras={} missing={} \
             tracks={} tag_cache_hits={} tag_candidates={} playlist_changed={}",
            ids.len(),
            seen_ids.len(),
            ids.len() - from_playlist - report.missing.len(),
            idmap.len(),
            added,
            replacements.len(),
            replaced,
            scanned.len(),
            probed,
            ordered.len() - from_playlist,
            report.missing.len(),
            report.tracks,
            cached_tags,
            report.tracks - cached_tags,
            report.playlist_changed,
        );
        return Ok(report);
    }

    let mut next_cache = Cache {
        root: root.to_owned(),
        album: cfg.album.to_owned(),
        artist: cfg.artist.to_owned(),
        total: ordered.len(),
        tracks: BTreeMap::new(),
    };
    for (index, rel) in ordered.into_iter().enumerate() {
        let number = index + 1;
        let mut stamp = files[rel];
        let path = cfg.root.join(rel);
        let is_opus = native
            && path
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("opus"))
            && Path::new(rel).starts_with(cfg.subdir);
        let old = cache
            .as_ref()
            .filter(|c| {
                !cfg.audit && mode != Mode::Index && c.album == cfg.album && c.artist == cfg.artist
            })
            .and_then(|c| c.tracks.get(rel))
            .filter(|entry| stamp.matches_cache(entry.stamp));
        let mut page = old.and_then(|e| e.page);
        if !cached_tag(rel, number, stamp) {
            ensure!(
                track_stamp(cfg.root, rel)? == Some(stamp),
                "audio changed before tagging"
            );
            let changed = if is_opus
                && let Some(previous) = old
                && let Some(hint) = page
                && previous.number.to_string().len() == number.to_string().len()
            {
                if previous.number != number {
                    page = Some(opus::renumber(
                        cfg,
                        rel,
                        stamp,
                        hint,
                        previous.number,
                        number,
                    )?);
                    report.fast += 1;
                    true
                } else {
                    false
                }
            } else {
                page = if is_opus {
                    opus::locate(&path, cfg.album, cfg.artist, number)?
                } else {
                    None
                };
                if page.is_some() {
                    false
                } else {
                    let changed = tag(&path, cfg.album, cfg.artist, number, report.tracks)?;
                    ensure!(
                        mode != Mode::Index || !changed,
                        "tag review required at position {number}"
                    );
                    if changed && is_opus {
                        page = opus::locate(&path, cfg.album, cfg.artist, number)?;
                    }
                    changed
                }
            };
            if changed {
                report.changed += 1;
                stamp = track_stamp(cfg.root, rel)?.context("audio disappeared after tagging")?;
                files.insert(rel.to_owned(), stamp);
            }
        }
        report.indexed += usize::from(page.is_some());
        next_cache.tracks.insert(
            rel.to_owned(),
            CachedTrack {
                stamp,
                number,
                unidentified: unidentified.contains(rel),
                page,
            },
        );
    }

    check_inventory(cfg.root, &dest, &files)?;
    check_state()?;
    let cache_bytes = serde_json::to_vec(&next_cache)?;
    if mode != Mode::Index {
        crate::atomic(&map_path, map_contents.as_bytes())?;
        crate::atomic(&playlist_path, playlist.as_bytes())?;
    }
    crate::atomic(&cache_path, &cache_bytes)?;
    Ok(report)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(char::is_control)
}

pub(crate) fn relative(value: &str) -> Result<&Path> {
    ensure!(
        !value.starts_with('#')
            && !value.contains('\\')
            && !value
                .split('/')
                .next()
                .is_some_and(|part| part.contains(':'))
            && (!cfg!(windows) || !value.contains(':'))
            && !value.chars().any(char::is_control)
            && value
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..")),
        "unsafe relative library path"
    );
    Ok(Path::new(value))
}

pub(crate) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "opus" | "m4a" | "mp3" | "ogg" | "webm" | "flac" | "aac" | "oga"
            )
        })
}

pub(crate) fn parse_tsv(contents: Option<&str>, name: &str) -> Result<HashMap<String, String>> {
    let mut rows = HashMap::new();
    for line in contents
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
    {
        let (id, rel) = line
            .split_once('\t')
            .with_context(|| format!("invalid row in {name}"))?;
        ensure!(valid_id(id), "invalid video ID in {name}");
        ensure!(is_audio(relative(rel)?), "non-audio path in {name}");
        ensure!(
            rows.insert(id.to_owned(), rel.to_owned()).is_none(),
            "duplicate ID in {name}"
        );
    }
    Ok(rows)
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            ensure!(
                !info.is_symlink(),
                "symlink in library path: {}",
                path.display()
            );
            Ok(Some(info))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("stat {}", path.display())),
    }
}

pub(crate) fn check_directory(path: &Path) -> Result<()> {
    ensure!(
        !path.components().any(|part| part == Component::ParentDir),
        "parent traversal in library directory"
    );
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if !dir.as_os_str().is_empty() {
            ensure!(
                metadata(dir)?.is_some_and(|info| info.is_dir()),
                "library directory unavailable: {}",
                dir.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<String>> {
    let Some(info) = metadata(path)? else {
        return Ok(None);
    };
    ensure!(
        info.is_file(),
        "not a regular library state file: {}",
        path.display()
    );
    Ok(Some(
        fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
    ))
}

fn track_stamp(root: &Path, rel: &str) -> Result<Option<Stamp>> {
    let path = relative(rel)?;
    ensure!(is_audio(path), "non-audio path in library");
    let mut parts = path.components().peekable();
    let mut current = root.to_path_buf();
    while let Some(part) = parts.next() {
        current.push(part);
        let Some(info) = metadata(&current)? else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            ensure!(info.is_file(), "not a regular audio file: {rel}");
            return Ok(Some(Stamp::from_metadata(&info)?));
        }
        ensure!(info.is_dir(), "not a directory in audio path: {rel}");
    }
    unreachable!("relative paths have at least one component")
}

pub(crate) fn scan(root: &Path, dest: &Path, files: &mut BTreeMap<String, Stamp>) -> Result<()> {
    let mut dirs = vec![dest.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("scan {}", dir.display()))? {
            let path = entry?.path();
            let info = metadata(&path)?.context("library entry disappeared during scan")?;
            if info.is_dir() {
                dirs.push(path);
            } else if is_audio(&path) {
                ensure!(info.is_file(), "non-regular audio entry");
                let rel = path
                    .strip_prefix(root)?
                    .to_str()
                    .context("audio path must be UTF-8")?;
                relative(rel)?;
                files.insert(rel.to_owned(), Stamp::from_metadata(&info)?);
            }
        }
    }
    Ok(())
}

fn check_inventory(root: &Path, dest: &Path, files: &BTreeMap<String, Stamp>) -> Result<()> {
    check_directory(dest)?;
    for (rel, stamp) in files {
        ensure!(
            track_stamp(root, rel)? == Some(*stamp),
            "audio inventory changed during reconciliation: {rel}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        music: std::path::PathBuf,
        config: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let music = base.join("music");
            let config = base.join("config");
            fs::create_dir_all(music.join("YTM")).unwrap();
            fs::create_dir(&config).unwrap();
            Self {
                _temp: temp,
                music,
                config,
            }
        }

        fn cfg(&self) -> Config<'_> {
            Config {
                root: &self.music,
                dir: &self.config,
                subdir: "YTM",
                album: "Album",
                artist: "Artist",
                dry: false,
                audit: false,
            }
        }

        fn file(&self, rel: &str) -> std::path::PathBuf {
            let path = self.music.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "synthetic").unwrap();
            path
        }

        fn map(&self, contents: &str) {
            fs::write(self.config.join("idmap.tsv"), contents).unwrap();
        }

        fn replacements(&self, contents: &str) {
            fs::write(self.config.join("replacements.tsv"), contents).unwrap();
        }

        fn playlist(&self) -> std::path::PathBuf {
            self.music.join("YTM.m3u")
        }
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn none(_: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    fn no_tag(_: &Path, _: &str, _: &str, _: usize, _: usize) -> Result<bool> {
        panic!("unexpected tag call")
    }

    #[test]
    fn preserves_map_and_playlist_order_with_replacements_and_extras() {
        let f = Fixture::new();
        let direct = f.file("YTM/old.opus");
        f.file("YTM/unused.FLAC");
        f.file("YTM/B/extra.mp3");
        f.file("YTM/Вложение/ручной: трек.oga");
        f.file("alternates/replacement.m4a");
        f.file("YTM/new.ogg");
        f.file("YTM/ignored.jpg");
        f.map("old\tYTM/old.opus\r\nunused\tYTM/unused.FLAC");
        f.replacements(
            "old\talternates/replacement.m4a\noriginal\talternates/replacement.m4a\n\
             alias\talternates/replacement.m4a\nstale\talternates/gone.m4a\n",
        );
        let mut tagged = Vec::new();
        let report = reconcile_with(
            &f.cfg(),
            &ids(&["original", "old", "new", "alias", "old", "absent", "stale"]),
            |path| {
                assert_ne!(path, direct);
                Ok((path.ends_with("new.ogg")).then(|| "new".to_owned()))
            },
            |path, album, artist, num, total| {
                assert_eq!((album, artist, total), ("Album", "Artist", 6));
                tagged.push((path.strip_prefix(&f.music)?.to_owned(), num));
                Ok(path == direct)
            },
        )
        .unwrap();

        let expected = [
            "alternates/replacement.m4a",
            "YTM/old.opus",
            "YTM/new.ogg",
            "YTM/B/extra.mp3",
            "YTM/unused.FLAC",
            "YTM/Вложение/ручной: трек.oga",
        ];
        assert_eq!(report.tracks, expected.len());
        assert_eq!(report.missing, ["absent", "stale"]);
        assert_eq!(report.changed, 1);
        assert!(report.playlist_changed);
        assert_eq!(
            fs::read_to_string(f.playlist()).unwrap(),
            expected.join("\n") + "\n"
        );
        assert_eq!(
            tagged,
            expected
                .iter()
                .enumerate()
                .map(|(index, path)| (Path::new(path).to_owned(), index + 1))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(f.config.join("idmap.tsv")).unwrap(),
            "old\tYTM/old.opus\r\nunused\tYTM/unused.FLAC\nnew\tYTM/new.ogg\n"
        );
    }

    #[test]
    fn dry_audit_reads_ids_without_writing_any_state_or_tags() {
        let f = Fixture::new();
        let old_track = f.file("YTM/old.opus");
        let new_track = f.file("YTM/new.opus");
        f.file("elsewhere/replacement.opus");
        f.map("old\tYTM/old.opus\n");
        f.replacements("original\telsewhere/replacement.opus\n");
        fs::write(f.playlist(), "YTM/old.opus\n").unwrap();
        let paths = [
            old_track,
            new_track,
            f.music.join("elsewhere/replacement.opus"),
            f.playlist(),
            f.config.join("idmap.tsv"),
            f.config.join("replacements.tsv"),
        ];
        let before = paths.each_ref().map(|path| {
            (
                fs::read(path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        });
        let mut cfg = f.cfg();
        cfg.dry = true;
        cfg.audit = true;
        let mut reads = 0;
        let report = reconcile_with(
            &cfg,
            &ids(&["new", "original", "missing", "missing"]),
            |path| {
                reads += 1;
                Ok(path.ends_with("new.opus").then(|| "new".to_owned()))
            },
            no_tag,
        )
        .unwrap();
        assert_eq!(reads, 3);
        assert_eq!(report.changed, 0);
        assert_eq!(report.missing, ["missing"]);
        assert!(report.playlist_changed);
        assert!(!f.config.join(CACHE_NAME).exists());
        for (path, (contents, modified)) in paths.iter().zip(before) {
            assert_eq!(fs::read(path).unwrap(), contents);
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_tracks_writes_order_total_metadata_and_album_and_audit_bypasses_it() {
        let f = Fixture::new();
        let a = f.file("YTM/a.opus");
        let b = f.file("YTM/b.opus");
        let extra = f.file("YTM/extra.opus");
        f.map("a\tYTM/a.opus\nb\tYTM/b.opus\n");
        let calls = RefCell::new(Vec::new());
        let run = |cfg: &Config<'_>, order: &[&str], write: bool| {
            let mut scanned = 0;
            let report = reconcile_with(
                cfg,
                &ids(order),
                |_| {
                    scanned += 1;
                    Ok(None)
                },
                |path, _, _, _, _| {
                    calls.borrow_mut().push(path.to_owned());
                    if write {
                        fs::write(path, "synthetically tagged")?;
                    }
                    Ok(write)
                },
            )
            .unwrap();
            (scanned, std::mem::take(&mut *calls.borrow_mut()), report)
        };
        let mut cfg = f.cfg();
        let first = run(&cfg, &["a", "b"], true);
        let all = vec![a.clone(), b.clone(), extra.clone()];
        assert_eq!(first.0, 1);
        assert_eq!(first.1, all);
        assert_eq!(first.2.changed, 3);

        let cached = run(&cfg, &["a", "b"], false);
        assert_eq!(cached.0, 0);
        assert!(cached.1.is_empty());
        assert_eq!(cached.2.changed, 0);
        assert!(!cached.2.playlist_changed);

        let reordered = run(&cfg, &["b", "a"], false);
        assert_eq!(reordered.1, [b.clone(), a.clone()]);
        assert!(reordered.2.playlist_changed);

        fs::write(&extra, "new size").unwrap();
        let touched = run(&cfg, &["b", "a"], false);
        assert_eq!(touched.0, 1);
        assert_eq!(touched.1, std::slice::from_ref(&extra));

        fs::File::open(&a)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            )
            .unwrap();
        let touched = run(&cfg, &["b", "a"], false);
        assert_eq!(touched.1, std::slice::from_ref(&a));

        cfg.album = "New album";
        assert_eq!(run(&cfg, &["b", "a"], false).1.len(), 3);
        cfg.artist = "New artist";
        assert_eq!(run(&cfg, &["b", "a"], false).1.len(), 3);
        cfg.audit = true;
        let audit = run(&cfg, &["b", "a"], false);
        assert_eq!(audit.0, 1);
        assert_eq!(audit.1, [b.clone(), a.clone(), extra.clone()]);
        cfg.audit = false;

        let added = f.file("YTM/last.opus");
        let longer = run(&cfg, &["b", "a"], false);
        assert_eq!(longer.1, [b, a, extra, added]);
    }

    #[cfg(unix)]
    #[test]
    fn warm_cache_revalidates_legacy_entries_and_same_stamp_replacements() -> Result<()> {
        let f = Fixture::new();
        let path = f.file("YTM/track.mp3");
        let ids = ids(&["AbCd-09_1xQ"]);
        f.map("AbCd-09_1xQ\tYTM/track.mp3\n");
        let cfg = f.cfg();
        let calls = std::cell::Cell::new(0);
        let run = || {
            reconcile_inner(&cfg, &ids, Mode::Sync, none, |_, _, _, _, _| {
                calls.set(calls.get() + 1);
                Ok(false)
            })
        };
        run()?;
        run()?;
        assert_eq!(calls.get(), 1);

        let cache = f.config.join(CACHE_NAME);
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&cache)?)?;
        legacy["tracks"]["YTM/track.mp3"]["stamp"]
            .as_object_mut()
            .unwrap()
            .remove("identity");
        fs::write(&cache, serde_json::to_vec(&legacy)?)?;
        run()?;
        run()?;
        assert_eq!(calls.get(), 2);

        let before = fs::metadata(&path)?;
        let replacement = f.music.join("replacement");
        fs::write(&replacement, b"different")?;
        fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_times(fs::FileTimes::new().set_modified(before.modified()?))?;
        fs::rename(replacement, &path)?;
        let after = fs::metadata(&path)?;
        assert_eq!(
            (before.len(), before.modified()?),
            (after.len(), after.modified()?)
        );
        assert_ne!(
            FileIdentity::from_metadata(&before),
            FileIdentity::from_metadata(&after)
        );
        run()?;
        run()?;
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[test]
    fn missing_map_entries_and_previous_extras_stop_before_tagging() {
        let f = Fixture::new();
        f.file("YTM/keep.opus");
        f.map("gone\tYTM/gone.opus\n");
        let cfg = f.cfg();
        let error = reconcile_with(&cfg, &[], none, no_tag).unwrap_err();
        assert!(error.to_string().contains("previously recorded"));
        assert!(!f.playlist().exists());
        assert_eq!(
            fs::read_to_string(f.config.join("idmap.tsv")).unwrap(),
            "gone\tYTM/gone.opus\n"
        );

        f.map("keep\tYTM/keep.opus\n");
        let playlist = "YTM/keep.opus\nYTM/old-extra.opus\n";
        fs::write(f.playlist(), playlist).unwrap();
        let error = reconcile_with(&cfg, &ids(&["keep"]), none, no_tag).unwrap_err();
        assert!(error.to_string().contains("previously recorded"));
        assert_eq!(fs::read_to_string(f.playlist()).unwrap(), playlist);
        assert!(!f.config.join(CACHE_NAME).exists());
    }

    #[test]
    fn disappearance_during_probe_stops_before_writes() {
        let f = Fixture::new();
        let old = f.file("YTM/old.opus");
        f.file("YTM/new.opus");
        f.map("old\tYTM/old.opus\n");
        let error = reconcile_with(
            &f.cfg(),
            &ids(&["old", "new"]),
            |_| {
                fs::remove_file(&old)?;
                Ok(Some("new".to_owned()))
            },
            no_tag,
        )
        .unwrap_err();
        assert!(error.to_string().contains("inventory changed"));
        assert_eq!(
            fs::read_to_string(f.config.join("idmap.tsv")).unwrap(),
            "old\tYTM/old.opus\n"
        );
        assert!(!f.playlist().exists());
    }

    #[test]
    fn rejects_traversal_and_ambiguous_mappings() {
        let f = Fixture::new();
        f.file("YTM/song.opus");
        let cfg = f.cfg();
        for row in [
            "a\t../escape.opus\n",
            "a\t/escape.opus\n",
            "a\tYTM/../escape.opus\n",
            "a\tYTM\\escape.opus\n",
            "a\tYTM/song.opus\na\tYTM/song.opus\n",
            "a\tYTM/song.opus\nb\tYTM/song.opus\n",
        ] {
            f.map(row);
            assert!(reconcile_with(&cfg, &[], none, no_tag).is_err());
            assert_eq!(fs::read_to_string(f.config.join("idmap.tsv")).unwrap(), row);
            assert!(!f.playlist().exists());
        }

        f.map("a\tYTM/song.opus\n");
        f.file("YTM/another.opus");
        let error = reconcile_with(&cfg, &[], |_| Ok(Some("a".to_owned())), no_tag).unwrap_err();
        assert!(error.to_string().contains("duplicate video ID"));

        f.replacements("unused\t../escape.opus\n");
        assert!(reconcile_with(&cfg, &[], none, no_tag).is_err());
        assert!(!f.playlist().exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_in_audio_paths_and_state_files() {
        use std::os::unix::fs::symlink;

        let f = Fixture::new();
        let target = f.file("elsewhere/target.opus");
        let link = f.music.join("YTM/link");
        symlink(target.parent().unwrap(), &link).unwrap();
        assert!(reconcile_with(&f.cfg(), &[], none, no_tag).is_err());
        fs::remove_file(link).unwrap();

        let map_link = f.config.join("idmap.tsv");
        symlink(&target, &map_link).unwrap();
        assert!(reconcile_with(&f.cfg(), &[], none, no_tag).is_err());
        fs::remove_file(map_link).unwrap();

        let outside_link = f.music.join("outside-link");
        symlink(target.parent().unwrap(), &outside_link).unwrap();
        f.replacements("a\toutside-link/target.opus\n");
        assert!(reconcile_with(&f.cfg(), &[], none, no_tag).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "synthetic");
        assert!(!f.playlist().exists());
    }

    #[test]
    fn missing_destination_and_tag_error_leave_state_unpublished() {
        let f = Fixture::new();
        let cfg = f.cfg();
        fs::remove_dir(f.music.join("YTM")).unwrap();
        assert!(reconcile_with(&cfg, &[], none, no_tag).is_err());
        assert!(!f.playlist().exists());
        f.file("YTM/new.opus");
        let error = reconcile_with(
            &cfg,
            &ids(&["new"]),
            |_| Ok(Some("new".to_owned())),
            |_, _, _, _, _| anyhow::bail!("synthetic tag error"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "synthetic tag error");
        assert!(!f.playlist().exists());
        assert!(!f.config.join("idmap.tsv").exists());
        assert!(!f.config.join(CACHE_NAME).exists());
    }
}
