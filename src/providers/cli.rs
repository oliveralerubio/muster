//! Optional CLI-backed providers (`op`, `bws`, `doppler`, `infisical`).
//!
//! Each shells out to its vendor CLI, capturing the stdout value. If the CLI
//! is missing from PATH, resolution fails with [`ProviderErrorKind::Unavailable`]
//! (exit 4). Stderr is classified into typed provider errors (unauthorized,
//! not found, rate-limited) without ever leaking secret values.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use secrecy::zeroize::Zeroize;

use super::{Description, Provider, ProviderError, ProviderErrorKind};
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
    pub batch: Option<Batch>,
}

/// One vendor call that answers several references.
pub struct Batch {
    /// References with the same scope fit in one call; `None` never does.
    scope: fn(&SecretRef) -> Option<String>,
    /// Arguments and standard input. `mark` is random text, new for each call.
    call: fn(&[&SecretRef], mark: &str) -> (Vec<String>, String),
    /// `None` when the output is not what was asked for.
    split: fn(&[&SecretRef], mark: &str, stdout: &str) -> Option<Printed>,
}

/// What the CLI would have printed for each reference on its own, or `None`
/// when that is not certain and the reference must be asked again.
type Printed = Vec<Option<String>>;

/// Most bytes of references in one batch call, far below any argument limit
/// and small enough for a pipe to take before the CLI reads it.
const MAX_BATCH_BYTES: usize = 16 * 1024;

/// Most copies of one vendor CLI running at the same time.
const MAX_PARALLEL: usize = 8;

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
    batch: Some(OP_INJECT),
};

/// `op inject` fills a template read from standard input and prints it. It
/// writes each value "exactly as it's stored" and fails as a whole when one
/// reference does. The template is `mark {{ reference }} mark ... mark`: no
/// value can contain a mark made after it was stored.
/// https://www.1password.dev/cli/reference/commands/inject/
const OP_INJECT: Batch = Batch {
    // Templates expand `$VAR` and unescape quotes, and `?attribute=otp` asks
    // for a code that changes: only the plain documented characters go in.
    scope: |r| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_. ".contains(c);
        r.segments()
            .iter()
            .all(|s| s.trim() == s && s.chars().all(plain))
            .then(String::new)
    },
    call: |references, mark| {
        let mut template = mark.to_owned();
        for reference in references {
            template.push_str(&format!("{{{{ {reference} }}}}{mark}"));
        }
        (vec!["inject".into()], template)
    },
    split: |references, mark, stdout| {
        let parts: Vec<_> = stdout.split(mark).collect();
        let [before, values @ .., after] = parts.as_slice() else {
            return None;
        };
        if !before.is_empty() || !after.trim().is_empty() || values.len() != references.len() {
            return None;
        }
        let certain = |reference: &SecretRef, value: &str| {
            // A tag left as it was, or bytes `op` could not print as text.
            !value.is_empty() && !value.contains(reference.as_str()) && !value.contains('\u{FFFD}')
        };
        Some(
            references
                .iter()
                .zip(values)
                .map(|(r, value)| certain(r, value).then(|| (*value).to_owned()))
                .collect(),
        )
    },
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
    batch: None,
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
    batch: Some(DOPPLER_GET),
};

/// `doppler secrets get A B --json` asks the API for those names only and
/// prints `{"A": {"computed": ...}}`; one missing name fails the call.
/// https://github.com/DopplerHQ/cli/blob/master/pkg/cmd/secrets.go
const DOPPLER_GET: Batch = Batch {
    scope: |r| Some(r.segments()[..2].join("/")),
    call: |references, _| {
        let mut args = (DOPPLER.args)(references[0]);
        args.splice(2..3, references.iter().map(|r| r.segments()[2].clone()));
        args.pop();
        args.push("--json".into());
        (args, String::new())
    },
    split: |references, _, stdout| {
        let Ok(serde_json::Value::Object(mut secrets)) = serde_json::from_str(stdout) else {
            return None;
        };
        let values = references
            .iter()
            .map(|r| {
                let value = secrets.get_mut(&r.segments()[2])?.get_mut("computed")?;
                match value.take() {
                    // `--plain` ends the value with a newline.
                    serde_json::Value::String(mut text) if !text.contains('\u{FFFD}') => {
                        let line = format!("{text}\n");
                        text.zeroize();
                        Some(line)
                    }
                    other => {
                        wipe(other);
                        None
                    }
                }
            })
            .collect();
        wipe(serde_json::Value::Object(secrets));
        Some(values)
    },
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
    batch: Some(INFISICAL_GET),
};

/// `infisical secrets get A B` prints one array for all the names, each found
/// or `*not found*`. Every call downloads the whole folder, even for one name.
const INFISICAL_GET: Batch = Batch {
    scope: |r| Some(r.segments()[..r.segments().len() - 1].join("/")),
    call: |references, _| {
        let mut args = (INFISICAL.args)(references[0]);
        let names = references.iter().filter_map(|r| r.segments().last());
        args.splice(3..4, names.cloned());
        (args, String::new())
    },
    split: |references, _, stdout| Some(vec![Some(stdout.to_owned()); references.len()]),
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

/// Split `group` into calls of at most [`MAX_BATCH_BYTES`]. A reference that
/// would be alone in its call gains nothing from it and is left out.
fn batches(references: &[SecretRef], group: &[usize]) -> Vec<Vec<usize>> {
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut bytes = MAX_BATCH_BYTES;
    for &i in group {
        // The mark and the braces around each reference count too.
        let size = references[i].as_str().len() + 64;
        if bytes + size > MAX_BATCH_BYTES {
            batches.push(Vec::new());
            bytes = 0;
        }
        bytes += size;
        batches.last_mut().expect("just pushed").push(i);
    }
    batches.retain(|batch| batch.len() > 1);
    batches
}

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
        self.value(reference, self.finish(child)?)
    }

    fn value(&self, reference: &SecretRef, stdout: String) -> SecretResult {
        let text = without_newline(stdout);
        Ok(SecretValue::new((self.spec.extract)(reference, text)?))
    }

    /// Fetch what is left once a call has succeeded, with as few calls as
    /// possible. `None` marks a reference to ask again alone.
    fn fetch_rest(
        &self,
        references: &[SecretRef],
        stop_at_error: bool,
    ) -> Vec<Option<SecretResult>> {
        let mut results: Vec<_> = references.iter().map(|_| None).collect();
        if let Some(batch) = &self.spec.batch {
            let mut scopes: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (i, reference) in references.iter().enumerate() {
                if let Some(scope) = (batch.scope)(reference) {
                    scopes.entry(scope).or_default().push(i);
                }
            }
            for group in scopes.values().flat_map(|all| batches(references, all)) {
                match self.fetch_batch(batch, references, &group) {
                    Ok(values) => {
                        for (i, value) in group.into_iter().zip(values) {
                            results[i] = value;
                        }
                    }
                    // More calls at once would only make these worse.
                    Err(ProviderErrorKind::Unauthorized | ProviderErrorKind::RateLimited) => {
                        return results;
                    }
                    Err(_) => {}
                }
            }
        }
        if self.spec.parallel {
            let left: Vec<_> = (0..references.len())
                .filter(|i| results[*i].is_none())
                .collect();
            let wanted: Vec<_> = left.iter().map(|i| references[*i].clone()).collect();
            for (i, result) in left
                .into_iter()
                .zip(self.fetch_together(&wanted, stop_at_error))
            {
                results[i] = result;
            }
        }
        results
    }

    fn fetch_batch(
        &self,
        batch: &Batch,
        references: &[SecretRef],
        group: &[usize],
    ) -> Result<Vec<Option<SecretResult>>, ProviderErrorKind> {
        let unusable = ProviderErrorKind::Unavailable;
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|_| unusable)?;
        let mark: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let wanted: Vec<_> = group.iter().map(|i| &references[*i]).collect();
        let (args, input) = (batch.call)(&wanted, &mark);
        let mut stdout = self
            .start(&args, &input)
            .and_then(|child| self.finish(child))
            .map_err(|e| e.kind)?;
        let printed = (batch.split)(&wanted, &mark, &stdout);
        stdout.zeroize();
        let values = wanted.iter().zip(printed.ok_or(unusable)?);
        Ok(values
            .map(|(reference, text)| {
                let result = self.value(reference, text?);
                let missing = matches!(&result, Err(e) if e.kind == ProviderErrorKind::NotFound);
                (result.is_ok() || missing).then_some(result)
            })
            .collect())
    }

    /// Fetch `references` in order with up to [`MAX_PARALLEL`] CLIs running.
    /// After any failure other than a missing secret (session expired,
    /// throttled, no more processes) nothing new starts. `None`, or a result
    /// that is not there, marks a reference to ask again alone. With
    /// `stop_at_error` a missing secret stops the rest too.
    fn fetch_together(
        &self,
        references: &[SecretRef],
        stop_at_error: bool,
    ) -> Vec<Option<SecretResult>> {
        let mut results = Vec::with_capacity(references.len());
        let mut waiting = references.iter();
        let mut running = VecDeque::new();
        let mut stop = false;
        loop {
            while !stop && running.len() < MAX_PARALLEL {
                let Some(reference) = waiting.next() else {
                    break;
                };
                match self.start(&(self.spec.args)(reference), "") {
                    Ok(child) => running.push_back((reference, child)),
                    Err(_) => stop = true,
                }
            }
            let Some((reference, child)) = running.pop_front() else {
                return results;
            };
            let result = self.read(reference, child);
            let missing = matches!(&result, Err(e) if e.kind == ProviderErrorKind::NotFound);
            stop |= result.is_err() && (stop_at_error || !missing);
            results.push((result.is_ok() || missing).then_some(result));
        }
    }

    fn run(&self, args: &[String]) -> Result<String, ProviderError> {
        Ok(without_newline(self.finish(self.start(args, "")?)?))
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
            return text.map_err(|e| {
                let mut bytes = e.into_bytes();
                bytes.zeroize();
                ProviderError::new(
                    ProviderErrorKind::Unavailable,
                    format!("{} returned a value that is not UTF-8", self.spec.binary),
                )
            });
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
    /// in batches or run together. An access or availability error is reported
    /// only from a call for that one reference with nothing running beside it.
    fn resolve_many(
        &mut self,
        references: &[SecretRef],
        stop_at_error: bool,
    ) -> Vec<Result<SecretValue, MusterError>> {
        let mut results = Vec::with_capacity(references.len());
        let mut tried_rest = false;
        let mut rest = Vec::new().into_iter();
        for (i, reference) in references.iter().enumerate() {
            let result = match rest.next().flatten() {
                Some(result) => result,
                None => self.fetch(reference),
            };
            let ok = result.is_ok();
            results.push(result.map_err(MusterError::from));
            if stop_at_error && !ok {
                break;
            }
            if ok && !tried_rest {
                tried_rest = true;
                rest = self
                    .fetch_rest(&references[i + 1..], stop_at_error)
                    .into_iter();
            }
        }
        results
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
