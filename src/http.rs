//! Small, bounded JSON transport. Credentials stay in headers or POST bodies.
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{path::Path, time::Duration};
use ureq::{Agent, Error, Proxy};

pub struct Http {
    primary: Agent,
    fallback: Option<Agent>,
    using_backup: bool,
    pub calls: usize,
}

fn client(proxy: Option<&str>) -> Result<Agent> {
    let proxy = proxy
        .map(Proxy::new)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid proxy configuration"))?;
    Ok(Agent::config_builder()
        .proxy(proxy)
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_resolve(Some(Duration::from_secs(4)))
        .timeout_global(Some(Duration::from_secs(18)))
        .max_idle_connections(5)
        .build()
        .into())
}

fn retryable(e: &Error) -> bool {
    matches!(
        e,
        Error::Timeout(_)
            | Error::ConnectionFailed
            | Error::ConnectProxyFailed(_)
            | Error::BodyStalled
            | Error::HostNotFound
            | Error::Io(_)
    )
}

pub struct Query<'a> {
    pub label: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a str>,
    pub read_only: bool,
}

impl Query<'_> {
    fn send(&self, agent: &Agent) -> Result<(u16, Vec<u8>), Error> {
        let mut response = match self.body {
            Some(data) => {
                let mut req = agent.post(self.url);
                for &(k, v) in self.headers {
                    req = req.header(k, v);
                }
                req.send(data)?
            }
            None => {
                let mut req = agent.get(self.url);
                for &(k, v) in self.headers {
                    req = req.header(k, v);
                }
                req.call()?
            }
        };
        let status = response.status().as_u16();
        let data = response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_vec()?;
        Ok((status, data))
    }
}

impl Http {
    pub fn new(dir: &Path) -> Result<Self> {
        // Only use explicitly configured routes. Never inherit a shell proxy for OAuth.
        let path = dir.join("routes.json");
        let routes: Vec<String> = if path.try_exists()? {
            serde_json::from_slice(&std::fs::read(path)?)?
        } else {
            vec!["direct".into()]
        };
        ensure!(
            (1..=2).contains(&routes.len()),
            "expected one or two routes"
        );
        let route = |s: &String| client((s != "direct").then_some(s.as_str()));
        Ok(Self {
            primary: route(&routes[0])?,
            fallback: routes.get(1).map(route).transpose()?,
            using_backup: false,
            calls: 0,
        })
    }

    // A failed write can change the route for the next operation but
    // must not be replayed. Only idempotent reads have a retry budget.
    fn retry_after(&mut self, read_only: bool, attempt: usize) -> Option<Duration> {
        if attempt >= 2 {
            return None;
        }
        let seconds = if self.fallback.is_some() {
            self.using_backup = !self.using_backup;
            [0, 2][attempt]
        } else {
            [2, 8][attempt]
        };
        read_only.then(|| Duration::from_secs(seconds))
    }

    pub fn send(&mut self, q: Query<'_>) -> Result<(u16, Value)> {
        let mut attempt = 0;
        loop {
            self.calls += 1;
            let agent = if self.using_backup {
                self.fallback.as_ref().unwrap_or(&self.primary)
            } else {
                &self.primary
            };
            let result = q.send(agent);
            let retry = match &result {
                Ok((status, _)) => matches!(status, 502..=504),
                Err(e) => retryable(e),
            };
            if retry && let Some(delay) = self.retry_after(q.read_only, attempt) {
                eprintln!(
                    "{}: temporary error, retry in {}s",
                    q.label,
                    delay.as_secs()
                );
                std::thread::sleep(delay);
                attempt += 1;
                continue;
            }
            // Avoid URLs with API keys, session material or raw response text in logs.
            let (code, bytes) = match result {
                Ok(v) => v,
                Err(err) => {
                    let kind = match err {
                        Error::HostNotFound => "DNS",
                        Error::Timeout(_) => "timeout",
                        Error::Io(_)
                        | Error::ConnectionFailed
                        | Error::ConnectProxyFailed(_)
                        | Error::BodyStalled => "connection",
                        Error::Tls(_) | Error::Rustls(_) => "TLS",
                        _ => "HTTP transport",
                    };
                    bail!(
                        "{}: {kind} failure after {} attempt(s)",
                        q.label,
                        attempt + 1
                    )
                }
            };
            if !(200..300).contains(&code) {
                return Ok((code, serde_json::from_slice(&bytes).unwrap_or(Value::Null)));
            }
            return Ok((
                code,
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("{}: invalid JSON", q.label))?,
            ));
        }
    }
}

pub fn params(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redact_proxy_and_reject_bad_routes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("routes.json"),
            r#"["invalid://privateuser:secret@invalid"]"#,
        )
        .unwrap();
        assert!(
            !Http::new(dir.path())
                .err()
                .unwrap()
                .to_string()
                .contains("secret")
        );
    }
    #[test]
    fn failover_never_replays_writes_and_bounds_read_retries() {
        let dir = tempfile::tempdir().unwrap();
        let mut direct = Http::new(dir.path()).unwrap();
        assert_eq!(direct.retry_after(true, 0), Some(Duration::from_secs(2)));
        assert_eq!(direct.retry_after(true, 1), Some(Duration::from_secs(8)));
        assert_eq!(direct.retry_after(true, 2), None);
        assert_eq!(direct.retry_after(false, 0), None);
        std::fs::write(
            dir.path().join("routes.json"),
            r#"["socks5h://127.0.0.1:1","direct"]"#,
        )
        .unwrap();
        let mut both = Http::new(dir.path()).unwrap();
        assert_eq!(both.retry_after(true, 0), Some(Duration::ZERO));
        assert!(both.using_backup);
        assert_eq!(both.retry_after(true, 1), Some(Duration::from_secs(2)));
        assert!(!both.using_backup);
        assert_eq!(both.retry_after(true, 2), None);
        assert!(!both.using_backup);
        assert_eq!(both.retry_after(false, 0), None);
        assert!(both.using_backup);
    }

    #[test]
    fn form_escape() {
        assert_eq!(params(&[("a", "& +")]), "a=%26+%2B");
    }
}
