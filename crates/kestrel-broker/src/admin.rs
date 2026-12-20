//! Runs the `$CONTROL/kestrel/v1/…` commands (ADR-071, ADR-080). The wire
//! types are in [`crate::control`].
//!
//! ```text
//!   connection: ACL `write` check ──► Admin::check (who, which topic, reply topic)
//!                                        │ PUBACK
//!                                        ▼
//!                                     Admin::run ──► router   (clients, sessions)
//!                                        │       └─► AdminBackend (users, ACL, reload)
//!                                        ▼
//!                             reply JSON, to this connection only
//! ```
//!
//! What the broker library can't do itself (it doesn't know the config file)
//! is behind [`AdminBackend`], implemented by `kestrel broker`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use kestrel_codec::ReasonCode;
use kestrel_core::{AuthMethod, Principal, RouterHandle};
use kestrel_session::{ControlFuture, ControlHandler, ControlRequest, for_log};
use secrecy::SecretSlice;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::{debug, info};

use crate::authn::BrokerAuthenticator;
use crate::control::{
    AclDocument, CONTROL_PREFIX, ClientInfo, ClientRef, DEFAULT_PAGE, ErrorCode, Listing, MAX_PAGE,
    Page, Reply, ReplyError, SessionInfo, UserInfo, UserPassword, UserRef, command, reply_topic,
};
use crate::password::validate_username;
use crate::stats::StatsSource;

/// Longest password accepted over `$CONTROL`, in bytes.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// How long a new password may wait for its turn to be hashed.
const HASH_TIMEOUT: Duration = Duration::from_secs(10);

/// A failed command: the code and one sentence, both sent to the admin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminError {
    /// Machine-readable reason.
    pub code: ErrorCode,
    /// For the operator. Never holds a secret.
    pub message: String,
}

impl AdminError {
    /// An error with this code and message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn bad(message: impl Into<String>) -> AdminError {
    AdminError::new(ErrorCode::BadRequest, message)
}

fn internal(message: impl Into<String>) -> AdminError {
    AdminError::new(ErrorCode::Internal, message)
}

/// The parts of the admin commands that belong to the program running the
/// broker: the password file, the ACL and reloading.
///
/// The methods read and write files, so they are plain blocking functions;
/// [`Admin`] calls them on tokio's blocking threads.
pub trait AdminBackend: fmt::Debug + Send + Sync + 'static {
    /// Users of the password file with their ACL roles, sorted by name.
    fn users(&self) -> Vec<UserInfo>;
    /// Adds a user with this Argon2id hash; `Conflict` if it exists.
    fn add_user(&self, username: &str, phc: String) -> Result<(), AdminError>;
    /// Replaces a user's hash; `NotFound` if there is no such user.
    fn set_password(&self, username: &str, phc: String) -> Result<(), AdminError>;
    /// Removes a user; `NotFound` if there is no such user.
    fn delete_user(&self, username: &str) -> Result<(), AdminError>;
    /// The ACL in force.
    fn acl(&self) -> AclDocument;
    /// Replaces the ACL, refusing one that would take `requester`'s right to
    /// set it back.
    fn set_acl(&self, acl: AclDocument, requester: &Principal) -> Result<(), AdminError>;
    /// The same as SIGHUP.
    fn reload(&self) -> Result<(), AdminError>;
}

/// What the broker needs to run admin commands.
#[derive(Debug, Clone)]
pub struct AdminConfig {
    /// Users, ACL, reload.
    pub backend: Arc<dyn AdminBackend>,
    /// The broker's authenticator: hashes new passwords, knows the users.
    pub authenticator: Arc<BrokerAuthenticator>,
}

/// The [`ControlHandler`] of a running broker.
#[derive(Debug)]
pub(crate) struct Admin {
    pub(crate) config: AdminConfig,
    pub(crate) router: RouterHandle,
    pub(crate) stats: Arc<StatsSource>,
}

/// What a command returns.
enum Outcome {
    /// `{"ok":true}`.
    Done,
    /// `{"ok":true,"data":…}`.
    Data(Value),
    /// A page of a list: each item with its name, and whether more follow.
    List(Vec<(String, Value)>, bool),
}

/// Parses a command's parameters; an empty payload means `{}`.
///
/// serde's own message is dropped on purpose: it can quote the input, and
/// the input can be a password.
fn params<T: DeserializeOwned>(payload: &[u8]) -> Result<T, AdminError> {
    let payload = if payload.is_empty() { b"{}" } else { payload };
    serde_json::from_slice(payload).map_err(|err| {
        bad(format!(
            "the payload is not the JSON this command expects (line {}, column {})",
            err.line(),
            err.column()
        ))
    })
}

fn value<T: Serialize>(data: &T) -> Result<Value, AdminError> {
    serde_json::to_value(data).map_err(|_| internal("could not encode the reply"))
}

/// The page asked for: `(after, limit)`.
fn page(payload: &[u8]) -> Result<(Option<String>, usize), AdminError> {
    let page: Page = params(payload)?;
    let limit = page.limit.unwrap_or(DEFAULT_PAGE);
    if limit == 0 {
        return Err(bad("limit must be at least 1"));
    }
    let limit = usize::try_from(limit.min(MAX_PAGE)).unwrap_or(1);
    Ok((page.after, limit))
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl Admin {
    /// Runs a command that changes nothing.
    async fn read(&self, command: &str, payload: &[u8]) -> Result<Outcome, AdminError> {
        match command {
            command::CLIENTS_LIST => {
                let (after, limit) = page(payload)?;
                let list = self
                    .router
                    .list_clients(after, limit)
                    .await
                    .map_err(|_| internal("the broker is shutting down"))?;
                let items = list
                    .items
                    .into_iter()
                    .map(|c| {
                        let info = ClientInfo {
                            client_id: c.client_id.to_string(),
                            username: c.username.map(|u| u.to_string()),
                            peer: c.peer.map(|p| p.to_string()).unwrap_or_default(),
                            connected_secs: c.connected_for.as_secs(),
                            subscriptions: to_u32(c.subscriptions),
                        };
                        Ok((info.client_id.clone(), value(&info)?))
                    })
                    .collect::<Result<_, AdminError>>()?;
                Ok(Outcome::List(items, list.more))
            }
            command::SESSIONS_LIST => {
                let (after, limit) = page(payload)?;
                let list = self
                    .router
                    .list_sessions(after, limit)
                    .await
                    .map_err(|_| internal("the broker is shutting down"))?;
                let items = list
                    .items
                    .into_iter()
                    .map(|s| {
                        let info = SessionInfo {
                            client_id: s.client_id.to_string(),
                            username: s.username.map(|u| u.to_string()),
                            connected: s.connected,
                            expiry_secs: s.expiry_secs,
                            queued_messages: u64::try_from(s.queued).unwrap_or(u64::MAX),
                            subscriptions: to_u32(s.subscriptions),
                        };
                        Ok((info.client_id.clone(), value(&info)?))
                    })
                    .collect::<Result<_, AdminError>>()?;
                Ok(Outcome::List(items, list.more))
            }
            command::USERS_LIST => {
                let (after, limit) = page(payload)?;
                let backend = Arc::clone(&self.config.backend);
                let users = blocking(move || Ok(backend.users())).await?;
                let mut rest = users
                    .into_iter()
                    .filter(|u| after.as_ref().is_none_or(|after| u.username > *after));
                let items = rest
                    .by_ref()
                    .take(limit)
                    .map(|u| Ok((u.username.clone(), value(&u)?)))
                    .collect::<Result<_, AdminError>>()?;
                Ok(Outcome::List(items, rest.next().is_some()))
            }
            command::ACL_GET => {
                let backend = Arc::clone(&self.config.backend);
                let acl = blocking(move || Ok(backend.acl())).await?;
                Ok(Outcome::Data(value(&acl)?))
            }
            command::STATS => Ok(Outcome::Data(value(&self.stats.snapshot())?)),
            _ => Err(AdminError::new(
                ErrorCode::UnknownCommand,
                "no such command",
            )),
        }
    }

    /// Runs a command that changes something; also returns what it was
    /// about, for the audit line.
    async fn change(
        &self,
        command: &str,
        request: &ControlRequest,
    ) -> (String, Result<Outcome, AdminError>) {
        let payload = &request.payload;
        let mut target = String::new();
        let result = async {
            let backend = Arc::clone(&self.config.backend);
            match command {
                command::CLIENTS_KICK => {
                    let client: ClientRef = params(payload)?;
                    target.clone_from(&client.client_id);
                    match self.router.kick(client.client_id).await {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(not_found("no client with this id is connected")),
                        Err(_) => Err(internal("the broker is shutting down")),
                    }
                }
                command::SESSIONS_DELETE => {
                    let client: ClientRef = params(payload)?;
                    target.clone_from(&client.client_id);
                    match self.router.delete_session(client.client_id).await {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(not_found("no session with this client id")),
                        Err(_) => Err(internal("the broker is shutting down")),
                    }
                }
                command::USERS_ADD | command::USERS_SET_PASSWORD => {
                    let user: UserPassword = params(payload)?;
                    target.clone_from(&user.username);
                    let add = command == command::USERS_ADD;
                    let phc = self.hash(&user, add).await?;
                    let name = user.username;
                    let who = name.clone();
                    blocking(move || {
                        if add {
                            backend.add_user(&name, phc)
                        } else {
                            backend.set_password(&name, phc)
                        }
                    })
                    .await?;
                    // A new password ends the sessions logged in with the
                    // old one (the stored sessions stay for the next login).
                    if !add {
                        self.kick_user(who, false).await?;
                    }
                    Ok(())
                }
                command::USERS_DELETE => {
                    let user: UserRef = params(payload)?;
                    target.clone_from(&user.username);
                    // This also means the last admin can't be removed: the
                    // one asking stays.
                    if request.principal.method == AuthMethod::Password
                        && request.principal.username.as_deref() == Some(user.username.as_str())
                    {
                        return Err(AdminError::new(
                            ErrorCode::Conflict,
                            "you can't delete the user you are logged in as",
                        ));
                    }
                    let name = user.username.clone();
                    blocking(move || backend.delete_user(&user.username)).await?;
                    // Their connections and stored sessions end too: a user
                    // created later with this name must not inherit them
                    // (ADR-083).
                    self.kick_user(name, true).await
                }
                command::ACL_SET => {
                    let acl: AclDocument = params(payload)?;
                    let requester = request.principal.clone();
                    blocking(move || backend.set_acl(acl, &requester)).await
                }
                command::RELOAD => blocking(move || backend.reload()).await,
                _ => Err(AdminError::new(
                    ErrorCode::UnknownCommand,
                    "no such command",
                )),
            }
        }
        .await;
        (target, result.map(|()| Outcome::Done))
    }

    /// Disconnects the live connections of a password user, after the file
    /// changed (see `RouterState::kick_user`).
    async fn kick_user(&self, username: String, forget_sessions: bool) -> Result<(), AdminError> {
        self.router
            .kick_user(username, forget_sessions)
            .await
            .map(|_| ())
            .map_err(|_| internal("the broker is shutting down"))
    }

    /// Checks a new password and hashes it.
    async fn hash(&self, user: &UserPassword, adding: bool) -> Result<String, AdminError> {
        validate_username(&user.username).map_err(bad)?;
        if user.password.is_empty() || user.password.len() > MAX_PASSWORD_BYTES {
            return Err(bad("the password must be 1 to 1024 bytes"));
        }
        // Checked again under the file lock; here it saves a useless hash.
        let exists = self.config.authenticator.has_user(&user.username);
        if adding && exists {
            return Err(AdminError::new(ErrorCode::Conflict, "the user exists"));
        }
        if !adding && !exists {
            return Err(not_found("no such user"));
        }
        // `SecretSlice` wipes this copy of the password when dropped.
        let password = SecretSlice::from(user.password.as_bytes().to_vec());
        tokio::time::timeout(
            HASH_TIMEOUT,
            self.config.authenticator.hash_new_password(password),
        )
        .await
        .ok()
        .flatten()
        .ok_or_else(|| internal("could not hash the password (broker busy?)"))
    }

    async fn run_command(&self, request: ControlRequest) -> Vec<u8> {
        let command = request
            .topic
            .strip_prefix(CONTROL_PREFIX)
            .unwrap_or_default();
        let changes = matches!(
            command,
            command::CLIENTS_KICK
                | command::SESSIONS_DELETE
                | command::USERS_ADD
                | command::USERS_SET_PASSWORD
                | command::USERS_DELETE
                | command::ACL_SET
                | command::RELOAD
        );
        let result = if changes {
            let (target, result) = self.change(command, &request).await;
            // The audit line: who, what, on whom, and how it went. `?` (Debug)
            // escapes the client-chosen strings.
            let by = &request.principal;
            match &result {
                Ok(_) => info!(?by, command, target = ?for_log(&target), "admin change"),
                Err(err) => info!(
                    ?by,
                    command,
                    target = ?for_log(&target),
                    code = ?err.code,
                    "admin change refused or failed"
                ),
            }
            result
        } else {
            debug!(by = ?request.principal, command = ?for_log(command), "admin request");
            self.read(command, &request.payload).await
        };
        encode(result, request.max_reply_bytes)
    }
}

fn not_found(message: &str) -> AdminError {
    AdminError::new(ErrorCode::NotFound, message)
}

/// Runs a backend call on a blocking thread.
async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, AdminError> + Send + 'static,
) -> Result<T, AdminError> {
    tokio::task::spawn_blocking(call)
        .await
        .unwrap_or_else(|_| Err(internal("the command failed; see the broker log")))
}

/// The reply payload. A list page that doesn't fit `max` bytes is halved
/// until it does (`next` then points at the rest).
fn encode(result: Result<Outcome, AdminError>, max: usize) -> Vec<u8> {
    let json = |ok, data: Option<Value>, error| {
        serde_json::to_vec(&Reply { ok, data, error }).unwrap_or_default()
    };
    let failure = |err: AdminError| {
        json(
            false,
            None,
            Some(ReplyError {
                code: err.code,
                message: err.message,
            }),
        )
    };
    let too_large = || {
        failure(internal(
            "the reply is larger than your Maximum Packet Size",
        ))
    };
    let reply = match result {
        Err(err) => return failure(err),
        Ok(Outcome::Done) => json(true, None, None),
        Ok(Outcome::Data(data)) => json(true, Some(data), None),
        Ok(Outcome::List(items, more)) => {
            let mut count = items.len();
            loop {
                let shown = items.get(..count).unwrap_or_default();
                let next = (more || count < items.len())
                    .then(|| shown.last().map(|(name, _)| name.clone()))
                    .flatten();
                let listing = Listing {
                    items: shown.iter().map(|(_, item)| item.clone()).collect(),
                    next,
                };
                let reply = json(true, serde_json::to_value(listing).ok(), None);
                if reply.len() <= max || count <= 1 {
                    break reply;
                }
                count /= 2;
            }
        }
    };
    if reply.len() <= max {
        reply
    } else {
        too_large()
    }
}

impl ControlHandler for Admin {
    fn check(
        &self,
        principal: &Principal,
        topic: &str,
        response_topic: Option<&str>,
    ) -> Result<(), ReasonCode> {
        if !topic.starts_with(CONTROL_PREFIX) {
            return Err(ReasonCode::TopicNameInvalid);
        }
        // Never anonymous, whatever the rules say; and a user deleted from
        // the password file loses admin rights even while still connected.
        let allowed = match principal.username.as_deref() {
            None => false,
            Some(user) => {
                principal.method != AuthMethod::Password || self.config.authenticator.has_user(user)
            }
        };
        if !allowed {
            return Err(ReasonCode::NotAuthorized);
        }
        // The answer goes to this connection, so it may only be asked for on
        // its own reply topic.
        if response_topic != Some(reply_topic(&principal.client_id).as_str()) {
            return Err(ReasonCode::ImplementationSpecificError);
        }
        Ok(())
    }

    fn run(&self, request: ControlRequest) -> ControlFuture<'_> {
        Box::pin(self.run_command(request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_page_is_cut_to_fit_and_points_at_the_rest() {
        let items = |n: usize| {
            (0..n)
                .map(|i| (format!("c{i:02}"), Value::from("x".repeat(50))))
                .collect::<Vec<_>>()
        };
        let reply = encode(Ok(Outcome::List(items(16), false)), 300);
        assert!(reply.len() <= 300, "{}", reply.len());
        let parsed: Reply<Listing<String>> = serde_json::from_slice(&reply).unwrap_or(Reply {
            ok: false,
            data: None,
            error: None,
        });
        let listing = parsed.data.unwrap_or(Listing {
            items: Vec::new(),
            next: None,
        });
        assert_eq!(listing.items.len(), 4);
        assert_eq!(listing.next.as_deref(), Some("c03"));
        // Not even one item fits: an error, itself small.
        let reply = encode(Ok(Outcome::List(items(1), false)), 10);
        assert!(String::from_utf8_lossy(&reply).contains("\"internal\""));
    }

    #[test]
    fn parse_errors_never_quote_the_payload() {
        let err = params::<UserPassword>(br#"{"username":"u","password":12345678}"#);
        assert!(!format!("{err:?}").contains("12345678"), "{err:?}");
        assert!(params::<Page>(b"").is_ok());
        assert_eq!(
            page(br#"{"limit":0}"#).map_err(|e| e.code),
            Err(ErrorCode::BadRequest)
        );
        assert_eq!(page(br#"{"limit":100000}"#), Ok((None, 500)));
    }
}
