use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::mp4::{AtomData, AtomIdent, Mp4Codec, Mp4File};
use lofty::mpeg::{Layer, MpegFile};
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tempfile::{Builder, TempPath};

use crate::library::{Config, check_directory, is_audio, parse_tsv, read_optional, relative, scan};
use crate::likes::valid_id;
use crate::tags::same_file;

const MAP: &str = "idmap.tsv";
const REPLACEMENTS: &str = "replacements.tsv";
const JOURNAL: &str = "intake.pending.json";
const STAGE_PREFIX: &str = ".ytm-intake-";

/// Import already-missing Main IDs. The caller holds the main process's
/// .ytm-sync.lock for writes. Pass an empty ID slice to recover a pending
/// import before reconciliation, even when the inbox is unavailable.
/// Producers must publish finished files by rename, or hold an exclusive lock
/// while writing the final name. In dry mode the number of committed files is zero.
pub fn import(cfg: &Config<'_>, inbox: &Path, ids: &[String], min_kbps: u32) -> Result<usize> {
    ensure!(ids.iter().all(|id| valid_id(id)), "invalid Main video ID");
    let subdir = relative(cfg.subdir)?;
    check_directory(cfg.root)?;
    check_directory(cfg.dir)?;
    check_directory(&cfg.root.join(subdir))?;
    let root = cfg.root.canonicalize()?;
    let dest = root.join(subdir);
    let journal = cfg.dir.join(JOURNAL);
    let mut count = 0;
    if let Some(record) = read_optional(&journal)? {
        ensure!(!cfg.dry, "pending intake requires writable recovery");
        let pending: Pending = serde_json::from_str(&record)?;
        ensure!(
            !occupied_ids(&root, &dest, Some(&pending.rel))?.contains(&pending.id),
            "pending intake ID already exists elsewhere in the library"
        );
        count += usize::from(pending.finish(cfg, &root, &dest)?);
    }

    if ids.is_empty() {
        return Ok(count);
    }

    check_directory(inbox)?;
    let inbox = std::path::absolute(inbox)?;
    let inbox_dir = local::directory(&inbox)?;
    ensure!(
        !local::contains(&root, &inbox)?
            && !local::contains(&inbox, &root)?
            && !local::contains(&inbox, &cfg.dir.canonicalize()?)?,
        "intake inbox overlaps library or state"
    );

    let (_, mapped, replacements) = read_state(cfg)?;
    let wanted: HashSet<_> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| !mapped.contains_key(*id) && !replacements.contains_key(*id))
        .collect();
    if wanted.is_empty() {
        return Ok(count);
    }

    let mut inbox_candidates = Vec::new();
    for entry in fs::read_dir(&inbox)? {
        let name = entry?.file_name();
        if let Some(id) = audio_id(Path::new(&name))
            .filter(|id| wanted.contains(id))
            .map(str::to_owned)
        {
            inbox_candidates.push((id, name));
        }
    }
    if inbox_candidates.is_empty() {
        return Ok(count);
    }

    let occupied = occupied_ids(&root, &dest, None)?;
    let mut candidates = BTreeMap::new();
    for (id, name) in inbox_candidates {
        if !occupied.contains(&id) {
            ensure!(
                !candidates.contains_key(&id),
                "ambiguous inbox files for {id}"
            );
            candidates.insert(id, name);
        }
    }

    let claimed: HashSet<_> = mapped.values().chain(replacements.values()).collect();
    for (id, name) in candidates {
        let name_str = name.to_str().context("inbox audio name must be UTF-8")?;
        let rel = format!("{}/{name_str}", cfg.subdir);
        if claimed.contains(&rel) {
            continue;
        }
        let source_path = inbox.join(&name);
        let before = fs::symlink_metadata(&source_path)?;
        ensure!(before.is_file(), "not a regular inbox file for {id}");
        let mut source = local::open(&inbox_dir, &name, false)?;
        source.try_lock_shared().context("inbox file is in use")?;
        ensure!(
            local::single_link(&before) && same_file(&before, &source.metadata()?),
            "inbox file changed or has additional links"
        );
        // Reject low-quality lossy audio on the local disk before staging on the NAS.
        // Another eligible recording in the same batch can still be imported.
        if cfg.dry || min_kbps != 0 {
            let rate = validate_audio(&mut source, Path::new(name_str), &id)?;
            unchanged(&source_path, &source, &before)?;
            if let Some(rate) = rate
                && rate < min_kbps
            {
                eprintln!("local inbox: skipped lossy audio ({rate} kbps, minimum {min_kbps})");
                continue;
            }
            if cfg.dry {
                continue;
            }
            source.rewind()?;
        }

        check_directory(&dest)?;
        let mut builder = Builder::new();
        builder.prefix(STAGE_PREFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o644));
        }
        let mut staged = builder.tempfile_in(&dest)?;
        let copied = io::copy(
            &mut (&mut source).take(before.len().saturating_add(1)),
            &mut staged,
        )?;
        ensure!(
            copied == before.len(),
            "inbox file size changed during copy"
        );
        let rate = validate_audio(staged.as_file_mut(), Path::new(name_str), &id)?;
        ensure!(
            rate.is_none_or(|r| r >= min_kbps),
            "staged bitrate below minimum"
        );
        let pending = Pending {
            root: root.clone(),
            rel,
            id,
            stage: staged
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid staging name")?
                .to_owned(),
            sha1: fingerprint(staged.as_file_mut())?,
        };
        unchanged(&source_path, &source, &before)?;
        staged.as_file().sync_all()?;
        local::directory(&dest)?.sync_all()?;
        let bytes = serde_json::to_vec(&pending)?;
        // Atomic can return an error after its rename, so preserve the stage
        // as soon as the journal might refer to it.
        staged.keep()?;
        crate::atomic(&journal, &bytes)?;
        count += usize::from(pending.finish(cfg, &root, &dest)?);
    }
    Ok(count)
}

fn audio_id(name: &Path) -> Option<&str> {
    let stem = name.file_stem()?.to_str()?;
    (valid_id(stem) && is_audio(name)).then_some(stem)
}

fn occupied_ids(root: &Path, dest: &Path, except: Option<&str>) -> Result<HashSet<String>> {
    let mut files = BTreeMap::new();
    scan(root, dest, &mut files)?;
    Ok(files
        .keys()
        .filter(|rel| Some(rel.as_str()) != except)
        .filter_map(|rel| audio_id(Path::new(rel)))
        .map(str::to_owned)
        .collect())
}

fn unchanged(path: &Path, file: &File, before: &Metadata) -> Result<()> {
    check_directory(path.parent().context("inbox file needs a parent")?)?;
    ensure!(
        same_file(before, &file.metadata()?) && same_file(before, &fs::symlink_metadata(path)?),
        "inbox file changed during intake"
    );
    Ok(())
}

type IdMap = HashMap<String, String>;

fn read_state(cfg: &Config<'_>) -> Result<(String, IdMap, IdMap)> {
    check_directory(cfg.dir)?;
    let contents = read_optional(&cfg.dir.join(MAP))?.unwrap_or_default();
    let mapped = parse_tsv(Some(&contents), MAP)?;
    let replacements = read_optional(&cfg.dir.join(REPLACEMENTS))?;
    let replacements = parse_tsv(replacements.as_deref(), REPLACEMENTS)?;
    ensure!(
        mapped.values().collect::<HashSet<_>>().len() == mapped.len()
            && mapped
                .keys()
                .chain(replacements.keys())
                .all(|id| valid_id(id)),
        "invalid library state for intake"
    );
    Ok((contents, mapped, replacements))
}

#[derive(Serialize, Deserialize)]
struct Pending {
    root: PathBuf,
    rel: String,
    id: String,
    stage: String,
    sha1: [u8; 20],
}

impl Pending {
    fn finish(&self, cfg: &Config<'_>, root: &Path, dest: &Path) -> Result<bool> {
        let target = root.join(relative(&self.rel)?);
        let name = target.file_name().context("missing intake target name")?;
        ensure!(
            self.root == root
                && target.parent() == Some(dest)
                && audio_id(Path::new(name)) == Some(&self.id)
                && self.stage.starts_with(STAGE_PREFIX)
                && relative(&self.stage)?.file_name().and_then(|s| s.to_str()) == Some(&self.stage),
            "invalid intake journal"
        );
        let (mut contents, mapped, replacements) = read_state(cfg)?;
        let committed = mapped.get(&self.id) == Some(&self.rel);
        ensure!(
            (!mapped.contains_key(&self.id) || committed)
                && !mapped
                    .iter()
                    .any(|(id, rel)| id != &self.id && rel == &self.rel)
                && !replacements.contains_key(&self.id)
                && !replacements.values().any(|rel| rel == &self.rel),
            "intake conflicts with library state"
        );

        let directory = local::directory(dest)?;
        let staged = dest.join(&self.stage);
        let saved = regular_metadata(&target)?;
        if let Some(stage) = regular_metadata(&staged)? {
            if let Some(saved) = saved {
                // tempfile may have linked the target and crashed before unlinking the stage.
                ensure!(same_file(&stage, &saved), "intake target already exists");
                self.verify(&directory, name, &saved)?;
                fs::remove_file(&staged)?;
            } else {
                ensure!(!committed, "mapped intake target disappeared");
                self.verify(&directory, self.stage.as_ref(), &stage)?;
                if let Err(error) = TempPath::try_from_path(staged)?.persist_noclobber(&target) {
                    let tempfile::PathPersistError { error, path } = error;
                    path.keep()?;
                    return Err(error).context("publishing intake audio without overwrite");
                }
            }
        } else {
            let saved = saved.context("pending intake audio is missing")?;
            self.verify(&directory, name, &saved)?;
        }
        directory.sync_all()?;

        if !committed {
            if !contents.is_empty() && !contents.ends_with('\n') {
                contents.push('\n');
            }
            contents.push_str(&format!("{}\t{}\n", self.id, self.rel));
            crate::atomic(&cfg.dir.join(MAP), contents.as_bytes())?;
        }
        fs::remove_file(cfg.dir.join(JOURNAL))?;
        File::open(cfg.dir)?.sync_all()?;
        Ok(!committed)
    }

    fn verify(&self, directory: &File, name: &std::ffi::OsStr, before: &Metadata) -> Result<()> {
        let mut file = local::open(directory, name, false)?;
        // SMB may refresh a just-closed temporary file's last-write time
        // on the next OPEN. Pin its identity and size across OPEN, then
        // compare the persisted bytes and all timestamps while reading.
        let opened = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                (before.dev(), before.ino(), before.nlink())
                    == (opened.dev(), opened.ino(), opened.nlink()),
                "pending intake audio replaced"
            );
        }
        ensure!(
            before.len() == opened.len()
                && fingerprint(&mut file)? == self.sha1
                && same_file(&opened, &file.metadata()?)
                && same_file(&opened, &local::open(directory, name, false)?.metadata()?),
            "pending intake audio changed"
        );
        Ok(())
    }
}

fn regular_metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => bail!("not a regular intake file: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn fingerprint(file: &mut File) -> Result<[u8; 20]> {
    file.rewind()?;
    let mut hash = Sha1::new();
    io::copy(file, &mut hash)?;
    Ok(hash.finalize().into())
}

/// None is lossless. An unknown lossy bitrate is treated as zero.
fn validate_audio(file: &mut File, name: &Path, id: &str) -> Result<Option<u32>> {
    file.rewind()?;
    let options = ParseOptions::new()
        .parsing_mode(ParsingMode::Strict)
        .read_cover_art(false)
        .implicit_conversions(false);
    let probe = Probe::new(&mut *file).options(options).guess_file_type()?;
    let ext = name
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let kind = probe.file_type().context("unknown intake audio format")?;
    ensure!(
        matches!(
            (ext.to_ascii_lowercase().as_str(), kind),
            ("opus" | "ogg" | "oga", FileType::Opus)
                | ("ogg" | "oga", FileType::Vorbis)
                | ("flac", FileType::Flac)
                | ("m4a", FileType::Mp4)
                | ("mp3", FileType::Mpeg)
        ),
        "unsupported audio format or extension mismatch"
    );

    let audio = probe.read()?;
    let props = audio.properties();
    let mut lossless = kind == FileType::Flac;
    ensure!(
        props.sample_rate().unwrap_or_default() > 0
            && props.channels().unwrap_or_default() > 0
            && !props.duration().is_zero(),
        "missing audio samples or properties"
    );
    if kind != FileType::Mp4 {
        for item in audio.tags().iter().flat_map(|tag| tag.items()) {
            let key = match item.key() {
                ItemKey::PodcastUrl => "purl",
                ItemKey::Comment => "comment",
                ItemKey::Unknown(key) => key,
                _ => continue,
            };
            check_identity(
                key,
                item.value().text().or_else(|| item.value().locator()),
                id,
            )?;
        }
    }

    file.rewind()?;
    match kind {
        FileType::Mp4 => {
            let audio = Mp4File::read_from(file, options)?;
            ensure!(
                matches!(audio.properties().codec(), Mp4Codec::AAC | Mp4Codec::ALAC)
                    && !audio.properties().is_drm_protected(),
                "unsupported M4A codec or protected audio"
            );
            lossless = matches!(audio.properties().codec(), Mp4Codec::ALAC);
            if let Some(tag) = audio.ilst() {
                for atom in tag {
                    let key = match atom.ident() {
                        AtomIdent::Fourcc([b'p', b'u', b'r', b'l']) => "purl",
                        AtomIdent::Fourcc([0xa9, b'c', b'm', b't']) => "comment",
                        AtomIdent::Freeform { name, .. } => name,
                        _ => continue,
                    };
                    for data in atom.data() {
                        let value = match data {
                            AtomData::UTF8(s) | AtomData::UTF16(s) => Some(s.as_str()),
                            AtomData::Unknown { data, .. } => std::str::from_utf8(data).ok(),
                            _ => None,
                        };
                        check_identity(key, value, id)?;
                    }
                }
            }
            check_mp4_boxes(file, 0, file.metadata()?.len(), id, b"root")?;
        }
        FileType::Mpeg => {
            let audio = MpegFile::read_from(file, options)?;
            ensure!(
                audio.properties().layer() == &Layer::Layer3,
                "expected MP3 audio"
            );
            if let Some(tag) = audio.id3v2() {
                check_id3(tag, id)?;
            }
        }
        FileType::Flac => {
            let audio = lofty::flac::FlacFile::read_from(file, options)?;
            if let Some(tag) = audio.id3v2() {
                check_id3(tag, id)?;
            }
        }
        FileType::Opus | FileType::Vorbis => check_ogg_end(file)?,
        _ => unreachable!("audio formats were checked"),
    }
    Ok((!lossless).then(|| props.audio_bitrate().unwrap_or_default()))
}

fn check_id3(tag: &Id3v2Tag, id: &str) -> Result<()> {
    for frame in tag {
        match frame {
            Frame::UserText(frame) => check_identity(&frame.description, Some(&frame.content), id)?,
            Frame::UserUrl(frame) => check_identity(&frame.description, Some(&frame.content), id)?,
            _ => {}
        }
    }
    Ok(())
}

fn check_identity(key: &str, value: Option<&str>, id: &str) -> Result<()> {
    if key.eq_ignore_ascii_case("video_id") {
        ensure!(
            value.map(str::trim) == Some(id),
            "invalid or conflicting video_id tag"
        );
    } else if ["purl", "comment", "description"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
        && let Some(value) = value
    {
        for (pos, _) in value.match_indices(['?', '&']) {
            if let Some(tail) = value[pos + 1..].strip_prefix("v=") {
                let found = tail
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                    .next()
                    .unwrap_or_default();
                if valid_id(found) {
                    ensure!(found == id, "conflicting video ID in audio tags");
                }
            }
        }
    }
    Ok(())
}

fn check_ogg_end(file: &mut File) -> Result<()> {
    let len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut end = false;
    let mut serial = None;
    for sequence in 0.. {
        if reader.stream_position()? == len {
            break;
        }
        ensure!(!end, "multiple Ogg streams");
        let page = ogg_pager::Page::read(&mut reader)?;
        let header = page.header();
        ensure!(
            header.stream_serial == *serial.get_or_insert(header.stream_serial)
                && header.sequence_number == sequence,
            "incomplete Ogg stream"
        );
        end = header.header_type_flag() & 4 != 0;
    }
    ensure!(end, "missing final Ogg page");
    Ok(())
}

use crate::tags::{Mp4Box, mp4_boxes};

fn check_mp4_boxes(
    file: &mut File,
    start: u64,
    end: u64,
    id: &str,
    parent: &[u8; 4],
) -> Result<()> {
    let boxes = mp4_boxes(file, start, end)?;
    if parent == b"root" {
        ensure!(
            boxes.iter().filter(|b| &b.id == b"moov").count() == 1
                && boxes.iter().any(|b| &b.id == b"mdat" && b.end > b.body)
                && !boxes.iter().any(|b| &b.id == b"moof"),
            "incomplete or fragmented M4A"
        );
    }
    for atom in boxes {
        match (parent, &atom.id) {
            (b"root", b"moov") | (b"moov", b"udta") => {
                check_mp4_boxes(file, atom.body, atom.end, id, &atom.id)?;
            }
            (b"moov" | b"udta", b"meta") => check_indexed_metadata(file, atom, id)?,
            _ => {}
        }
    }
    Ok(())
}

// Lofty's native ilst handles named atoms. QuickTime mdta also uses numbered atoms.
fn check_indexed_metadata(file: &mut File, meta: Mp4Box, id: &str) -> Result<()> {
    ensure!(meta.end - meta.body >= 4, "truncated M4A metadata");
    file.seek(SeekFrom::Start(meta.body))?;
    let mut flags = [0; 4];
    file.read_exact(&mut flags)?;
    let start = if flags == [0; 4] {
        meta.body + 4
    } else {
        meta.body
    };
    let boxes = mp4_boxes(file, start, meta.end)?;
    for keys in boxes.iter().filter(|b| &b.id == b"keys") {
        ensure!(keys.end - keys.body >= 8, "truncated M4A metadata keys");
        let fields = mp4_boxes(file, keys.body + 8, keys.end)?;
        file.seek(SeekFrom::Start(keys.body + 4))?;
        let mut count = [0; 4];
        file.read_exact(&mut count)?;
        ensure!(
            fields.len() == u32::from_be_bytes(count) as usize,
            "invalid M4A metadata key count"
        );
        for (index, key) in fields.iter().enumerate() {
            if &key.id != b"mdta" || key.end - key.body > "description".len() as u64 {
                continue;
            }
            file.seek(SeekFrom::Start(key.body))?;
            let mut field = [0; "description".len()];
            let field = &mut field[..(key.end - key.body) as usize];
            file.read_exact(field)?;
            let Ok(key) = std::str::from_utf8(field) else {
                continue;
            };
            if !["video_id", "purl", "comment", "description"]
                .iter()
                .any(|k| key.eq_ignore_ascii_case(k))
            {
                continue;
            }
            let index = u32::try_from(index + 1)?.to_be_bytes();
            for list in boxes.iter().filter(|b| &b.id == b"ilst") {
                for atom in mp4_boxes(file, list.body, list.end)?
                    .iter()
                    .filter(|b| b.id == index)
                {
                    for data in mp4_boxes(file, atom.body, atom.end)?
                        .iter()
                        .filter(|b| &b.id == b"data")
                    {
                        ensure!(
                            (8..=1024 * 1024).contains(&(data.end - data.body)),
                            "invalid M4A identity metadata length"
                        );
                        file.seek(SeekFrom::Start(data.body + 8))?;
                        let mut bytes = vec![0; (data.end - data.body - 8) as usize];
                        file.read_exact(&mut bytes)?;
                        let value = std::str::from_utf8(&bytes)
                            .context("unsupported M4A identity metadata")?;
                        check_identity(key, Some(value), id)?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
mod local {
    use super::*;
    use rustix::fs::{Mode, OFlags, openat};
    use std::ffi::OsStr;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    pub(super) fn open(dir: &File, name: &OsStr, directory: bool) -> Result<File> {
        let mut flags = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::RDONLY;
        if directory {
            flags |= OFlags::DIRECTORY;
        }
        let file = File::from(openat(dir, name, flags, Mode::empty())?);
        ensure!(
            directory || file.metadata()?.is_file(),
            "not a regular intake file"
        );
        Ok(file)
    }

    pub(super) fn directory(path: &Path) -> Result<File> {
        ensure!(path.is_absolute(), "intake directory must be absolute");
        let mut dir = File::open("/")?;
        for component in path.components().skip(1) {
            let Component::Normal(name) = component else {
                bail!("invalid intake directory")
            };
            dir = open(&dir, name, true)?;
        }
        Ok(dir)
    }

    pub(super) fn contains(parent: &Path, path: &Path) -> Result<bool> {
        let parent = fs::symlink_metadata(parent)?;
        for ancestor in path.ancestors() {
            let child = fs::symlink_metadata(ancestor)?;
            if (parent.dev(), parent.ino()) == (child.dev(), child.ino()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn single_link(meta: &Metadata) -> bool {
        meta.nlink() == 1
    }
}

#[cfg(not(unix))]
mod local {
    use super::*;

    pub(super) fn open(_: &File, _: &std::ffi::OsStr, _: bool) -> Result<File> {
        bail!("safe intake file opening is unsupported on this platform")
    }

    pub(super) fn directory(_: &Path) -> Result<File> {
        bail!("safe intake directory opening is unsupported on this platform")
    }

    pub(super) fn contains(_: &Path, _: &Path) -> Result<bool> {
        bail!("safe intake directory opening is unsupported on this platform")
    }

    pub(super) fn single_link(_: &Metadata) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogg_pager::paginate;

    const ID: &str = "AbCd-09_1xQ";
    const OTHER: &str = "ZbCd-09_1xQ";
    const NAME: &str = "AbCd-09_1xQ.opus";

    fn opus(comments: &[&str], complete: bool) -> Vec<u8> {
        let mut tags = b"OpusTags\0\0\0\0".to_vec();
        tags.extend((comments.len() as u32).to_le_bytes());
        for comment in comments {
            tags.extend((comment.len() as u32).to_le_bytes());
            tags.extend(comment.as_bytes());
        }
        let audio = [0xf8, 0xff, 0xfe];
        let packets: [&[u8]; 3] = [b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0", &tags, &audio];
        packets
            .into_iter()
            .zip([2, 0, if complete { 4 } else { 0 }])
            .enumerate()
            .flat_map(|(seq, (packet, flags))| {
                let granule = if seq == 2 { 960 } else { 0 };
                let mut page = paginate([packet], 1, granule, flags).unwrap().remove(0);
                page.header_mut().sequence_number = seq as u32;
                page.gen_crc();
                page.as_bytes()
            })
            .collect()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        inbox: PathBuf,
        state: PathBuf,
        root: PathBuf,
        dest: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let base = dir.path().canonicalize()?;
            let fixture = Self {
                _dir: dir,
                inbox: base.join("inbox"),
                state: base.join("state"),
                root: base.join("music"),
                dest: base.join("music/Main"),
            };
            for path in [&fixture.inbox, &fixture.state, &fixture.root, &fixture.dest] {
                fs::create_dir(path)?;
            }
            Ok(fixture)
        }

        fn cfg(&self, dry: bool) -> Config<'_> {
            Config {
                root: &self.root,
                dir: &self.state,
                subdir: "Main",
                album: "Main",
                artist: "Test",
                dry,
                audit: false,
            }
        }

        fn import(&self, dry: bool) -> Result<usize> {
            import(&self.cfg(dry), &self.inbox, &[ID.into(), ID.into()], 0)
        }

        fn pending(&self, bytes: &[u8]) -> Result<PathBuf> {
            let stage = format!("{STAGE_PREFIX}test");
            let path = self.dest.join(&stage);
            fs::write(&path, bytes)?;
            let record = Pending {
                root: self.root.clone(),
                rel: format!("Main/{NAME}"),
                id: ID.into(),
                stage,
                sha1: Sha1::digest(bytes).into(),
            };
            crate::atomic(&self.state.join(JOURNAL), &serde_json::to_vec(&record)?)?;
            Ok(path)
        }

        fn row(&self) -> Result<String> {
            Ok(fs::read_to_string(self.state.join(MAP))?)
        }
    }

    #[test]
    fn low_bitrate_stays_in_the_inbox_without_staging() -> Result<()> {
        let f = Fixture::new()?;
        let original = opus(&[], true);
        fs::write(f.inbox.join(NAME), &original)?;
        for dry in [true, false] {
            assert_eq!(import(&f.cfg(dry), &f.inbox, &[ID.into()], 100)?, 0);
            assert!(fs::read_dir(&f.dest)?.next().is_none());
            assert!(!f.state.join(JOURNAL).exists());
            assert!(!f.state.join(MAP).exists());
        }
        assert_eq!(f.import(false)?, 1);
        assert_eq!(fs::read(f.dest.join(NAME))?, original);
        Ok(())
    }

    #[test]
    fn exact_id_dry_run_and_repeated_import() -> Result<()> {
        let f = Fixture::new()?;
        let original = opus(&[], true);
        fs::write(f.inbox.join(NAME), &original)?;
        fs::write(f.inbox.join(format!("{ID}-copy.opus")), b"ignored")?;
        fs::create_dir(f.inbox.join("child"))?;
        fs::write(f.inbox.join(format!("child/{NAME}")), b"ignored")?;
        let old_row = format!("{OTHER}\tMain/existing.opus");
        fs::write(f.state.join(MAP), &old_row)?;
        assert_eq!(f.import(true)?, 0);
        assert!(fs::read_dir(&f.dest)?.next().is_none());
        assert_eq!(f.row()?, old_row);
        assert_eq!(f.import(false)?, 1);
        assert_eq!(f.import(false)?, 0);
        assert_eq!(f.row()?, format!("{old_row}\n{ID}\tMain/{NAME}\n"));
        assert_eq!(fs::read(f.dest.join(NAME))?, original);
        assert_eq!(fs::read(f.inbox.join(NAME))?, original);
        assert!(!f.state.join(JOURNAL).exists());
        Ok(())
    }

    #[test]
    fn refuses_ambiguity_bad_content_and_mismatched_tags() -> Result<()> {
        let f = Fixture::new()?;
        let src = f.inbox.join(NAME);
        let matching = format!("VIDEO_ID={ID}");
        let wrong = format!("VIDEO_ID={OTHER}");
        let url = format!("purl=https://example.invalid/watch?v={ID}&v={OTHER}");
        for input in [
            b"not music".to_vec(),
            opus(&[&matching], false),
            opus(&[&wrong], true),
            opus(&[&matching, &wrong], true),
            opus(&[&url], true),
        ] {
            fs::write(&src, input)?;
            assert!(f.import(false).is_err());
            assert!(fs::read_dir(&f.dest)?.next().is_none());
            assert!(!f.state.join(JOURNAL).exists());
        }
        let second = f.inbox.join(format!("{ID}.ogg"));
        fs::write(&src, opus(&[&matching], true))?;
        fs::write(&second, opus(&[&matching], true))?;
        assert!(f.import(false).is_err());
        fs::remove_file(second)?;
        assert_eq!(f.import(false)?, 1);
        Ok(())
    }

    #[test]
    fn ignores_replacements_and_occupied_ids() -> Result<()> {
        let f = Fixture::new()?;
        fs::write(f.inbox.join(NAME), opus(&[], true))?;
        fs::write(
            f.state.join(REPLACEMENTS),
            format!("{ID}\tMain/local.ogg\n"),
        )?;
        assert_eq!(f.import(false)?, 0);
        fs::remove_file(f.state.join(REPLACEMENTS))?;
        let occupied = f.dest.join(format!("{ID}.m4a"));
        fs::write(&occupied, b"existing")?;
        assert_eq!(f.import(false)?, 0);
        assert_eq!(fs::read(occupied)?, b"existing");
        assert!(!f.state.join(MAP).exists());
        Ok(())
    }

    #[test]
    fn nested_tracks_reserve_ids_for_import_and_recovery() -> Result<()> {
        let f = Fixture::new()?;
        let nested = f.dest.join("child");
        fs::create_dir(&nested)?;
        let bytes = opus(&[], true);
        let existing = nested.join(NAME);
        fs::write(&existing, &bytes)?;
        fs::write(f.inbox.join(NAME), &bytes)?;
        assert_eq!(f.import(false)?, 0);
        assert!(!f.state.join(MAP).exists());
        assert!(!f.dest.join(NAME).exists());

        let staged = f.pending(&bytes)?;
        assert!(import(&f.cfg(false), &f.inbox, &[], 0).is_err());
        assert!(f.state.join(JOURNAL).is_file());
        assert!(!f.state.join(MAP).exists());
        assert!(!f.dest.join(NAME).exists());
        assert_eq!(fs::read(staged)?, bytes);
        assert_eq!(fs::read(existing)?, bytes);
        Ok(())
    }

    #[test]
    fn rejects_locked_files_and_symlinks() -> Result<()> {
        let f = Fixture::new()?;
        let src = f.inbox.join(NAME);
        let locked = File::create(&src)?;
        locked.try_lock()?;
        assert!(f.import(false).is_err());
        drop(locked);
        fs::remove_file(&src)?;
        let other = f.inbox.join("other.opus");
        fs::write(&other, opus(&[], true))?;
        std::os::unix::fs::symlink(&other, &src)?;
        assert!(f.import(false).is_err());
        let alias = f.inbox.join("alias");
        std::os::unix::fs::symlink(&f.dest, &alias)?;
        assert!(import(&f.cfg(false), &alias, &[ID.into()], 0).is_err());
        assert!(import(&f.cfg(false), &f.dest, &[ID.into()], 0).is_err());
        Ok(())
    }

    #[test]
    fn recovers_before_and_after_publish_and_map_commit() -> Result<()> {
        for step in 0..4 {
            let f = Fixture::new()?;
            let bytes = opus(&[], true);
            let stage = f.pending(&bytes)?;
            let target = f.dest.join(NAME);
            match step {
                1 => fs::hard_link(&stage, &target)?,
                2 | 3 => fs::rename(&stage, &target)?,
                _ => {}
            }
            if step == 3 {
                fs::write(f.state.join(MAP), format!("{ID}\tMain/{NAME}\n"))?;
            }
            assert!(f.import(true).is_err());
            assert!(f.state.join(JOURNAL).is_file());
            fs::remove_dir(&f.inbox)?;
            assert_eq!(
                import(&f.cfg(false), &f.inbox, &[], 0)?,
                usize::from(step < 3)
            );
            assert_eq!(fs::read(target)?, bytes);
            assert_eq!(f.row()?, format!("{ID}\tMain/{NAME}\n"));
            assert!(!f.state.join(JOURNAL).exists());
            assert!(!stage.exists());
        }
        Ok(())
    }

    #[test]
    fn recovery_never_claims_an_unrelated_occupied_path() -> Result<()> {
        let f = Fixture::new()?;
        let stage = f.pending(&opus(&[], true))?;
        let target = f.dest.join(NAME);
        fs::write(&target, b"collision")?;
        assert!(f.import(false).is_err());
        assert!(stage.is_file());
        assert_eq!(fs::read(&target)?, b"collision");
        fs::remove_file(stage)?;
        assert!(f.import(false).is_err());
        assert!(!f.state.join(MAP).exists());
        assert_eq!(fs::read(target)?, b"collision");
        Ok(())
    }
}
