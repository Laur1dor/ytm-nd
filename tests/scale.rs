use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

fn contents_and_stamp(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
    (
        fs::read(path).unwrap(),
        path.metadata().unwrap().modified().unwrap(),
    )
}

#[cfg(unix)]
fn file_identity(path: &Path) -> serde_json::Value {
    use std::os::unix::fs::MetadataExt;
    let m = path.metadata().unwrap();
    json!({"dev":m.dev(), "ino":m.ino()})
}

#[cfg(unix)]
#[test]
#[ignore = "offline scale benchmark"]
fn offline_scale() {
    for size in [832, 1739, 10_000] {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("music");
        let config = base.join("config");
        fs::create_dir_all(root.join("YTM")).unwrap();
        fs::create_dir(&config).unwrap();

        let mut ids = Vec::with_capacity(size);
        let mut playlist = String::new();
        let mut idmap = String::new();
        let mut tracks = BTreeMap::new();
        let mut protected = Vec::with_capacity(size + 4);
        for number in 1..=size {
            let id = format!("S{number:09}A");
            let rel = format!("YTM/{id}.opus");
            let path = root.join(&rel);
            fs::write(&path, format!("synthetic track {id}")).unwrap();
            let (bytes, modified) = contents_and_stamp(&path);
            tracks.insert(
                rel.clone(),
                json!({
                    "stamp": {
                        "size": bytes.len(),
                        "identity": file_identity(&path),
                        "modified_ns": modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
                    },
                    "number": number,
                    "unidentified": false,
                }),
            );
            writeln!(playlist, "{rel}").unwrap();
            writeln!(idmap, "{id}\t{rel}").unwrap();
            ids.push(id);
            protected.push((path, (bytes, modified)));
        }
        let missing_track = protected[size - 1].0.clone();
        let cache = json!({
            "root": root.to_str().unwrap(),
            "album": "YTM",
            "artist": "YouTube Music",
            "total": size,
            "tracks": tracks,
        });
        let snapshot = json!({"playlist": "PLsynthetic", "ids": ids});
        fs::write(config.join("main.snapshot.json"), snapshot.to_string()).unwrap();
        for (path, contents) in [
            (root.join("YTM.m3u"), playlist),
            (config.join("idmap.tsv"), idmap),
            (config.join("library-cache.json"), cache.to_string()),
            (config.join("missing.json"), "[]".into()),
        ] {
            fs::write(&path, contents).unwrap();
            let original = contents_and_stamp(&path);
            protected.push((path, original));
        }

        let override_path = std::env::var("YTM_TEST_BIN").ok();
        let binary = override_path
            .as_deref()
            .unwrap_or(env!("CARGO_BIN_EXE_ytm-sync"));
        #[cfg(target_os = "macos")]
        let mut cli = {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.args(["-p", "(version 1) (allow default) (deny network*)", binary]);
            command
        };
        #[cfg(not(target_os = "macos"))]
        let mut cli = Command::new(binary);
        cli.arg("--offline")
            .env_clear()
            .env("HOME", &base)
            .env("TMPDIR", &base)
            .env("CONFIG_DIR", &config)
            .env("MUSIC_ROOT", &root)
            .env("MUSIC_SUBDIR", "YTM")
            .env("PLAYLIST_URL", "https://example.invalid/?list=PLsynthetic")
            .env("REQUIRE_SHARE", "false")
            .current_dir(&base);

        let check_unchanged = |removed: Option<&Path>| {
            for (path, original) in &protected {
                if removed == Some(path.as_path()) {
                    assert!(
                        !path.try_exists().unwrap(),
                        "{} was recreated",
                        path.display()
                    );
                } else {
                    assert_eq!(&contents_and_stamp(path), original, "{}", path.display());
                }
            }
        };
        let mut timings = Vec::with_capacity(5);
        for run in 0..=5 {
            let start = Instant::now();
            let result = cli.output().unwrap();
            let elapsed = start.elapsed();
            assert!(result.status.success(), "{size} tracks: {result:?}");
            let stdout = String::from_utf8(result.stdout).unwrap();
            assert!(
                stdout.lines().any(|line| line == format!(
                    "local tracks={size} changed_tags=0 page_patches=0 playlist_changed=false unavailable=0 pending=0"
                )),
                "{size} tracks: {stdout}"
            );
            check_unchanged(None);
            if run > 0 {
                timings.push(elapsed);
            }
        }
        timings.sort_unstable();
        println!(
            "{size} tracks, {} runs: median={:?}, max={:?}",
            timings.len(),
            timings[timings.len() / 2],
            timings.last().unwrap()
        );

        fs::remove_file(&missing_track).unwrap();
        let result = cli.output().unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{size} tracks: {result:?}");
        assert!(
            stderr.contains("previously recorded audio file is missing:")
                && stderr.contains(missing_track.file_name().unwrap().to_str().unwrap()),
            "{size} tracks: {stderr}"
        );
        check_unchanged(Some(&missing_track));
    }
}
