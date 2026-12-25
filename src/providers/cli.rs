//! Optional CLI-backed providers (`op`, `bws`, `doppler`, `infisical`).
//!
//! Each shells out to its vendor CLI, capturing the stdout value. If the CLI
//! is missing from PATH, resolution fails with [`ProviderErrorKind::Unavailable`]
//! (exit 4). Stderr is classified into typed provider errors (unauthorized,
//! not found, rate-limited) without ever leaking secret values.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use secrecy::zeroize::Zeroize;

use super::{Description, Each, Provider, ProviderError, ProviderErrorKind};
use crate::errors::MusterError;
use crate::secrets::{Scheme, SecretRef, SecretValue};

pub struct CliSpec {
    pub scheme: Scheme,
    pub name: &'static str,
    pub binary: &'static str,
    pub check_args: &'static [&'static str],
    pub args: fn(&SecretRef) -> Vec<String>,
    /// Turns the CLI's stdout (one trailing newline removed) into the value.
    pub extract: fn(&SecretRef, String) -> Result<String, ProviderError>,
    /// Whether the vendor CLI tolerates other copies of itself running.
    pub parallel: bool,
}

/// Most copies of one vendor CLI running at the same time.
const MAX_PARALLEL: usize = 8;

/// Most bytes of `op inject` template in one call: small enough for a pipe to
/// take before the CLI reads it.
const MAX_TEMPLATE: usize = 16 * 1024;

/// How many of `references`, from the first on, `op inject` can answer in one
/// call. Templates expand `$VAR` and unescape quotes, and `?attribute=otp`
/// asks for a code that changes: only the plain documented characters go in.
/// https://www.1password.dev/cli/secrets-template-syntax/
fn injectable(references: &[SecretRef]) -> usize {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_. ".contains(c);
    let mut bytes = 0;
    references
        .iter()
        .take_while(|r| {
            // The mark and the braces around each reference count too.
            bytes += r.as_str().len() + 64;
            r.scheme() == Scheme::Op
                && bytes <= MAX_TEMPLATE
                && r.segments()
                    .iter()
                    .all(|s| s.trim() == s && s.chars().all(plain))
        })
        .count()
}

/// Drop a single trailing newline common in CLI output.
fn without_newline(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

fn plain(_: &SecretRef, stdout: String) -> Result<String, ProviderError> {
    Ok(stdout)
}

pub static OP: CliSpec = CliSpec {
    scheme: Scheme::Op,
    name: "1Password",
    binary: "op",
    check_args: &["--version"],
    args: |r| vec!["read".into(), "--no-newline".into(), r.as_str().into()],
    extract: plain,
    parallel: true,
};

pub static BWS: CliSpec = CliSpec {
    scheme: Scheme::Bws,
    name: "Bitwarden Secrets Manager",
    binary: "bws",
    check_args: &["--version"],
    args: |r| {
        vec![
            "secret".into(),
            "get".into(),
            r.segments()[0].clone(),
            "--output".into(),
            "json".into(),
        ]
    },
    extract: bws_field,
    parallel: true,
};

/// `bws secret get -o json` prints the whole secret object; pick the field
/// (`value` unless the reference names `key` or `note`). Non-JSON output is
/// taken as the value itself.
fn bws_field(reference: &SecretRef, mut stdout: String) -> Result<String, ProviderError> {
    let field = reference.segments().get(1).map_or("value", String::as_str);
    match serde_json::from_str::<serde_json::Value>(&stdout) {
        Ok(serde_json::Value::Object(mut object)) => {
            // The parsed copy is moved, never cloned; every other string and
            // the raw CLI output are wiped.
            stdout.zeroize();
            let found = object.remove(field);
            object.into_iter().for_each(|(_, v)| wipe(v));
            match found {
                Some(serde_json::Value::String(value)) => Ok(value),
                other => {
                    other.into_iter().for_each(wipe);
                    Err(ProviderError::new(
                        ProviderErrorKind::NotFound,
                        format!("Bitwarden secret {reference} has no `{field}` field"),
                    ))
                }
            }
        }
        _ => Ok(stdout),
    }
}

/// Zeroize every string inside a parsed JSON value before it is dropped.
fn wipe(value: serde_json::Value) {
    match value {
        serde_json::Value::String(mut s) => s.zeroize(),
        serde_json::Value::Array(items) => items.into_iter().for_each(wipe),
        serde_json::Value::Object(map) => map.into_iter().for_each(|(_, v)| wipe(v)),
        _ => {}
    }
}

/// Every secret of a Bitwarden project (`bws secret list [PROJECT] --output
/// json`) as `(key, value)` pairs, for `muster import bws`. The CLI output is
/// zeroized; parse errors never quote it.
pub fn bws_list(project: Option<&str>) -> Result<Vec<(String, SecretValue)>, MusterError> {
    #[derive(serde::Deserialize)]
    struct Item {
        key: String,
        value: String,
    }
    if let Some(project) = project {
        validate_bws_project(project)?;
    }
    let mut args = vec![
        "secret".to_string(),
        "list".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ];
    if let Some(project) = project {
        args.extend(["--".to_string(), project.to_string()]);
    }
    let mut stdout = Cli::new(&BWS).run(&args)?;
    let parsed = serde_json::from_str::<Vec<Item>>(&stdout);
    stdout.zeroize();
    let items = parsed.map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::Unavailable,
            "bws secret list did not return a JSON array of {key, value} objects",
        )
    })?;
    Ok(items
        .into_iter()
        .map(|item| (item.key, SecretValue::new(item.value)))
        .collect())
}

pub fn validate_bws_project(project: &str) -> Result<(), MusterError> {
    if project.starts_with('-')
        || project.len() > 64
        || project.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(MusterError::Usage("invalid Bitwarden project ID".into()));
    }
    Ok(())
}

/// `doppler://<project>/<config>/<NAME>` selects exactly one config secret.
/// CLI flags: https://github.com/DopplerHQ/cli/blob/master/pkg/cmd/secrets.go
pub static DOPPLER: CliSpec = CliSpec {
    scheme: Scheme::Doppler,
    name: "Doppler",
    binary: "doppler",
    check_args: &["--version"],
    args: |r| {
        let s = r.segments();
        vec![
            "secrets".into(),
            "get".into(),
            s[2].clone(),
            "--project".into(),
            s[0].clone(),
            "--config".into(),
            s[1].clone(),
            "--plain".into(),
        ]
    },
    extract: plain,
    parallel: true,
};

/// `infisical://<project-id>/<environment>/[<folder>/...]<NAME>`.
/// No folder means `/`, regardless of local CLI configuration. Credentials
/// come from the vendor login or environment, never command-line arguments.
/// https://infisical.com/docs/cli/reference#sm-secrets-get
pub static INFISICAL: CliSpec = CliSpec {
    scheme: Scheme::Infisical,
    name: "Infisical",
    binary: "infisical",
    check_args: &["--version"],
    args: |r| {
        let s = r.segments();
        let (project, env) = (&s[0], &s[1]);
        let secret = s.last().expect("at least 3 segments").clone();
        let path = format!("/{}", s[2..s.len() - 1].join("/"));
        vec![
            "sm".into(),
            "secrets".into(),
            "get".into(),
            secret,
            "--projectId".into(),
            project.clone(),
            "--env".into(),
            env.clone(),
            "--path".into(),
            path,
            "--output".into(),
            "json".into(),
            "--silent".into(),
        ]
    },
    extract: infisical_value,
    // For a signed-in user every read rewrites a shared backup file in place,
    // and offline reads are served from it (`WriteBackupSecrets`):
    // https://github.com/Infisical/cli/blob/main/packages/util/secrets.go
    parallel: false,
};

/// JSON preserves empty/multiline values. The CLI represents missing names
/// with the reserved value `*not found*`; plain output silently omits them.
fn infisical_value(reference: &SecretRef, mut stdout: String) -> Result<String, ProviderError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Secret {
        secret_key: String,
        secret_value: String,
    }
    let parsed = serde_json::from_str::<Vec<Secret>>(&stdout);
    stdout.zeroize();
    let secrets = parsed.map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::Unavailable,
            "Infisical CLI did not return a JSON array of secretKey/secretValue objects",
        )
    })?;
    let name = reference.segments().last().expect("validated secret name");
    let mut value = None;
    for mut secret in secrets {
        if &secret.secret_key == name && secret.secret_value != "*not found*" && value.is_none() {
            value = Some(std::mem::take(&mut secret.secret_value));
        }
        secret.secret_value.zeroize();
    }
    value.ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::NotFound,
            "Infisical secret was not found",
        )
    })
}

type SecretResult = Result<SecretValue, ProviderError>;

pub struct Cli {
    spec: &'static CliSpec,
}

impl Cli {
    pub fn new(spec: &'static CliSpec) -> Self {
        Self { spec }
    }

    fn which(&self) -> Result<PathBuf, ProviderError> {
        find_on_path(self.spec.binary).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::Unavailable,
                format!(
                    "{} provider requires the `{}` CLI, but it was not found on PATH",
                    self.spec.name, self.spec.binary
                ),
            )
        })
    }

    fn fetch(&self, reference: &SecretRef) -> SecretResult {
        self.read(reference, self.start(&(self.spec.args)(reference), "")?)
    }

    fn read(&self, reference: &SecretRef, child: Child) -> SecretResult {
        let stdout = self.finish(child)?;
        Ok(SecretValue::new((self.spec.extract)(reference, stdout)?))
    }

    /// Fetch `references` with up to [`MAX_PARALLEL`] CLIs running and deliver
    /// them in order. Ends early after a failure other than a missing secret
    /// (session expired, throttled, no more processes). Returns how many were
    /// delivered, or `None` when `each` asked to stop.
    fn fetch_together(&self, references: &[SecretRef], each: &mut Each) -> Option<usize> {
        let mut waiting = references.iter();
        let mut running = VecDeque::new();
        let mut start_more = true;
        let mut delivered = 0;
        let go_on = loop {
            while start_more && running.len() < MAX_PARALLEL {
                let Some(reference) = waiting.next() else {
                    break;
                };
                match self.start(&(self.spec.args)(reference), "") {
                    Ok(child) => running.push_back((reference, child)),
                    Err(_) => start_more = false,
                }
            }
            let Some((reference, child)) = running.pop_front() else {
                break true;
            };
            let result = self.read(reference, child);
            if matches!(&result, Err(e) if e.kind != ProviderErrorKind::NotFound) {
                break true;
            }
            delivered += 1;
            if !each(reference, result.map_err(MusterError::from)) {
                break false;
            }
        };
        // Let the others end by themselves, with someone reading: closing their
        // output would kill a CLI in the middle of its own work.
        for (_, child) in running {
            if let Ok(mut output) = child.wait_with_output() {
                output.stdout.zeroize();
                output.stderr.zeroize();
            }
        }
        go_on.then_some(delivered)
    }

    /// The values of `references` from one `op inject` call. It fills a template
    /// read from standard input, writes each value "exactly as it's stored" and
    /// fails as a whole when one reference does. The template is
    /// `mark {{ reference }} mark ... mark`: no value can contain a mark made
    /// after it was stored. An answer that is not certain is an error.
    /// https://www.1password.dev/cli/reference/commands/inject/
    fn inject(&self, references: &[SecretRef]) -> Result<Vec<SecretValue>, ProviderErrorKind> {
        let unusable = ProviderErrorKind::Unavailable;
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|_| unusable)?;
        let mark: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let mut template = mark.clone();
        for reference in references {
            template.push_str(&format!("{{{{ {reference} }}}}{mark}"));
        }
        let mut stdout = self
            .start(&["inject".into()], &template)
            .and_then(|child| self.finish(child))
            .map_err(|e| e.kind)?;
        let parts: Vec<_> = stdout.split(mark.as_str()).collect();
        let values = match parts.as_slice() {
            ["", values @ .., ""] if values.len() == references.len() => {
                let pairs = references.iter().zip(values);
                pairs
                    .map(|(reference, value)| {
                        // A tag left as it was, or bytes that are not text.
                        let uncertain = value.is_empty()
                            || value.contains(reference.as_str())
                            || value.contains('\u{FFFD}');
                        let text = || SecretValue::new(without_newline((*value).to_owned()));
                        (!uncertain).then(text)
                    })
                    .collect()
            }
            _ => None,
        };
        stdout.zeroize();
        values.ok_or(unusable)
    }

    /// Deliver `references` in order once a call has succeeded, with as few
    /// calls as possible. Returns like [`Cli::fetch_together`].
    fn fetch_rest(&self, references: &[SecretRef], each: &mut Each) -> Option<usize> {
        let mut done = 0;
        while done < references.len() {
            let rest = &references[done..];
            let mut count = injectable(rest);
            if count > 1 {
                match self.inject(&rest[..count]) {
                    Ok(values) => {
                        let mut pairs = rest.iter().zip(values);
                        if !pairs.all(|(reference, value)| each(reference, Ok(value))) {
                            return None;
                        }
                        done += count;
                        continue;
                    }
                    // More calls at once would only make these worse.
                    Err(ProviderErrorKind::Unauthorized | ProviderErrorKind::RateLimited) => break,
                    Err(_) => {}
                }
            } else {
                // Up to where the next template begins.
                count = (1..rest.len())
                    .find(|i| injectable(&rest[*i..]) > 1)
                    .unwrap_or(rest.len());
            }
            let delivered = self.fetch_together(&rest[..count], each)?;
            done += delivered;
            if delivered < count {
                break;
            }
        }
        Some(done)
    }

    fn run(&self, args: &[String]) -> Result<String, ProviderError> {
        self.finish(self.start(args, "")?)
    }

    fn start(&self, args: &[String], input: &str) -> Result<Child, ProviderError> {
        let exe = self.which()?;
        let mut child = Command::new(&exe)
            .args(args)
            .stdin(if input.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                ProviderError::new(
                    ProviderErrorKind::Unavailable,
                    format!("cannot run {}: {e}", exe.display()),
                )
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            // A CLI that ended early says why in its exit code and output.
            let _ = stdin.write_all(input.as_bytes());
        }
        Ok(child)
    }

    fn finish(&self, child: Child) -> Result<String, ProviderError> {
        let mut output = child.wait_with_output().map_err(|e| {
            ProviderError::new(
                ProviderErrorKind::Unavailable,
                format!("cannot run {}: {e}", self.spec.binary),
            )
        })?;
        if output.status.success() {
            output.stderr.zeroize();
            let text = String::from_utf8(std::mem::take(&mut output.stdout));
            let text = text.map_err(|e| {
                let mut bytes = e.into_bytes();
                bytes.zeroize();
                ProviderError::new(
                    ProviderErrorKind::Unavailable,
                    format!("{} returned a value that is not UTF-8", self.spec.binary),
                )
            })?;
            return Ok(without_newline(text));
        }

        output.stdout.zeroize();
        let mut lower = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let kind = if lower.contains("unauthorized")
            || lower.contains("not signed in")
            || lower.contains("not logged in")
            || lower.contains("authentication")
            || lower.contains("unauthenticated")
            || lower.contains("permission denied")
            || lower.contains("forbidden")
            || lower.contains("session expired")
            || lower.contains("session has expired")
            || lower.contains("must be logged in")
            || lower.contains("unable to authenticate")
            || lower.contains("you must provide a token")
            || lower.contains("invalid service token")
        {
            ProviderErrorKind::Unauthorized
        } else if lower.contains("not found")
            || lower.contains("could not find requested secret")
            || lower.contains("doesn't exist")
            || lower.contains("does not exist")
            || lower.contains("unknown secret")
            || lower.contains("unknown item")
        {
            ProviderErrorKind::NotFound
        } else if lower.contains("rate limit")
            || lower.contains("too many requests")
            || lower.contains("throttl")
        {
            ProviderErrorKind::RateLimited
        } else {
            ProviderErrorKind::Unavailable
        };

        output.stderr.zeroize();
        lower.zeroize();
        // Vendor errors can echo tokens or secret values, even on the first
        // line. Report only our classification, never any captured output.
        let authentication = match self.spec.scheme {
            Scheme::Op => "run `op signin` or check its credentials and permissions",
            Scheme::Bws => "check BWS_ACCESS_TOKEN and its permissions",
            Scheme::Doppler => "run `doppler login` or check its credentials and permissions",
            Scheme::Infisical => "run `infisical login` or check its credentials and permissions",
            _ => "check its credentials and permissions",
        };
        let message = match kind {
            ProviderErrorKind::Unauthorized => format!(
                "{} CLI is not authenticated or access was denied; {authentication}",
                self.spec.name
            ),
            ProviderErrorKind::NotFound => format!(
                "{} secret was not found; check the reference",
                self.spec.name
            ),
            ProviderErrorKind::RateLimited => {
                format!("{} CLI was rate limited; try again later", self.spec.name)
            }
            _ => format!(
                "{} CLI exited with code {:?}",
                self.spec.binary,
                output.status.code()
            ),
        };
        Err(ProviderError::new(kind, message))
    }
}

impl Provider for Cli {
    fn describe(&self) -> Description {
        Description {
            scheme: self.spec.scheme,
            name: self.spec.name,
            builtin: false,
            binary: Some(self.spec.binary),
        }
    }

    fn check(&mut self) -> Result<(), MusterError> {
        self.which()?;
        let args: Vec<String> = self.spec.check_args.iter().map(|s| (*s).into()).collect();
        self.run(&args)?;
        Ok(())
    }

    fn resolve(&mut self, reference: &SecretRef) -> Result<SecretValue, MusterError> {
        Ok(self.fetch(reference)?)
    }

    /// One call at a time until one succeeds: the first may ask the user to
    /// unlock the vendor's app, and only after that do the others reuse the
    /// session instead of each opening a prompt of its own. The rest then go
    /// in one call or run together. An access or availability error is reported
    /// only from a call for that one reference with nothing running beside it.
    fn resolve_each(&mut self, references: &[SecretRef], each: &mut Each) -> bool {
        let mut tried_rest = !self.spec.parallel;
        let mut next = 0;
        while let Some(reference) = references.get(next) {
            let result = self.fetch(reference);
            let ok = result.is_ok();
            next += 1;
            if !each(reference, result.map_err(MusterError::from)) {
                return false;
            }
            if ok && !tried_rest {
                tried_rest = true;
                match self.fetch_rest(&references[next..], each) {
                    Some(delivered) => next += delivered,
                    None => return false,
                }
            }
        }
        true
    }
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = crate::platform::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        crate::platform::is_file(&path)
            && path
                .metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        crate::platform::is_file(&path)
    }
}

#[cfg(test)]
mod project_argument_security_tests {
    use super::validate_bws_project;

    #[test]
    fn rejects_options_and_control_characters() {
        assert!(validate_bws_project("project-123").is_ok());
        assert!(validate_bws_project("--help").is_err());
        assert!(validate_bws_project("project\nother").is_err());
        assert!(validate_bws_project("project\0other").is_err());
    }
}
