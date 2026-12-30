//! Playlist tags for local files. Uses Lofty 0.22.4 without converting native tags to generic tags.

use crate::library::{self, FileIdentity};
use std::borrow::Cow;
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use lofty::TextEncoding;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::flac::FlacFile;
use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, Id3v2Version, TextInformationFrame};
use lofty::mp4::{Atom, AtomData, AtomIdent, DataType, Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::{OpusFile, VorbisComments, VorbisFile};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, TagExt};

const VORBIS_DATES: [&str; 5] = [
    "DATE",
    "YEAR",
    "ORIGINALDATE",
    "ORIGINALYEAR",
    "RELEASEDATE",
];
const MP4_DATE: AtomIdent<'static> = AtomIdent::Fourcc(*b"\xa9day");
const MP4_SOURCE_DATE: AtomIdent<'static> = AtomIdent::Freeform {
    mean: Cow::Borrowed("com.apple.iTunes"),
    name: Cow::Borrowed("YTM_SOURCE_DATE"),
};
const COMMENT_FIELDS: [&str; 4] = ["ALBUM", "ALBUMARTIST", "TRACKNUMBER", "DISCNUMBER"];

type SaveTags<'a> = Box<dyn FnOnce(&mut File) -> Result<()> + 'a>;

/// Update the playlist grouping fields. The artist argument sets the album artist.
pub fn tag(path: &Path, album: &str, artist: &str, num: usize, total: usize) -> Result<bool> {
    tag_file(path, album, artist, num, total, true, None)
        .with_context(|| format!("tagging {}", path.display()))
}

pub fn needs_tag(path: &Path, album: &str, artist: &str, num: usize, total: usize) -> Result<bool> {
    tag_file(path, album, artist, num, total, false, None)
        .with_context(|| format!("checking {}", path.display()))
}

pub(crate) fn tag_library(
    cfg: &library::Config<'_>,
    path: &Path,
    num: usize,
    total: usize,
) -> Result<bool> {
    tag_file(path, cfg.album, cfg.artist, num, total, true, Some(cfg))
        .with_context(|| format!("tagging {}", path.display()))
}

fn tag_file(
    path: &Path,
    album: &str,
    artist: &str,
    num: usize,
    total: usize,
    apply: bool,
    state: Option<&library::Config<'_>>,
) -> Result<bool> {
    let before = fs::symlink_metadata(path)?;
    ensure!(before.is_file(), "expected a regular file");
    let mut source = File::open(path)?;
    ensure!(
        same_file(&before, &source.metadata()?),
        "file changed while opening"
    );
    let options = parse_options().parsing_mode(ParsingMode::Strict);
    let kind = Probe::new(&mut source).guess_file_type()?.file_type();
    let mut write_options = WriteOptions::default();
    let save: SaveTags<'_> = match kind {
        Some(FileType::Opus | FileType::Vorbis) => {
            ensure!(
                !album.is_empty() && !artist.is_empty(),
                "empty album or album artist"
            );
            let opus = kind == Some(FileType::Opus);
            let mut tags = if opus {
                OpusFile::read_from(&mut source, options)?
                    .vorbis_comments()
                    .clone()
            } else {
                VorbisFile::read_from(&mut source, options)?
                    .vorbis_comments()
                    .clone()
            };
            if !edit_comments(&mut tags, album, artist, num, opus) {
                return Ok(false);
            }
            Box::new(move |dst| {
                tags.save_to(dst, write_options)?;
                dst.rewind()?;
                let mut actual = if opus {
                    OpusFile::read_from(dst, options)?.vorbis_comments().clone()
                } else {
                    VorbisFile::read_from(dst, options)?
                        .vorbis_comments()
                        .clone()
                };
                ensure!(
                    !edit_comments(&mut actual, album, artist, num, opus),
                    "Ogg playlist tags did not round-trip"
                );
                if opus {
                    for key in VORBIS_DATES {
                        let archive = format!("YTM_SOURCE_{key}");
                        ensure!(
                            tags.get_all(&archive).eq(actual.get_all(&archive)),
                            "Opus source date did not round-trip"
                        );
                    }
                }
                Ok(())
            })
        }
        Some(FileType::Mp4) => {
            let num = u32::from(u16::try_from(num).context("MP4 track number exceeds 65535")?);
            let total = u32::from(u16::try_from(total).context("MP4 track total exceeds 65535")?);
            ensure!(
                !album.is_empty() && !artist.is_empty(),
                "empty album or album artist"
            );
            let mut tags = Mp4File::read_from(&mut source, options)?
                .ilst()
                .cloned()
                .unwrap_or_default();
            if !edit_mp4(&mut tags, album, artist, num, total) {
                return Ok(false);
            }
            Box::new(move |dst| {
                tags.save_to(dst, write_options)?;
                dst.rewind()?;
                let mut actual = Mp4File::read_from(dst, options)?
                    .ilst()
                    .cloned()
                    .context("missing written MP4 tag")?;
                ensure!(
                    !edit_mp4(&mut actual, album, artist, num, total),
                    "MP4 playlist tags did not round-trip"
                );
                ensure!(
                    tags.get(&MP4_SOURCE_DATE) == actual.get(&MP4_SOURCE_DATE),
                    "MP4 source date did not round-trip"
                );
                Ok(())
            })
        }
        Some(FileType::Flac) => {
            ensure!(
                !album.is_empty() && !artist.is_empty(),
                "empty album or album artist"
            );
            let mut flac = FlacFile::read_from(&mut source, options)?;
            let mut tags = flac.remove_vorbis_comments().unwrap_or_default();
            if !edit_comments(&mut tags, album, artist, num, false) {
                return Ok(false);
            }
            // The FLAC writer stores pictures separately from the comments.
            flac.set_vorbis_comments(tags);
            ensure!(flac.id3v2().is_none(), "FLAC with a legacy ID3v2 tag");
            Box::new(move |dst| Ok(flac.save_to(dst, write_options)?))
        }
        Some(FileType::Mpeg) => {
            let mut tags = MpegFile::read_from(&mut source, options)?
                .id3v2()
                .cloned()
                .unwrap_or_default();
            if !edit_id3(&mut tags, album, artist, num) {
                return Ok(false);
            }
            write_options.use_id3v23(tags.original_version() == Id3v2Version::V3);
            Box::new(move |dst| Ok(tags.save_to(dst, write_options)?))
        }
        _ => return Ok(false),
    };

    if !apply {
        return Ok(true);
    }
    replace(path, source, &before, state, |src, dst| {
        save(dst)?;
        match kind {
            Some(FileType::Opus) => verify_ogg(src, dst, true),
            Some(FileType::Vorbis) => verify_ogg(src, dst, false),
            Some(FileType::Mp4) => verify_mp4(src, dst),
            _ => Ok(()),
        }
    })?;
    Ok(true)
}

fn parse_options() -> ParseOptions {
    ParseOptions::new()
        .read_properties(false)
        .implicit_conversions(false)
}

fn edit_comments(
    tag: &mut VorbisComments,
    album: &str,
    artist: &str,
    number: usize,
    opus: bool,
) -> bool {
    let mut changed = false;
    if opus {
        for key in VORBIS_DATES {
            let values: Vec<_> = tag.remove(key).collect();
            if !values.is_empty() {
                changed = true;
                let archive = format!("YTM_SOURCE_{key}");
                for value in values {
                    if !tag.get_all(&archive).any(|saved| saved == value) {
                        tag.push(archive.clone(), value);
                    }
                }
            }
        }
    }
    let number = number.to_string();
    for (key, value) in COMMENT_FIELDS
        .into_iter()
        .zip([album, artist, &number, "1"])
    {
        if !tag.get_all(key).eq([value]) {
            tag.insert(key.to_owned(), value.to_owned());
            changed = true;
        }
    }
    changed
}

fn edit_mp4(tag: &mut Ilst, album: &str, artist: &str, number: u32, total: u32) -> bool {
    let mut edits = Vec::new();
    let mut remove_date = false;
    if tag.get(&MP4_DATE).is_some() {
        let dates = |id| {
            (&*tag)
                .into_iter()
                .filter(move |atom| atom.ident() == &id)
                .flat_map(Atom::data)
        };
        let mut saved: Vec<_> = dates(MP4_SOURCE_DATE).cloned().collect();
        for date in dates(MP4_DATE) {
            if !saved.contains(date) {
                saved.push(date.clone());
            }
        }
        if let Some(atom) = Atom::from_collection(MP4_SOURCE_DATE, saved) {
            edits.push(atom);
        }
        remove_date = true;
    }
    for (id, value) in [(*b"\xa9alb", album), (*b"aART", artist)] {
        let id = AtomIdent::Fourcc(id);
        if !tag.get(&id).is_some_and(|atom| {
            let mut data = atom.data();
            data.next().and_then(atom_text) == Some(value) && data.next().is_none()
        }) {
            edits.push(Atom::new(id, AtomData::UTF8(value.to_owned())));
        }
    }
    for (id, number, total, changed) in [
        (
            *b"trkn",
            number,
            total,
            tag.track() != Some(number) || tag.track_total() != Some(total),
        ),
        (
            *b"disk",
            1,
            1,
            tag.disk() != Some(1) || tag.disk_total() != Some(1),
        ),
    ] {
        if changed {
            let mut data = vec![0, 0];
            data.extend_from_slice(&(number as u16).to_be_bytes());
            data.extend_from_slice(&(total as u16).to_be_bytes());
            if &id == b"trkn" {
                data.extend_from_slice(&[0, 0]);
            }
            edits.push(Atom::new(
                AtomIdent::Fourcc(id),
                AtomData::Unknown {
                    code: DataType::Reserved,
                    data,
                },
            ));
        }
    }
    if edits.is_empty() && !remove_date {
        return false;
    }
    tag.retain(|a| {
        !(remove_date && a.ident() == &MP4_DATE)
            && !edits.iter().any(|edit| edit.ident() == a.ident())
    });
    for edit in edits {
        tag.insert(edit);
    }
    true
}

fn edit_id3(tag: &mut Id3v2Tag, album: &str, artist: &str, number: usize) -> bool {
    let number = number.to_string();
    let mut changed = false;
    for (id, value) in [
        ("TALB", album),
        ("TPE2", artist),
        ("TRCK", number.as_str()),
        ("TPOS", "1"),
    ] {
        let id = FrameId::Valid(Cow::Borrowed(id));
        if tag.get_text(&id) != Some(value) {
            tag.insert(Frame::Text(TextInformationFrame::new(
                id,
                TextEncoding::UTF8,
                value.into(),
            )));
            changed = true;
        }
    }
    changed
}

/// Read a YouTube video ID from the embedded purl or comment, without running a process.
pub fn video_id(path: &Path) -> Result<Option<String>> {
    read_video_id(path).with_context(|| format!("reading video ID from {}", path.display()))
}

fn read_video_id(path: &Path) -> Result<Option<String>> {
    let options = parse_options().read_cover_art(false);
    let probe = Probe::open(path)?.options(options).guess_file_type()?;
    match probe.file_type() {
        Some(FileType::Mp4) => {
            let mut reader = probe.into_inner();
            let mp4 = Mp4File::read_from(&mut reader, options)?;
            let id = mp4.ilst().and_then(|tag| {
                tag.into_iter()
                    .filter(|atom| match atom.ident() {
                        AtomIdent::Fourcc(id) => matches!(id, b"purl" | b"\xa9cmt"),
                        AtomIdent::Freeform { name, .. } => is_url_key(name),
                    })
                    .flat_map(Atom::data)
                    .filter_map(atom_text)
                    .find_map(extract_id)
            });
            match id {
                Some(_) => Ok(id),
                None => mdta_video_id(&mut reader.into_inner()),
            }
        }
        None => Ok(None),
        _ => {
            let file = probe.read()?;
            let id = file
                .tags()
                .iter()
                .flat_map(|tag| tag.items())
                .filter(|item| match item.key() {
                    ItemKey::PodcastUrl | ItemKey::Comment => true,
                    ItemKey::Unknown(key) => {
                        is_url_key(key)
                            || (matches!(
                                file.file_type(),
                                FileType::Opus | FileType::Vorbis | FileType::Flac
                            ) && key.eq_ignore_ascii_case("DESCRIPTION"))
                    }
                    _ => false,
                })
                .filter_map(|item| item.value().text().or_else(|| item.value().locator()))
                .find_map(extract_id);
            Ok(id)
        }
    }
}

fn is_url_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("purl") || key.eq_ignore_ascii_case("comment")
}

fn atom_text(data: &AtomData) -> Option<&str> {
    match data {
        AtomData::UTF8(s) | AtomData::UTF16(s) => Some(s),
        AtomData::Unknown { data, .. } => std::str::from_utf8(data).ok(),
        _ => None,
    }
}

fn extract_id(value: &str) -> Option<String> {
    let id_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    value
        .as_bytes()
        .windows(3)
        .enumerate()
        .find_map(|(pos, prefix)| {
            if !matches!(prefix, b"?v=" | b"&v=") {
                return None;
            }
            let tail = &value.as_bytes()[pos + 3..];
            let id = tail.get(..11)?;
            if id.iter().copied().all(id_char) && !tail.get(11).copied().is_some_and(id_char) {
                return value.get(pos + 3..pos + 14).map(str::to_owned);
            }
            None
        })
}

pub(crate) fn same_file(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (a.dev(), a.ino(), a.ctime(), a.ctime_nsec(), a.nlink())
            != (b.dev(), b.ino(), b.ctime(), b.ctime_nsec(), b.nlink())
        {
            return false;
        }
    }
    b.is_file() && a.len() == b.len() && a.modified().ok() == b.modified().ok()
}

const TEMP_LOG: &str = "tag-copy.pending.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingCopy {
    original: PathBuf,
    original_id: FileIdentity,
    dir: String,
    dir_id: FileIdentity,
    file_id: FileIdentity,
}

fn identity(info: &Metadata) -> Result<FileIdentity> {
    FileIdentity::from_metadata(info).context("missing file identity")
}

impl PendingCopy {
    fn record(
        cfg: &library::Config<'_>,
        source: &Path,
        original: &Metadata,
        dir: &Path,
        destination: &File,
    ) -> Result<PathBuf> {
        let log = cfg.dir.join(TEMP_LOG);
        ensure!(!log.try_exists()?, "unfinished tag copy");
        let copy = Self {
            original: source.strip_prefix(cfg.root)?.to_owned(),
            original_id: identity(original)?,
            dir: dir
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid stage")?
                .to_owned(),
            dir_id: identity(&fs::symlink_metadata(dir)?)?,
            file_id: identity(&destination.metadata()?)?,
        };
        crate::atomic(&log, &serde_json::to_vec(&copy)?)?;
        Ok(log)
    }

    fn discard(&self, root: &Path) -> Result<()> {
        let relative = library::relative(
            self.original
                .to_str()
                .context("invalid pending copy path")?,
        )?;
        let ids = self
            .dir
            .strip_prefix(".ytm-tags-")
            .and_then(|x| x.split_once('-'));
        ensure!(
            library::is_audio(relative)
                && ids.is_some_and(|(pid, n)| {
                    pid.parse::<u32>().is_ok() && n.parse::<u64>().is_ok()
                }),
            "unexpected temporary copy path"
        );
        let original = root.join(relative);
        let parent = original.parent().context("missing original parent")?;
        library::check_directory(parent)?;
        let dir = parent.join(&self.dir);
        let Some(info) = optional_metadata(&dir)? else {
            return Ok(());
        };
        ensure!(
            info.is_dir() && identity(&info)? == self.dir_id,
            "temporary directory was replaced"
        );
        let staged = dir.join("audio");
        if let Some(info) = optional_metadata(&staged)? {
            let source = fs::symlink_metadata(&original)?;
            ensure!(
                source.is_file()
                    && identity(&source)? == self.original_id
                    && info.is_file()
                    && identity(&info)? == self.file_id
                    && self.original_id != self.file_id,
                "changed source or temporary copy, manual check required"
            );
            fs::remove_file(&staged)?;
        }
        // Never recurse, even when a foreign file appears in our stage.
        fs::remove_dir(dir)?;
        Ok(())
    }
}

fn optional_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Caller holds the writer lock. Only the exact work file recorded by the
/// previous process may be discarded, never a similarly named directory.
pub(crate) fn recover(cfg: &library::Config<'_>) -> Result<()> {
    let path = cfg.dir.join(TEMP_LOG);
    if let Some(log) = library::read_optional(&path)? {
        ensure!(!cfg.dry, "pending tag copy requires recovery");
        let copy: PendingCopy = serde_json::from_str(&log)?;
        copy.discard(cfg.root)?;
        fs::remove_file(path)?;
    }
    Ok(())
}

fn replace(
    path: &Path,
    mut source: File,
    before: &Metadata,
    state: Option<&library::Config<'_>>,
    write: impl FnOnce(&mut File, &mut File) -> Result<()>,
) -> Result<()> {
    ensure!(!before.permissions().readonly(), "file is read-only");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            before.nlink() == 1,
            "refusing to replace a hard-linked file"
        );
    }

    let dir = StagingDir::new(path.parent().unwrap_or_else(|| Path::new(".")))?;
    let staged = dir.0.join("audio");
    let mut dst = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = dst.metadata()?;
        ensure!(
            (before.uid(), before.gid()) == (mode.uid(), mode.gid()),
            "replacement would change owner or group"
        );
    }
    let log = state
        .map(|cfg| PendingCopy::record(cfg, path, before, &dir.0, &dst))
        .transpose()?;
    source.rewind()?;
    let copied = io::copy(&mut source, &mut dst)?;
    ensure!(copied == before.len(), "short tag copy");
    dst.rewind()?;
    write(&mut source, &mut dst)?;
    if dst.metadata()?.permissions() != before.permissions() {
        dst.set_permissions(before.permissions())?;
    }
    dst.sync_all()?;
    ensure!(
        same_file(&dst.metadata()?, &fs::symlink_metadata(&staged)?),
        "staged file was replaced"
    );
    drop(dst);
    ensure!(
        same_file(before, &fs::symlink_metadata(path)?),
        "file changed during tagging"
    );
    fs::rename(staged, path)?;
    if let Some(log) = log {
        fs::remove_file(log)?;
    }
    Ok(())
}

struct StagingDir(PathBuf);

impl StagingDir {
    fn new(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..64 {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".ytm-tags-{}-{serial}", std::process::id()));
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not stage tags",
        ))
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("audio"));
        let _ = fs::remove_dir(&self.0);
    }
}

// Lofty repaginates Ogg headers and can silently stop at an invalid page. Compare the
// complete audio pages (except sequence number and CRC) and the original raw comments.
struct OggPage {
    header: [u8; 27],
    lacing: Vec<u8>,
    data: Vec<u8>,
}

impl OggPage {
    fn read(reader: &mut impl Read) -> Result<Option<Self>> {
        let mut header = [0; 27];
        if reader.read(&mut header[..1])? == 0 {
            return Ok(None);
        }
        reader.read_exact(&mut header[1..])?;
        ensure!(&header[..5] == b"OggS\0", "invalid Ogg page");
        let mut lacing = vec![0; usize::from(header[26])];
        reader.read_exact(&mut lacing)?;
        let mut data = vec![0; lacing.iter().map(|&len| usize::from(len)).sum()];
        reader.read_exact(&mut data)?;
        Ok(Some(Self {
            header,
            lacing,
            data,
        }))
    }
}

fn ogg_headers(reader: &mut impl Read, opus: bool) -> Result<([u8; 4], Vec<Vec<u8>>)> {
    let count = if opus { 2 } else { 3 };
    let mut packets = Vec::new();
    let mut packet = Vec::new();
    let mut serial = None;
    while packets.len() < count {
        let page = OggPage::read(reader)?.context("missing Ogg headers")?;
        let page_serial = page.header[14..18].try_into()?;
        ensure!(
            *serial.get_or_insert(page_serial) == page_serial,
            "multiple Ogg streams"
        );
        let mut offset = 0;
        for len in page.lacing {
            let end = offset + usize::from(len);
            ensure!(packet.len() < 32 * 1024 * 1024, "Ogg header exceeds 32 MiB");
            packet.extend_from_slice(&page.data[offset..end]);
            offset = end;
            if len < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
    }
    ensure!(
        packets.len() == count && packet.is_empty(),
        "Ogg header and audio share a page"
    );
    Ok((serial.context("missing Ogg stream")?, packets))
}

fn untouched_comments(mut bytes: &[u8], opus: bool) -> Result<Vec<&[u8]>> {
    fn integer(bytes: &mut &[u8]) -> Result<usize> {
        let mut length = [0; 4];
        bytes.read_exact(&mut length)?;
        Ok(u32::from_le_bytes(length) as usize)
    }

    fn field<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
        let len = integer(bytes)?;
        let (value, rest) = bytes
            .split_at_checked(len)
            .context("invalid Ogg comment length")?;
        *bytes = rest;
        Ok(value)
    }

    bytes = bytes
        .strip_prefix(if opus {
            &b"OpusTags"[..]
        } else {
            &b"\x03vorbis"[..]
        })
        .context("missing Ogg comment signature")?;
    let vendor = field(&mut bytes)?;
    let count = integer(&mut bytes)?;
    let mut fields = Vec::new();
    for _ in 0..count {
        let value = field(&mut bytes)?;
        let key = value.split(|&b| b == b'=').next().unwrap_or_default();
        let grouping = COMMENT_FIELDS
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name.as_bytes()));
        let date = opus
            && VORBIS_DATES
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name.as_bytes()));
        if !grouping && !date {
            fields.push(value);
        }
    }
    fields.sort_unstable();
    fields.insert(0, vendor);
    // Opus permits zero padding at the end of the comment packet.
    if !opus || bytes.iter().any(|&b| b != 0) {
        fields.push(bytes);
    }
    Ok(fields)
}

fn verify_ogg(src: &mut File, dst: &mut File, opus: bool) -> Result<()> {
    src.rewind()?;
    dst.rewind()?;
    let mut src = BufReader::new(src);
    let mut dst = BufReader::new(dst);
    let (serial, original) = ogg_headers(&mut src, opus)?;
    let (new_serial, updated) = ogg_headers(&mut dst, opus)?;
    ensure!(
        serial == new_serial && original[0] == updated[0] && original.get(2) == updated.get(2),
        "Ogg codec headers changed"
    );
    let old = untouched_comments(&original[1], opus)?;
    let new = untouched_comments(&updated[1], opus)?;
    // Extra archived dates may have been added during the update.
    let mut remaining = new.into_iter().peekable();
    for field in old {
        while let Some(&next) = remaining.peek() {
            if next == field {
                break;
            }
            ensure!(
                opus && next.starts_with(b"YTM_SOURCE_"),
                "unrelated Ogg comments would change"
            );
            remaining.next();
        }
        ensure!(
            remaining.next() == Some(field),
            "unrelated Ogg comments would change"
        );
    }
    ensure!(
        remaining.all(|field| opus && field.starts_with(b"YTM_SOURCE_")),
        "unrelated Ogg comments would change"
    );
    let mut ended = false;
    loop {
        match (OggPage::read(&mut src)?, OggPage::read(&mut dst)?) {
            (None, None) => break,
            (Some(a), Some(b)) if !ended && a.header[14..18] == serial => {
                ensure!(
                    a.header[..18] == b.header[..18] && a.lacing == b.lacing && a.data == b.data,
                    "Ogg audio pages changed"
                );
                ended = a.header[5] & 4 != 0;
            }
            _ => bail!("incomplete or chained Ogg stream"),
        }
    }
    ensure!(ended, "missing final Ogg page");
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Mp4Box {
    pub(crate) id: [u8; 4],
    pub(crate) body: u64,
    pub(crate) end: u64,
}

pub(crate) fn mp4_boxes(file: &mut File, mut pos: u64, end: u64) -> Result<Vec<Mp4Box>> {
    let mut boxes = Vec::new();
    while pos < end {
        ensure!(
            end - pos >= 8 && boxes.len() < 16_384,
            "invalid MP4 box header"
        );
        file.seek(SeekFrom::Start(pos))?;
        let mut size = [0; 4];
        let mut id = [0; 4];
        file.read_exact(&mut size)?;
        file.read_exact(&mut id)?;
        let (len, header) = match u32::from_be_bytes(size) {
            0 => (end - pos, 8),
            1 => {
                ensure!(end - pos >= 16, "truncated MP4 box size");
                let mut extended = [0; 8];
                file.read_exact(&mut extended)?;
                (u64::from_be_bytes(extended), 16)
            }
            len => (u64::from(len), 8),
        };
        ensure!(len >= header && len <= end - pos, "invalid MP4 box length");
        boxes.push(Mp4Box {
            id,
            body: pos + header,
            end: pos + len,
        });
        pos += len;
    }
    Ok(boxes)
}

fn one_box(boxes: &[Mp4Box], id: [u8; 4]) -> Result<Option<Mp4Box>> {
    let mut matches = boxes.iter().copied().filter(|atom| atom.id == id);
    let first = matches.next();
    ensure!(
        matches.next().is_none(),
        "multiple MP4 boxes of the same role"
    );
    Ok(first)
}

fn box_bytes(file: &mut File, atom: Mp4Box) -> Result<Vec<u8>> {
    let len = atom.end - atom.body;
    ensure!(len <= 32 * 1024 * 1024, "MP4 metadata box exceeds 32 MiB");
    let mut data = vec![0; usize::try_from(len)?];
    file.seek(SeekFrom::Start(atom.body))?;
    file.read_exact(&mut data)?;
    Ok(data)
}

fn archived_mp4_date(file: &mut File, atom: Mp4Box) -> Result<bool> {
    let children = mp4_boxes(file, atom.body, atom.end)?;
    let (Some(mean), Some(name)) = (one_box(&children, *b"mean")?, one_box(&children, *b"name")?)
    else {
        return Ok(false);
    };
    Ok(box_bytes(file, mean)?.get(4..) == Some(b"com.apple.iTunes")
        && box_bytes(file, name)?.get(4..) == Some(b"YTM_SOURCE_DATE"))
}

// QuickTime indexed metadata (for example ffmpeg -movflags use_metadata_tags).
fn mdta_video_id(file: &mut File) -> Result<Option<String>> {
    let top = mp4_boxes(file, 0, file.metadata()?.len())?;
    let Some(moov) = one_box(&top, *b"moov")? else {
        return Ok(None);
    };
    let children = mp4_boxes(file, moov.body, moov.end)?;
    let mut meta = Vec::new();
    if let Some(atom) = one_box(&children, *b"meta")? {
        meta.push(atom);
    }
    if let Some(udta) = one_box(&children, *b"udta")?
        && let Some(atom) = one_box(&mp4_boxes(file, udta.body, udta.end)?, *b"meta")?
    {
        meta.push(atom);
    }
    for atom in meta {
        // The metadata we want is a full box, with zero version and flags.
        let mut flags = [0; 4];
        if atom.end - atom.body < 4 {
            continue;
        }
        file.seek(SeekFrom::Start(atom.body))?;
        file.read_exact(&mut flags)?;
        if flags != [0; 4] {
            continue;
        }
        let children = mp4_boxes(file, atom.body + 4, atom.end)?;
        let (Some(keys), Some(ilst)) =
            (one_box(&children, *b"keys")?, one_box(&children, *b"ilst")?)
        else {
            continue;
        };
        ensure!(keys.end - keys.body >= 8, "truncated MP4 keys");
        let fields = mp4_boxes(file, keys.body + 8, keys.end)?;
        let values = mp4_boxes(file, ilst.body, ilst.end)?;
        for (i, key) in fields.into_iter().enumerate() {
            if &key.id != b"mdta" || key.end - key.body > 7 {
                continue;
            }
            if !std::str::from_utf8(&box_bytes(file, key)?).is_ok_and(is_url_key) {
                continue;
            }
            let index = u32::try_from(i + 1)?.to_be_bytes();
            for atom in values.iter().filter(|a| a.id == index) {
                for data in mp4_boxes(file, atom.body, atom.end)? {
                    if &data.id == b"data" {
                        let bytes = box_bytes(file, data)?;
                        if let Some(id) = bytes
                            .get(8..)
                            .and_then(|b| std::str::from_utf8(b).ok())
                            .and_then(extract_id)
                        {
                            return Ok(Some(id));
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

fn mp4_contents(file: &mut File) -> Result<(Vec<Mp4Box>, Vec<Mp4Box>)> {
    let top = mp4_boxes(file, 0, file.metadata()?.len())?;
    ensure!(
        !top.iter()
            .any(|atom| matches!(&atom.id, b"moof" | b"mfra" | b"sidx")),
        "fragmented MP4"
    );
    let media: Vec<_> = top
        .iter()
        .copied()
        .filter(|atom| &atom.id == b"mdat")
        .collect();
    ensure!(!media.is_empty(), "missing MP4 media data");
    let moov = one_box(&top, *b"moov")?.context("missing MP4 movie box")?;
    let children = mp4_boxes(file, moov.body, moov.end)?;
    ensure!(one_box(&children, *b"mvex")?.is_none(), "fragmented MP4");
    let mut untouched = Vec::new();
    if let Some(udta) = one_box(&children, *b"udta")? {
        let children = mp4_boxes(file, udta.body, udta.end)?;
        if let Some(meta) = one_box(&children, *b"meta")? {
            // Standard iTunes meta is a full box, starting with version and flags.
            ensure!(meta.end - meta.body >= 4, "truncated MP4 meta box");
            let children = mp4_boxes(file, meta.body + 4, meta.end)?;
            ensure!(
                one_box(&children, *b"keys")?.is_none(),
                "indexed MP4 metadata cannot be safely retagged"
            );
            if let Some(ilst) = one_box(&children, *b"ilst")? {
                for atom in mp4_boxes(file, ilst.body, ilst.end)? {
                    if matches!(
                        &atom.id,
                        b"\xa9alb" | b"aART" | b"trkn" | b"disk" | b"\xa9day" | b"free" | b"skip"
                    ) || (&atom.id == b"----" && archived_mp4_date(file, atom)?)
                    {
                        continue;
                    }
                    untouched.push(atom);
                }
            }
        }
    }
    Ok((media, untouched))
}

fn verify_mp4(src: &mut File, dst: &mut File) -> Result<()> {
    let (old_media, old_tags) = mp4_contents(src)?;
    let (new_media, new_tags) = mp4_contents(dst)?;
    ensure!(
        old_media.len() == new_media.len(),
        "MP4 media layout changed"
    );
    ensure!(
        old_tags.len() == new_tags.len(),
        "unrelated MP4 tags would change"
    );
    let mut a = [0; 32 * 1024];
    let mut b = [0; 32 * 1024];
    for (old, new) in old_media
        .into_iter()
        .chain(old_tags)
        .zip(new_media.into_iter().chain(new_tags))
    {
        let mut left = old.end - old.body;
        ensure!(
            old.id == new.id && left == new.end - new.body,
            "MP4 media or unrelated tag would change"
        );
        src.seek(SeekFrom::Start(old.body))?;
        dst.seek(SeekFrom::Start(new.body))?;
        while left > 0 {
            let chunk = left.min(a.len() as u64) as usize;
            src.read_exact(&mut a[..chunk])?;
            dst.read_exact(&mut b[..chunk])?;
            ensure!(
                a[..chunk] == b[..chunk],
                "MP4 media or unrelated tag would change"
            );
            left -= chunk as u64;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn only_removes_our_confirmed_interrupted_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let state = root.join("conf");
        let album = root.join("YTM");
        fs::create_dir(&state)?;
        fs::create_dir(&album)?;
        let cfg = library::Config {
            dir: &state,
            root: &root,
            subdir: "YTM",
            album: "YTM",
            artist: "Music",
            dry: false,
            audit: false,
        };
        let track = album.join("song.opus");
        fs::write(&track, b"original")?;
        let dir = album.join(".ytm-tags-123-45");
        fs::create_dir(&dir)?;
        let other = album.join(".ytm-tags-987-65");
        fs::create_dir(&other)?;
        let stage = dir.join("audio");
        let out = File::create(&stage)?;
        let log = PendingCopy::record(&cfg, &track, &track.metadata()?, &dir, &out)?;
        drop(out);
        fs::write(&stage, b"partial")?;
        let saved = album.join("saved");
        fs::rename(&stage, &saved)?;
        fs::write(&stage, b"foreign")?;
        assert!(recover(&cfg).is_err());
        assert_eq!(fs::read(&stage)?, b"foreign");
        assert!(log.exists());
        fs::remove_file(&stage)?;
        fs::rename(saved, &stage)?;
        let mut dry = cfg;
        dry.dry = true;
        assert!(recover(&dry).is_err());
        assert!(stage.exists());
        dry.dry = false;
        recover(&dry)?;
        assert_eq!(fs::read(track)?, b"original");
        assert!(!log.exists() && !dir.exists() && other.exists());
        Ok(())
    }
}
