//! `kestrel broker`'s side of the admin commands (ADR-080), and the one
//! reload path: SIGHUP and `$CONTROL/…/reload` both end up in
//! [`Backend::reload`].
//!
//! Everything here reads or writes files, so it is blocking code; callers run
//! it on tokio's blocking threads. One `Mutex` around the live state makes
//! changes happen one at a time (two admins adding users at once can't lose
//! one). A `std` mutex is right here: it is never held across an `.await`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use kestrel_broker::control::{AclDocument, CONTROL_PREFIX, ErrorCode, UserInfo, command};
use kestrel_broker::password::PasswordFile;
use kestrel_broker::{AdminBackend, AdminError, files};
use kestrel_core::acl::{Acl, AclRules};
use kestrel_core::{Action, Principal};
use tracing::{error, info, warn};

use crate::config::{ConfigError, SecuritySettings, Settings, acl_document, acl_from_document};
use crate::dev_credentials;
use crate::security::{self, Mode, Prepared, Security, SetupError};

/// Reads the config file again, with the same command-line flags.
pub type LoadSettings = Box<dyn Fn() -> Result<Settings, ConfigError> + Send + Sync>;

/// What is in force now, apart from the objects in [`Security`].
#[derive(Debug)]
struct Live {
    password_file: Option<PathBuf>,
    acl_file: Option<PathBuf>,
    /// The ACL rules, the development `admin` grant included.
    rules: AclRules,
    /// The development password file is in use (its `admin` gets the role).
    dev_admin: bool,
}

impl Live {
    fn of(settings: &Settings, prepared: &Prepared) -> Self {
        Self {
            password_file: prepared.password_file.clone(),
            acl_file: settings.security.acl_file.clone(),
            rules: prepared.rules.clone(),
            dev_admin: prepared.dev_admin(),
        }
    }
}

/// The running broker's security objects plus how to change them.
pub struct Backend {
    security: Security,
    load: LoadSettings,
    /// The `[auth]` settings the broker started with: changing them needs a
    /// restart, which a reload says out loud.
    started: SecuritySettings,
    live: Mutex<Live>,
}

// Hand-written: a boxed closure has no `Debug`.
impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend").finish_non_exhaustive()
    }
}

/// The `[auth]` (and related) keys that differ and only apply after a restart.
fn restart_needed(old: &SecuritySettings, new: &SecuritySettings) -> Vec<&'static str> {
    [
        (
            "auth.allow_insecure_anonymous",
            old.allow_insecure_anonymous != new.allow_insecure_anonymous,
        ),
        (
            "auth.max_concurrent_hashes",
            old.max_concurrent_hashes != new.max_concurrent_hashes,
        ),
        (
            "auth.failure_backoff",
            old.failure_backoff != new.failure_backoff,
        ),
        (
            "auth.failure_backoff_max",
            old.failure_backoff_max != new.failure_backoff_max,
        ),
        (
            "tls.require_identity_matches_client_id",
            old.require_identity_matches_client_id != new.require_identity_matches_client_id,
        ),
    ]
    .into_iter()
    .filter_map(|(key, changed)| changed.then_some(key))
    .collect()
}

/// A failed write: "you can't here" for a read-only place, else "it broke".
/// The details (paths) go to the log only.
fn write_error(path: &Path, err: &std::io::Error) -> AdminError {
    use std::io::ErrorKind;
    error!(path = %path.display(), %err, "admin: could not write the file");
    match err.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => AdminError::new(
            ErrorCode::ReadOnly,
            "the broker may not write this file (see the broker log)",
        ),
        _ => AdminError::new(ErrorCode::Internal, "could not write the file"),
    }
}

impl Backend {
    /// `prepared` is the material `security` was started with.
    pub fn new(
        security: Security,
        load: LoadSettings,
        settings: &Settings,
        live: &Prepared,
    ) -> Self {
        Self {
            security,
            load,
            started: settings.security.clone(),
            live: Mutex::new(Live::of(settings, live)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Live> {
        // Poisoned = a panic while holding it; the state is replaced whole,
        // so it is still consistent.
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// SIGHUP: certificates, CRLs, password file and ACL (ADR-067). On any
    /// error nothing changes.
    pub fn reload_from_disk(&self) -> Result<(), SetupError> {
        let mut live = self.lock();
        let settings = (self.load)().map_err(|e| SetupError::Config(e.to_string()))?;
        let prepared =
            security::prepare(&settings, &|name| std::env::var(name).ok(), Mode::Create)?;
        let next = Live::of(&settings, &prepared);
        let (users, roles) = (prepared.passwords.len(), prepared.rules.roles.len());
        self.security.reload(prepared)?;
        *live = next;
        let restart = restart_needed(&self.started, &settings.security);
        if !restart.is_empty() {
            warn!(
                settings = %restart.join(", "),
                "these settings changed but only apply after a restart"
            );
        }
        info!(
            password_users = users,
            acl_roles = roles,
            "reload done (listener, limits, budget, [auth], [sys] and [metrics] changes need a restart)"
        );
        Ok(())
    }

    /// Reads the password file, lets `change` edit it, writes it atomically
    /// and puts it in force.
    fn edit_users(
        &self,
        change: impl FnOnce(&mut PasswordFile) -> Result<(), AdminError>,
    ) -> Result<(), AdminError> {
        let live = self.lock();
        let Some(path) = &live.password_file else {
            return Err(AdminError::new(
                ErrorCode::ReadOnly,
                "the broker has no password file (auth.password_file)",
            ));
        };
        // From disk, so edits made with `kestrel admin passwd` aren't undone.
        let mut entries = PasswordFile::load(path).map_err(|err| {
            error!(%err, "admin: could not read the password file");
            AdminError::new(ErrorCode::Internal, "could not read the password file")
        })?;
        change(&mut entries)?;
        files::replace(path, entries.render().as_bytes()).map_err(|e| write_error(path, &e))?;
        self.security.authenticator.reload_passwords(entries);
        Ok(())
    }
}

fn exists() -> AdminError {
    AdminError::new(ErrorCode::Conflict, "the user exists")
}

fn no_user() -> AdminError {
    AdminError::new(ErrorCode::NotFound, "no such user")
}

impl AdminBackend for Backend {
    fn users(&self) -> Vec<UserInfo> {
        let live = self.lock();
        let mut users: Vec<UserInfo> = self
            .security
            .authenticator
            .usernames()
            .into_iter()
            .map(|username| {
                let roles = live
                    .rules
                    .users
                    .iter()
                    .find(|u| u.username == username)
                    .map(|u| u.roles.clone())
                    .unwrap_or_default();
                UserInfo { username, roles }
            })
            .collect();
        users.sort_by(|a, b| a.username.cmp(&b.username));
        users
    }

    fn add_user(&self, username: &str, phc: String) -> Result<(), AdminError> {
        self.edit_users(|file| {
            if file.get(username).is_some() {
                return Err(exists());
            }
            file.insert(username.to_owned(), phc);
            Ok(())
        })
    }

    fn set_password(&self, username: &str, phc: String) -> Result<(), AdminError> {
        self.edit_users(|file| {
            if file.get(username).is_none() {
                return Err(no_user());
            }
            file.insert(username.to_owned(), phc);
            Ok(())
        })?;
        if self.lock().dev_admin && username == dev_credentials::ADMIN_USER {
            warn!(
                "the development admin's password changed: the `{}` file in the state directory \
                 no longer matches it, so `kestrel pub` / `sub` need -u and -P now",
                dev_credentials::ADMIN_PASSWORD
            );
        }
        Ok(())
    }

    fn delete_user(&self, username: &str) -> Result<(), AdminError> {
        self.edit_users(|file| {
            if file.remove(username) {
                Ok(())
            } else {
                Err(no_user())
            }
        })
    }

    fn acl(&self) -> AclDocument {
        acl_document(&self.lock().rules)
    }

    fn set_acl(&self, document: AclDocument, requester: &Principal) -> Result<(), AdminError> {
        let bad = |message: String| AdminError::new(ErrorCode::BadRequest, message);
        let mut live = self.lock();
        let Some(path) = live.acl_file.clone() else {
            return Err(AdminError::new(
                ErrorCode::ReadOnly,
                "the ACL is in the broker's config file; set acl.file to manage it here",
            ));
        };
        // The same checks as reading the file, so what is written loads again.
        let (mut rules, text) = acl_from_document(&document).map_err(bad)?;
        if live.dev_admin {
            security::grant_admin(&mut rules, dev_credentials::ADMIN_USER);
        }
        let acl = Acl::compile(rules.clone()).map_err(|e| bad(e.to_string()))?;
        let again = format!("{CONTROL_PREFIX}{}", command::ACL_SET);
        if !acl.allows(requester, Action::Publish, &again) {
            return Err(AdminError::new(
                ErrorCode::Conflict,
                "this ACL would take away your own right to set the ACL",
            ));
        }
        files::replace(&path, text.as_bytes()).map_err(|e| write_error(&path, &e))?;
        self.security.acl.reload(acl);
        live.rules = rules;
        Ok(())
    }

    fn reload(&self) -> Result<(), AdminError> {
        self.reload_from_disk().map_err(|err| {
            error!(%err, "reload failed; the previous configuration stays in use");
            AdminError::new(
                ErrorCode::Internal,
                "reload failed, nothing changed (see the broker log)",
            )
        })
    }
}
