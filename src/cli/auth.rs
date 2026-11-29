//! `govee auth …` — the Platform API key (`login`/`logout`/`status`/
//! `set-credential`, the SPEC v1 surface) and the Govee Home account session
//! (`login-account`/`logout-account`) the room commands need.

use clap::Subcommand;
use pk_cli_auth::{AuthMethod, AuthStatus, LoginArgs, LogoutArgs, SetCredentialArgs};
use pk_cli_core::output::{self, emit_one};
use pk_cli_core::CliError;
use pk_cli_secrets::{read_stdin, Secret};
use serde_json::json;

use super::{prompt_line, Ctx};
use crate::api::app::{GoveeApp, LoginOutcome};
use crate::api::client::GoveeApi;
use crate::auth::account::{self, AccountSession, Probe};
use crate::auth::{api_key, legacy, ACCOUNT_ITEM, API_KEY_ITEM};

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Store the Govee Platform API key in the OS keychain (verified live
    /// unless --no-verify). Get one in the Govee Home app: Profile >
    /// Settings > Apply for API Key.
    Login(LoginArgs),
    /// Report credential/session state (auth-status/v1).
    Status,
    /// Clear the account session; --forget also removes the API key, the connector token and
    /// the config file.
    Logout(LogoutArgs),
    /// Raw keychain write of the API key for rotation / headless setup.
    SetCredential(SetCredentialArgs),
    /// Sign in to the Govee Home account itself (email + password + emailed
    /// code), for the room commands the Platform API can't serve. The
    /// password is kept in the keychain with the session, so later runs (and
    /// an expired session) sign in again without it.
    LoginAccount {
        /// The verification code Govee emailed, when resuming a login
        /// that asked for one
        #[arg(long)]
        code: Option<String>,
        /// Read the password from stdin (`op read … | govee auth
        /// login-account --stdin --email you@example.com`). Without it,
        /// $GOVEE_PASSWORD is used, else the password stored for this
        /// email, else a prompt
        #[arg(long)]
        stdin: bool,
        /// Account email (with --stdin; otherwise prompted). Also
        /// $GOVEE_EMAIL, then `config set username`.
        #[arg(long)]
        email: Option<String>,
    },
    /// Clear the stored account session and password (the API key stays).
    LogoutAccount,
}

pub async fn handle(ctx: &Ctx, cmd: &AuthCommand) -> Result<(), CliError> {
    match cmd {
        AuthCommand::Login(args) => login(ctx, args).await,
        AuthCommand::Status => status(ctx).await,
        AuthCommand::Logout(args) => logout(ctx, args),
        AuthCommand::SetCredential(args) => set_credential(ctx, args),
        AuthCommand::LoginAccount { code, stdin, email } => {
            login_account(ctx, code.as_deref(), *stdin, email.as_deref()).await
        }
        AuthCommand::LogoutAccount => logout_account(ctx),
    }
}

/// Move 0.1's keychain entries (service `govee-cli`) and record them in the
/// config so the gated reads find them. Reports what moved on stderr.
fn migrate_legacy(ctx: &Ctx) -> Result<legacy::Moved, CliError> {
    let moved = legacy::migrate(&ctx.creds)?;
    if !moved.any() {
        return Ok(moved);
    }
    // The moved session names the account the config must record.
    let email = if moved.account {
        ctx.creds
            .get_json::<AccountSession>(ACCOUNT_ITEM)?
            .map(|s| s.email)
    } else {
        None
    };
    ctx.update_config(|c| {
        if moved.api_key {
            c.api_key_in_keychain = true;
        }
        if let Some(e) = email.clone() {
            c.username = Some(e);
        }
    })?;
    if moved.api_key {
        ctx.note(&format!(
            "moved the API key stored by govee-cli 0.1 (keychain service `{}`) to `{}`",
            legacy::LEGACY_SERVICE,
            ctx.creds.service()
        ));
    }
    if let Some(e) = &email {
        ctx.note(&format!(
            "moved the Govee account session for {e} to `{}`",
            ctx.creds.service()
        ));
    }
    Ok(moved)
}

async fn verify_key(ctx: &Ctx, key: &Secret) -> Result<usize, CliError> {
    let api = GoveeApi::new(key.expose().to_string(), ctx.verbose)?;
    let data = api.get_devices().await?;
    let n = data.as_array().map(|a| a.len()).unwrap_or(0);
    ctx.note(&format!("ok: {n} device(s) visible to this key"));
    Ok(n)
}

async fn login(ctx: &Ctx, args: &LoginArgs) -> Result<(), CliError> {
    let explicit = args.source.stdin || args.source.from_env.is_some();
    if args.non_interactive && !explicit {
        return Err(CliError::Usage(
            "--non-interactive never prompts: provide the key via --stdin or --from-env <VAR>"
                .into(),
        ));
    }
    // Upgrade path: at a terminal with nothing configured yet, a key stored
    // by 0.1 is moved instead of asked for again.
    if !ctx.cfg.api_key_in_keychain && !explicit && ctx.interactive && migrate_legacy(ctx)?.api_key
    {
        if !args.no_verify {
            // Just written by this binary, so reading it back is prompt-free.
            let key = ctx.creds.get(API_KEY_ITEM)?.ok_or_else(|| {
                CliError::Keychain("the moved API key could not be read back".into())
            })?;
            verify_key(ctx, &key).await?;
        }
        return Ok(());
    }
    if ctx.cfg.api_key_in_keychain && ctx.creds.get(API_KEY_ITEM)?.is_some() && !args.overwrite {
        return Err(CliError::Usage(
            "an API key is already stored; pass --overwrite to replace it".into(),
        ));
    }
    let prompt = if args.non_interactive {
        None
    } else {
        Some("Govee API key")
    };
    let pasted = args.source.read(prompt)?;
    let key = Secret::new(pasted.expose().trim().to_string());
    if key.is_empty() {
        return Err(CliError::Usage("no API key given".into()));
    }
    if !args.no_verify {
        verify_key(ctx, &key).await?;
    }
    ctx.creds.set(API_KEY_ITEM, &key)?;
    ctx.update_config(|c| c.api_key_in_keychain = true)?;
    ctx.note(&format!(
        "API key stored in the OS keychain ({})",
        ctx.creds.service()
    ));
    Ok(())
}

async fn status(ctx: &Ctx) -> Result<(), CliError> {
    let (source, in_keychain) = api_key::status(&ctx.cfg, &ctx.creds)?;
    let mut status = AuthStatus::new(true, source.is_some(), AuthMethod::Password);
    status.username = ctx.cfg.username.clone();
    status.credential_in_keychain = Some(in_keychain);

    // The app account session is a second, optional credential; reported as
    // an extra field (additive within auth-status/v1).
    // `signed_in` is Govee's answer, not merely a stored token: a token Govee
    // has expired reads `false` with `token: "rejected"`.
    let session = ctx.account()?;
    let probe = match &session {
        Some(s) if s.signed_in() => Some(account::probe(s, ctx.verbose).await),
        _ => None,
    };
    let signed_in = probe == Some(Probe::Accepted);
    let renewable = session.as_ref().is_some_and(AccountSession::renewable);
    let account_session = json!({
        "configured": ctx.cfg.username.is_some(),
        "signed_in": signed_in,
        "token": probe.map_or("none", Probe::as_str),
        "password_stored": renewable,
    });

    if ctx.json {
        let mut v = status.to_json();
        if let Some(s) = source {
            v["key_source"] = json!(s.as_str());
        }
        v["account_session"] = account_session;
        output::json(&v);
    } else {
        status.render();
        if let Some(s) = source {
            println!("Key source:    {}", s.as_str());
        }
        println!(
            "App account:   {}",
            match (&ctx.cfg.username, probe, renewable) {
                (Some(u), Some(Probe::Accepted), _) => format!("signed in as {u}"),
                (Some(u), Some(Probe::Unknown), _) =>
                    format!("{u} (a token is stored; Govee could not be asked whether it is valid)"),
                (Some(u), Some(Probe::Rejected), true) =>
                    format!("{u} (session expired; the next room command will try to sign in again with the stored password)"),
                (Some(u), None, true) =>
                    format!("{u} (sign-in not finished; run `govee auth login-account --code <CODE>`, or without --code for a new code)"),
                (Some(u), _, false) => format!("{u} (not signed in; run `govee auth login-account`)"),
                (None, _, _) =>
                    "not signed in (run `govee auth login-account` for rooms)".to_string(),
            }
        );
    }
    Ok(())
}

fn logout(ctx: &Ctx, args: &LogoutArgs) -> Result<(), CliError> {
    if ctx.cfg.username.is_some() && account::clear(&ctx.creds)? {
        ctx.note("account session and stored password cleared");
    }
    if args.forget {
        // Ungated: --forget is the explicit "remove everything", and the item
        // (password included) may outlive the config's record of it after
        // `config unset username`.
        if ctx.cfg.username.is_none() && account::clear(&ctx.creds)? {
            ctx.note("account session and stored password cleared");
        }
        if ctx.cfg.api_key_in_keychain {
            ctx.creds.delete(API_KEY_ITEM)?;
        }
        // Nothing records whether `mcp --new-token` ran, so this read is ungated: a keyring that
        // is not running, or a prompt declined, must not leave the config behind it.
        let token = ctx.creds.delete(pk_cli_mcp::HTTP_TOKEN_ACCOUNT);
        ctx.store.clear()?;
        let token_removed = token.map_err(connector_token_stays)?;
        ctx.note("API key removed from the keychain; config cleared");
        ctx.note(&pk_cli_mcp::forget_note(crate::BIN, token_removed));
    } else {
        ctx.note("API key and connector token kept; pass --forget to remove them");
    }
    Ok(())
}

/// What a failed token delete still leaves true. Nothing, if `mcp --new-token` never ran here.
fn connector_token_stays(failure: CliError) -> CliError {
    CliError::Keychain(format!(
        "the API key and config are cleared, but the connector token of `govee mcp --http` could \
         not be removed, if there is one: {failure}"
    ))
}

fn set_credential(ctx: &Ctx, args: &SetCredentialArgs) -> Result<(), CliError> {
    if ctx.cfg.api_key_in_keychain && ctx.creds.get(API_KEY_ITEM)?.is_some() && !args.overwrite {
        return Err(CliError::Usage(
            "an API key is already stored; pass --overwrite to replace it".into(),
        ));
    }
    let pasted = args.source.read(None)?;
    let key = Secret::new(pasted.expose().trim().to_string());
    if key.is_empty() {
        return Err(CliError::Usage("no API key given".into()));
    }
    ctx.creds.set(API_KEY_ITEM, &key)?;
    ctx.update_config(|c| c.api_key_in_keychain = true)?;
    ctx.note("API key stored");
    Ok(())
}

fn logout_account(ctx: &Ctx) -> Result<(), CliError> {
    // Gated like every read, so a machine with nothing configured is never
    // asked for keychain access; `auth logout --forget` removes the item
    // even without the config's record of it.
    if ctx.cfg.username.is_none() {
        ctx.note("no account session configured; nothing to clear (`govee auth logout --forget` removes any item left behind)");
        return Ok(());
    }
    account::clear(&ctx.creds)?;
    ctx.note("account session and stored password cleared (the API key stays)");
    Ok(())
}

async fn login_account(
    ctx: &Ctx,
    code: Option<&str>,
    stdin: bool,
    email_flag: Option<&str>,
) -> Result<(), CliError> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal() && !stdin;
    let env_password = std::env::var("GOVEE_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty());
    // The password's source must be knowable before any keychain read, so a
    // headless run with no account on record and no password given stops
    // here (exit 2), prompt-free. With an account on record, the stored
    // password is the source; its absence is reported after the read.
    if !stdin && env_password.is_none() && !interactive && ctx.cfg.username.is_none() {
        return Err(CliError::Usage(
            "not a terminal: pass the password on --stdin (or set $GOVEE_PASSWORD)".into(),
        ));
    }

    // The existing session, if any, for a stable client id and the
    // remembered email — from the new store, or moved from 0.1's.
    let mut existing = ctx.account()?;
    let mut migrated = false;
    if existing.is_none() && ctx.cfg.username.is_none() && migrate_legacy(ctx)?.account {
        existing = ctx.creds.get_json(ACCOUNT_ITEM)?;
        migrated = true;
    }
    if let (true, None, Some(s)) = (migrated, code, existing.as_ref()) {
        if s.signed_in() {
            ctx.note("the moved session is ready to use; run again to sign in afresh");
            emit_one(
                ctx.json,
                "account-login",
                json!({ "status": "migrated", "email": s.email }),
            );
            return Ok(());
        }
    }
    // Keep the client id stable across attempts so the emailed code matches.
    let (client_id, remembered_email, stored_password) = match existing {
        Some(a) => (a.client_id, Some(a.email), a.password),
        None => (GoveeApp::new_client_id(), None, None),
    };
    let remembered_email_for_check = remembered_email.clone();
    let email = match email_flag
        .map(str::to_string)
        .or_else(|| std::env::var("GOVEE_EMAIL").ok().filter(|e| !e.is_empty()))
        .or_else(|| ctx.cfg.username.clone())
        .or(remembered_email)
    {
        Some(e) => e,
        None if interactive => {
            let e = prompt_line("Govee account email", None)?;
            if e.is_empty() {
                return Err(CliError::Usage("an email is required".into()));
            }
            e
        }
        None => {
            return Err(CliError::Usage(
                "no account email: pass --email (or set $GOVEE_EMAIL)".into(),
            ))
        }
    };
    // A stored password belongs to the email it was stored with.
    let stored_password = stored_password
        .filter(|p| !p.is_empty())
        .filter(|_| remembered_email_matches(&remembered_email_for_check, &email));
    let source = password_source(
        stdin,
        env_password.is_some(),
        stored_password.is_some(),
        interactive,
    );
    let mut password =
        match source {
            PasswordSource::Stdin => {
                let pw = read_stdin()?;
                if pw.is_empty() {
                    return Err(CliError::Usage("no password on stdin".into()));
                }
                pw
            }
            PasswordSource::Env => Secret::new(env_password.unwrap_or_default()),
            PasswordSource::Stored => Secret::new(stored_password.clone().unwrap_or_default()),
            PasswordSource::Prompt => Secret::prompt("Govee account password")?,
            PasswordSource::Missing => return Err(CliError::Usage(
                "no password stored for this account: pass it on --stdin (or set $GOVEE_PASSWORD)"
                    .into(),
            )),
        };

    let app = GoveeApp::new(client_id.clone(), ctx.verbose)?;
    let identity = |token: String, account_id: String, password: Option<String>| AccountSession {
        token,
        account_id,
        client_id: client_id.clone(),
        email: email.clone(),
        password,
    };
    // Remember the identity before any network call so a code-resume finds
    // it. The password kept here is the one Govee last accepted, never the
    // one about to be tried: a mistyped password must not replace it.
    account::store(
        &ctx.creds,
        &identity(String::new(), String::new(), stored_password.clone()),
    )?;
    ctx.update_config(|c| c.username = Some(email.clone()))?;

    let mut code = code.map(str::to_string);
    let mut retried_stored = false;
    loop {
        let outcome = match app.login(&email, password.expose(), code.as_deref()).await {
            Ok(o) => o,
            Err(e)
                if account::refused(&e) && source == PasswordSource::Stored && !retried_stored =>
            {
                // The stored password no longer works (changed on Govee's
                // side): forget it, then ask once at a terminal.
                account::store(&ctx.creds, &identity(String::new(), String::new(), None))?;
                if !interactive {
                    return Err(CliError::Auth(format!(
                        "Govee refused the stored password ({e}); it has been forgotten. Pass the \
                         current one with `govee auth login-account --stdin` (or set $GOVEE_PASSWORD)"
                    )));
                }
                ctx.note(&format!(
                    "Govee refused the stored password ({e}); enter the current one."
                ));
                password = Secret::prompt("Govee account password")?;
                retried_stored = true;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        match outcome {
            LoginOutcome::Token { token, account_id } => {
                account::store(
                    &ctx.creds,
                    &identity(
                        token,
                        account_id.clone(),
                        Some(password.expose().to_string()),
                    ),
                )?;
                ctx.note(&format!(
                    "account session and password stored in the OS keychain ({})",
                    ctx.creds.service()
                ));
                emit_one(
                    ctx.json,
                    "account-login",
                    json!({ "status": "authenticated", "email": email, "account_id": account_id }),
                );
                return Ok(());
            }
            LoginOutcome::NeedsCode => {
                if code.is_some() {
                    return Err(CliError::Upstream(
                        "Govee still wants a verification code; request a fresh one by running without --code".into(),
                    ));
                }
                // Govee asks for a code only after the password checks out,
                // so the resume with --code can take it from the keychain.
                account::store(
                    &ctx.creds,
                    &identity(
                        String::new(),
                        String::new(),
                        Some(password.expose().to_string()),
                    ),
                )?;
                app.request_code(&email).await?;
                ctx.note(&format!("Govee emailed a verification code to {email}."));
                if !interactive {
                    emit_one(
                        ctx.json,
                        "account-login",
                        json!({
                            "status": "code_sent",
                            "email": email,
                            "next": "re-run `govee auth login-account --code <CODE>` (the password is stored)",
                        }),
                    );
                    return Ok(());
                }
                let c = prompt_line("Verification code", None)?;
                code = Some(c);
            }
        }
    }
}

/// Where `auth login-account` takes the password from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSource {
    Stdin,
    Env,
    Stored,
    Prompt,
    Missing,
}

/// Explicit beats stored: `--stdin`, then `$GOVEE_PASSWORD`, then the
/// password kept from the last sign-in, then a prompt at a terminal.
pub fn password_source(stdin: bool, env: bool, stored: bool, interactive: bool) -> PasswordSource {
    if stdin {
        PasswordSource::Stdin
    } else if env {
        PasswordSource::Env
    } else if stored {
        PasswordSource::Stored
    } else if interactive {
        PasswordSource::Prompt
    } else {
        PasswordSource::Missing
    }
}

/// A stored password is reused only for the account it was stored with.
fn remembered_email_matches(remembered: &Option<String>, email: &str) -> bool {
    remembered
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case(email))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_passwords_win_over_the_stored_one() {
        use PasswordSource::*;
        assert_eq!(password_source(true, true, true, true), Stdin);
        assert_eq!(password_source(false, true, true, true), Env);
        assert_eq!(password_source(false, false, true, true), Stored);
        assert_eq!(password_source(false, false, true, false), Stored);
        assert_eq!(password_source(false, false, false, true), Prompt);
        assert_eq!(password_source(false, false, false, false), Missing);
    }

    #[test]
    fn a_stored_password_is_reused_only_for_its_own_account() {
        let r = Some("Someone@example.com".to_string());
        assert!(remembered_email_matches(&r, "someone@example.com"));
        assert!(!remembered_email_matches(&r, "other@example.com"));
        assert!(!remembered_email_matches(&None, "someone@example.com"));
    }
}
