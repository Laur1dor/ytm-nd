//! Explicit, interactive initial provisioning. Never invoked by the daemon.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use ytm_sync::{
    google::{client_credentials, setting},
    http::{Http, Query, params},
};

const CODE: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/youtube";

#[derive(Deserialize)]
struct Grant {
    device_code: String,
    user_code: String,
    verification_url: String,
    expires_in: u64,
    interval: Option<u64>,
}

fn grant(body: Value) -> Result<Grant> {
    let g: Grant = serde_json::from_value(body)
        .map_err(|_| anyhow::anyhow!("invalid device-code response"))?;
    ensure!(
        matches!(
            g.verification_url.as_str(),
            "https://www.google.com/device" | "https://google.com/device"
        ) && (1..=128).contains(&g.user_code.len())
            && g.user_code.bytes().all(|c| c.is_ascii_graphic())
            && !g.device_code.is_empty()
            && (1..=3600).contains(&g.expires_in)
            && (1..=120).contains(&g.interval.unwrap_or(5)),
        "unexpected Google verification response"
    );
    Ok(g)
}

fn post(client: &mut Http, url: &str, form: &str) -> Result<(u16, Value)> {
    client.send(Query {
        label: "OAuth device authorization",
        url,
        headers: &[("Content-Type", "application/x-www-form-urlencoded")],
        body: Some(form),
        read_only: false,
    })
}

fn poll(code: u16, body: &Value, interval: &mut u64, now: i64) -> Result<Option<Value>> {
    if code != 200 {
        match body["error"].as_str() {
            Some("authorization_pending") => return Ok(None),
            Some("slow_down") => {
                *interval += 5;
                return Ok(None);
            }
            Some("access_denied") => bail!("permission denied"),
            Some("expired_token") => bail!("device code expired"),
            _ => bail!("token endpoint returned HTTP {code}"),
        }
    }
    let field = |k: &str| {
        body[k]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("incomplete OAuth response")
    };
    let ttl = body["expires_in"]
        .as_i64()
        .filter(|s| (60..=86400).contains(s))
        .context("invalid token lifetime")?;
    Ok(Some(json!({
        "access_token": field("access_token")?,
        "refresh_token": field("refresh_token")?,
        "expires_at": now+ttl,
        "token_type":"Bearer",
    })))
}

fn save_new(dir: &Path, value: &Value) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dir.join("oauth.json"))
        .context("could not create oauth.json without overwriting existing credentials")?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn main() -> Result<()> {
    let Some(arg) = std::env::args().nth(1) else {
        bail!("usage: ytm-authorize --device (interactive, new credentials only)");
    };
    if matches!(arg.as_str(), "-h" | "--help") {
        println!(
            "ytm-authorize --device\nCreates a new OAuth grant in CONFIG_DIR after manual Google approval. Never overwrites oauth.json."
        );
        return Ok(());
    }
    ensure!(
        arg == "--device" && std::env::args().len() == 2,
        "expected --device"
    );
    ensure!(
        std::io::stdout().is_terminal() && std::io::stdin().is_terminal(),
        "authorization requires an interactive terminal"
    );
    let dir = PathBuf::from(setting("CONFIG_DIR").as_deref().unwrap_or("/config"));
    let lock = std::fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".ytm-sync.lock"))?;
    lock.try_lock()
        .context("stop the writer before provisioning credentials")?;
    ensure!(
        !dir.join("oauth.json").try_exists()?,
        "oauth.json already exists"
    );
    let (id, secret) = client_credentials(&dir)?;
    let mut http = Http::new(&dir)?;
    let start = Instant::now();
    let (code, body) = post(
        &mut http,
        CODE,
        &params(&[("client_id", &id), ("scope", SCOPE)]),
    )?;
    ensure!(code == 200, "device authorization returned HTTP {code}");
    let grant = grant(body)?;
    println!(
        "Confirm YouTube access for the intended playlist owner at {} with code {}",
        grant.verification_url, grant.user_code
    );
    let form = params(&[
        ("client_id", &id),
        ("client_secret", &secret),
        ("device_code", &grant.device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ]);
    let mut interval = grant.interval.unwrap_or(5);
    while start.elapsed().as_secs() + interval < grant.expires_in {
        std::thread::sleep(Duration::from_secs(interval));
        let (code, body) = post(&mut http, TOKEN, &form)?;
        if let Some(value) = poll(
            code,
            &body,
            &mut interval,
            jiff::Timestamp::now().as_second(),
        )? {
            save_new(&dir, &value)?;
            println!(
                "Saved oauth.json. Verify ownership and run a preview before enabling writes."
            );
            return Ok(());
        }
    }
    bail!("device code expired")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval_waits_and_denials_emit_no_secrets() {
        let mut seconds = 5;
        for (error, delay) in [
            ("authorization_pending", 5),
            ("slow_down", 10),
            ("slow_down", 15),
        ] {
            assert!(
                poll(400, &json!({"error":error}), &mut seconds, 0)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(seconds, delay);
        }
        for error in ["access_denied", "expired_token", "secret-marker"] {
            let failure = poll(403, &json!({"error":error}), &mut seconds, 0).unwrap_err();
            assert!(!failure.to_string().contains("secret-marker"));
        }
    }

    #[test]
    fn reject_other_destinations_and_controls() {
        let mut body = json!({"user_code":"TEST","device_code":"test","verification_url":"https://www.google.com/device","expires_in":900});
        assert!(grant(body.clone()).is_ok());
        body["verification_url"] = json!("https://example.invalid/");
        assert!(grant(body).is_err());
    }

    #[test]
    fn requires_refresh_and_never_replaces_a_grant() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut delay = 5;
        let mut body = json!({"access_token":"fake","expires_in":3600});
        assert!(poll(200, &body, &mut delay, 0).is_err());
        body["refresh_token"] = json!("test");
        let grant = poll(200, &body, &mut delay, 3)?.unwrap();
        assert_eq!(grant["expires_at"], 3603);
        save_new(dir.path(), &grant)?;
        assert!(save_new(dir.path(), &json!({})).is_err());
        let file = dir.path().join("oauth.json");
        assert_eq!(ytm_sync::google::read(&file)?, grant);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }
}
