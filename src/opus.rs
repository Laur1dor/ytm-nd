//! Renumber a verified OpusTags page without rewriting the cover or audio.
//! A small local intent is durable before the single SMB write. On a torn
//! write the previous CRC must still match after normalising just the two
//! mutable fields. A concurrent, unrelated edit is never overwritten.
use crate::atomic;
use crate::library::{self, FileIdentity, Stamp};
use anyhow::{Context, Result, ensure};
use ogg_pager::crc32;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, Metadata};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

const LOG: &str = "opus-renumber.pending.json";
const MAX_HEADER: usize = 32 * 1024 * 1024;
const MAX_PAGE: usize = 27 + 255 + 255 * 255;
const FIELD: &[u8] = b"TRACKNUMBER=";
const CRC: std::ops::Range<usize> = 22..26;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Hint {
    offset: u64,
    length: usize,
    digit: usize,
    crc: u32,
}

#[derive(Serialize, Deserialize)]
struct Change {
    rel: String,
    size: u64,
    identity: FileIdentity,
    page: Hint,
    from: usize,
    to: usize,
}

fn checksum(bytes: &mut [u8]) -> u32 {
    bytes[CRC].fill(0);
    let sum = crc32(bytes);
    bytes[CRC].copy_from_slice(&sum.to_le_bytes());
    sum
}

fn int(input: &mut &[u8]) -> Result<usize> {
    let mut buf = [0; 4];
    input.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf) as usize)
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = int(input)?;
    let (value, rest) = input.split_at_checked(n).context("truncated comment")?;
    *input = rest;
    Ok(value)
}

fn track_digit(packet: &[u8], album: &str, artist: &str, number: usize) -> Result<Option<usize>> {
    let mut rest = packet
        .strip_prefix(b"OpusTags")
        .context("missing OpusTags")?;
    field(&mut rest)?;
    let n = int(&mut rest)?;
    let num = number.to_string();
    let expected = [
        ("ALBUM", album),
        ("ALBUMARTIST", artist),
        ("DISCNUMBER", "1"),
        ("TRACKNUMBER", num.as_str()),
    ];
    let mut found = [false; 4];
    let mut digit = None;
    for _ in 0..n {
        let value = field(&mut rest)?;
        let Some(eq) = value.iter().position(|&b| b == b'=') else {
            return Ok(None);
        };
        let key = &value[..eq];
        if [
            "DATE",
            "YEAR",
            "ORIGINALDATE",
            "ORIGINALYEAR",
            "RELEASEDATE",
        ]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k.as_bytes()))
        {
            return Ok(None);
        }
        for (i, (k, v)) in expected.iter().enumerate() {
            if key.eq_ignore_ascii_case(k.as_bytes()) {
                if found[i] || &value[eq + 1..] != v.as_bytes() {
                    return Ok(None);
                }
                found[i] = true;
                if i == 3 {
                    digit = Some(packet.len() - rest.len() - num.len());
                }
            }
        }
    }
    Ok(if found.iter().all(|v| *v) {
        digit
    } else {
        None
    })
}

/// Parse the actual comment packet once, including large multi-page cover art.
/// A hint only applies to this file stamp and this exact page CRC.
pub(crate) fn locate(
    path: &Path,
    album: &str,
    artist: &str,
    number: usize,
) -> Result<Option<Hint>> {
    let mut input = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let mut packet = Vec::new();
    let mut pages = Vec::new();
    let mut serial = [0; 4];
    let mut pos = 0u64;
    for index in 0..8192u32 {
        let mut header = [0; 27];
        input.read_exact(&mut header)?;
        ensure!(&header[..5] == b"OggS\0", "bad Opus header");
        let count = usize::from(header[26]);
        let mut table = [0u8; 255];
        let lacing = &mut table[..count];
        input.read_exact(lacing)?;
        ensure!(count > 0, "empty Opus header");
        let n: usize = lacing.iter().map(|&x| usize::from(x)).sum();
        let data_start = 27 + count;
        let length = data_start + n;
        ensure!(
            pos + length as u64 <= MAX_HEADER as u64,
            "oversized Opus headers"
        );
        let mut bytes = Vec::with_capacity(length);
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(lacing);
        bytes.resize(length, 0);
        input.read_exact(&mut bytes[data_start..])?;
        let crc = u32::from_le_bytes(header[CRC].try_into()?);
        ensure!(crc == checksum(&mut bytes), "bad Opus header CRC");
        if index == 0 {
            serial.copy_from_slice(&header[14..18]);
        }
        if header[14..18] != serial
            || header[18..22] != index.to_le_bytes()
            || lacing[..count - 1].iter().any(|&v| v != 255)
            || header[5]
                != match index {
                    0 => 2,
                    1 => 0,
                    _ => 1,
                }
        {
            return Ok(None);
        }
        if index == 0 {
            if !bytes[data_start..].starts_with(b"OpusHead") || lacing[count - 1] == 255 {
                return Ok(None);
            }
        } else {
            pages.push((
                packet.len(),
                data_start,
                Hint {
                    offset: pos,
                    length,
                    digit: 0,
                    crc,
                },
            ));
            packet.extend_from_slice(&bytes[data_start..]);
            if lacing[count - 1] != 255 {
                let Some(at) = track_digit(&packet, album, artist, number)? else {
                    return Ok(None);
                };
                let Some((start, base, hint)) =
                    pages.iter().rev().find(|(start, _, _)| *start <= at)
                else {
                    return Ok(None);
                };
                let digit = base + (at - start);
                if digit < base + FIELD.len() + 4 || digit + number.to_string().len() > hint.length
                {
                    return Ok(None);
                }
                return Ok(Some(Hint { digit, ..*hint }));
            }
        }
        pos += length as u64;
    }
    Ok(None)
}

impl Change {
    fn path(&self, root: &Path, subdir: &str) -> Result<std::path::PathBuf> {
        let rel = library::relative(&self.rel)?;
        ensure!(
            rel.starts_with(subdir)
                && rel
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("opus")),
            "unexpected journal path"
        );
        let path = root.join(rel);
        library::check_directory(path.parent().context("missing audio directory")?)?;
        Ok(path)
    }

    fn check_file(&self, meta: &Metadata) -> Result<Stamp> {
        ensure!(
            meta.is_file() && meta.len() == self.size && !meta.permissions().readonly(),
            "recording changed"
        );
        ensure!(
            FileIdentity::from_metadata(meta) == Some(self.identity),
            "recording identity changed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.nlink() == 1, "hard-linked recording");
        }
        Stamp::from_metadata(meta)
    }

    fn perform(&self, root: &Path, subdir: &str, dir: &Path, recovering: bool) -> Result<Hint> {
        let path = self.path(root, subdir)?;
        let stamp = self.check_file(&fs::symlink_metadata(&path)?)?;
        let mut file = File::options().read(true).write(true).open(&path)?;
        ensure!(
            self.check_file(&file.metadata()?)? == stamp,
            "recording changed while opening"
        );
        let p = self.page;
        let before = self.from.to_string();
        let after = self.to.to_string();
        ensure!(
            (28..=MAX_PAGE).contains(&p.length)
                && p.offset < MAX_HEADER as u64
                && p.offset + p.length as u64 <= self.size
                && p.digit < p.length
                && before.len() == after.len()
                && p.digit + before.len() <= p.length
                && self.from > 0
                && self.to > 0,
            "invalid Opus change"
        );
        file.seek(SeekFrom::Start(p.offset))?;
        let mut bytes = vec![0; p.length];
        file.read_exact(&mut bytes)?;
        let head = 27 + bytes[26] as usize;
        ensure!(
            &bytes[..5] == b"OggS\0"
                && bytes[5] <= 1
                && p.digit >= head + FIELD.len() + 4
                && head + bytes[27..head].iter().map(|&x| x as usize).sum::<usize>() == p.length,
            "invalid Opus page"
        );
        let first = p.digit - FIELD.len();
        let range = p.digit..p.digit + before.len();
        ensure!(
            bytes[first..p.digit].eq_ignore_ascii_case(FIELD)
                && bytes[first - 4..first] == ((FIELD.len() + before.len()) as u32).to_le_bytes(),
            "wrong field in Opus page"
        );
        let original_crc: [u8; 4] = bytes[CRC].try_into()?;
        let original_digits = bytes[range.clone()].to_owned();
        if !recovering {
            ensure!(
                original_digits == before.as_bytes() && original_crc == p.crc.to_le_bytes(),
                "stale Opus hint"
            );
        }
        bytes[range.clone()].copy_from_slice(before.as_bytes());
        ensure!(checksum(&mut bytes) == p.crc, "unrelated edit to Opus page");
        bytes[range.clone()].copy_from_slice(after.as_bytes());
        let next = checksum(&mut bytes);
        if recovering {
            // Recover only known old/new byte combinations, never a foreign edit.
            let mixed = |data: &[u8], from: &[u8], to: &[u8]| {
                data.iter()
                    .enumerate()
                    .all(|(i, b)| *b == from[i] || *b == to[i])
            };
            ensure!(
                mixed(&original_crc, &p.crc.to_le_bytes(), &next.to_le_bytes())
                    && mixed(&original_digits, before.as_bytes(), after.as_bytes()),
                "unexpected journal contents"
            );
        }
        let journal = dir.join(LOG);
        if !recovering {
            ensure!(!journal.try_exists()?, "unfinished Opus journal");
            atomic(&journal, &serde_json::to_vec(self)?)?;
        }
        ensure!(
            self.check_file(&file.metadata()?)? == stamp
                && self.check_file(&fs::symlink_metadata(&path)?)? == stamp,
            "recording changed before writing"
        );
        if original_crc != next.to_le_bytes() || original_digits != after.as_bytes() {
            file.seek(SeekFrom::Start(p.offset + 22))?;
            file.write_all(&bytes[22..range.end])?;
        }
        file.sync_all()?;
        file.seek(SeekFrom::Start(p.offset))?;
        let mut check = vec![0; p.length];
        file.read_exact(&mut check)?;
        ensure!(
            check == bytes
                && self.check_file(&file.metadata()?)?
                    == self.check_file(&fs::symlink_metadata(&path)?)?,
            "Opus write verification failed"
        );
        fs::remove_file(journal)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(Hint { crc: next, ..p })
    }
}

pub(crate) fn renumber(
    cfg: &library::Config<'_>,
    rel: &str,
    stamp: Stamp,
    page: Hint,
    from: usize,
    to: usize,
) -> Result<Hint> {
    Change {
        rel: rel.into(),
        size: stamp.size,
        identity: stamp
            .identity
            .context("recording has no known file identity")?,
        page,
        from,
        to,
    }
    .perform(cfg.root, cfg.subdir, cfg.dir, false)
}

pub(crate) fn recover(cfg: &library::Config<'_>) -> Result<()> {
    let path = cfg.dir.join(LOG);
    if path.try_exists()? {
        ensure!(!cfg.dry, "pending Opus journal requires recovery");
        let change: Change = serde_json::from_slice(&fs::read(path)?).context(
            "unusable Opus journal; recording identity must be verified before recovery",
        )?;
        change.perform(cfg.root, cfg.subdir, cfg.dir, true)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn page(sequence: u32, flags: u8, payload: &[u8], last: bool) -> Vec<u8> {
        let mut bytes = vec![0; 27];
        bytes[..4].copy_from_slice(b"OggS");
        bytes[5] = flags;
        bytes[14..18].copy_from_slice(&123u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&sequence.to_le_bytes());
        bytes.extend(std::iter::repeat_n(255, payload.len() / 255));
        if last {
            bytes.push((payload.len() % 255) as u8);
        }
        bytes[26] = (bytes.len() - 27) as u8;
        bytes.extend_from_slice(payload);
        checksum(&mut bytes);
        bytes
    }
    fn sample() -> Vec<u8> {
        let mut raw = page(0, 2, b"OpusHead\x01\x02\0\0\0\0\0\0\0\0\0", true);
        let mut data = b"OpusTags\0\0\0\0\x05\0\0\0".to_vec();
        for f in [
            &format!("COMMENT={}", "z".repeat(730)),
            "album=YTM",
            "albumartist=Artist",
            "tracknumber=21",
            "discnumber=1",
        ] {
            data.extend_from_slice(&(f.len() as u32).to_le_bytes());
            data.extend_from_slice(f.as_bytes());
        }
        raw.extend(page(1, 0, &data[..510], false));
        raw.extend(page(2, 1, &data[510..], true));
        raw.extend(page(3, 4, b"test payload", true));
        raw
    }
    fn cfg(path: &Path) -> library::Config<'_> {
        fs::create_dir(path.join("YTM")).unwrap();
        library::Config {
            dir: path,
            root: path,
            subdir: "YTM",
            album: "YTM",
            artist: "Artist",
            dry: false,
            audit: false,
        }
    }
    const REL: &str = "YTM/sample.opus";
    #[test]
    fn only_crc_and_number_are_changed_and_original_can_be_restored() -> Result<()> {
        let dir = tempdir()?;
        let root = &dir.path().canonicalize()?;
        let cfg = cfg(root);
        let path = root.join(REL);
        let orig = sample();
        fs::write(&path, &orig)?;
        let stamp = Stamp::from_metadata(&fs::metadata(&path)?)?;
        let p = locate(&path, "YTM", "Artist", 21)?.unwrap();
        assert!(locate(&path, "YTM", "Other", 21)?.is_none());
        assert!(renumber(&cfg, REL, stamp, p, 21, 100).is_err());
        let next = renumber(&cfg, REL, stamp, p, 21, 32)?;
        let updated = fs::read(&path)?;
        assert_eq!(orig.len(), updated.len());
        let i = p.offset as usize;
        assert!(
            orig.iter()
                .zip(&updated)
                .enumerate()
                .all(|(k, (a, b))| a == b
                    || (i + 22..i + 26).contains(&k)
                    || (i + p.digit..i + p.digit + 2).contains(&k))
        );
        assert!(locate(&path, "YTM", "Artist", 32)?.is_some());
        let stamp = Stamp::from_metadata(&fs::metadata(&path)?)?;
        assert!(renumber(&cfg, REL, stamp, p, 21, 43).is_err());
        renumber(&cfg, REL, stamp, next, 32, 21)?;
        assert_eq!(fs::read(&path)?, orig);
        assert!(!root.join(LOG).exists());
        Ok(())
    }

    #[test]
    fn interrupted_write_resumes_but_foreign_edits_are_never_overwritten() -> Result<()> {
        let dir = tempdir()?;
        let root = &dir.path().canonicalize()?;
        let mut cfg = cfg(root);
        let path = root.join(REL);
        let orig = sample();
        fs::write(&path, &orig)?;
        let stamp = Stamp::from_metadata(&fs::metadata(&path)?)?;
        let p = locate(&path, "YTM", "Artist", 21)?.unwrap();
        let log = serde_json::to_vec(&Change {
            rel: REL.into(),
            size: stamp.size,
            identity: stamp.identity.unwrap(),
            page: p,
            from: 21,
            to: 45,
        })?;
        renumber(&cfg, REL, stamp, p, 21, 45)?;
        let expected = fs::read(&path)?;
        let start = p.offset as usize;
        for stop in [
            0,
            start + 24,
            start + p.digit,
            start + p.digit + 1,
            expected.len(),
        ] {
            fs::write(&path, [&expected[..stop], &orig[stop..]].concat())?;
            atomic(&root.join(LOG), &log)?;
            cfg.dry = true;
            assert!(recover(&cfg).is_err());
            cfg.dry = false;
            recover(&cfg)?;
            assert_eq!(fs::read(&path)?, expected);
            assert!(!root.join(LOG).exists());
        }
        let mut foreign = orig;
        foreign[start + 40] ^= 1;
        fs::write(&path, &foreign)?;
        atomic(&root.join(LOG), &log)?;
        assert!(recover(&cfg).is_err());
        assert_eq!(fs::read(&path)?, foreign);
        assert!(root.join(LOG).exists());
        Ok(())
    }

    #[test]
    fn refuses_renumber_and_recovery_for_a_replacement_with_the_same_tags() -> Result<()> {
        let dir = tempdir()?;
        let root = &dir.path().canonicalize()?;
        let cfg = cfg(root);
        let path = root.join(REL);
        let mut original = sample();
        fs::write(&path, &original)?;
        let stamp = Stamp::from_metadata(&fs::metadata(&path)?)?;
        let p = locate(&path, cfg.album, cfg.artist, 21)?.unwrap();
        let change = Change {
            rel: REL.into(),
            size: stamp.size,
            identity: stamp.identity.unwrap(),
            page: p,
            from: 21,
            to: 45,
        };
        let journal = root.join(LOG);
        atomic(&journal, &serde_json::to_vec(&change)?)?;
        let mut legacy = serde_json::to_value(&change)?;
        legacy.as_object_mut().unwrap().remove("identity");
        atomic(&journal, &serde_json::to_vec(&legacy)?)?;
        assert!(recover(&cfg).unwrap_err().to_string().contains("identity"));
        assert_eq!(fs::read(&path)?, original);
        assert!(journal.is_file());
        fs::remove_file(&journal)?;

        original.truncate(original.len() - page(3, 4, b"test payload", true).len());
        original.extend(page(3, 4, b"diff payload", true));
        let replacement = root.join("replacement.opus");
        fs::write(&replacement, &original)?;
        fs::rename(replacement, &path)?;
        assert!(
            renumber(&cfg, REL, stamp, p, 21, 45)
                .unwrap_err()
                .to_string()
                .contains("identity")
        );
        assert!(!journal.exists());
        let log = serde_json::to_vec(&change)?;
        atomic(&journal, &log)?;
        assert!(recover(&cfg).unwrap_err().to_string().contains("identity"));
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read(journal)?, log);
        Ok(())
    }
}
