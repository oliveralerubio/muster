//! `muster connection`: connect accounts through OAuth ("connect with ...")
//! so agents use them without anyone copying an API key.

use std::time::Duration;

use serde_json::{json, Value};

use crate::connections::loopback::Listener;
use crate::connections::oauth::{self, AuthorizationRequest, OAuthApp};
use crate::connections::{
    self, app_secret_names, reference, AppCredentials, ConnectionState, Local, ProviderSpec,
    TokenRecord, TokenStore, APP_GROUP,
};
use crate::context::Context;
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::manifest::{validate_allow_entry, Manifest, SecretApproval, SecretPolicy};
use crate::output::{Diagnostic, Format, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::secrets::{is_name, SecretValue};
use crate::vault::Vault;

pub const APP: CommandSpec = CommandSpec {
    name: "connection.app",
    about: "Store the client id and client secret of your OAuth app for a provider (stdin or a \
            graphical prompt, never arguments)",
    params: &[
        ParamSpec {
            name: "service",
            about: "Provider id (see `muster connection providers`)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "value-stdin",
            about: "Read two lines from stdin: the client id, then the client secret",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "prompt",
            about: "Ask for the client id and secret in graphical dialogs",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: app,
};

pub const ADD: CommandSpec = CommandSpec {
    name: "connection.add",
    about: "Connect an account in the browser (OAuth with PKCE) and declare it as a secret",
    params: &[
        ParamSpec {
            name: "service",
            about: "Provider id (see `muster connection providers`)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "id",
            about: "Connection id, used in its reference oauth://<id> [default: the provider id]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "scope",
            about: "Scope to request (repeatable) [default: the provider's default scopes]",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "allow",
            about: "Agent allowed to use the connection (repeatable): <agent> or <agent>@<project>",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "approval",
            about: "`each` to require a human approval (lease) before an agent uses it",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "temporary",
            about: "Require a provider lifetime of at most one hour and discard the refresh token",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "no-browser",
            about: "Print the authorization URL instead of opening the browser",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "port",
            about: "Loopback port for the callback [default: any free port, or the provider's fixed port]",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "redirect-uri",
            about: "Redirect URI to send instead of http://127.0.0.1:<port>/callback (an HTTPS \
                    forwarder to that port, for providers that refuse http)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "timeout",
            about: "Seconds to wait for the browser [default: 300]",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: add,
};

pub const LIST: CommandSpec = CommandSpec {
    name: "connection.list",
    about: "List connections and their state (active, expiring, needs_reconnect), never tokens",
    params: &[],
    mutating: false,
    handler: list,
};

pub const PROVIDERS: CommandSpec = CommandSpec {
    name: "connection.providers",
    about: "List the OAuth providers Muster can connect and whether your app is configured",
    params: &[],
    mutating: false,
    handler: providers,
};

pub const RM: CommandSpec = CommandSpec {
    name: "connection.rm",
    about: "Disconnect: revoke the grant at the provider when it can, delete the tokens and the declaration",
    params: &[ParamSpec {
        name: "id",
        about: "Connection id (the <id> of oauth://<id>)",
        kind: ParamKind::String,
        required: true,
        positional: true,
    }],
    mutating: true,
    handler: rm,
};

const DEFAULT_TIMEOUT_SECS: i64 = 300;

fn required<'p>(params: &'p Params, name: &str) -> Result<&'p str, MusterError> {
    params
        .get_string(name)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| MusterError::Usage(format!("missing required argument <{name}>")))
}

fn rfc3339(unix: Option<i64>) -> Value {
    unix.and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .map_or(Value::Null, Value::String)
}

/// Names of the app credentials stored in the vault's `oauth` group.
fn stored_app_names(ctx: &Context) -> Result<Vec<String>, MusterError> {
    let vault = Vault::open(&ctx.config_dir)?;
    if !vault.groups()?.iter().any(|g| g == APP_GROUP) {
        return Ok(Vec::new());
    }
    Ok(vault
        .list(APP_GROUP)?
        .into_iter()
        .map(|meta| meta.name)
        .collect())
}

// ---------------------------------------------------------------- app

fn app(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let service = required(params, "service")?;
    let catalog = connections::Catalog::load(&ctx.state_dir)?;
    let spec = catalog.require(service)?.clone();
    let (id_name, secret_name) = app_secret_names(service);
    let (prompt, stdin) = (params.get_bool("prompt"), params.get_bool("value-stdin"));
    if prompt == stdin {
        return Err(MusterError::Usage(format!(
            "choose one: pipe the client id and the client secret, one per line, to \
             `muster connection app {service} --value-stdin`, or use --prompt"
        )));
    }
    if ctx.dry_run {
        return Ok(json!({ "dry_run": true, "service": service }));
    }
    let (client_id, client_secret) = if prompt {
        let reason = format!("OAuth app registered at {}", spec.display_name);
        let id = crate::commands::secret::prompt_secret_gui(
            ctx,
            APP_GROUP,
            &id_name,
            false,
            Some(&reason),
            &[],
        )?;
        let secret = crate::commands::secret::prompt_secret_gui(
            ctx,
            APP_GROUP,
            &secret_name,
            false,
            Some(&reason),
            &[],
        )?;
        (id, Some(secret).filter(|s| !s.expose().is_empty()))
    } else {
        split_app_input(&ctx.read_secret_stdin()?)?
    };
    let identity = Identity::load(&ctx.state_dir)?;
    let vault = Vault::open(&ctx.config_dir)?;
    let recipients =
        crate::commands::secret::resolve_recipients(ctx, &vault, APP_GROUP, &identity)?;
    let mut vault = vault.with_actor(crate::machine::load_name(&ctx.state_dir));
    let existing = stored_app_names(ctx)?;
    let mut values = vec![(id_name.clone(), client_id)];
    if let Some(secret) = client_secret {
        values.push((secret_name.clone(), secret));
    }
    let with_secret = values.len() == 2;
    for (name, value) in values {
        let subject = format!("{APP_GROUP}/{name}");
        if existing.contains(&name) {
            crate::audit::record(&ctx.state_dir, "secret.rotate", &subject)?;
            vault.rotate(APP_GROUP, &name, value, &identity)?;
        } else {
            crate::audit::record(&ctx.state_dir, "secret.add", &subject)?;
            vault.add(APP_GROUP, &name, value, &recipients, &identity)?;
        }
    }
    if !with_secret && existing.contains(&secret_name) {
        vault.remove(APP_GROUP, &secret_name, &identity)?;
    }
    let committed =
        crate::trust::commit(ctx, &format!("feat(connection): OAuth app for {service}"))?;
    let result = json!({
        "service": service,
        "client_id": format!("native://{APP_GROUP}/{id_name}"),
        "client_secret": with_secret.then(|| format!("native://{APP_GROUP}/{secret_name}")),
        "committed": committed,
        "next": format!("muster connection add {service}"),
    });
    if ctx.format == Format::Text {
        return Ok(Value::String(format!(
            "Stored the {} OAuth app credentials in the vault. Next: muster connection add {service}",
            spec.display_name
        )));
    }
    Ok(result)
}

/// Stdin for `connection app`: the client id on the first line, the client
/// secret on the second (absent for a public client).
fn split_app_input(input: &SecretValue) -> Result<(SecretValue, Option<SecretValue>), MusterError> {
    let mut lines = input.expose().lines().map(str::trim);
    let id = lines.next().unwrap_or_default();
    let secret = lines.next().unwrap_or_default();
    if id.is_empty() || id.chars().any(char::is_whitespace) {
        return Err(MusterError::Usage(
            "the first line on stdin must be the OAuth app's client id".into(),
        ));
    }
    if lines.any(|l| !l.is_empty()) {
        return Err(MusterError::Usage(
            "expected two lines on stdin: the client id, then the client secret".into(),
        ));
    }
    Ok((
        SecretValue::new(id.to_owned()),
        (!secret.is_empty()).then(|| SecretValue::new(secret.to_owned())),
    ))
}

// ---------------------------------------------------------------- add

/// A connection attempt: the listener is bound and the URL is ready; the
/// user has to authorize in the browser.
pub(crate) struct Attempt {
    pub(crate) url: String,
    pub(crate) id: String,
    pub(crate) service: String,
    pub(crate) display_name: String,
    listener: Listener,
    request: AuthorizationRequest,
    spec: ProviderSpec,
    app: OAuthApp,
    scopes: Vec<String>,
    allow: Vec<String>,
    approval: Option<SecretApproval>,
    temporary: bool,
    timeout: Duration,
    retry: String,
}

/// Validate everything, bind the loopback listener and build the
/// authorization URL. Nothing is stored yet.
pub(crate) fn start(ctx: &Context, params: &Params) -> Result<Attempt, MusterError> {
    let service = required(params, "service")?.to_owned();
    let local = Local::open(&ctx.config_dir, &ctx.state_dir)?;
    let spec = local.catalog.require(&service)?.clone();
    let id = params.get_string("id").unwrap_or(&service).to_owned();
    if !is_name(&id) {
        return Err(MusterError::Usage(format!(
            "invalid connection id '{id}': use letters, digits, '_', '-' or '.'"
        )));
    }
    let allow = params.get_list("allow");
    for entry in &allow {
        validate_allow_entry(entry).map_err(MusterError::Usage)?;
    }
    let approval = match params.get_string("approval") {
        None => None,
        Some("each") => Some(SecretApproval::Each),
        Some("none") => Some(SecretApproval::None),
        Some(other) => {
            return Err(MusterError::Usage(format!(
                "--approval must be `each` or `none`, not `{other}`"
            )))
        }
    };
    let mut scopes: Vec<String> = params
        .get_list("scope")
        .iter()
        .flat_map(|s| s.split([' ', ',']))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if scopes.is_empty() {
        scopes = spec.default_scopes.clone();
    }
    if params.get_bool("temporary") {
        scopes.retain(|scope| scope != "offline_access");
    }
    let timeout = params.get_int("timeout").unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(1..=3600).contains(&timeout) {
        return Err(MusterError::Usage(
            "--timeout must be 1 to 3600 seconds".into(),
        ));
    }
    let port = match params.get_int("port") {
        Some(p) => Some(
            u16::try_from(p)
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| MusterError::Usage("--port must be 1 to 65535".into()))?,
        ),
        None => spec.loopback_port,
    };
    let redirect_override = params.get_string("redirect-uri").map(str::to_owned);
    if let Some(uri) = &redirect_override {
        let loopback = ["http://127.0.0.1:", "http://localhost:"]
            .iter()
            .any(|p| uri.starts_with(p));
        if !uri.starts_with("https://") && !loopback {
            return Err(MusterError::Usage(
                "--redirect-uri must be https:// or an http://127.0.0.1 loopback address".into(),
            ));
        }
        if params.get_int("port").is_none() {
            return Err(MusterError::Usage(
                "--redirect-uri needs --port: the forwarder must reach the loopback listener \
                 on a known port"
                    .into(),
            ));
        }
    } else if spec.https_redirect_only {
        return Err(MusterError::Usage(format!(
            "{} only accepts HTTPS redirect URLs: run an HTTPS forwarder to a local port and \
             pass `--port <port> --redirect-uri https://<forwarder>/callback` (see \
             docs/guides/oauth-connections.md)",
            spec.display_name
        )));
    }
    let reference = reference(&id);
    if let Ok(manifest) = Manifest::load(&ctx.config_dir) {
        if let Some(declared) = manifest
            .secrets
            .get(&reference)
            .and_then(|p| p.service.as_deref())
        {
            if declared != service {
                return Err(service_conflict(&reference, &id, declared));
            }
        }
    }
    if let Some(stored) = local.tokens.load(&id).ok().flatten() {
        if stored.service != service {
            return Err(service_conflict(&reference, &id, &stored.service));
        }
    }
    let app = local.apps.app(&service)?;
    let mut listener = Listener::bind(port)?;
    let redirect = match &redirect_override {
        Some(uri) => {
            listener.accept_forwarded_host();
            uri.clone()
        }
        None => listener.redirect_uri(),
    };
    let request = oauth::authorization_request(&spec, &app, &redirect, &scopes)?;
    let retry = connections::reconnect_command(&service, &id);
    Ok(Attempt {
        url: request.url.clone(),
        display_name: spec.display_name.clone(),
        id,
        service,
        listener,
        request,
        spec,
        app,
        scopes,
        allow,
        approval,
        temporary: params.get_bool("temporary"),
        timeout: Duration::from_secs(timeout as u64),
        retry,
    })
}

impl Attempt {
    /// Wait for the browser, redeem the code and store the connection.
    pub(crate) fn complete(self, ctx: &mut Context) -> Result<Value, MusterError> {
        let code = self
            .listener
            .wait(&self.request.state, self.timeout)
            .map_err(|e| e.into_error(&self.retry))?;
        drop(self.listener);
        let tokens = oauth::exchange_code(
            &self.spec,
            &self.app,
            &code,
            &self.request.verifier,
            &self.request.redirect_uri,
        )
        .map_err(|e| {
            MusterError::Operational(format!(
                "{e}; no connection was created. To try again run `{}`",
                self.retry
            ))
            .with_diagnostic("oauth_exchange_failed", Some(self.retry.clone()))
        })?;
        let mut record = TokenRecord::from_response(
            &self.id,
            &self.service,
            tokens,
            &self.scopes,
            connections::now(),
        );
        if self.temporary {
            let lifetime = record
                .expires_at
                .map(|end| end.saturating_sub(record.issued_at));
            if !matches!(lifetime, Some(1..=3600)) {
                let _ = oauth::revoke(&self.spec, &self.app, &record);
                return Err(MusterError::Security(
                    "temporary connections require a provider-issued lifetime between 1 and 3600 seconds. No token was stored".into(),
                ));
            }
            record.refresh_token = None;
        }
        finish(
            ctx,
            &self.spec,
            &self.app,
            record,
            &self.allow,
            self.approval,
        )
    }
}

fn add(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    if ctx.dry_run {
        let service = required(params, "service")?;
        connections::Catalog::load(&ctx.state_dir)?.require(service)?;
        return Ok(
            json!({ "dry_run": true, "service": service, "temporary": params.get_bool("temporary") }),
        );
    }
    let attempt = start(ctx, params)?;
    let no_browser = params.get_bool("no-browser");
    // The URL is not secret (state and the PKCE challenge are single-use and
    // useless without the listener and the verifier), and the person needs it.
    eprintln!(
        "Open this URL in your browser to connect {}:\n{}",
        attempt.display_name, attempt.url
    );
    if !no_browser {
        if let Err(e) = crate::commands::secret::launch_prompt_browser(&attempt.url) {
            eprintln!("Could not open a browser ({e}); open the URL above yourself.");
        }
    }
    eprintln!(
        "Waiting up to {}s for the authorization...",
        attempt.timeout.as_secs()
    );
    attempt.complete(ctx)
}

/// Store the tokens, declare the connection in `muster.toml` when needed,
/// and publish that change. Holds the mutation lock only for this step, not
/// while the person is in the browser.
/// `reference` already belongs to another provider. Connecting it again
/// with a different one would hand that connection's `allow` list and
/// approval to a new account.
fn service_conflict(reference: &str, id: &str, existing: &str) -> MusterError {
    MusterError::Usage(format!(
        "{reference} is already used for the service `{existing}`; pick another --id, or \
         disconnect it first with `muster connection rm {id}`"
    ))
    .with_diagnostic(
        "connection_service_conflict",
        Some(format!("muster connection rm {id}")),
    )
}

pub(crate) fn finish(
    ctx: &mut Context,
    spec: &ProviderSpec,
    app: &OAuthApp,
    record: TokenRecord,
    allow: &[String],
    approval: Option<SecretApproval>,
) -> Result<Value, MusterError> {
    let _lock = crate::lock::acquire(&ctx.state_dir)?;
    crate::trust::guard(ctx, ADD.name, true)?;
    let reference = reference(&record.id);
    let local = Local::open(&ctx.config_dir, &ctx.state_dir)?;
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let current = manifest.secrets.get(&reference).cloned();
    let previous = local.tokens.load(&record.id).ok().flatten();
    // Checked again under the lock: another attempt for the same id may have
    // finished while this one waited for the browser.
    // Both the declaration and the stored tokens must name this provider.
    let existing = [
        current.as_ref().and_then(|p| p.service.clone()),
        previous.as_ref().map(|p| p.service.clone()),
    ];
    if let Some(existing) = existing
        .into_iter()
        .flatten()
        .find(|s| *s != record.service)
    {
        let _ = oauth::revoke(spec, app, &record);
        return Err(service_conflict(&reference, &record.id, &existing));
    }
    let mut policy: SecretPolicy = current.clone().unwrap_or_default();
    policy.service = Some(record.service.clone());
    if !allow.is_empty() {
        policy.allow = Some(allow.to_vec());
    }
    if let Some(approval) = approval {
        policy.approval = approval;
    }
    let changed = current.as_ref() != Some(&policy);
    local.tokens.save(&record)?;
    crate::audit::record(&ctx.state_dir, "connection.connect", &reference)?;
    let mut committed = false;
    if changed {
        let manifest_path = ctx.config_dir.join(crate::manifest::FILE_NAME);
        let original = std::fs::read_to_string(&manifest_path).ok();
        manifest.secrets.insert(reference.clone(), policy.clone());
        let published = manifest.save(&ctx.config_dir).and_then(|()| {
            crate::trust::commit(ctx, &format!("feat(connection): connect {reference}"))
        });
        match published {
            Ok(done) => committed = done,
            Err(e) => {
                // The connection is not created: put everything back.
                if let Some(text) = original {
                    let _ = std::fs::write(&manifest_path, text);
                }
                match previous {
                    Some(previous) => {
                        let _ = local.tokens.save(&previous);
                    }
                    None => {
                        let _ = oauth::revoke(spec, app, &record);
                        let _ = local.tokens.delete(&record.id);
                    }
                }
                return Err(e);
            }
        }
    }
    let quorum = match crate::fleet_state::FleetState::load(&ctx.config_dir)? {
        Some(state) if changed => {
            crate::fleet_state::pending_quorum(&ctx.state_dir, &state, &manifest)?.map(
                |(received, required)| {
                    json!({ "received": received, "required": required, "pending": true })
                },
            )
        }
        _ => None,
    };
    if quorum.is_some() {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "governance_pending",
            format!(
                "the declaration of {reference} waits for admin co-signatures; other machines \
                 see it once the remaining admins run `muster trust cosign`"
            ),
        ));
    }
    let now = connections::now();
    let result = json!({
        "id": record.id,
        "reference": reference,
        "service": record.service,
        "state": connections::state_of(&record, now),
        "scopes": record.scopes,
        "expires_at": rfc3339(record.expires_at),
        "refreshable": record.refresh_token.is_some(),
        "allow": policy.allow.clone().unwrap_or_default(),
        "approval": if policy.approval == SecretApproval::Each { "each" } else { "none" },
        "declared": changed,
        "committed": committed,
        "quorum": quorum,
    });
    if ctx.format == Format::Text {
        let allowed = if policy.allow_list().is_empty() {
            format!(
                "No agent may use it yet: run `muster secret allow {reference} --entry <agent>`."
            )
        } else {
            format!("Agents allowed: {}.", policy.allowed_text())
        };
        return Ok(Value::String(format!(
            "Connected {} as {reference}. {allowed}",
            spec.display_name
        )));
    }
    Ok(result)
}

// ---------------------------------------------------------------- list

fn list(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let local = Local::open(&ctx.config_dir, &ctx.state_dir)?;
    let manifest = Manifest::load(&ctx.config_dir).ok();
    let declared: Vec<(String, SecretPolicy)> = manifest
        .iter()
        .flat_map(|m| m.secrets.iter())
        .filter_map(|(r, p)| connections::connection_id(r).map(|id| (id.to_owned(), p.clone())))
        .collect();
    let mut ids: Vec<String> = local.tokens.list()?;
    ids.extend(declared.iter().map(|(id, _)| id.clone()));
    ids.sort();
    ids.dedup();
    let now = connections::now();
    let mut entries = Vec::new();
    for id in ids {
        let policy = declared.iter().find(|(d, _)| *d == id).map(|(_, p)| p);
        let mut entry = json!({
            "id": id,
            "reference": reference(&id),
            "declared": policy.is_some(),
            "service": policy.and_then(|p| p.service.clone()),
            "allow": policy.map(|p| p.allow_list().to_vec()).unwrap_or_default(),
            "approval": if policy.is_some_and(|p| p.approval == SecretApproval::Each) { "each" } else { "none" },
        });
        match local.tokens.load(&id) {
            Ok(Some(record)) => {
                let state = connections::state_of(&record, now);
                entry["service"] = Value::String(record.service.clone());
                entry["state"] = json!(state);
                entry["scopes"] = json!(record.scopes);
                entry["connected_at"] = rfc3339(Some(record.connected_at));
                entry["expires_at"] = rfc3339(record.expires_at);
                entry["refreshed_at"] = rfc3339(record.refreshed_at);
                entry["refreshable"] = Value::Bool(record.refresh_token.is_some());
                entry["message"] = match state {
                    ConnectionState::NeedsReconnect => {
                        json!(connections::reconnect_message(&record, now))
                    }
                    ConnectionState::Expiring => json!(format!(
                        "expires soon and cannot be renewed; run `{}` before it does",
                        connections::reconnect_command(&record.service, &record.id)
                    )),
                    ConnectionState::Active => Value::Null,
                };
            }
            Ok(None) => {
                entry["state"] = json!("not_connected");
                let service = policy.and_then(|p| p.service.clone()).unwrap_or_default();
                entry["message"] = json!(format!(
                    "declared, but this machine holds no tokens for it; run `{}` on the \
                     machine that serves the agents",
                    connections::reconnect_command(&service, &id)
                ));
            }
            Err(e) => {
                entry["state"] = json!("unreadable");
                entry["message"] = json!(e.to_string());
            }
        }
        entries.push(entry);
    }
    if ctx.format == Format::Text {
        if entries.is_empty() {
            return Ok(Value::String(
                "No connections. Connect one with `muster connection add <provider>` \
                 (`muster connection providers` lists them)."
                    .into(),
            ));
        }
        let lines: Vec<String> = entries
            .iter()
            .map(|e| {
                let mut line = format!(
                    "{}  {}  {}",
                    e["reference"].as_str().unwrap_or_default(),
                    e["service"].as_str().unwrap_or("?"),
                    e["state"].as_str().unwrap_or_default()
                );
                if let Some(expires) = e["expires_at"].as_str() {
                    line.push_str(&format!("  expires {expires}"));
                }
                if let Some(message) = e["message"].as_str() {
                    line.push_str(&format!("\n    {message}"));
                }
                line
            })
            .collect();
        return Ok(Value::String(lines.join("\n")));
    }
    Ok(Value::Array(entries))
}

// ---------------------------------------------------------------- providers

fn providers(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let catalog = connections::Catalog::load(&ctx.state_dir)?;
    let builtin = connections::Catalog::builtin();
    let stored = stored_app_names(ctx).unwrap_or_default();
    let entries: Vec<Value> = catalog
        .iter()
        .map(|spec| {
            let (id_name, _) = app_secret_names(&spec.id);
            let redirect = match spec.loopback_port {
                Some(port) => format!("http://127.0.0.1:{port}/callback"),
                None => "http://127.0.0.1/callback (any port)".to_owned(),
            };
            json!({
                "id": spec.id,
                "display_name": spec.display_name,
                "app_configured": stored.contains(&id_name),
                "custom": builtin.get(&spec.id).is_none(),
                "default_scopes": spec.default_scopes,
                "pkce": spec.pkce,
                "refresh": spec.refresh,
                "revocation": spec.revocation,
                "redirect_uri": if spec.https_redirect_only { Value::Null } else { Value::String(redirect) },
                "setup_url": spec.setup_url,
                "notes": spec.notes,
            })
        })
        .collect();
    if ctx.format == Format::Text {
        let lines: Vec<String> = entries
            .iter()
            .map(|e| {
                let configured = if e["app_configured"] == true {
                    "app configured".to_owned()
                } else {
                    format!(
                        "no app: muster connection app {} --value-stdin",
                        e["id"].as_str().unwrap_or_default()
                    )
                };
                format!(
                    "{}  {}  ({configured})",
                    e["id"].as_str().unwrap_or_default(),
                    e["display_name"].as_str().unwrap_or_default()
                )
            })
            .collect();
        return Ok(Value::String(lines.join("\n")));
    }
    Ok(Value::Array(entries))
}

// ---------------------------------------------------------------- rm

fn rm(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let id = required(params, "id")?;
    if !is_name(id) {
        return Err(MusterError::Usage(format!("invalid connection id '{id}'")));
    }
    let reference = reference(id);
    let local = Local::open(&ctx.config_dir, &ctx.state_dir)?;
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let declared = manifest.secrets.contains_key(&reference);
    let stored = local.tokens.list()?.iter().any(|s| s == id);
    if !declared && !stored {
        return Err(
            MusterError::Usage(format!("there is no connection {reference}")).with_diagnostic(
                "connection_not_found",
                Some("muster connection list".into()),
            ),
        );
    }
    ctx.confirm(&format!(
        "Disconnect {reference}? Muster revokes the grant at the provider when it can, deletes \
         the tokens{}.",
        if declared {
            " and removes the declaration from muster.toml"
        } else {
            ""
        }
    ))?;
    if ctx.dry_run {
        return Ok(json!({ "dry_run": true, "reference": reference }));
    }
    let outcome = connections::disconnect(&local.connections(), id)?;
    if let Some(note) = &outcome.revoke_note {
        if outcome.had_tokens {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "connection_not_revoked",
                format!("the tokens were deleted, but {note}"),
            ));
        }
    }
    let mut committed = false;
    if declared {
        let manifest_path = ctx.config_dir.join(crate::manifest::FILE_NAME);
        let original = std::fs::read_to_string(&manifest_path).ok();
        manifest.secrets.remove(&reference);
        let published = manifest.save(&ctx.config_dir).and_then(|()| {
            crate::trust::commit(ctx, &format!("feat(connection): disconnect {reference}"))
        });
        match published {
            Ok(done) => committed = done,
            Err(e) => {
                if let Some(text) = original {
                    let _ = std::fs::write(&manifest_path, text);
                }
                return Err(e);
            }
        }
    }
    let result = json!({
        "id": id,
        "reference": reference,
        "revoked": outcome.revoked,
        "tokens_deleted": outcome.had_tokens,
        "declaration_removed": declared,
        "committed": committed,
    });
    if ctx.format == Format::Text {
        return Ok(Value::String(format!(
            "Disconnected {reference}{}.",
            if outcome.revoked {
                " and revoked its access at the provider"
            } else {
                ""
            }
        )));
    }
    Ok(result)
}
