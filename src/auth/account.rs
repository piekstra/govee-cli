//! The Govee Home app session: one keychain item (SPEC §1.7) holding the
//! bearer token, the identity it was minted for and the account password.
//! The `client_id` must stay stable across login attempts (the emailed
//! verification code is bound to it), so it is persisted before the first
//! network call. The password rides in the same item so a session Govee has
//! expired is renewed without asking for it again, and without a second
//! keychain read.

use pk_cli_core::CliError;
use pk_cli_secrets::CredentialStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::app::{GoveeApp, LoginOutcome};
use crate::config::Config;
use crate::error::AppError;

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountSession {
    pub token: String,
    pub account_id: String,
    pub client_id: String,
    pub email: String,
    /// The account password, kept from the last `auth login-account`. Absent
    /// in items written before 0.5.0, which renew only by signing in again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// The bearer token never appears in a `{:?}` rendering: a session that
/// reaches a log line or an error message shows a placeholder instead.
impl std::fmt::Debug for AccountSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSession")
            .field(
                "token",
                &if self.token.is_empty() {
                    "<none>"
                } else {
                    "<redacted>"
                },
            )
            .field("account_id", &self.account_id)
            .field("client_id", &self.client_id)
            .field("email", &self.email)
            .field(
                "password",
                &if self.password.is_some() {
                    "<redacted>"
                } else {
                    "<none>"
                },
            )
            .finish()
    }
}

impl AccountSession {
    /// A token is stored. Govee may still have expired it; [`probe`] asks.
    pub fn signed_in(&self) -> bool {
        !self.token.is_empty()
    }

    /// The session can be renewed without the owner: a password is stored.
    pub fn renewable(&self) -> bool {
        self.password.as_deref().is_some_and(|p| !p.is_empty())
    }
}

/// The stored session, read only when the config names an account (the
/// gate that keeps a fresh machine prompt-free). `None` when no item
/// exists; an unreadable item is an error naming it, never "absent".
pub fn load(cfg: &Config, creds: &CredentialStore) -> Result<Option<AccountSession>, CliError> {
    if cfg.username.is_none() {
        return Ok(None);
    }
    creds.get_json(super::ACCOUNT_ITEM)
}

/// The session a room command needs, or exit 3 pointing at `auth login-account`.
/// A session with no token but a stored password is returned: [`device_list`]
/// signs it in.
pub fn require(cfg: &Config, creds: &CredentialStore) -> Result<AccountSession, CliError> {
    match load(cfg, creds)? {
        Some(s) if s.signed_in() || s.renewable() => Ok(s),
        _ => Err(CliError::Auth(
            "no Govee account session; run `govee auth login-account`".into(),
        )),
    }
}

/// What renewing a session needs from the app API; [`GoveeApp`] in use, a
/// fake in tests.
pub(crate) trait AppAuth {
    async fn device_list(&self, token: &str) -> Result<Value, AppError>;
    async fn login(&self, email: &str, password: &str) -> Result<LoginOutcome, AppError>;
}

impl AppAuth for GoveeApp {
    async fn device_list(&self, token: &str) -> Result<Value, AppError> {
        GoveeApp::device_list(self, token).await
    }
    async fn login(&self, email: &str, password: &str) -> Result<LoginOutcome, AppError> {
        GoveeApp::login(self, email, password, None).await
    }
}

/// Govee wants an emailed code before it renews the session. Nothing was
/// emailed yet: `auth login-account` requests the code, so asking for one is
/// always the owner's explicit step.
pub const NEEDS_CODE: &str = "the Govee account session expired and Govee wants an emailed \
verification code to renew it: run `govee auth login-account` (it emails the code), then \
`govee auth login-account --code <CODE>`";

/// The app's device list with a live session. When Govee rejects the stored
/// token (or none is stored) and a password is, signs in once with the same
/// client id, stores the new token and retries. Returns the session the list
/// was read with, so later writes in the same command use the renewed token.
pub(crate) async fn device_list_renewing<A: AppAuth>(
    app: &A,
    mut session: AccountSession,
    save: impl FnOnce(&AccountSession) -> Result<(), CliError>,
) -> Result<(AccountSession, Value), CliError> {
    if session.signed_in() {
        match app.device_list(&session.token).await {
            Err(AppError::AccountNotAuthenticated) if session.renewable() => {}
            other => return Ok((session, other?)),
        }
    }
    let Some(password) = session.password.clone().filter(|p| !p.is_empty()) else {
        return Err(AppError::AccountNotAuthenticated.into());
    };
    let outcome = match app.login(&session.email, &password).await {
        Ok(o) => o,
        Err(e) if refused(&e) => {
            // Forget the refused password so later runs do not send it again.
            session.token.clear();
            session.password = None;
            save(&session)?;
            return Err(CliError::Auth(format!(
                "the Govee account session expired and Govee refused the stored password ({e}); \
                 it has been forgotten. Sign in with `govee auth login-account --stdin`"
            )));
        }
        Err(e) => return Err(e.into()),
    };
    match outcome {
        LoginOutcome::Token { token, account_id } => {
            session.token = token;
            session.account_id = account_id;
            save(&session)?;
            let list = app.device_list(&session.token).await?;
            Ok((session, list))
        }
        LoginOutcome::NeedsCode => Err(CliError::Auth(NEEDS_CODE.into())),
    }
}

/// Govee turned the credentials down, as opposed to failing: a 4xx status
/// other than 429 in the body or on the wire. Transport errors, 5xx and rate
/// limits are outages, and the stored password is kept through them.
pub fn refused(e: &AppError) -> bool {
    matches!(
        e,
        AppError::AccountNotAuthenticated
            | AppError::Api {
                error_code: Some(400..=499),
                ..
            }
    ) && !matches!(
        e,
        // 429 is a rate limit; 455 is a wrong verification code, not a wrong password.
        AppError::Api {
            error_code: Some(429 | 455),
            ..
        }
    )
}

/// Only what reading needs: the token and the client id it is bound to. The
/// MCP server reads the session through this, so the password stored in the
/// same item is never deserialized in that process.
#[derive(Clone, Deserialize)]
pub struct TokenSession {
    pub token: String,
    pub client_id: String,
}

impl std::fmt::Debug for TokenSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSession")
            .field("token", &"<redacted>")
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl TokenSession {
    pub fn signed_in(&self) -> bool {
        !self.token.is_empty()
    }
}

/// [`load`] without the password.
pub fn load_token(cfg: &Config, creds: &CredentialStore) -> Result<Option<TokenSession>, CliError> {
    if cfg.username.is_none() {
        return Ok(None);
    }
    creds.get_json(super::ACCOUNT_ITEM)
}

/// [`device_list_renewing`] with the live app client for `session`.
pub async fn device_list(
    session: AccountSession,
    creds: &CredentialStore,
    verbose: bool,
) -> Result<(AccountSession, Value, GoveeApp), CliError> {
    let app = GoveeApp::new(session.client_id.clone(), verbose)?;
    let (session, list) = device_list_renewing(&app, session, |s| store(creds, s)).await?;
    Ok((session, list, app))
}

/// Whether Govee accepts the stored token, for `auth status`. Never renews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Accepted,
    Rejected,
    /// The check itself failed (network, Govee down): unknown.
    Unknown,
}

impl Probe {
    pub fn as_str(self) -> &'static str {
        match self {
            Probe::Accepted => "accepted",
            Probe::Rejected => "rejected",
            Probe::Unknown => "unknown",
        }
    }
}

pub(crate) async fn probe_with<A: AppAuth>(app: &A, session: &AccountSession) -> Probe {
    if !session.signed_in() {
        return Probe::Rejected;
    }
    match app.device_list(&session.token).await {
        Ok(_) => Probe::Accepted,
        Err(AppError::AccountNotAuthenticated) => Probe::Rejected,
        Err(_) => Probe::Unknown,
    }
}

pub async fn probe(session: &AccountSession, verbose: bool) -> Probe {
    match GoveeApp::new(session.client_id.clone(), verbose) {
        Ok(app) => probe_with(&app, session).await,
        Err(_) => Probe::Unknown,
    }
}

pub fn store(creds: &CredentialStore, session: &AccountSession) -> Result<(), CliError> {
    creds.set_json(super::ACCOUNT_ITEM, session)
}

/// Remove the session item. Returns whether one existed.
pub fn clear(creds: &CredentialStore) -> Result<bool, CliError> {
    creds.delete(super::ACCOUNT_ITEM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Scripted app answers, in call order.
    #[derive(Default)]
    struct Fake {
        lists: RefCell<VecDeque<Result<Value, AppError>>>,
        logins: RefCell<VecDeque<Result<LoginOutcome, AppError>>>,
        calls: RefCell<Vec<String>>,
    }

    impl AppAuth for Fake {
        async fn device_list(&self, token: &str) -> Result<Value, AppError> {
            self.calls.borrow_mut().push(format!("list:{token}"));
            self.lists
                .borrow_mut()
                .pop_front()
                .expect("unscripted list")
        }
        async fn login(&self, email: &str, password: &str) -> Result<LoginOutcome, AppError> {
            self.calls
                .borrow_mut()
                .push(format!("login:{email}:{password}"));
            self.logins
                .borrow_mut()
                .pop_front()
                .expect("unscripted login")
        }
    }

    fn session(token: &str, password: Option<&str>) -> AccountSession {
        AccountSession {
            token: token.into(),
            account_id: "1".into(),
            client_id: "client".into(),
            email: "someone@example.com".into(),
            password: password.map(str::to_string),
        }
    }

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn rejected() -> Result<Value, AppError> {
        Err(AppError::AccountNotAuthenticated)
    }

    #[test]
    fn a_valid_token_is_used_without_signing_in() {
        let fake = Fake::default();
        fake.lists
            .borrow_mut()
            .push_back(Ok(serde_json::json!({"ok": 1})));
        let saved = RefCell::new(None);
        let (s, list) = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |s| {
                *saved.borrow_mut() = Some(s.clone());
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!(s.token, "old");
        assert_eq!(list["ok"], 1);
        assert!(saved.borrow().is_none());
        assert_eq!(*fake.calls.borrow(), ["list:old"]);
    }

    #[test]
    fn an_expired_token_is_renewed_with_the_stored_password_and_saved() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        fake.lists
            .borrow_mut()
            .push_back(Ok(serde_json::json!({"ok": 2})));
        fake.logins.borrow_mut().push_back(Ok(LoginOutcome::Token {
            token: "new".into(),
            account_id: "2".into(),
        }));
        let saved = RefCell::new(None);
        let (s, list) = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |s| {
                *saved.borrow_mut() = Some(s.clone());
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!((s.token.as_str(), s.account_id.as_str()), ("new", "2"));
        assert_eq!(list["ok"], 2);
        let saved = saved.borrow().clone().unwrap();
        assert_eq!(saved.token, "new");
        assert_eq!(
            saved.password.as_deref(),
            Some("pw"),
            "the password stays stored"
        );
        assert_eq!(
            saved.client_id, "client",
            "the client id the code is bound to stays"
        );
        assert_eq!(
            *fake.calls.borrow(),
            ["list:old", "login:someone@example.com:pw", "list:new"]
        );
    }

    #[test]
    fn no_token_but_a_password_signs_in_first() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(Ok(LoginOutcome::Token {
            token: "new".into(),
            account_id: "2".into(),
        }));
        fake.lists.borrow_mut().push_back(Ok(serde_json::json!({})));
        let (s, _) = run(device_list_renewing(&fake, session("", Some("pw")), |_| {
            Ok(())
        }))
        .unwrap();
        assert_eq!(s.token, "new");
        assert_eq!(
            *fake.calls.borrow(),
            ["login:someone@example.com:pw", "list:new"]
        );
    }

    #[test]
    fn an_expired_token_without_a_password_is_an_auth_error() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        let e = run(device_list_renewing(
            &fake,
            session("old", None),
            |_| Ok(()),
        ))
        .unwrap_err();
        assert!(matches!(e, CliError::Auth(_)), "{e:?}");
        assert_eq!(*fake.calls.borrow(), ["list:old"]);
    }

    #[test]
    fn a_code_request_stops_without_emailing_and_says_how_to_finish() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        fake.logins
            .borrow_mut()
            .push_back(Ok(LoginOutcome::NeedsCode));
        let saved = RefCell::new(false);
        let e = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |_| {
                *saved.borrow_mut() = true;
                Ok(())
            },
        ))
        .unwrap_err();
        match e {
            CliError::Auth(m) => assert!(m.contains("--code"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(!*saved.borrow());
    }

    #[test]
    fn other_failures_are_not_mistaken_for_an_expired_session() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(Err(AppError::Api {
            message: "down".into(),
            error_code: Some(500),
        }));
        let e = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |_| Ok(()),
        ))
        .unwrap_err();
        assert!(matches!(e, CliError::Upstream(_)), "{e:?}");
        assert_eq!(
            *fake.calls.borrow(),
            ["list:old"],
            "no sign-in on an outage"
        );
    }

    #[test]
    fn a_renewed_token_rejected_again_is_not_retried_in_a_loop() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        fake.lists.borrow_mut().push_back(rejected());
        fake.logins.borrow_mut().push_back(Ok(LoginOutcome::Token {
            token: "new".into(),
            account_id: "2".into(),
        }));
        let e = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |_| Ok(()),
        ))
        .unwrap_err();
        assert!(matches!(e, CliError::Auth(_)), "{e:?}");
        assert_eq!(fake.calls.borrow().len(), 3);
    }

    #[test]
    fn a_refused_stored_password_is_forgotten_and_exits_auth() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        fake.logins.borrow_mut().push_back(Err(AppError::Api {
            message: "login failed: wrong password".into(),
            error_code: Some(401),
        }));
        let saved = RefCell::new(None);
        let e = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |s| {
                *saved.borrow_mut() = Some(s.clone());
                Ok(())
            },
        ))
        .unwrap_err();
        match e {
            CliError::Auth(m) => assert!(m.contains("login-account --stdin"), "{m}"),
            other => panic!("{other:?}"),
        }
        let saved = saved.borrow().clone().unwrap();
        assert!(saved.password.is_none() && saved.token.is_empty());
        assert_eq!(saved.client_id, "client");
        assert!(!saved.renewable(), "the next run does not send it again");
    }

    #[test]
    fn an_outage_during_renewal_keeps_the_password() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(rejected());
        fake.logins.borrow_mut().push_back(Err(AppError::Api {
            message: "HTTP 503".into(),
            error_code: Some(503),
        }));
        let saved = RefCell::new(false);
        let e = run(device_list_renewing(
            &fake,
            session("old", Some("pw")),
            |_| {
                *saved.borrow_mut() = true;
                Ok(())
            },
        ))
        .unwrap_err();
        assert!(matches!(e, CliError::Upstream(_)), "{e:?}");
        assert!(!*saved.borrow(), "nothing is forgotten on an outage");
    }

    #[test]
    fn refusal_is_a_4xx_but_not_a_rate_limit() {
        let api = |c| AppError::Api {
            message: String::new(),
            error_code: c,
        };
        assert!(refused(&api(Some(400))));
        assert!(refused(&api(Some(401))));
        assert!(refused(&AppError::AccountNotAuthenticated));
        assert!(!refused(&api(Some(429))));
        assert!(
            !refused(&api(Some(455))),
            "a wrong code is not a wrong password"
        );
        assert!(!refused(&api(Some(500))));
        assert!(!refused(&api(None)));
    }

    #[test]
    fn the_token_view_never_holds_the_password() {
        let item = r#"{"token":"t","account_id":"1","client_id":"c","email":"someone@example.com","password":"secret-pw"}"#;
        let t: TokenSession = serde_json::from_str(item).unwrap();
        assert!(t.signed_in());
        assert!(!format!("{t:?}").contains("secret-pw"));
    }

    #[test]
    fn probe_reports_what_govee_said() {
        let fake = Fake::default();
        fake.lists.borrow_mut().push_back(Ok(serde_json::json!({})));
        fake.lists.borrow_mut().push_back(rejected());
        fake.lists.borrow_mut().push_back(Err(AppError::Api {
            message: "down".into(),
            error_code: None,
        }));
        let s = session("tok", Some("pw"));
        assert_eq!(run(probe_with(&fake, &s)), Probe::Accepted);
        assert_eq!(run(probe_with(&fake, &s)), Probe::Rejected);
        assert_eq!(run(probe_with(&fake, &s)), Probe::Unknown);
        assert_eq!(run(probe_with(&fake, &session("", None))), Probe::Rejected);
        assert!(fake.logins.borrow().is_empty(), "a probe never signs in");
    }

    #[test]
    fn an_item_written_before_the_password_field_still_reads() {
        let old = r#"{"token":"t","account_id":"1","client_id":"c","email":"someone@example.com"}"#;
        let s: AccountSession = serde_json::from_str(old).unwrap();
        assert!(s.signed_in());
        assert!(!s.renewable());
    }

    #[test]
    fn debug_never_shows_the_password_or_token() {
        let shown = format!("{:?}", session("secret-token", Some("secret-pw")));
        assert!(
            !shown.contains("secret-token") && !shown.contains("secret-pw"),
            "{shown}"
        );
    }
}
