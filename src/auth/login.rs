//! The `auth login-account` attempt loop, apart from the terminal and the
//! keychain so its persistence rules are testable: which password is saved
//! when, what happens when Govee refuses a stored one, and when a code is
//! requested.

use pk_cli_core::CliError;
use pk_cli_secrets::Secret;

use super::account::refused;
use crate::api::app::{GoveeApp, LoginOutcome};
use crate::error::AppError;

/// What the loop needs from the app API; [`GoveeApp`] in use, a fake in tests.
pub(crate) trait AccountLogin {
    async fn login(
        &self,
        email: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<LoginOutcome, AppError>;
    async fn request_code(&self, email: &str) -> Result<(), AppError>;
}

impl AccountLogin for GoveeApp {
    async fn login(
        &self,
        email: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<LoginOutcome, AppError> {
        GoveeApp::login(self, email, password, code).await
    }
    async fn request_code(&self, email: &str) -> Result<(), AppError> {
        GoveeApp::request_code(self, email).await
    }
}

/// One write of the `account` item: token, account id, password. The client
/// id and email are fixed for the whole attempt and added by the caller.
pub(crate) type Save<'a> = dyn FnMut(&str, &str, Option<&str>) -> Result<(), CliError> + 'a;

pub(crate) struct Attempt<'a> {
    pub email: &'a str,
    pub password: Secret,
    /// The password came from the keychain, not from the owner.
    pub from_store: bool,
    /// The password Govee last accepted, kept through the pre-network write.
    pub accepted: Option<String>,
    pub code: Option<String>,
    pub interactive: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Finished {
    Authenticated {
        account_id: String,
    },
    /// Headless: Govee emailed a code; the resume is `--code`.
    CodeSent,
}

/// Run the attempt. Interactive prompts go through `ask_password` and
/// `ask_code`; `note` is a stderr line.
pub(crate) async fn run<A: AccountLogin>(
    app: &A,
    mut a: Attempt<'_>,
    save: &mut Save<'_>,
    ask_password: &mut dyn FnMut() -> Result<Secret, CliError>,
    ask_code: &mut dyn FnMut() -> Result<String, CliError>,
    note: &mut dyn FnMut(&str),
) -> Result<Finished, CliError> {
    // The identity goes in before any request so a code-resume finds it. The
    // password kept is the one Govee last accepted, never the one about to be
    // tried: a mistyped password must not replace it.
    save("", "", a.accepted.as_deref())?;
    let mut retried = false;
    loop {
        let outcome = match app
            .login(a.email, a.password.expose(), a.code.as_deref())
            .await
        {
            Ok(o) => o,
            Err(e) if refused(&e) && a.from_store && !retried => {
                // The stored password no longer works (changed on Govee's
                // side): forget it, then ask once at a terminal.
                save("", "", None)?;
                if !a.interactive {
                    return Err(CliError::Auth(format!(
                        "Govee refused the stored password ({e}); it has been forgotten. Pass the \
                         current one with `govee auth login-account --stdin` (or set $GOVEE_PASSWORD)"
                    )));
                }
                note(&format!(
                    "Govee refused the stored password ({e}); enter the current one."
                ));
                a.password = ask_password()?;
                retried = true;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        match outcome {
            LoginOutcome::Token { token, account_id } => {
                save(&token, &account_id, Some(a.password.expose()))?;
                return Ok(Finished::Authenticated { account_id });
            }
            LoginOutcome::NeedsCode => {
                if a.code.is_some() {
                    return Err(CliError::Upstream(
                        "Govee still wants a verification code; request a fresh one by running without --code".into(),
                    ));
                }
                // Govee asks for a code only after the password checks out,
                // so the resume with --code can take it from the keychain.
                save("", "", Some(a.password.expose()))?;
                app.request_code(a.email).await?;
                note(&format!(
                    "Govee emailed a verification code to {}.",
                    a.email
                ));
                if !a.interactive {
                    return Ok(Finished::CodeSent);
                }
                a.code = Some(ask_code()?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fake {
        logins: RefCell<VecDeque<Result<LoginOutcome, AppError>>>,
        calls: RefCell<Vec<String>>,
    }

    impl AccountLogin for Fake {
        async fn login(
            &self,
            _email: &str,
            password: &str,
            code: Option<&str>,
        ) -> Result<LoginOutcome, AppError> {
            self.calls
                .borrow_mut()
                .push(format!("login:{password}:{}", code.unwrap_or("-")));
            self.logins
                .borrow_mut()
                .pop_front()
                .expect("unscripted login")
        }
        async fn request_code(&self, _email: &str) -> Result<(), AppError> {
            self.calls.borrow_mut().push("request_code".into());
            Ok(())
        }
    }

    type Saved = Vec<(String, String, Option<String>)>;

    fn attempt(
        password: &str,
        from_store: bool,
        accepted: Option<&str>,
        interactive: bool,
    ) -> Attempt<'static> {
        Attempt {
            email: "someone@example.com",
            password: Secret::new(password.to_string()),
            from_store,
            accepted: accepted.map(str::to_string),
            code: None,
            interactive,
        }
    }

    fn go(
        fake: &Fake,
        a: Attempt<'_>,
        prompted: Option<&str>,
    ) -> (Result<Finished, CliError>, Saved) {
        let saved = RefCell::new(Vec::new());
        let mut save = |t: &str, id: &str, p: Option<&str>| {
            saved
                .borrow_mut()
                .push((t.to_string(), id.to_string(), p.map(str::to_string)));
            Ok(())
        };
        let mut ask_password = || match prompted {
            Some(p) => Ok(Secret::new(p.to_string())),
            None => panic!("prompted for a password"),
        };
        let mut ask_code = || Ok("123456".to_string());
        let mut note = |_: &str| {};
        let r = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(run(
                fake,
                a,
                &mut save,
                &mut ask_password,
                &mut ask_code,
                &mut note,
            ));
        (r, saved.into_inner())
    }

    fn refusal() -> Result<LoginOutcome, AppError> {
        Err(AppError::LoginRefused {
            message: "login failed".into(),
            status: 400,
        })
    }

    fn token() -> Result<LoginOutcome, AppError> {
        Ok(LoginOutcome::Token {
            token: "tok".into(),
            account_id: "7".into(),
        })
    }

    fn s(t: &str, id: &str, p: Option<&str>) -> (String, String, Option<String>) {
        (t.into(), id.into(), p.map(str::to_string))
    }

    #[test]
    fn an_accepted_password_is_saved_with_the_token() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(token());
        let (r, saved) = go(&fake, attempt("new", false, Some("old"), false), None);
        assert_eq!(
            r.unwrap(),
            Finished::Authenticated {
                account_id: "7".into()
            }
        );
        assert_eq!(saved, [s("", "", Some("old")), s("tok", "7", Some("new"))]);
    }

    #[test]
    fn a_refused_explicit_password_never_replaces_the_accepted_one() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(refusal());
        let (r, saved) = go(&fake, attempt("typo", false, Some("good"), true), None);
        assert!(matches!(r, Err(CliError::Upstream(_))), "{r:?}");
        assert_eq!(saved, [s("", "", Some("good"))]);
    }

    #[test]
    fn a_refused_stored_password_is_forgotten_and_headless_exits_auth() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(refusal());
        let (r, saved) = go(&fake, attempt("stale", true, Some("stale"), false), None);
        match r {
            Err(CliError::Auth(m)) => assert!(m.contains("--stdin"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(saved.last().unwrap(), &s("", "", None));
    }

    #[test]
    fn a_refused_stored_password_at_a_terminal_asks_once() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(refusal());
        fake.logins.borrow_mut().push_back(token());
        let (r, saved) = go(
            &fake,
            attempt("stale", true, Some("stale"), true),
            Some("fresh"),
        );
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(saved.last().unwrap(), &s("tok", "7", Some("fresh")));
        assert_eq!(*fake.calls.borrow(), ["login:stale:-", "login:fresh:-"]);
    }

    #[test]
    fn a_second_refusal_after_the_prompt_is_not_retried() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(refusal());
        fake.logins.borrow_mut().push_back(refusal());
        let (r, _) = go(
            &fake,
            attempt("stale", true, Some("stale"), true),
            Some("also-wrong"),
        );
        assert!(r.is_err());
        assert_eq!(fake.calls.borrow().len(), 2);
    }

    #[test]
    fn an_outage_keeps_the_stored_password() {
        let fake = Fake::default();
        fake.logins.borrow_mut().push_back(Err(AppError::Api {
            message: "HTTP 403".into(),
            error_code: Some(403),
        }));
        let (r, saved) = go(&fake, attempt("good", true, Some("good"), false), None);
        assert!(matches!(r, Err(CliError::Upstream(_))), "{r:?}");
        assert_eq!(saved, [s("", "", Some("good"))]);
    }

    #[test]
    fn a_code_request_saves_the_password_for_the_resume_and_stops_headless() {
        let fake = Fake::default();
        fake.logins
            .borrow_mut()
            .push_back(Ok(LoginOutcome::NeedsCode));
        let (r, saved) = go(&fake, attempt("new", false, None, false), None);
        assert_eq!(r.unwrap(), Finished::CodeSent);
        assert_eq!(saved, [s("", "", None), s("", "", Some("new"))]);
        assert_eq!(*fake.calls.borrow(), ["login:new:-", "request_code"]);
    }

    #[test]
    fn at_a_terminal_the_code_is_asked_for_and_sent() {
        let fake = Fake::default();
        fake.logins
            .borrow_mut()
            .push_back(Ok(LoginOutcome::NeedsCode));
        fake.logins.borrow_mut().push_back(token());
        let (r, _) = go(&fake, attempt("new", false, None, true), None);
        assert!(r.is_ok());
        assert_eq!(
            *fake.calls.borrow(),
            ["login:new:-", "request_code", "login:new:123456"]
        );
    }
}
