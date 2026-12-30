use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};
use ytm_sync::{
    atomic,
    google::{Google, setting},
    intake, library,
    likes::{self, Api, Settings},
};

const HELP:&str="ytm-sync [--daemon | --probe | --likes | --main | --check-music | --snapshot | --index | --offline] [--dry-run] [--audit]
ytm-sync --status checks a running daemon without network or credentials.
Default: one reconciliation. --probe returns 10 when likes need processing.
--likes --signal-added returns 10 if Main changed. --main only reads playlist metadata.
--offline uses the last complete Main snapshot without any Google requests.
--snapshot refreshes the local Main snapshot without modifying playlists or the library.
--index seeds a verified tag cache from an unchanged library and a local snapshot.
--check-music checks account, LM and first rating without writing.
--dry-run never writes library, checkpoints, token or playlists.";

fn playlist_id(url: &str) -> Result<String> {
    let query = url
        .split('#')
        .next()
        .unwrap_or("")
        .split_once('?')
        .context("PLAYLIST_URL is missing list")?
        .1;
    let mut ids = form_urlencoded::parse(query.as_bytes()).filter(|(k, _)| k == "list");
    let id = ids.next().context("missing list")?.1.into_owned();
    ensure!(
        ids.next().is_none()
            && !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "invalid or repeated list"
    );
    Ok(id)
}
fn flag(k: &str, default: bool) -> Result<bool> {
    match setting(k)
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None => Ok(default),
        Some("1" | "on" | "yes" | "true") => Ok(true),
        Some("0" | "off" | "no" | "false") => Ok(false),
        _ => bail!("invalid boolean {k}"),
    }
}
fn interval(k: &str, default: u64, min: u64) -> Result<Duration> {
    let secs = setting(k)
        .map(|v| v.parse::<u64>())
        .transpose()?
        .unwrap_or(default);
    ensure!((min..=604800).contains(&secs), "invalid interval: {k}");
    Ok(Duration::from_secs(secs))
}
fn mounted(path: &Path) -> Result<bool> {
    let wanted = path.canonicalize()?;
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let mut last = None;
    for line in mounts.lines() {
        let Some((info, device)) = line.split_once(" - ") else {
            continue;
        };
        if let Some(raw) = info.split_whitespace().nth(4) {
            let decoded = raw.replace(r"\040", " ").replace(r"\134", "\\");
            let mount = Path::new(&decoded);
            if wanted.starts_with(mount) && last.is_none_or(|(len, _)| decoded.len() >= len) {
                last = Some((
                    decoded.len(),
                    device.split_whitespace().next().unwrap_or_default(),
                ));
            }
        }
    }
    Ok(matches!(
        last,
        Some((_, "cifs" | "smb3" | "smb2" | "nfs" | "nfs4" | "smbfs"))
    ) && fs::symlink_metadata(path.join(".ytm_share_ok")).is_ok_and(|m| m.is_file()))
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
enum Mode {
    #[default]
    Once,
    Daemon,
    Probe,
    Likes,
    Main,
    Snapshot,
    Index,
    Offline,
    Music,
}
#[derive(Default)]
struct Args {
    mode: Mode,
    dry: bool,
    audit: bool,
    signal: bool,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Args> {
    let mut a = Args::default();
    for s in args {
        let mode = match s.as_str() {
            "--daemon" => Mode::Daemon,
            "--probe" => Mode::Probe,
            "--likes" => Mode::Likes,
            "--main" => Mode::Main,
            "--snapshot" => Mode::Snapshot,
            "--index" => Mode::Index,
            "--check-music" => Mode::Music,
            "--offline" => Mode::Offline,
            "--dry-run" => {
                a.dry = true;
                continue;
            }
            "--audit" => {
                a.audit = true;
                continue;
            }
            "--signal-added" => {
                a.signal = true;
                continue;
            }
            _ => bail!("{HELP}"),
        };
        ensure!(a.mode == Mode::Once, "select one mode");
        a.mode = mode;
    }
    if a.signal && a.mode == Mode::Once {
        a.mode = Mode::Likes
    }
    ensure!(
        !a.signal || a.mode == Mode::Likes,
        "--signal-added requires --likes"
    );
    if matches!(a.mode, Mode::Music | Mode::Probe | Mode::Main) {
        a.dry = true;
    }
    ensure!(
        !(a.mode == Mode::Index && a.dry),
        "--index writes the cache, remove --dry-run"
    );
    Ok(a)
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    playlist: String,
    ids: Vec<String>,
}

struct Config {
    dir: PathBuf,
    root: PathBuf,
    subdir: String,
    album: String,
    artist: String,
    main: String,
    share: bool,
    likes: bool,
    youtube: bool,
    inbox: Option<PathBuf>,
    min_kbps: u32,
    mirror: Option<String>,
    full: Duration,
    probe: Duration,
}
impl Config {
    fn load() -> Result<Self> {
        let dir = PathBuf::from(setting("CONFIG_DIR").as_deref().unwrap_or("/config"));
        let root = PathBuf::from(setting("MUSIC_ROOT").as_deref().unwrap_or("/music"));
        let main = playlist_id(&setting("PLAYLIST_URL").context("missing PLAYLIST_URL")?)?;
        ensure!(
            main != "LM" && main != "LL",
            "Main cannot be a liked playlist"
        );
        let subdir = setting("MUSIC_SUBDIR").unwrap_or("YouTube Music".into());
        ensure!(
            !subdir.contains(['/', '\\']) && subdir != ".." && subdir != ".",
            "invalid subdir"
        );
        Ok(Self {
            dir,
            root,
            main,
            subdir,
            album: setting("ALBUM_NAME").unwrap_or("YTM".into()),
            artist: setting("ALBUM_ARTIST").unwrap_or("YouTube Music".into()),
            share: flag("REQUIRE_SHARE", true)?,
            likes: flag("LIKES_TO_MAIN", false)?,
            youtube: flag("YOUTUBE_LIKES_TO_MAIN", false)?,
            inbox: setting("MUSIC_INBOX").map(PathBuf::from),
            min_kbps: setting("INBOX_MIN_KBPS")
                .map(|s| s.parse())
                .transpose()
                .context("invalid INBOX_MIN_KBPS")?
                .unwrap_or(100),
            mirror: setting("RCLONE_REMOTE"),
            full: interval("INTERVAL_SECONDS", 3600, 300)?,
            probe: interval("LIKES_PROBE_SECONDS", 60, 30)?,
        })
    }
    fn settings(&self, api: &Google, dry: bool) -> Settings<'_> {
        Settings {
            dir: &self.dir,
            main: &self.main,
            youtube: self.youtube,
            bridge: api.music.enabled(),
            dry,
        }
    }
    fn snapshot(&self) -> Result<Snapshot> {
        let v: Snapshot = serde_json::from_slice(&fs::read(self.dir.join("main.snapshot.json"))?)?;
        ensure!(
            v.playlist == self.main
                && !v.ids.is_empty()
                && v.ids.len() <= 10_000
                && v.ids.iter().all(|id| likes::valid_id(id))
                && v.ids.iter().collect::<std::collections::HashSet<_>>().len() == v.ids.len(),
            "no valid snapshot for this playlist"
        );
        Ok(v)
    }
    fn catalog(&self, api: &mut Google, dry: bool) -> Result<Snapshot> {
        let ids = likes::playlist(api, &self.main)?;
        ensure!(!ids.is_empty(), "empty Main, keeping previous snapshot");
        let v = Snapshot {
            playlist: self.main.clone(),
            ids,
        };
        let file = self.dir.join("main.snapshot.json");
        if file.try_exists()? {
            let prev = self.snapshot()?;
            ensure!(
                v.ids.len() * 10 >= prev.ids.len() * 9,
                "unexpected shrink of Main, review snapshot"
            );
        }
        println!("Main: {} unique IDs", v.ids.len());
        if !dry {
            atomic(&file, &serde_json::to_vec(&v)?)?;
        }
        Ok(v)
    }
    fn local(&self, v: &Snapshot, args: &Args) -> Result<Option<Inventory>> {
        ensure!(
            !self.share || mounted(&self.root)?,
            "network share or marker unavailable"
        );
        let cfg = library::Config {
            dir: &self.dir,
            root: &self.root,
            subdir: &self.subdir,
            album: &self.album,
            artist: &self.artist,
            dry: args.dry,
            audit: args.audit,
        };
        if args.mode == Mode::Index {
            let report = library::index(&cfg, &v.ids)?;
            println!(
                "verified tags={} cached Opus pages={}",
                report.tracks, report.indexed
            );
            return Ok(None);
        }
        let recovery = self.dir.join("intake.pending.json");
        if recovery.try_exists()? {
            intake::import(
                &cfg,
                self.inbox.as_deref().unwrap_or(&self.dir),
                &[],
                self.min_kbps,
            )?;
        }
        let mut report = library::reconcile(&cfg, &v.ids)?;
        if let Some(inbox) = &self.inbox
            && !report.missing.is_empty()
        {
            let committed = intake::import(&cfg, inbox, &report.missing, self.min_kbps)?;
            if committed > 0 {
                println!("local inbox: imported={committed}");
                report = library::reconcile(&cfg, &v.ids)?;
            }
        }
        let unavailable = self.dir.join("unavailable.txt");
        let excluded = if unavailable.try_exists()? {
            fs::read_to_string(unavailable)?
        } else {
            String::new()
        };
        let missing: Vec<_> = report
            .missing
            .iter()
            .filter(|id| !excluded.lines().any(|l| l.trim() == id.as_str()))
            .collect();
        println!(
            "local tracks={} changed_tags={} page_patches={} playlist_changed={} unavailable={} pending={}",
            report.tracks,
            report.changed,
            report.fast,
            report.playlist_changed,
            report.missing.len() - missing.len(),
            missing.len()
        );
        if !args.dry {
            atomic(
                &self.dir.join("missing.json"),
                &serde_json::to_vec(&missing)?,
            )?;
            if args.mode != Mode::Offline
                && let Some(remote) = &self.mirror
            {
                mirror(&cfg, remote)?;
            }
        }
        Ok(Some(Inventory {
            main_ids: v.ids.len(),
            local_tracks: report.tracks,
            unavailable: report.missing.len() - missing.len(),
            pending: missing.len(),
        }))
    }
    fn signal(&self) -> (Option<std::time::SystemTime>, Option<std::time::SystemTime>) {
        let changed = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        (
            changed(&self.dir.join("inventory.request")),
            self.inbox.as_deref().and_then(changed),
        )
    }
}

/// Optional existing rclone remote. No shell expansion, deletion, or raw
/// subprocess output. Offline mode has no network side effects.
fn mirror(cfg: &library::Config<'_>, remote: &str) -> Result<()> {
    use std::process::{Command, Stdio};
    ensure!(
        !remote.starts_with('-')
            && remote
                .split_once(':')
                .is_some_and(|(name, _)| !name.is_empty() && !name.contains(['/', '\\'])),
        "expected a configured rclone remote"
    );
    let mut cmd = Command::new("rclone");
    cmd.args(["copy", "--transfers", "1", "--checkers", "2", "--quiet"]);
    let path = cfg.dir.join("rclone.conf");
    if path.try_exists()? {
        cmd.arg("--config").arg(path);
    }
    let status = cmd
        .arg("--")
        .arg(cfg.root.join(cfg.subdir))
        .arg(format!("{}/{}", remote.trim_end_matches('/'), cfg.subdir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(status.success(), "rclone copy failed");
    Ok(())
}

fn retry_delay(probe: Duration, failures: u32) -> Duration {
    (probe * (1 << failures.min(4))).min(Duration::from_secs(900))
}

#[derive(Serialize, Deserialize)]
struct Inventory {
    main_ids: usize,
    local_tracks: usize,
    unavailable: usize,
    pending: usize,
}

// systemd supplies a private tmpfs directory. Keep only the latest status,
// never a per-minute log, credentials, exception text or recording IDs.
#[derive(Default, Serialize)]
struct Status {
    cycles: u64,
    failed_cycles: u64,
    consecutive_failures: u32,
    phase: &'static str,
    checked_at: i64,
    last_ok_at: Option<i64>,
    library_at: Option<i64>,
    library: Option<Inventory>,
    next_check_at: i64,
    quota_until: Option<i64>,
    elapsed_ms: u128,
    requests: usize,
    last_requests: usize,
    main_inserts: usize,
    full: bool,
}

impl Status {
    fn finish(&mut self, failures: u32, now: i64, sleep: Duration) {
        self.cycles += 1;
        self.checked_at = now;
        self.consecutive_failures = failures;
        if failures == 0 {
            self.last_ok_at = Some(now);
            self.phase = "ok";
        } else {
            self.failed_cycles += 1;
        }
        self.next_check_at = now + sleep.as_secs() as i64;
    }

    fn publish(&self, dir: &Path) -> Result<()> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        atomic(&dir.join("status.json"), &bytes)
    }
}

fn tick(
    cfg: &Config,
    api: &mut Google,
    args: &Args,
    full: bool,
    status: &mut Status,
) -> Result<u8> {
    status.phase = "probe";
    status.full = full;
    api.begin_cycle();
    let settings = cfg.settings(api, args.dry);
    match args.mode {
        Mode::Probe => return Ok(if likes::probe(api, &settings)? { 10 } else { 0 }),
        Mode::Music => {
            let set = api.music_likes(true)?;
            let lm = api.page("LM", None, 1)?;
            let id = lm.ids.first().context("no recent music likes")?;
            ensure!(set.contains(id), "Music browser and LM do not match");
            println!(
                "Music: channel verified, {} liked IDs, first rating={}, classified={}",
                set.len(),
                api.rating(id)?,
                api.is_music(id)?
            );
            return Ok(0);
        }
        Mode::Main | Mode::Snapshot => {
            cfg.catalog(api, args.dry)?;
            return Ok(0);
        }
        _ => {}
    }
    let before = api.writes;
    let result =
        if args.mode == Mode::Likes || (cfg.likes && (full || likes::probe(api, &settings)?)) {
            status.phase = "likes";
            likes::run(api, &settings)
                .map(|plan| println!("likes: additions={} dry={}", plan.len(), args.dry))
        } else {
            Ok(())
        };
    let added = api.writes != before;
    if args.mode == Mode::Likes {
        if added && args.signal {
            if let Err(e) = result {
                eprintln!("partial transfer: {e:#}")
            }
            return Ok(10);
        }
        result?;
        return Ok(0);
    }
    if full || added {
        if let Err(ref err) = result {
            eprintln!("likes: {err:#}")
        }
        status.phase = "main";
        match cfg.catalog(api, args.dry) {
            Ok(v) => {
                status.phase = "library";
                status.library = cfg.local(&v, args)?;
                status.library_at = Some(jiff::Timestamp::now().as_second());
                status.phase = "likes";
            }
            Err(err) => {
                if args.mode == Mode::Daemon
                    && let Ok(v) = cfg.snapshot()
                {
                    // A stale snapshot may guide diagnostics but may never undo
                    // a more recent NAS change performed while offline.
                    let check = Args {
                        dry: true,
                        ..Default::default()
                    };
                    eprintln!(
                        "Main unavailable, checking local library against last good snapshot"
                    );
                    if let Err(e) = cfg.local(&v, &check) {
                        eprintln!("offline check: {e:#}");
                    }
                }
                return Err(err);
            }
        }
    }
    result?;
    Ok(0)
}

fn check_status(dir: &Path, now: i64) -> Result<()> {
    let v = ytm_sync::google::read(&dir.join("status.json"))?;
    let checked = v["checked_at"].as_i64().context("missing check time")?;
    let due = v["next_check_at"].as_i64().context("missing next check")?;
    let phase = match v["phase"].as_str() {
        Some(s @ ("ok" | "main" | "probe" | "likes" | "library")) => s,
        _ => bail!("invalid status phase"),
    };
    println!(
        "phase={phase} checked_at={checked} next_check_at={due} cycles={} failed_cycles={}",
        v["cycles"].as_u64().unwrap_or_default(),
        v["failed_cycles"].as_u64().unwrap_or_default()
    );
    if let Some(library) = v.get("library").filter(|v| !v.is_null()) {
        let inventory: Inventory =
            serde_json::from_value(library.clone()).context("invalid library counts")?;
        let at = v["library_at"].as_i64().context("missing library time")?;
        println!(
            "library_at={at} main_ids={} local_tracks={} unavailable={} pending={}",
            inventory.main_ids, inventory.local_tracks, inventory.unavailable, inventory.pending
        );
    }
    ensure!(
        checked > 0 && checked <= now + 120 && due >= checked && now <= due.saturating_add(120),
        "stale or invalid service status"
    );
    ensure!(
        phase == "ok" && v["last_ok_at"].as_i64() == Some(checked),
        "last cycle failed"
    );
    Ok(())
}

fn run() -> Result<u8> {
    if std::env::args().skip(1).eq(["--status"]) {
        let dir = setting("RUNTIME_DIRECTORY").unwrap_or("/run/ytm-sync".into());
        check_status(Path::new(&dir), jiff::Timestamp::now().as_second())?;
        return Ok(0);
    }
    if std::env::args()
        .nth(1)
        .is_some_and(|s| s == "--help" || s == "-h")
    {
        println!("{HELP}");
        return Ok(0);
    }
    let args = parse(std::env::args().skip(1))?;
    let cfg = Config::load()?;
    let _lock = if args.dry {
        None
    } else {
        let file = fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(cfg.dir.join(".ytm-sync.lock"))?;
        file.try_lock()
            .context("another ytm-sync instance is running")?;
        Some(file)
    };
    if matches!(args.mode, Mode::Offline | Mode::Index) {
        cfg.local(&cfg.snapshot()?, &args)?;
        return Ok(0);
    }
    let mut api = Google::new(&cfg.dir, args.dry)?;
    let mut status = Status::default();
    let runtime = setting("RUNTIME_DIRECTORY")
        .filter(|_| !args.dry)
        .map(PathBuf::from);
    let mut due = Instant::now();
    let mut failures = 0;
    let mut handled = cfg.signal();
    loop {
        let now = Instant::now();
        let signal = cfg.signal();
        let full = now >= due || signal != handled;
        let calls = api.http.calls;
        let writes = api.writes;
        let result = tick(&cfg, &mut api, &args, full, &mut status);
        if args.mode != Mode::Daemon || full || result.is_err() || failures > 0 {
            println!(
                "cycle full={full} requests={} elapsed_ms={} success={}",
                api.http.calls - calls,
                now.elapsed().as_millis(),
                result.is_ok()
            );
        }
        if args.mode != Mode::Daemon {
            return result;
        }
        if full {
            due = Instant::now() + cfg.full;
        }
        let mut sleep = cfg.probe;
        match result {
            Ok(_) => {
                failures = 0;
                handled = signal;
            }
            Err(e) => {
                failures = (failures + 1).min(4);
                eprintln!("sync: {e:#}");
                sleep = retry_delay(cfg.probe, failures);
                if full || api.writes != writes {
                    due = Instant::now() + sleep;
                }
            }
        }
        if !cfg.likes && cfg.inbox.is_none() && failures == 0 {
            sleep = cfg.full;
        }
        sleep = sleep.min(due.saturating_duration_since(Instant::now()));
        let left = api.quota_until - jiff::Timestamp::now().as_second();
        if left > 0 && !cfg.dir.join("music_bridge_pending.json").try_exists()? {
            sleep = Duration::from_secs(left as u64).min(cfg.full);
            due = Instant::now();
        }
        if let Some(dir) = &runtime {
            let at = jiff::Timestamp::now().as_second();
            status.elapsed_ms = now.elapsed().as_millis();
            status.last_requests = api.http.calls - calls;
            status.requests = api.http.calls;
            status.main_inserts = api.writes;
            status.quota_until = (api.quota_until > at).then_some(api.quota_until);
            status.finish(failures, at, sleep);
            if let Err(e) = status.publish(dir) {
                eprintln!("runtime status unavailable: {e:#}");
            }
        }
        std::thread::sleep(sleep);
    }
}
fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("ytm-sync: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_runtime_status_distinguishes_stale_and_recovered_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let mut status = Status::default();
        status.finish(0, 100, Duration::from_secs(60));
        status.phase = "library";
        status.finish(1, 160, Duration::from_secs(120));
        status.publish(dir.path()).unwrap();
        let value = ytm_sync::google::read(&dir.path().join("status.json")).unwrap();
        assert_eq!(value["phase"], "library");
        assert_eq!(value["next_check_at"], 280);
        assert_eq!(value["last_ok_at"], 100);
        assert!(check_status(dir.path(), 200).is_err());
        status.finish(0, 280, Duration::from_secs(60));
        assert_eq!(status.phase, "ok");
        assert_eq!(status.failed_cycles, 1);
        assert_eq!(status.last_ok_at, Some(280));
        assert_eq!(status.cycles, 3);
        status.publish(dir.path()).unwrap();
        assert!(check_status(dir.path(), 460).is_ok());
        assert!(check_status(dir.path(), 461).is_err());
        assert!(check_status(dir.path(), 1).is_err());
    }
    #[test]
    fn last_inventory_survives_probes_and_older_status_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("status.json");
        let mut status = Status::default();
        status.finish(0, 100, Duration::from_secs(60));
        let mut old = serde_json::to_value(&status)?;
        old.as_object_mut().unwrap().remove("library");
        fs::write(&path, serde_json::to_vec(&old)?)?;
        check_status(dir.path(), 101)?;
        status.library_at = Some(100);
        status.library = Some(Inventory {
            main_ids: 5,
            local_tracks: 4,
            unavailable: 1,
            pending: 1,
        });
        status.finish(0, 160, Duration::from_secs(60));
        status.publish(dir.path())?;
        check_status(dir.path(), 161)?;
        let mut v = ytm_sync::google::read(&path)?;
        assert_eq!(v["library_at"], 100);
        assert_eq!(v["library"]["pending"], 1);
        assert_eq!(v["library"].as_object().unwrap().len(), 4);
        v["library"]["pending"] = "not a count".into();
        fs::write(&path, serde_json::to_vec(&v)?)?;
        assert!(check_status(dir.path(), 161).is_err());
        Ok(())
    }
    #[test]
    fn probes_back_off_and_recover() {
        let p = Duration::from_secs(60);
        let waits: Vec<_> = [0, 1, 2, 3, 4, 50, 0]
            .into_iter()
            .map(|n| retry_delay(p, n).as_secs())
            .collect();
        assert_eq!(waits, [60, 120, 240, 480, 900, 900, 60]);
    }
    #[test]
    fn no_ambiguous_playlist() {
        assert_eq!(
            playlist_id("https://music.youtube.com/playlist?list=A_B-2&x=3").unwrap(),
            "A_B-2"
        );
        for bad in ["?list=A&list=B", "?list=../a", "?list=", "a", "?list=%0A"] {
            assert!(playlist_id(bad).is_err());
        }
    }
    #[test]
    fn read_only_modes() {
        for flag in ["--probe", "--main", "--check-music"] {
            assert!(parse([flag.to_owned()].into_iter()).unwrap().dry);
        }
        assert!(parse(["--daemon".into(), "--offline".into()].into_iter()).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn plain_disk_is_not_a_share() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".ytm_share_ok"), "").unwrap();
        assert!(!mounted(tmp.path()).unwrap());
    }
}
