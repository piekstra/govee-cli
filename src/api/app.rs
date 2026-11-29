//! The Govee Home app's private API (`app2.govee.com`). The public Platform
//! API has no notion of rooms; the app API does (device `groupId` +
//! `groups[]`). Login is email + password and, since mid-2026, an emailed
//! verification code (status 454 → request a code → log in again with it).
//! Header set mirrors the iOS app; older `appVersion`s are rejected.

use pk_cli_core::transport::same_host_redirects;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Value};

use crate::error::AppError;

const BASE: &str = "https://app2.govee.com";
const APP_VERSION: &str = "7.4.10";
const USER_AGENT: &str =
    "GoveeHome/7.4.10 (com.ihoment.GoVeeSensor; build:8; iOS 26.5.0) Alamofire/5.11.0";

pub struct GoveeApp {
    client: reqwest::Client,
    client_id: String,
    verbose: bool,
}

pub enum LoginOutcome {
    /// Logged in: the bearer token and account id.
    Token { token: String, account_id: String },
    /// Govee wants the code it just emailed (or will email on request).
    NeedsCode,
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

impl GoveeApp {
    /// `client_id` identifies this installation to Govee; keep it stable
    /// across runs (it is stored alongside the token).
    pub fn new(client_id: String, verbose: bool) -> Result<Self, AppError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            // A 307 or 308 would re-send the body, and login's body holds the password and code.
            .redirect(same_host_redirects())
            .build()?;
        Ok(Self {
            client,
            client_id,
            verbose,
        })
    }

    pub fn new_client_id() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn headers(&self, token: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("appVersion", HeaderValue::from_static(APP_VERSION));
        h.insert("clientId", HeaderValue::from_str(&self.client_id).unwrap());
        h.insert("clientType", HeaderValue::from_static("1"));
        h.insert("iotVersion", HeaderValue::from_static("0"));
        h.insert(
            "timestamp",
            HeaderValue::from_str(&now_ms().to_string()).unwrap(),
        );
        h.insert("User-Agent", HeaderValue::from_static(USER_AGENT));
        h.insert("Content-Type", HeaderValue::from_static("application/json"));
        if let Some(t) = token {
            if let Ok(v) = HeaderValue::from_str(&format!("Bearer {t}")) {
                h.insert("Authorization", v);
            }
        }
        h
    }

    async fn post(&self, path: &str, body: Value, token: Option<&str>) -> Result<Value, AppError> {
        self.request(reqwest::Method::POST, path, body, token).await
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Value,
        token: Option<&str>,
    ) -> Result<Value, AppError> {
        let url = format!("{BASE}{path}");
        if self.verbose {
            eprintln!("[verbose] {method} {url}");
        }
        let resp = self
            .client
            .request(method, &url)
            .headers(self.headers(token))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if self.verbose {
            eprintln!("[verbose] HTTP {} ({} bytes)", status.as_u16(), text.len());
        }
        serde_json::from_str(&text).map_err(|_| AppError::Api {
            message: format!(
                "HTTP {}: {}",
                status.as_u16(),
                text.chars().take(200).collect::<String>()
            ),
            error_code: Some(status.as_u16() as i32),
        })
    }

    /// Ask Govee to email the verification code for `email`.
    pub async fn request_code(&self, email: &str) -> Result<(), AppError> {
        let v = self
            .post(
                "/account/rest/account/v1/verification",
                json!({"type": 8, "email": email}),
                None,
            )
            .await?;
        match v.get("status").and_then(Value::as_i64) {
            Some(200) => Ok(()),
            other => Err(AppError::Api {
                message: format!(
                    "verification request failed: {}",
                    v.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message")
                ),
                error_code: other.map(|n| n as i32),
            }),
        }
    }

    pub async fn login(
        &self,
        email: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<LoginOutcome, AppError> {
        let mut body = json!({"email": email, "password": password, "client": self.client_id});
        if let Some(c) = code {
            body["code"] = json!(c);
        }
        let v = self
            .post("/account/rest/account/v2/login", body, None)
            .await?;
        parse_login(&v)
    }

    /// The app's device list: devices with `groupId`, plus the `groups`
    /// table (the app's rooms).
    pub async fn device_list(&self, token: &str) -> Result<Value, AppError> {
        let v = self
            .post("/device/rest/devices/v1/list", json!({}), Some(token))
            .await?;
        match v.get("status").and_then(Value::as_i64) {
            Some(200) => Ok(v),
            Some(401) | Some(403) => Err(AppError::AccountNotAuthenticated),
            other => Err(AppError::Api {
                message: format!(
                    "device list failed: {}",
                    v.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message")
                ),
                error_code: other.map(|n| n as i32),
            }),
        }
    }
}

fn status_ok(v: &Value, what: &str) -> Result<(), AppError> {
    match v.get("status").and_then(Value::as_i64) {
        Some(200) => Ok(()),
        Some(401) | Some(403) => Err(AppError::AccountNotAuthenticated),
        other => Err(AppError::Api {
            message: format!(
                "{what}: {}",
                v.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            ),
            error_code: other.map(|n| n as i32),
        }),
    }
}

/// Classify a login answer. Which statuses become [`AppError::LoginRefused`]
/// decides whether a stored password is forgotten, so this is a pure function
/// with table tests: only a 4xx other than 429 in Govee's own `status`.
pub fn parse_login(v: &Value) -> Result<LoginOutcome, AppError> {
    match v.get("status").and_then(Value::as_i64) {
        Some(200) => {
            let client = v.get("client").cloned().unwrap_or(Value::Null);
            let token = client
                .get("token")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::Api {
                    message: "login succeeded but no token in response".into(),
                    error_code: None,
                })?
                .to_string();
            let account_id = client
                .get("accountId")
                .map(|a| a.to_string().trim_matches('"').to_string())
                .unwrap_or_default();
            Ok(LoginOutcome::Token { token, account_id })
        }
        Some(454) => Ok(LoginOutcome::NeedsCode),
        Some(455) => Err(AppError::Api {
            message: "verification code wrong or expired".into(),
            error_code: Some(455),
        }),
        other => {
            let message = format!(
                "login failed: {}",
                v.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            );
            match other {
                Some(n @ 400..=499) if n != 429 => Err(AppError::LoginRefused {
                    message,
                    status: n as i32,
                }),
                other => Err(AppError::Api {
                    message,
                    error_code: other.map(|n| n as i32),
                }),
            }
        }
    }
}

#[cfg(test)]
mod login_parse_tests {
    use super::*;

    fn kind(v: Value) -> String {
        match parse_login(&v) {
            Ok(LoginOutcome::Token { token, account_id }) => format!("token:{token}:{account_id}"),
            Ok(LoginOutcome::NeedsCode) => "needs_code".into(),
            Err(AppError::LoginRefused { status, .. }) => format!("refused:{status}"),
            Err(AppError::Api { error_code, .. }) => format!("api:{error_code:?}"),
            Err(e) => format!("other:{e}"),
        }
    }

    #[test]
    fn only_a_4xx_other_than_429_is_a_refusal() {
        let ok = json!({"status": 200, "client": {"token": "t", "accountId": 7}});
        assert_eq!(kind(ok), "token:t:7");
        assert_eq!(kind(json!({"status": 200, "client": {}})), "api:None");
        assert_eq!(kind(json!({"status": 454})), "needs_code");
        assert_eq!(kind(json!({"status": 455})), "api:Some(455)");
        assert_eq!(kind(json!({"status": 400, "message": "x"})), "refused:400");
        assert_eq!(kind(json!({"status": 401})), "refused:401");
        assert_eq!(kind(json!({"status": 429})), "api:Some(429)");
        assert_eq!(kind(json!({"status": 500})), "api:Some(500)");
        assert_eq!(kind(json!({"message": "no status"})), "api:None");
    }

    #[test]
    fn a_refusal_exits_like_any_upstream_answer() {
        let e: pk_cli_core::CliError = AppError::LoginRefused {
            message: "login failed: x".into(),
            status: 400,
        }
        .into();
        assert!(matches!(e, pk_cli_core::CliError::Upstream(m) if m.contains("400")));
    }
}

/// The legacy request envelope the app's room calls carry.
fn envelope() -> Value {
    json!({"transaction": now_ms().to_string(), "key": "", "view": 0})
}

impl GoveeApp {
    /// Create a room; returns its id. (`POST /bff-app/v1/devices/groups`)
    pub async fn create_room(&self, token: &str, name: &str) -> Result<i64, AppError> {
        let mut body = envelope();
        body["groupName"] = json!(name);
        let v = self
            .post("/bff-app/v1/devices/groups", body, Some(token))
            .await?;
        status_ok(&v, "create room")?;
        v.pointer("/data/groupId")
            .and_then(Value::as_i64)
            .ok_or_else(|| AppError::Api {
                message: "create room succeeded but returned no groupId".into(),
                error_code: None,
            })
    }

    /// Set a room's name and its complete membership: what the app's "Edit
    /// the Room" screen sends. (`PUT /bff-app/v1/group/edit`)
    pub async fn edit_room(
        &self,
        token: &str,
        group_id: i64,
        name: &str,
        members: &[(String, String)],
    ) -> Result<(), AppError> {
        let mut body = envelope();
        body["transaction"] = json!("");
        body["groupId"] = json!(group_id);
        body["groupName"] = json!(name);
        body["devices"] = json!(members
            .iter()
            .map(|(device, sku)| json!({"device": device, "sku": sku}))
            .collect::<Vec<_>>());
        let v = self
            .request(
                reqwest::Method::PUT,
                "/bff-app/v1/group/edit",
                body,
                Some(token),
            )
            .await?;
        status_ok(&v, "edit room")
    }

    /// Delete rooms, keeping the others in `keep` order: the app's "Room
    /// Management" call. (`PUT /bff-app/v1/devices/groups/manage`)
    pub async fn manage_rooms(
        &self,
        token: &str,
        keep: &[i64],
        delete: &[i64],
    ) -> Result<(), AppError> {
        let mut body = envelope();
        body["groupIds"] = json!(keep);
        body["deleteGroupIds"] = json!(delete);
        let v = self
            .request(
                reqwest::Method::PUT,
                "/bff-app/v1/devices/groups/manage",
                body,
                Some(token),
            )
            .await?;
        status_ok(&v, "manage rooms")
    }
}

/// How a device can be reached. `Wifi` devices are cloud-reachable (and so
/// visible to the Platform API and Google Home); `Bluetooth` devices are
/// controllable only from a phone next to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Connectivity {
    Wifi,
    Bluetooth,
}

/// One row of the app's device list, reduced to what the CLI needs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AppDevice {
    pub sku: String,
    pub device: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// The app's group id behind `room`; membership is keyed by this, never
    /// by the display name (two rooms may share one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<i64>,
    pub connectivity: Connectivity,
}

/// A device row as `devices list` prints it: the Platform view joined with
/// the app view, plus the app's Bluetooth-only devices.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceRow {
    pub name: String,
    pub device: String,
    pub sku: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub category: String,
    pub connectivity: Connectivity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
}

/// A Platform-listed device, as much of it as the merge needs.
#[derive(Debug, Clone)]
pub struct PlatformDevice {
    pub device: String,
    pub sku: String,
    pub name: String,
    pub kind: String,
    pub category: String,
}

/// Join the Platform list with the app view. Platform devices are Wi-Fi by
/// definition (the Platform API only lists cloud devices) and gain their
/// room from the app; app devices the Platform never listed are appended
/// with the connectivity the app reports (Bluetooth-only in practice; a
/// Wi-Fi device missing from the Platform list is Platform-side lag and is
/// shown rather than dropped). With no app view, rows come out room-less.
pub fn merge_app_view(platform: &[PlatformDevice], app: Option<&[AppDevice]>) -> Vec<DeviceRow> {
    let mut rows: Vec<DeviceRow> = platform
        .iter()
        .map(|p| DeviceRow {
            name: p.name.clone(),
            device: p.device.clone(),
            sku: p.sku.clone(),
            kind: p.kind.clone(),
            category: p.category.clone(),
            connectivity: Connectivity::Wifi,
            room: app.and_then(|a| {
                a.iter()
                    .find(|x| x.device == p.device)
                    .and_then(|x| x.room.clone())
            }),
        })
        .collect();
    if let Some(app) = app {
        for a in app.iter() {
            if !platform.iter().any(|p| p.device == a.device) {
                rows.push(DeviceRow {
                    name: a.name.clone(),
                    device: a.device.clone(),
                    sku: a.sku.clone(),
                    kind: match a.connectivity {
                        Connectivity::Bluetooth => "bluetooth-only".into(),
                        Connectivity::Wifi => "app-only".into(),
                    },
                    category: "app-only".into(),
                    connectivity: a.connectivity,
                    room: a.room.clone(),
                });
            }
        }
    }
    rows
}

/// Parse the app device list into rows, resolving groups to room names and
/// deciding connectivity from the device's Wi-Fi settings.
pub fn app_devices(list: &Value) -> Vec<AppDevice> {
    let groups: Vec<(i64, String)> = list
        .get("groups")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|g| {
                    Some((
                        g.get("groupId")?.as_i64()?,
                        g.get("groupName")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    list.get("devices")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|d| {
                    let settings = d
                        .pointer("/deviceExt/deviceSettings")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or(Value::Null);
                    let wifi = settings
                        .get("wifiName")
                        .and_then(Value::as_str)
                        .is_some_and(|w| !w.is_empty())
                        || settings.get("wifiSoftVersion").is_some();
                    let gid = d.get("groupId").and_then(Value::as_i64);
                    let room = gid.and_then(|gid| {
                        groups
                            .iter()
                            .find(|(id, _)| *id == gid)
                            .map(|(_, n)| n.clone())
                    });
                    Some(AppDevice {
                        sku: d.get("sku")?.as_str()?.to_string(),
                        device: d.get("device")?.as_str()?.to_string(),
                        name: d
                            .get("deviceName")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        room: room.clone(),
                        room_id: gid.filter(|_| room.is_some()),
                        connectivity: if wifi {
                            Connectivity::Wifi
                        } else {
                            Connectivity::Bluetooth
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod redirect_tests {
    use super::*;
    use crate::api::redirect_stub::{redirect_to_another_host, runtime};

    /// A 307 re-sends the body, and `login`'s holds the password. reqwest strips `Authorization`
    /// across hosts but never a body.
    #[test]
    fn a_login_body_does_not_follow_a_redirect_to_another_host() {
        let (first, elsewhere) = redirect_to_another_host();
        let app = GoveeApp::new("dummy-client".into(), false).unwrap();
        let sent = runtime().block_on(async {
            app.client
                .post(&first)
                .json(&json!({"email": "someone@example.com", "password": "dummy"}))
                .send()
                .await
        });
        assert!(sent.is_err());
        assert!(elsewhere.lock().unwrap().is_empty());
    }
}
