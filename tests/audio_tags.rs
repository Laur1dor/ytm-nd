use std::fs::{self, File, FileTimes};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::mp4::{Atom, AtomData, AtomIdent, DataType, Mp4File};
use lofty::ogg::OpusFile;
use lofty::picture::{Picture, PictureInformation, PictureType};
use lofty::tag::{Accessor, ItemKey, Tag, TagExt};
use tempfile::TempDir;
use ytm_sync::tags::{tag, video_id};

const VIDEO_ID: &str = "aBcD-09_1xQ";
const COMMENT: &str = "Short ?v=bad and overlong ?v=aBcD-09_1xQx; then https://example.invalid/watch?x=1&v=aBcD-09_1xQ&x=2";
const DATE: &str = "2022-04-17";
const ALBUM: &str = "Плейлист";
const ALBUM_ARTIST: &str = "Сборник";

const OPUS: &[&str] = &["libopus", "opus"];
const VORBIS: &[&str] = &["libvorbis", "vorbis"];
const MP3: &[&str] = &["libmp3lame", "libshine"];

fn skip(message: &str) -> io::Result<()> {
    // Writing directly makes skips visible even with libtest output capture enabled.
    writeln!(io::stderr().lock(), "SKIP audio_tags: {message}")
}

fn encoder(format: &str, candidates: &[&'static str]) -> Result<Option<&'static str>> {
    let output = match Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            skip(&format!("{format}: ffmpeg is not installed"))?;
            return Ok(None);
        }
        Err(error) => return Err(error).context("running ffmpeg"),
    };
    ensure!(
        output.status.success(),
        "ffmpeg -encoders failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let encoders = String::from_utf8_lossy(&output.stdout);
    let name = candidates.iter().copied().find(|candidate| {
        encoders
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(*candidate))
    });
    if name.is_none() {
        skip(&format!(
            "{format}: ffmpeg has none of the encoders {}",
            candidates.join(", ")
        ))?;
    }
    Ok(name)
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    command
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("running {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

struct Fixture {
    dir: TempDir,
    audio: PathBuf,
    cover: Vec<u8>,
}

fn fixture(extension: &str, codec: &str, movflags: Option<&str>) -> Result<Fixture> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("cover.png");
    let audio = dir.path().join(format!("signal.{extension}"));
    run(ffmpeg()
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=34x36",
            "-frames:v",
            "1",
            "-threads:v",
            "1",
        ])
        .arg(&image))?;
    let cover = fs::read(&image)?;
    let mut command = ffmpeg();
    command.args([
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=411:sample_rate=48000:duration=1.3",
    ]);
    if matches!(extension, "opus" | "ogg") {
        let mut picture = Picture::from_reader(&mut cover.as_slice())?;
        picture.set_pic_type(PictureType::CoverFront);
        let info = PictureInformation::from_picture(&picture)?;
        let encoded = String::from_utf8(picture.as_flac_bytes(info, true))?;
        command.args(["-metadata", &format!("METADATA_BLOCK_PICTURE={encoded}")]);
        command.args(["-metadata", "X_TEST_CUSTOM=keep this value"]);
        if extension == "opus" {
            command.args([
                "-metadata",
                "YTM_SOURCE_DATE=1998",
                "-metadata",
                "ORIGINALDATE=2001-02-03",
            ]);
        }
    } else {
        command.arg("-i").arg(&image).args([
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:v",
            "copy",
            "-disposition:v",
            "attached_pic",
            "-metadata:s:v",
            "comment=Cover (front)",
        ]);
    }

    command.args([
        "-ac",
        "2",
        "-c:a",
        codec,
        "-strict",
        "experimental",
        "-metadata",
        "title=Synthetic tone",
        "-metadata",
        "artist=Original artist",
        "-metadata",
        "album=Original album",
        "-metadata",
        "album_artist=Original album artist",
        "-metadata",
        "track=2",
        "-metadata",
        "disc=3",
        "-metadata",
        "genre=Test signal",
        "-metadata",
        &format!("date={DATE}"),
    ]);
    let url_key = if movflags == Some("use_metadata_tags") {
        "purl"
    } else {
        "comment"
    };
    command.args(["-metadata", &format!("{url_key}={COMMENT}")]);
    if let Some(flags) = movflags {
        command.args(["-movflags", flags]);
    }
    run(command.arg(&audio))?;
    Ok(Fixture { dir, audio, cover })
}

fn decode(path: &Path) -> Result<Vec<u8>> {
    let bytes = run(ffmpeg().arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s32le",
        "-f",
        "s32le",
        "pipe:1",
    ]))?;
    ensure!(!bytes.is_empty(), "{} decoded no samples", path.display());
    Ok(bytes)
}

fn mp4(path: &Path) -> Result<Mp4File> {
    Ok(Mp4File::read_from(
        &mut File::open(path)?,
        ParseOptions::new().read_properties(false),
    )?)
}

fn check_date(path: &Path, extension: &str) -> Result<()> {
    match extension {
        "opus" => {
            let file = OpusFile::read_from(&mut File::open(path)?, ParseOptions::new())?;
            let tags = file.vorbis_comments();
            assert_eq!(tags.get("DATE"), None);
            assert_eq!(tags.get("ORIGINALDATE"), None);
            assert!(tags.get_all("YTM_SOURCE_DATE").eq(["1998", DATE]));
            assert_eq!(tags.get("YTM_SOURCE_ORIGINALDATE"), Some("2001-02-03"));
            assert_eq!(tags.get("X_TEST_CUSTOM"), Some("keep this value"));
        }
        "m4a" => {
            let file = mp4(path)?;
            let ilst = file.ilst().context("missing MP4 tags")?;
            assert!(ilst.get(&AtomIdent::Fourcc(*b"\xa9day")).is_none());
            let archived = ilst
                .get(&AtomIdent::Freeform {
                    mean: "com.apple.iTunes".into(),
                    name: "YTM_SOURCE_DATE".into(),
                })
                .context("missing archived MP4 date")?;
            assert!(archived.data().eq([&AtomData::UTF8(DATE.into())]));
        }
        _ => {}
    }
    Ok(())
}

fn assert_unchanged(path: &Path, before: &fs::Metadata, bytes: &[u8]) -> Result<()> {
    assert!(fs::read(path)? == bytes, "{} bytes changed", path.display());
    let after = fs::metadata(path)?;
    assert_eq!(after.modified()?, before.modified()?, "mtime changed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            (after.dev(), after.ino()),
            (before.dev(), before.ino()),
            "file was replaced"
        );
    }
    Ok(())
}

fn comment(tags: &Tag) -> Option<&str> {
    tags.items()
        .find(|item| match item.key() {
            ItemKey::Comment => true,
            ItemKey::Unknown(key) => key.eq_ignore_ascii_case("DESCRIPTION"),
            _ => false,
        })
        .and_then(|item| item.value().text())
}

fn round_trip(extension: &str, candidates: &[&'static str], movflags: Option<&str>) -> Result<()> {
    let Some(codec) = encoder(extension, candidates)? else {
        return Ok(());
    };
    let fixture = fixture(extension, codec, movflags)?;
    let audio = &fixture.audio;

    // An unmapped binary freeform field exercises MP4 preservation beyond common text tags.
    let custom = AtomIdent::Freeform {
        mean: "example.invalid".into(),
        name: "KEEP".into(),
    };
    let binary = AtomData::Unknown {
        code: DataType::Reserved,
        data: vec![0, 0xff, 9],
    };
    if extension == "m4a" {
        let file = mp4(audio)?;
        let mut ilst = file.ilst().context("missing initial MP4 tags")?.clone();
        ilst.insert(Atom::new(custom.clone(), binary.clone()));
        ilst.save_to_path(audio, WriteOptions::default().preferred_padding(0))?;
    }

    let pcm = decode(audio)?;
    let original = lofty::read_from_path(audio)?;
    let before = original.primary_tag().context("missing initial tag")?;
    assert_eq!(before.album().as_deref(), Some("Original album"));
    assert_eq!(before.track(), Some(2));
    assert_eq!(before.disk(), Some(3));
    assert_eq!(before.year(), Some(2022));
    assert_eq!(before.title().as_deref(), Some("Synthetic tone"));
    assert_eq!(before.artist().as_deref(), Some("Original artist"));
    assert_eq!(before.genre().as_deref(), Some("Test signal"));
    assert_eq!(comment(before), Some(COMMENT));
    assert_eq!(before.pictures().len(), 1);
    assert_eq!(before.pictures()[0].data(), fixture.cover);
    assert_eq!(video_id(audio)?.as_deref(), Some(VIDEO_ID));

    for (number, total) in [(7, 42), (11, 50)] {
        assert!(tag(audio, ALBUM, ALBUM_ARTIST, number, total)?);
        assert!(decode(audio)? == pcm, "decoded {extension} samples changed");
        assert_eq!(video_id(audio)?.as_deref(), Some(VIDEO_ID));

        let file = lofty::read_from_path(audio)?;
        let after = file.primary_tag().context("missing written tag")?;
        assert_eq!(after.album().as_deref(), Some(ALBUM));
        assert_eq!(after.get_string(&ItemKey::AlbumArtist), Some(ALBUM_ARTIST));
        assert_eq!(after.track(), Some(number as u32));
        assert_eq!(after.disk(), Some(1));
        assert_eq!(after.title(), before.title());
        assert_eq!(after.artist(), before.artist());
        assert_eq!(after.genre(), before.genre());
        assert_eq!(comment(after), Some(COMMENT));
        assert!(
            after.pictures() == before.pictures(),
            "cover bytes or metadata changed"
        );
        if extension == "m4a" {
            assert_eq!(after.track_total(), Some(total as u32));
            assert_eq!(after.disk_total(), Some(1));
            let m4a = mp4(audio)?;
            let ilst = m4a.ilst().context("missing written MP4 tag")?;
            assert!(
                ilst.get(&custom)
                    .context("missing unrelated MP4 tag")?
                    .data()
                    .eq([&binary])
            );
        }
        let groups_date = matches!(extension, "m4a" | "opus");
        assert_eq!(after.year(), if groups_date { None } else { before.year() });
        check_date(audio, extension)?;

        let bytes = fs::read(audio)?;
        File::options().write(true).open(audio)?.set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        )?;
        let before_noop = fs::metadata(audio)?;
        assert!(!tag(audio, ALBUM, ALBUM_ARTIST, number, total)?);
        assert_unchanged(audio, &before_noop, &bytes)?;
    }
    assert_eq!(fs::read_dir(fixture.dir.path())?.count(), 2);
    Ok(())
}

#[test]
fn opus_round_trip() -> Result<()> {
    round_trip("opus", OPUS, None)
}

#[test]
fn m4a_aac_faststart_round_trip() -> Result<()> {
    round_trip("m4a", &["aac"], Some("faststart"))
}

#[test]
fn m4a_alac_round_trip() -> Result<()> {
    round_trip("m4a", &["alac"], None)
}

#[test]
fn mp3_round_trip() -> Result<()> {
    round_trip("mp3", MP3, None)
}

#[test]
fn flac_round_trip() -> Result<()> {
    round_trip("flac", &["flac"], None)
}

#[test]
fn vorbis_round_trip() -> Result<()> {
    round_trip("ogg", VORBIS, None)
}

#[test]
fn rejects_truncated_and_chained_ogg_without_replacing_source() -> Result<()> {
    let Some(codec) = encoder("Opus damaged-container guard", OPUS)? else {
        return Ok(());
    };
    let fixture = fixture("opus", codec, None)?;
    let audio = &fixture.audio;
    let original = fs::read(audio)?;
    let mut chained = original.clone();
    chained.extend_from_slice(&original);
    for bad in [&original[..original.len() - 13], chained.as_slice()] {
        fs::write(audio, bad)?;
        let before = fs::metadata(audio)?;
        assert!(tag(audio, ALBUM, ALBUM_ARTIST, 7, 42).is_err());
        assert_unchanged(audio, &before, bad)?;
        assert_eq!(fs::read_dir(fixture.dir.path())?.count(), 2);
    }
    Ok(())
}

#[test]
fn rejects_m4a_number_overflow_without_replacing_source() -> Result<()> {
    let Some(codec) = encoder("M4A bounds guard", &["aac"])? else {
        return Ok(());
    };
    let fixture = fixture("m4a", codec, None)?;
    let audio = &fixture.audio;
    let bytes = fs::read(audio)?;
    let before = fs::metadata(audio)?;
    let too_large = usize::from(u16::MAX) + 1;
    for (number, total) in [(too_large, too_large), (1, too_large)] {
        assert!(tag(audio, ALBUM, ALBUM_ARTIST, number, total).is_err());
        assert_unchanged(audio, &before, &bytes)?;
    }
    Ok(())
}

#[test]
fn reads_indexed_purl_but_refuses_unsafe_m4a_rewrite() -> Result<()> {
    let Some(codec) = encoder("M4A indexed metadata guard", &["aac"])? else {
        return Ok(());
    };
    let fixture = fixture("m4a", codec, Some("use_metadata_tags"))?;
    let audio = &fixture.audio;
    assert_eq!(video_id(audio)?.as_deref(), Some(VIDEO_ID));
    let bytes = fs::read(audio)?;
    let before = fs::metadata(audio)?;
    assert!(tag(audio, ALBUM, ALBUM_ARTIST, 7, 42).is_err());
    assert_unchanged(audio, &before, &bytes)?;
    assert_eq!(fs::read_dir(fixture.dir.path())?.count(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_links_without_replacing_source() -> Result<()> {
    let Some(codec) = encoder("FLAC link guard", &["flac"])? else {
        return Ok(());
    };
    let fixture = fixture("flac", codec, None)?;
    let audio = &fixture.audio;
    let bytes = fs::read(audio)?;
    let symlink = fixture.dir.path().join("symlink.flac");
    let hardlink = fixture.dir.path().join("hardlink.flac");
    std::os::unix::fs::symlink(audio, &symlink)?;
    fs::hard_link(audio, &hardlink)?;
    let before = fs::metadata(audio)?;
    assert!(tag(&symlink, ALBUM, ALBUM_ARTIST, 7, 42).is_err());
    assert!(tag(audio, ALBUM, ALBUM_ARTIST, 7, 42).is_err());
    assert!(fs::symlink_metadata(&symlink)?.is_symlink());
    assert_unchanged(audio, &before, &bytes)?;
    assert_unchanged(&hardlink, &before, &bytes)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn inbox_quality_gate_does_not_block_good_files_or_modify_originals() -> Result<()> {
    for name in ["aac", "alac"] {
        if encoder(name, &[name])?.is_none() {
            return Ok(());
        }
    }
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("music");
    let inbox = base.join("inbox");
    let state = base.join("state");
    let dest = root.join("YTM");
    for folder in [&dest, &inbox, &state] {
        fs::create_dir_all(folder)?;
    }
    fs::write(
        state.join("main.snapshot.json"),
        r#"{"playlist":"PLsynthetic","ids":["AAAAAAAAAAA","BBBBBBBBBBB","CCCCCCCCCCC"]}"#,
    )?;
    let mut originals = Vec::new();
    for (name, codec, rate) in [
        ("AAAAAAAAAAA.m4a", "aac", "48k"),
        ("BBBBBBBBBBB.m4a", "aac", "160k"),
        ("CCCCCCCCCCC.m4a", "alac", ""),
    ] {
        let path = inbox.join(name);
        let mut cmd = ffmpeg();
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            if codec == "alac" {
                "anullsrc=r=48000:cl=stereo:d=5"
            } else {
                "sine=frequency=349:sample_rate=48000:duration=5"
            },
            "-ac",
            "2",
            "-c:a",
            codec,
        ]);
        if !rate.is_empty() {
            cmd.args(["-b:a", rate]);
        }
        run(cmd.arg(&path))?;
        originals.push((path.clone(), fs::read(path)?));
    }
    let mut cli = Command::new(env!("CARGO_BIN_EXE_ytm-sync"));
    cli.arg("--offline")
        .env_clear()
        .env("HOME", &base)
        .env("TMPDIR", &base)
        .env("CONFIG_DIR", &state)
        .env("MUSIC_ROOT", &root)
        .env("MUSIC_SUBDIR", "YTM")
        .env("MUSIC_INBOX", &inbox)
        .env("REQUIRE_SHARE", "false")
        .env("PLAYLIST_URL", "https://example.invalid/?list=PLsynthetic");
    for _ in 0..2 {
        run(&mut cli)?;
        assert!(!dest.join("AAAAAAAAAAA.m4a").exists());
        assert_eq!(
            fs::read_to_string(state.join("missing.json"))?,
            r#"["AAAAAAAAAAA"]"#
        );
        for id in ["BBBBBBBBBBB", "CCCCCCCCCCC"] {
            let name = format!("{id}.m4a");
            assert_eq!(decode(&inbox.join(&name))?, decode(&dest.join(&name))?);
        }
    }
    run(cli.env("INBOX_MIN_KBPS", "0"))?;
    assert_eq!(fs::read_to_string(state.join("missing.json"))?, "[]");
    assert!(dest.join("AAAAAAAAAAA.m4a").is_file());
    run(cli.env("INBOX_MIN_KBPS", "500"))?;
    assert_eq!(fs::read_to_string(state.join("missing.json"))?, "[]");
    for (path, data) in originals {
        assert_eq!(fs::read(path)?, data);
    }
    Ok(())
}
