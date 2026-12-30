use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, IsTerminal, Read};
use std::path::Path;
use std::time::{Duration, Instant};
use ureq::http::{HeaderValue, Method, Request, Response, Uri, uri::Scheme};

const API: &str = "http://127.0.0.1:4533/api/radio";
const PAGE: &str = "?_start=0&_end=5000";
const AUTH: &str = "X-ND-Authorization";
const BOUNDARY: &str = "radio-apply-cover-boundary";
const INTERVAL: Duration = Duration::from_micros(166_667);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    id: String,
    name: String,
    before: String,
    before_url: String,
    #[serde(deserialize_with = "Option::deserialize")]
    url: Option<String>,
}

impl Entry {
    fn stream(&self) -> &str {
        self.url.as_deref().unwrap_or(&self.before_url)
    }

    fn needs_update(&self, station: &Station) -> Result<bool> {
        if station.name == self.name && station.stream_url == self.stream() {
            return Ok(false);
        }
        ensure!(
            station.name == self.before && station.stream_url == self.before_url,
            "unexpected name or stream URL for {}",
            self.id
        );
        Ok(true)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Station {
    id: String,
    name: String,
    stream_url: String,
    home_page_url: String,
    #[serde(default)]
    uploaded_image: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Update<'a> {
    name: &'a str,
    stream_url: &'a str,
    home_page_url: &'a str,
}

fn https(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    uri.scheme() == Some(&Scheme::HTTPS)
        && !url.contains(['#', '\\'])
        && uri.authority().is_some_and(|authority| {
            let host = authority.host();
            let valid_host = if let Some(ip) = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
            {
                ip.parse::<std::net::Ipv6Addr>().is_ok()
            } else {
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            };
            valid_host
                && !authority.as_str().contains('@')
                && (authority.as_str() == host || authority.port_u16().is_some())
        })
}

fn manifest(bytes: &[u8]) -> Result<Vec<Entry>> {
    let plan: Vec<Entry> =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid manifest JSON"))?;
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for entry in &plan {
        // Case variants would share a cover on a case-insensitive filesystem.
        ensure!(
            entry.id.len() == 22
                && entry
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && ids.insert(entry.id.to_ascii_lowercase()),
            "invalid or duplicate manifest ID"
        );
        ensure!(
            !entry.name.trim().is_empty()
                && !entry.name.chars().any(char::is_control)
                && names.insert(name_key(&entry.name)),
            "invalid or duplicate target name for {}",
            entry.id
        );
        ensure!(
            entry.url.as_deref().is_none_or(https),
            "invalid HTTPS replacement for {}",
            entry.id
        );
    }
    Ok(plan)
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn read_file(directory: &Path, name: &str) -> Result<Vec<u8>> {
    let path = directory.join(name);
    let metadata = fs::symlink_metadata(&path).with_context(|| format!("cannot inspect {name}"))?;
    ensure!(metadata.is_file(), "{name} must be a regular file");
    let mut file = File::open(&path).with_context(|| format!("cannot open {name}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file
            .metadata()
            .with_context(|| format!("cannot inspect {name}"))?;
        ensure!(
            opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
            "{name} changed while opening"
        );
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {name}"))?;
    Ok(bytes)
}

fn cover(directory: &Path, entry: &Entry) -> Result<Vec<u8>> {
    let jpeg = read_file(directory, &format!("{}.jpg", entry.id))?;
    ensure!(
        jpeg.starts_with(&[0xff, 0xd8, 0xff]) && jpeg.ends_with(&[0xff, 0xd9]),
        "invalid JPEG for {}",
        entry.id
    );
    ensure!(
        !jpeg
            .windows(BOUNDARY.len())
            .any(|part| part == BOUNDARY.as_bytes()),
        "JPEG contains the multipart boundary for {}",
        entry.id
    );
    Ok(jpeg)
}

fn multipart(jpeg: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"cover.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
    ).into_bytes();
    body.extend_from_slice(jpeg);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

fn authorization(input: impl BufRead) -> Result<HeaderValue> {
    let mut token = String::new();
    input
        .take(8193)
        .read_line(&mut token)
        .context("cannot read token from stdin")?;
    let token = token.trim_end_matches(['\r', '\n']);
    ensure!(
        !token.is_empty()
            && token.len() <= 8192
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
        "invalid token on stdin"
    );
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow::anyhow!("invalid token on stdin"))?;
    value.set_sensitive(true);
    Ok(value)
}

struct Api<F> {
    authorization: HeaderValue,
    exchange: F,
}

impl<F> Api<F>
where
    F: FnMut(Request<&[u8]>) -> Result<Response<Vec<u8>>>,
{
    fn request(
        &mut self,
        method: Method,
        suffix: &str,
        body: &[u8],
        content_type: Option<&str>,
        action: &str,
    ) -> Result<Response<Vec<u8>>> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{API}{suffix}"))
            .header(AUTH, self.authorization.clone());
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        let request = request
            .body(body)
            .map_err(|_| anyhow::anyhow!("{action}: invalid request"))?;
        let response = (self.exchange)(request).with_context(|| action.to_owned())?;
        ensure!(
            response.status().is_success(),
            "{action}: HTTP {}",
            response.status().as_u16()
        );
        Ok(response)
    }

    fn catalog(&mut self) -> Result<Vec<Station>> {
        let response = self.request(Method::GET, PAGE, &[], None, "read station catalog")?;
        let count = response
            .headers()
            .get("X-Total-Count")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .context("missing or invalid station count")?;
        let rows: Vec<Station> = serde_json::from_slice(response.body())
            .map_err(|_| anyhow::anyhow!("invalid station catalog response"))?;
        ensure!(
            count == rows.len() && count <= 5000,
            "station catalog is incomplete"
        );
        Ok(rows)
    }

    fn station(&mut self, entry: &Entry) -> Result<Station> {
        let response = self.request(
            Method::GET,
            &format!("/{}", entry.id),
            &[],
            None,
            &format!("read {}", entry.id),
        )?;
        let station: Station = serde_json::from_slice(response.body())
            .map_err(|_| anyhow::anyhow!("invalid station response for {}", entry.id))?;
        ensure!(
            station.id == entry.id,
            "station ID mismatch for {}",
            entry.id
        );
        Ok(station)
    }

    fn update(&mut self, entry: &Entry, station: &Station) -> Result<()> {
        let json = serde_json::to_vec(&Update {
            name: &entry.name,
            stream_url: entry.stream(),
            home_page_url: &station.home_page_url,
        })
        .map_err(|_| anyhow::anyhow!("cannot encode station update"))?;
        self.request(
            Method::PUT,
            &format!("/{}", entry.id),
            &json,
            Some("application/json"),
            &format!("update {}", entry.id),
        )?;
        Ok(())
    }

    fn upload(&mut self, entry: &Entry, jpeg: &[u8]) -> Result<()> {
        self.request(
            Method::POST,
            &format!("/{}/image", entry.id),
            &multipart(jpeg),
            Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
            &format!("upload cover for {}", entry.id),
        )?;
        Ok(())
    }
}

fn check_catalog(
    plan: &[Entry],
    catalog: &[Station],
    home_pages: Option<&HashMap<&str, String>>,
) -> Result<(usize, usize)> {
    let targets: HashMap<_, _> = plan
        .iter()
        .map(|entry| (name_key(&entry.name), entry.id.as_str()))
        .collect();
    let mut by_id = HashMap::new();
    for station in catalog {
        ensure!(
            by_id.insert(station.id.as_str(), station).is_none(),
            "duplicate ID in station catalog"
        );
        if let Some(id) = targets.get(&name_key(&station.name)) {
            ensure!(*id == station.id, "target name already in use for {id}");
        }
    }
    let (mut updates, mut uploads) = (0, 0);
    for entry in plan {
        let station = by_id
            .get(entry.id.as_str())
            .with_context(|| format!("missing station {}", entry.id))?;
        let update = entry.needs_update(station)?;
        let upload = station.uploaded_image.is_empty();
        if let Some(home_pages) = home_pages {
            ensure!(
                !update
                    && !upload
                    && home_pages.get(entry.id.as_str()) == Some(&station.home_page_url),
                "final state differs from plan for {}",
                entry.id
            );
        }
        updates += usize::from(update);
        uploads += usize::from(upload);
    }
    Ok((updates, uploads))
}

fn execute(
    api: &mut Api<impl FnMut(Request<&[u8]>) -> Result<Response<Vec<u8>>>>,
    plan: &[Entry],
    apply: bool,
    mut load_cover: impl FnMut(&Entry) -> Result<Vec<u8>>,
) -> Result<()> {
    let (updates, uploads) = check_catalog(plan, &api.catalog()?, None)?;
    for (index, entry) in plan.iter().enumerate() {
        load_cover(entry)?;
        if !apply && (index + 1) % 100 == 0 {
            println!("Checked {}/{} stations", index + 1, plan.len());
        }
    }
    println!(
        "{}: {} stations, {updates} updates, {uploads} cover uploads",
        if apply { "Plan" } else { "Dry run" },
        plan.len()
    );
    if !apply {
        return Ok(());
    }

    let mut next = Instant::now();
    let mut home_pages = HashMap::new();
    for (index, entry) in plan.iter().enumerate() {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        let mut station = api.station(entry)?;
        home_pages.insert(entry.id.as_str(), station.home_page_url.clone());
        let update = entry.needs_update(&station)?;
        if update {
            api.update(entry, &station)?;
            station = api.station(entry)?;
            ensure!(
                !entry.needs_update(&station)?,
                "update was not confirmed for {}",
                entry.id
            );
        }
        let upload = station.uploaded_image.is_empty();
        if upload {
            api.upload(entry, &load_cover(entry)?)?;
        }
        if update || upload {
            next = Instant::now() + INTERVAL;
        }
        if (index + 1) % 100 == 0 {
            println!("Processed {}/{} stations", index + 1, plan.len());
        }
    }
    check_catalog(plan, &api.catalog()?, Some(&home_pages))?;
    println!("Verified {} stations", plan.len());
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (apply, directory) = match args.as_slice() {
        [directory] if directory != "--apply" => (false, Path::new(directory)),
        [flag, directory] if flag == "--apply" => (true, Path::new(directory)),
        _ => bail!("usage: radio-apply [--apply] DIRECTORY"),
    };
    let plan = manifest(&read_file(directory, "manifest.json")?)?;
    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "provide the token through a pipe or redirected stdin"
    );
    let authorization = authorization(stdin.lock())?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut api = Api {
        authorization,
        exchange: |request: Request<&[u8]>| {
            let read = request.method() == Method::GET;
            let (parts, mut body) = agent
                .run(request)
                .map_err(|_| anyhow::anyhow!("loopback request failed"))?
                .into_parts();
            let bytes = if read && parts.status.is_success() {
                body.read_to_vec()
                    .map_err(|_| anyhow::anyhow!("cannot read API response"))?
            } else {
                Vec::new()
            };
            Ok(Response::from_parts(parts, bytes))
        },
    };
    execute(&mut api, &plan, apply, |entry| cover(directory, entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ID: &str = "abcdefghijklmnopqrstuv";
    const OTHER: &str = "abcdefghijklmnopqrstuw";
    const OLD: &str = "http://old.example/live";
    const NEW: &str = "https://new.example/live";
    const JPEG: &[u8] = b"\xff\xd8\xff\xd9";

    fn item() -> Value {
        json!({"id":ID,"name":"New","before":"Old","beforeUrl":OLD,"url":NEW})
    }

    fn plan(items: Value) -> Result<Vec<Entry>> {
        manifest(&serde_json::to_vec(&items)?)
    }

    fn row(id: &str, name: &str, stream: &str, image: bool) -> Value {
        let mut row =
            json!({"id":id,"name":name,"streamUrl":stream,"homePageUrl":"https://home.example/"});
        if image {
            row["uploadedImage"] = json!("existing.jpg");
        }
        row
    }

    fn api<F>(exchange: F) -> Api<F>
    where
        F: FnMut(Request<&[u8]>) -> Result<Response<Vec<u8>>>,
    {
        Api {
            authorization: authorization(&b"test-token\r\n"[..]).unwrap(),
            exchange,
        }
    }

    fn response(value: Value) -> Result<Response<Vec<u8>>> {
        let mut response = Response::builder();
        if let Some(rows) = value.as_array() {
            response = response.header("X-Total-Count", rows.len());
        }
        Ok(response.body(serde_json::to_vec(&value)?)?)
    }

    #[test]
    fn rejects_invalid_manifest_fields_and_duplicates() {
        for field in ["beforeUrl", "url"] {
            let mut item = item();
            item.as_object_mut().unwrap().remove(field);
            assert!(plan(json!([item])).is_err());
        }
        for (field, invalid) in [
            ("id", json!("../../outside")),
            ("beforeUrl", Value::Null),
            ("url", json!("http://example.test/")),
            ("url", json!("https://user@example.test/")),
            ("url", json!("https://example.test:/")),
            ("url", json!("https://example.test/#fragment")),
        ] {
            let mut item = item();
            item[field] = invalid;
            assert!(plan(json!([item])).is_err(), "{field}");
        }
        assert!(plan(json!([item(), item()])).is_err());
        let mut second = item();
        second["id"] = json!(OTHER);
        second["name"] = json!(" new ");
        assert!(plan(json!([item(), second])).is_err());

        let mut item = item();
        item["url"] = Value::Null;
        assert_eq!(plan(json!([item])).unwrap()[0].stream(), OLD);
        assert!(https("https://[::1]:443/live"));
        assert!(authorization(&b"bad token\n"[..]).is_err());
    }

    #[test]
    fn preflight_blocks_entire_batch_on_conflicts() {
        let mut second = item();
        second["id"] = json!(OTHER);
        second["name"] = json!("Second");
        let plan = plan(json!([item(), second])).unwrap();
        let first = row(ID, "Old", OLD, false);
        for catalog in [
            json!([first]),                                  // Missing ID.
            json!([first, first]),                           // Repeated API ID.
            json!([first, row(OTHER, " new ", OLD, false)]), // Occupied target.
            json!([first, row(OTHER, "Old", "https://other.example/", false)]),
            json!([first, row(OTHER, "Second", OLD, false)]), // Mixed states.
        ] {
            let mut api = api(|request| {
                assert_eq!(
                    request.uri().path_and_query().unwrap(),
                    "/api/radio?_start=0&_end=5000"
                );
                response(catalog.clone())
            });
            assert!(execute(&mut api, &plan, true, |_| panic!("preflight must stop")).is_err());
        }
    }

    #[test]
    fn dry_run_is_read_only() -> Result<()> {
        let plan = plan(json!([item()]))?;
        let mut calls = 0;
        let mut api = api(|request| {
            calls += 1;
            assert_eq!(request.method(), Method::GET);
            assert_eq!(request.uri().to_string(), format!("{API}{PAGE}"));
            response(json!([row(ID, "Old", OLD, false)]))
        });
        execute(&mut api, &plan, false, |_| Ok(JPEG.to_vec()))?;
        assert_eq!(calls, 1);
        Ok(())
    }

    #[test]
    fn applies_and_resumes_through_the_http_handlers() -> Result<()> {
        let plan = plan(json!([item()]))?;
        let station_path = format!("/api/radio/{ID}");
        let image_path = format!("{station_path}/image");
        for (mut updated, mut uploaded, expected) in [
            (false, false, (1, 1)),
            (true, false, (0, 1)),
            (true, true, (0, 0)),
            (false, true, (1, 0)),
        ] {
            let (mut puts, mut posts) = (0, 0);
            let mut previous_get = false;
            let mut catalog_reads = 0;
            let mut api = api(|request| {
                assert_eq!(request.uri().scheme_str(), Some("http"));
                assert_eq!(
                    request.uri().authority().unwrap().as_str(),
                    "127.0.0.1:4533"
                );
                assert_eq!(request.headers()[AUTH], "Bearer test-token");
                assert!(request.headers()[AUTH].is_sensitive());
                let station = row(
                    ID,
                    if updated { "New" } else { "Old" },
                    if updated { NEW } else { OLD },
                    uploaded,
                );
                let path = request.uri().path_and_query().unwrap().as_str();
                match (request.method(), path) {
                    (&Method::GET, "/api/radio?_start=0&_end=5000") => {
                        catalog_reads += 1;
                        response(json!([station]))
                    }
                    (&Method::GET, path) if path == station_path => {
                        previous_get = true;
                        response(station)
                    }
                    (&Method::PUT, path) if path == station_path => {
                        assert!(previous_get && !updated);
                        previous_get = false;
                        assert_eq!(request.headers()["Content-Type"], "application/json");
                        assert_eq!(
                            serde_json::from_slice::<Value>(request.body())?,
                            json!({"name":"New","streamUrl":NEW,"homePageUrl":"https://home.example/"})
                        );
                        puts += 1;
                        updated = true;
                        response(Value::Null)
                    }
                    (&Method::POST, path) if path == image_path => {
                        assert!(previous_get && updated && !uploaded);
                        previous_get = false;
                        assert_eq!(
                            request.headers()["Content-Type"],
                            format!("multipart/form-data; boundary={BOUNDARY}")
                        );
                        let prefix = format!(
                            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"cover.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
                        );
                        let suffix = format!("\r\n--{BOUNDARY}--\r\n");
                        assert_eq!(
                            *request.body(),
                            [prefix.as_bytes(), JPEG, suffix.as_bytes()].concat()
                        );
                        posts += 1;
                        uploaded = true;
                        response(Value::Null)
                    }
                    _ => panic!("unexpected request"),
                }
            });
            execute(&mut api, &plan, true, |_| Ok(JPEG.to_vec()))?;
            assert_eq!((puts, posts), expected);
            assert_eq!(catalog_reads, 2);
        }
        Ok(())
    }

    #[test]
    fn detects_a_new_state_before_write_and_missing_final_cover() -> Result<()> {
        let plan = plan(json!([item()]))?;
        let mut stale = api(|request| {
            assert_eq!(request.method(), Method::GET);
            if request.uri().query().is_some() {
                return response(json!([row(ID, "Old", OLD, false)]));
            }
            response(row(ID, "Changed", OLD, false))
        });
        assert!(execute(&mut stale, &plan, true, |_| Ok(JPEG.to_vec())).is_err());
        let mut missing = api(|request| {
            let station = row(ID, "New", NEW, false);
            match (request.method(), request.uri().query()) {
                (&Method::GET, Some(_)) => response(json!([station])),
                (&Method::GET, None) => response(station),
                (&Method::POST, None) => response(Value::Null),
                _ => panic!("unexpected request"),
            }
        });
        assert!(
            execute(&mut missing, &plan, true, |_| Ok(JPEG.to_vec()))
                .unwrap_err()
                .to_string()
                .contains("final state")
        );
        Ok(())
    }

    #[test]
    fn rejects_redirects_and_truncated_catalogs() {
        for (status, count, message) in [(302, 1, "HTTP 302"), (200, 2, "incomplete")] {
            let mut api = api(|_| {
                Ok(Response::builder()
                    .status(status)
                    .header("Location", "https://private.example/")
                    .header("X-Total-Count", count)
                    .body(serde_json::to_vec(&json!([row(ID, "Old", OLD, false)]))?)?)
            });
            let error = api.catalog().err().unwrap().to_string();
            assert!(error.contains(message));
            assert!(!error.contains("private.example"));
        }
    }
}
