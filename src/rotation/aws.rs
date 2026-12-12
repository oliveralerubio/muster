use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroizing;

use crate::errors::MusterError;
use crate::secrets::SecretValue;

const CURRENT: &str = "AWSCURRENT";
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE: usize = 512 * 1024;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct SecretArn(String);

impl SecretArn {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    fn region(&self) -> &str {
        self.0.split(':').nth(3).unwrap_or_default()
    }

    pub(super) fn valid(&self) -> bool {
        let mut parts = self.0.split(':');
        let (
            Some("arn"),
            Some(partition),
            Some("secretsmanager"),
            Some(region),
            Some(account),
            Some("secret"),
            Some(secret),
            None,
        ) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        )
        else {
            return false;
        };
        let Some((name, suffix)) = secret.rsplit_once('-') else {
            return false;
        };
        partition.starts_with("aws")
            && region_component(partition)
            && region_component(region)
            && account.len() == 12
            && account.bytes().all(|byte| byte.is_ascii_digit())
            && !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/_+=.@-".contains(&byte))
            && suffix.len() == 6
            && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }
}

fn region_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AwsConfig {
    executable: PathBuf,
    profile: Option<String>,
}

impl AwsConfig {
    pub(super) fn valid(&self) -> bool {
        self.executable.is_absolute()
            && self.profile.as_deref().is_none_or(|profile| {
                !profile.is_empty()
                    && !profile.starts_with('-')
                    && !profile.chars().any(char::is_control)
            })
    }
}

pub(super) trait Remote {
    fn start(&mut self, arn: &SecretArn, token: &str) -> Result<(), &'static str>;
    fn current(&mut self, arn: &SecretArn, token: &str) -> Result<SecretValue, &'static str>;
}

pub(super) struct Aws<'a> {
    config: &'a AwsConfig,
    executable: PathBuf,
    dir: &'a Path,
    history: Option<Result<(), &'static str>>,
}

impl<'a> Aws<'a> {
    pub(super) fn new(
        config: &'a AwsConfig,
        dir: &'a Path,
        fleet: &Path,
    ) -> Result<Self, MusterError> {
        let unavailable =
            || MusterError::Unavailable("the configured AWS CLI is unavailable".into());
        let executable = config
            .executable
            .canonicalize()
            .map_err(|_| unavailable())?;
        let fleet = fleet.canonicalize().map_err(|_| super::unsafe_location())?;
        if executable.starts_with(fleet) || !executable.is_file() {
            return Err(unavailable());
        }
        Ok(Self {
            config,
            executable,
            dir,
            history: None,
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(self.dir)
            .args([
                "--no-cli-pager",
                "--no-cli-auto-prompt",
                "--output",
                "json",
                "--cli-connect-timeout",
                "5",
                "--cli-read-timeout",
                "15",
            ])
            .env("AWS_IGNORE_CONFIGURED_ENDPOINT_URLS", "true")
            .env("AWS_MAX_ATTEMPTS", "1")
            .env_remove("AWS_DATA_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(profile) = &self.config.profile {
            cmd.args(["--profile", profile]);
        }
        cmd
    }

    fn check_cli_history(&mut self) -> Result<(), &'static str> {
        if let Some(checked) = self.history {
            return checked;
        }
        // The AWS CLI's optional history records service response bodies.
        let checked = output(self.command().args(["configure", "get", "cli_history"])).and_then(
            |(status, bytes)| match (status.code(), bytes.trim_ascii()) {
                (Some(0), b"disabled") | (Some(1), b"") => Ok(()),
                _ => Err("disable AWS CLI history in the selected profile before rotating"),
            },
        );
        self.history = Some(checked);
        checked
    }

    fn request<T: serde::de::DeserializeOwned>(
        &self,
        action: &str,
        arn: &SecretArn,
        query: &str,
        options: &[&str],
    ) -> Result<T, &'static str> {
        let (status, bytes) = output(
            self.command()
                .args([
                    "secretsmanager",
                    action,
                    "--region",
                    arn.region(),
                    "--secret-id",
                    arn.as_str(),
                    "--query",
                    query,
                ])
                .args(options),
        )?;
        if !status.success() {
            return Err(match action {
                "describe-secret" => "AWS DescribeSecret failed",
                "rotate-secret" => "AWS RotateSecret failed",
                _ => "AWS GetSecretValue failed",
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| "AWS CLI returned an invalid response")
    }

    fn describe(&mut self, arn: &SecretArn) -> Result<Description, &'static str> {
        self.check_cli_history()?;
        let description: Description = self.request(
            "describe-secret",
            arn,
            "{ARN: ARN, RotationEnabled: RotationEnabled, VersionIdsToStages: VersionIdsToStages}",
            &[],
        )?;
        if description.arn != arn.as_str() {
            return Err("AWS returned a different secret ARN");
        }
        Ok(description)
    }
}

impl Remote for Aws<'_> {
    fn start(&mut self, arn: &SecretArn, token: &str) -> Result<(), &'static str> {
        let description = self.describe(arn)?;
        if description.stages(token).is_some() {
            return Ok(());
        }
        if description.rotation_enabled != Some(true) {
            return Err("AWS Secrets Manager rotation is disabled for the mapped secret");
        }
        let response: Started = self.request(
            "rotate-secret",
            arn,
            "{ARN: ARN, VersionId: VersionId}",
            &["--client-request-token", token, "--rotate-immediately"],
        )?;
        if response.arn != arn.as_str() || response.version_id != token {
            return Err("AWS returned a different rotation version");
        }
        Ok(())
    }

    fn current(&mut self, arn: &SecretArn, token: &str) -> Result<SecretValue, &'static str> {
        let description = self.describe(arn)?;
        let stages = description.stages(token).unwrap_or_default();
        if !stages.iter().any(|stage| stage == CURRENT) {
            if stages.iter().any(|stage| stage == "AWSPREVIOUS") {
                return Err("AWS superseded the requested version before publication");
            }
            return Err("the requested AWS version is waiting for AWSCURRENT");
        }
        let response: Current = self.request(
            "get-secret-value",
            arn,
            "{ARN: ARN, VersionId: VersionId, VersionStages: VersionStages, SecretString: SecretString}",
            &["--version-id", token, "--version-stage", CURRENT],
        )?;
        response.into_value(arn, token)
    }
}

fn output(cmd: &mut Command) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), &'static str> {
    let mut child = cmd
        .spawn()
        .map_err(|_| "could not invoke the configured AWS CLI")?;
    let result = bounded_output(&mut child, CLI_TIMEOUT);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn bounded_output(
    child: &mut Child,
    timeout: Duration,
) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), &'static str> {
    let deadline = Instant::now() + timeout;
    let stdout = child.stdout.take().ok_or("AWS CLI stdout is unavailable")?;
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .spawn(move || {
            let mut bytes = Zeroizing::new(Vec::new());
            let read = stdout
                .take((MAX_RESPONSE + 1) as u64)
                .read_to_end(&mut bytes);
            let _ = send.send(read.map(|_| bytes));
        })
        .map_err(|_| "could not read AWS CLI output")?;
    let bytes = receive
        .recv_timeout(timeout)
        .map_err(|_| "AWS CLI timed out")?
        .map_err(|_| "could not read AWS CLI output")?;
    if bytes.len() > MAX_RESPONSE {
        return Err("AWS CLI output exceeded the response limit");
    }
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|_| "could not read AWS CLI status")?
        {
            return Ok((status, bytes));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("AWS CLI timed out");
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Description {
    #[serde(rename = "ARN")]
    arn: String,
    rotation_enabled: Option<bool>,
    version_ids_to_stages: Option<BTreeMap<String, Vec<String>>>,
}

impl Description {
    fn stages(&self, token: &str) -> Option<&[String]> {
        self.version_ids_to_stages
            .as_ref()?
            .get(token)
            .map(Vec::as_slice)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Started {
    #[serde(rename = "ARN")]
    arn: String,
    version_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Current {
    #[serde(rename = "ARN")]
    arn: String,
    version_id: String,
    version_stages: Vec<String>,
    #[serde(default, deserialize_with = "secret_value")]
    secret_string: Option<SecretValue>,
}

impl Current {
    fn into_value(self, arn: &SecretArn, token: &str) -> Result<SecretValue, &'static str> {
        if self.arn != arn.as_str()
            || self.version_id != token
            || !self.version_stages.iter().any(|stage| stage == CURRENT)
        {
            return Err("AWS returned a different or non-current secret version");
        }
        self.secret_string
            .ok_or("the mapped AWS secret has no SecretString")
    }
}

fn secret_value<'de, D: Deserializer<'de>>(input: D) -> Result<Option<SecretValue>, D::Error> {
    Option::<String>::deserialize(input).map(|value| value.map(SecretValue::new))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ARN: &str = "arn:aws:secretsmanager:us-east-1:000000000000:secret:test-AbCd12";
    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const VALUE: &str = "synthetic-string-value";

    struct Fixture {
        dir: tempfile::TempDir,
        config: AwsConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let executable = dir.path().join("aws-double");
            let script = format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in
        configure) /bin/cat history && exit 0; exit 2 ;;
        secretsmanager) shift; break ;;
    esac
    shift
done
action=$1
shift
while [ "$#" -gt 0 ]; do
    case "$1" in
        --secret-id) [ "$2" = '{ARN}' ] || exit 2; shift ;;
        --region) [ "$2" = us-east-1 ] || exit 2; shift ;;
        --client-request-token) [ "$2" = '{TOKEN}' ] || exit 2; rotate_token=1; shift ;;
        --rotate-immediately) immediate=1 ;;
        --version-id) [ "$2" = '{TOKEN}' ] || exit 2; get_token=1; shift ;;
        --version-stage) [ "$2" = AWSCURRENT ] || exit 2; get_stage=1; shift ;;
    esac
    shift
done
case "$action" in
    describe-secret) ;;
    rotate-secret) [ "$rotate_token$immediate" = 11 ] || exit 2 ;;
    get-secret-value) [ "$get_token$get_stage" = 11 ] || exit 2 ;;
    *) exit 2 ;;
esac
printf '%s\n' "$action" >> calls
/bin/cat "$action.json"
"#,
            );
            fs::write(&executable, script).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dir.path().join("history"), "disabled\n").unwrap();
            fs::create_dir(dir.path().join("fleet")).unwrap();
            let config = AwsConfig {
                executable,
                profile: Some("assumed-role".into()),
            };
            Self { dir, config }
        }

        fn client(&self) -> Aws<'_> {
            Aws::new(
                &self.config,
                self.dir.path(),
                &self.dir.path().join("fleet"),
            )
            .unwrap()
        }

        fn response(&self, action: &str, value: serde_json::Value) {
            fs::write(
                self.dir.path().join(format!("{action}.json")),
                value.to_string(),
            )
            .unwrap();
        }

        fn describe(&self, enabled: bool, stages: serde_json::Value) {
            self.response(
                "describe-secret",
                json!({
                    "ARN": ARN,
                    "RotationEnabled": enabled,
                    "VersionIdsToStages": stages,
                }),
            );
        }

        fn calls(&self) -> String {
            fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
        }
    }

    #[test]
    fn honors_rotation_enabled_and_requires_the_exact_current_version() {
        let fixture = Fixture::new();
        let mut client = fixture.client();
        let arn = SecretArn(ARN.into());
        fixture.describe(false, json!({}));
        assert!(client.start(&arn, TOKEN).is_err());
        assert_eq!(fixture.calls(), "describe-secret\n");

        fixture.describe(true, json!({}));
        fixture.response("rotate-secret", json!({ "ARN": ARN, "VersionId": TOKEN }));
        client.start(&arn, TOKEN).unwrap();
        fixture.describe(true, json!({ (TOKEN): ["AWSPENDING"] }));
        assert!(client.current(&arn, TOKEN).is_err());
        assert!(!fixture.calls().contains("get-secret-value"));
        client.start(&arn, TOKEN).unwrap();
        assert_eq!(fixture.calls().matches("rotate-secret").count(), 1);

        fixture.describe(true, json!({ (TOKEN): ["AWSCURRENT"] }));
        fixture.response("get-secret-value", json!({
            "ARN": ARN, "VersionId": "wrong", "VersionStages": ["AWSCURRENT"], "SecretString": VALUE,
        }));
        let error = client.current(&arn, TOKEN).unwrap_err();
        assert!(!error.contains(VALUE));
        fixture.response("get-secret-value", json!({
            "ARN": ARN, "VersionId": TOKEN, "VersionStages": ["AWSPREVIOUS"], "SecretString": VALUE,
        }));
        assert!(client.current(&arn, TOKEN).is_err());
        fixture.response("get-secret-value", json!({
            "ARN": ARN, "VersionId": TOKEN, "VersionStages": ["AWSCURRENT"], "SecretString": VALUE,
        }));
        assert_eq!(client.current(&arn, TOKEN).unwrap().expose(), VALUE);
    }

    #[test]
    fn refuses_a_profile_that_records_cli_history() {
        let fixture = Fixture::new();
        fs::write(fixture.dir.path().join("history"), "enabled\n").unwrap();
        let arn = SecretArn(ARN.into());
        let mut client = fixture.client();
        assert!(client
            .start(&arn, TOKEN)
            .unwrap_err()
            .contains("CLI history"));
        assert!(client
            .current(&arn, TOKEN)
            .unwrap_err()
            .contains("CLI history"));
        assert!(fixture.calls().is_empty());
    }
}
