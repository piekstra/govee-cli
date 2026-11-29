//! Vendor-layer errors, mapped onto the family exit-code contract
//! (`pk_cli_core::CliError`, SPEC v1 §1.5) at the command boundary via
//! `From`. The API clients and models speak `AppError`; command handlers
//! return `CliError`, and `?` does the translation.

use pk_cli_core::CliError;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// The Platform API key is missing or was rejected.
    #[error("no valid Govee API key; run `govee auth login`")]
    NotAuthenticated,

    /// The Govee Home account session is missing or was rejected.
    #[error("no valid Govee account session; run `govee auth login-account`")]
    AccountNotAuthenticated,

    #[error("{0}")]
    DeviceNotFound(String),

    /// Govee's login answered with a 4xx status in its own JSON body (not
    /// 429): the credentials were turned down. Distinct from `Api`, which
    /// also carries wire statuses from non-JSON answers (a proxy's HTML 403).
    #[error("{message}")]
    LoginRefused { message: String, status: i32 },

    #[error("{message}")]
    Api {
        message: String,
        error_code: Option<i32>,
    },

    #[error("rate limit exceeded: {0}")]
    RateLimited(String),

    #[error("device does not support this operation: {0}")]
    UnsupportedOperation(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error(transparent)]
    Http(#[from] reqwest::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<AppError> for CliError {
    fn from(e: AppError) -> Self {
        match e {
            AppError::NotAuthenticated | AppError::AccountNotAuthenticated => {
                CliError::Auth(e.to_string())
            }
            AppError::DeviceNotFound(m) => CliError::NotFound(m),
            AppError::LoginRefused { message, status } => {
                CliError::Upstream(format!("{message} (Govee status {status})"))
            }
            AppError::Api {
                message,
                error_code: Some(code),
            } => CliError::Upstream(format!("{message} (Govee status {code})")),
            AppError::Api {
                message,
                error_code: None,
            } => CliError::Upstream(message),
            AppError::RateLimited(_) => CliError::Upstream(e.to_string()),
            // The shared conversion keeps the policy's reason, which holds no URL.
            AppError::Http(e) if e.is_redirect() => e.into(),
            // A reqwest error prints the URL it was for, and this text can reach a model.
            AppError::Http(e) => {
                CliError::Upstream(format!("no usable answer from Govee: {}", e.without_url()))
            }
            AppError::UnsupportedOperation(_) | AppError::InvalidInput(_) => {
                CliError::Usage(e.to_string())
            }
            AppError::Json(_) | AppError::Io(_) => CliError::Other(e.to_string()),
        }
    }
}
