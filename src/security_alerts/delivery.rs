use std::time::Duration;

use serde::Deserialize;
use ureq::http::{HeaderValue, Uri};

use super::governance::Alert;

const TITLE: &str = "Muster security alert";

#[derive(Deserialize)]
#[serde(tag = "destination", rename_all = "snake_case", deny_unknown_fields)]
enum Config {
    Desktop,
    Webhook {
        url: String,
        bearer_token_env: Option<String>,
    },
    Ntfy {
        url: String,
        bearer_token_env: Option<String>,
    },
}

pub(super) enum Destination {
    Desktop,
    Https {
        url: Uri,
        bearer_token_env: Option<String>,
        ntfy: bool,
    },
}

impl Destination {
    pub(super) fn parse(text: &str) -> Result<Self, ()> {
        let (url, bearer_token_env, ntfy) = match toml::from_str(text).map_err(|_| ())? {
            Config::Desktop => {
                return if cfg!(target_os = "linux") {
                    Ok(Self::Desktop)
                } else {
                    Err(())
                }
            }
            Config::Webhook {
                url,
                bearer_token_env,
            } => (url, bearer_token_env, false),
            Config::Ntfy {
                url,
                bearer_token_env,
            } => (url, bearer_token_env, true),
        };
        if url.contains('#')
            || bearer_token_env
                .as_deref()
                .is_some_and(|name| !env_name(name))
        {
            return Err(());
        }
        let url: Uri = url.parse().map_err(|_| ())?;
        let authority = url.authority().ok_or(())?;
        if url.scheme_str() != Some("https")
            || authority.host().is_empty()
            || authority.as_str().contains('@')
            || url.query().is_some()
        {
            return Err(());
        }
        Ok(Self::Https {
            url,
            bearer_token_env,
            ntfy,
        })
    }

    pub(super) fn deliver(&self, alert: &Alert, timeout: Duration) -> bool {
        let (url, bearer_token_env, ntfy) = match self {
            Self::Desktop => return notify_desktop(alert, timeout),
            Self::Https {
                url,
                bearer_token_env,
                ntfy,
            } => (url, bearer_token_env, *ntfy),
        };
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build()
            .new_agent();
        let mut request = agent
            .post(url.clone())
            .header("Idempotency-Key", alert.id.as_str());
        if let Some(name) = bearer_token_env {
            let Ok(token) = std::env::var(name) else {
                return false;
            };
            if token.is_empty() {
                return false;
            }
            let Ok(mut authorization) = HeaderValue::from_str(&format!("Bearer {token}")) else {
                return false;
            };
            authorization.set_sensitive(true);
            request = request.header("Authorization", authorization);
        }
        let response = if ntfy {
            request
                .header("Title", TITLE)
                .header("Content-Type", "text/plain; charset=utf-8")
                .send(alert.message())
        } else {
            request.send_json(alert)
        };
        response.is_ok_and(|response| response.status().is_success())
    }
}

fn env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[cfg(target_os = "linux")]
fn desktop_command(message: &str) -> std::process::Command {
    use std::process::{Command, Stdio};

    let mut command = Command::new("/usr/bin/notify-send");
    command.env_clear().envs(
        [
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "DISPLAY",
            "XAUTHORITY",
        ]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
    );
    command
        .args([
            "--app-name=Muster",
            "--urgency=critical",
            "--",
            TITLE,
            message,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(target_os = "linux")]
fn notify_desktop(alert: &Alert, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let Ok(mut child) = desktop_command(&alert.message()).spawn() else {
        return false;
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn notify_desktop(_: &Alert, _: Duration) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_explicit_https_destinations() {
        for url in [
            "http://127.0.0.1/topic",
            "/topic",
            "https://user@example.invalid/topic",
            "https://example.invalid/topic?key=private",
            "https://example.invalid/topic#path",
        ] {
            assert!(
                Destination::parse(&format!("destination = 'webhook'\nurl = '{url}'")).is_err()
            );
        }
        assert!(Destination::parse("destination = 'ntfy'\nurl = 'https://example.invalid/topic'\nbearer_token_env = 'MUSTER_ALERT_TOKEN'").is_ok());
        assert!(Destination::parse(
            "destination = 'ntfy'\nurl = 'https://example.invalid/topic'\nbearer_token = 'literal'"
        )
        .is_err());
        assert!(Destination::parse("destination = 'ntfy'\nurl = 'https://example.invalid/topic'\nbearer_token_env = '$MUSTER_ALERT_TOKEN'").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_delivery_selects_the_system_binary_and_separates_arguments() {
        assert!(Destination::parse("destination = 'desktop'").is_ok());
        let command = desktop_command("body");
        assert_eq!(command.get_program(), "/usr/bin/notify-send");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--app-name=Muster",
                "--urgency=critical",
                "--",
                TITLE,
                "body"
            ]
        );
        assert!(command
            .get_envs()
            .all(|(name, _)| name != "PATH" && name != "LD_PRELOAD"));
    }
}
