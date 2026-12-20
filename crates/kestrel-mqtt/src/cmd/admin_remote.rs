//! `kestrel admin clients|sessions|users|acl|reload|stats`: administer a
//! **running** broker over MQTT (`$CONTROL/kestrel/v1/…`, ADR-071; the types
//! are the contract in `kestrel_broker::control`).
//!
//! ```text
//!   kestrel admin clients list                      # who is connected
//!   kestrel admin clients kick sensor-7
//!   kestrel admin users add gateway-2 --password-stdin < pw.txt
//!   kestrel admin acl get > acl.json && kestrel admin acl set acl.json
//! ```
//!
//! One request is: connect (TLS by default, like `pub`), subscribe to our own
//! reply topic, publish the command with that Response Topic, wait for the
//! reply with the same Correlation Data. The user needs the `admin` role; on
//! the broker's own machine the development admin credentials are used
//! automatically (ADR-058).
//!
//! Exit codes as `pub`: 0 done, 1 refused or failed, 2 usage.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow, bail};
use bytes::Bytes;
use kestrel_broker::control::{
    AclDocument, CONTROL_PREFIX, ClientInfo, ClientRef, ErrorCode, Listing, MAX_PAGE, Page, Reply,
    SessionInfo, Stats, UserInfo, UserPassword, UserRef, command, reply_topic,
};
use kestrel_client::{
    AsyncClient, ClientError, ClientOptions, Messages, OutgoingMessage, QoS, ReasonCode,
    Subscription, SubscriptionOptions, TopicFilter, TopicName,
};
use secrecy::ExposeSecret;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::admin::{prompt_password, read_stdin_password};
use super::conn::{self, SecurityArgs, Target, usage};

/// The remote subcommands of `kestrel admin` (flattened next to `passwd`).
#[derive(Debug, clap::Subcommand)]
pub enum RemoteCommand {
    /// Connected clients of a running broker: list, disconnect.
    #[command(subcommand)]
    Clients(ClientsCommand),
    /// Sessions (online and offline): list, delete.
    #[command(subcommand)]
    Sessions(SessionsCommand),
    /// Users of a running broker: list, add, change password, delete.
    #[command(subcommand)]
    Users(UsersCommand),
    /// The access control list: print it, replace it.
    #[command(subcommand)]
    Acl(AclCommand),
    /// Reload passwords, ACL and certificates (like SIGHUP).
    Reload(RemoteArgs),
    /// Show the broker's statistics.
    Stats {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// `kestrel admin clients …`
#[derive(Debug, clap::Subcommand)]
pub enum ClientsCommand {
    /// List the connected clients.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Disconnect a client.
    Kick {
        /// Its client id.
        client_id: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// `kestrel admin sessions …`
#[derive(Debug, clap::Subcommand)]
pub enum SessionsCommand {
    /// List the sessions the broker holds.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Delete a session (its client is disconnected, queued messages dropped).
    Delete {
        /// The session's client id.
        client_id: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// `kestrel admin users …`
#[derive(Debug, clap::Subcommand)]
pub enum UsersCommand {
    /// List the users and their roles.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Add a user (asks for the password).
    Add {
        /// The new user name.
        user: String,
        /// Read the new password from the first line of stdin.
        #[arg(long)]
        password_stdin: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Change a user's password.
    Passwd {
        /// The user name.
        user: String,
        /// Read the new password from the first line of stdin.
        #[arg(long)]
        password_stdin: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Delete a user.
    Delete {
        /// The user name.
        user: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// `kestrel admin acl …`
#[derive(Debug, clap::Subcommand)]
pub enum AclCommand {
    /// Print the ACL in force as JSON.
    Get(RemoteArgs),
    /// Replace the ACL with a JSON file (needs `acl.file` in the broker's
    /// config).
    Set {
        /// The file, in the shape `acl get` prints; `-` reads stdin.
        file: PathBuf,
        #[command(flatten)]
        remote: RemoteArgs,
    },
}

/// Where the broker is and who we are.
#[derive(Debug, clap::Args)]
pub struct RemoteArgs {
    /// Broker host name or IP address.
    #[arg(short = 'H', long, default_value = "localhost")]
    host: String,
    /// Broker port (default 8883, or 1883 with `--no-tls`).
    #[arg(short = 'p', long)]
    port: Option<u16>,
    /// Client identifier (default: a unique `kestrel-admin-…`).
    // (Not named `client_id`: `kick` and `delete` have an argument of that
    // name, and clap keeps one namespace.)
    #[arg(short = 'i', long = "client-id", value_name = "ID")]
    own_id: Option<String>,
    /// Seconds to wait for the broker's reply.
    #[arg(long, default_value_t = 10, value_name = "SECONDS")]
    timeout: u64,
    #[command(flatten)]
    security: SecurityArgs,
}

/// Runs one remote command; the exit code is the process's.
pub fn run(command: RemoteCommand) -> ExitCode {
    conn::run_async("admin", execute(command))
}

#[allow(
    clippy::too_many_lines,
    reason = "one flat match: a few lines per command"
)]
async fn execute(command: RemoteCommand) -> anyhow::Result<()> {
    use ClientsCommand as C;
    use SessionsCommand as S;
    use UsersCommand as U;
    match command {
        RemoteCommand::Clients(C::List { json, remote }) => {
            let mut admin = Admin::connect(&remote).await?;
            let items: Vec<ClientInfo> = admin.list(command::CLIENTS_LIST).await?;
            admin.close().await;
            if json {
                return print_json(&items);
            }
            print_lines(items.iter().map(|c| {
                format!(
                    "{}\tuser={}\tpeer={}\tconnected={}s\tsubscriptions={}",
                    printable(&c.client_id),
                    user_or_anonymous(c.username.as_deref()),
                    printable(&c.peer),
                    c.connected_secs,
                    c.subscriptions
                )
            }))
        }
        RemoteCommand::Clients(C::Kick { client_id, remote }) => {
            let done = format!("disconnected {}", printable(&client_id));
            act(
                &remote,
                command::CLIENTS_KICK,
                &ClientRef { client_id },
                &done,
            )
            .await
        }
        RemoteCommand::Sessions(S::List { json, remote }) => {
            let mut admin = Admin::connect(&remote).await?;
            let items: Vec<SessionInfo> = admin.list(command::SESSIONS_LIST).await?;
            admin.close().await;
            if json {
                return print_json(&items);
            }
            print_lines(items.iter().map(|s| {
                format!(
                    "{}\tuser={}\t{}\texpiry={}s\tqueued={}\tsubscriptions={}",
                    printable(&s.client_id),
                    user_or_anonymous(s.username.as_deref()),
                    if s.connected { "online" } else { "offline" },
                    s.expiry_secs,
                    s.queued_messages,
                    s.subscriptions
                )
            }))
        }
        RemoteCommand::Sessions(S::Delete { client_id, remote }) => {
            let done = format!("deleted the session of {}", printable(&client_id));
            let params = ClientRef { client_id };
            act(&remote, command::SESSIONS_DELETE, &params, &done).await
        }
        RemoteCommand::Users(U::List { json, remote }) => {
            let mut admin = Admin::connect(&remote).await?;
            let items: Vec<UserInfo> = admin.list(command::USERS_LIST).await?;
            admin.close().await;
            if json {
                return print_json(&items);
            }
            print_lines(items.iter().map(|u| {
                format!(
                    "{}\troles={}",
                    printable(&u.username),
                    printable(&u.roles.join(","))
                )
            }))
        }
        RemoteCommand::Users(U::Add {
            user,
            password_stdin,
            remote,
        }) => {
            let done = format!("added {}", printable(&user));
            let params = new_password(user, password_stdin)?;
            act(&remote, command::USERS_ADD, &params, &done).await
        }
        RemoteCommand::Users(U::Passwd {
            user,
            password_stdin,
            remote,
        }) => {
            let mut done = format!("changed the password of {}", printable(&user));
            if user == crate::dev_credentials::ADMIN_USER {
                done.push_str(
                    "\nnote: the development `admin-password` file in the state directory is now \
                     stale, so `kestrel pub/sub/admin` on localhost need -P or \
                     KESTREL_PASSWORD from now on",
                );
            }
            let params = new_password(user, password_stdin)?;
            act(&remote, command::USERS_SET_PASSWORD, &params, &done).await
        }
        RemoteCommand::Users(U::Delete { user, remote }) => {
            let done = format!("deleted {}", printable(&user));
            let params = UserRef { username: user };
            act(&remote, command::USERS_DELETE, &params, &done).await
        }
        RemoteCommand::Acl(AclCommand::Get(remote)) => {
            let acl: AclDocument = query(&remote, command::ACL_GET).await?;
            print_json(&acl)
        }
        RemoteCommand::Acl(AclCommand::Set { file, remote }) => {
            let acl = read_acl(&file)?;
            act(&remote, command::ACL_SET, &acl, "ACL replaced").await
        }
        RemoteCommand::Reload(remote) => {
            act(&remote, command::RELOAD, &NoParams {}, "reloaded").await
        }
        RemoteCommand::Stats { json, remote } => {
            let stats: Stats = query(&remote, command::STATS).await?;
            if json {
                return print_json(&stats);
            }
            let version = format!("version {}", printable(&stats.version));
            let values = stats.values();
            print_lines(
                std::iter::once(version)
                    .chain(values.iter().map(|(name, value)| format!("{name} {value}"))),
            )
        }
    }
}

/// The broker's statistics, for `kestrel bench`: connect with `security`
/// (as `kestrel admin stats` would) and ask once.
#[cfg(feature = "bench")]
pub async fn fetch_stats(
    host: &str,
    port: u16,
    security: &SecurityArgs,
    timeout_secs: u64,
) -> anyhow::Result<Stats> {
    let remote = RemoteArgs {
        host: host.to_owned(),
        port: Some(port),
        own_id: None,
        timeout: timeout_secs,
        security: security.clone(),
    };
    query(&remote, command::STATS).await
}

/// Commands without parameters send `{}`.
#[derive(Serialize)]
struct NoParams {}

/// A command that changes something: run it and confirm on stderr.
async fn act(
    remote: &RemoteArgs,
    command: &str,
    params: &impl Serialize,
    done: &str,
) -> anyhow::Result<()> {
    let mut admin = Admin::connect(remote).await?;
    admin.request(command, params).await?;
    admin.close().await;
    eprintln!("{done}");
    Ok(())
}

/// A command without parameters that returns data.
async fn query<T: DeserializeOwned>(remote: &RemoteArgs, command: &str) -> anyhow::Result<T> {
    let mut admin = Admin::connect(remote).await?;
    let data = admin.request(command, &NoParams {}).await?;
    admin.close().await;
    serde_json::from_value(data).with_context(|| format!("unexpected reply to {command}"))
}

/// A connection with the reply topic subscribed.
struct Admin {
    client: AsyncClient,
    messages: Messages,
    reply_to: TopicName,
    timeout: Duration,
    requests: u32,
}

impl Admin {
    async fn connect(args: &RemoteArgs) -> anyhow::Result<Self> {
        let resolved = args
            .security
            .resolve(&args.host, &|name| std::env::var(name).ok())?;
        let id = args.own_id.clone().unwrap_or_else(unique_client_id);
        // The id becomes a topic level of the reply topic.
        if id.is_empty() || id.contains(['/', '+', '#']) {
            return Err(usage("-i: the client id can't be empty or contain / + #"));
        }
        let mut options = ClientOptions::new(id.clone());
        options.username = resolved.username;
        options.password = resolved.password;
        let port = args.port.unwrap_or_else(|| args.security.default_port());
        let target = Target {
            host: &args.host,
            port,
            expected_ca: resolved.expected_ca.as_deref(),
            other_address: "-H 127.0.0.1",
        };
        let (client, messages) =
            AsyncClient::connect_with((args.host.as_str(), port), &resolved.transport, options)
                .await
                .map_err(|err| conn::explain(err, &target))?;

        let topic = reply_topic(&id);
        let subscription = Subscription {
            filter: TopicFilter::parse(&topic).context("reply topic")?,
            options: SubscriptionOptions {
                max_qos: QoS::AtLeastOnce,
                ..SubscriptionOptions::default()
            },
        };
        // A refusal here is not fatal: the broker sends replies to the
        // requester's connection whether or not its ACL allows the
        // subscription (the PUBACK of the request says if it may ask).
        let _ = client.subscribe(vec![subscription]).await?;
        Ok(Self {
            client,
            messages,
            reply_to: TopicName::parse(&topic).context("reply topic")?,
            timeout: Duration::from_secs(args.timeout),
            requests: 0,
        })
    }

    /// Sends one command and returns the reply's `data` (`null` if none).
    async fn request(&mut self, command: &str, params: &impl Serialize) -> anyhow::Result<Value> {
        self.requests += 1;
        let correlation = Bytes::from(format!("{}-{}", std::process::id(), self.requests));
        let topic =
            TopicName::parse(&format!("{CONTROL_PREFIX}{command}")).context("command topic")?;
        let mut message = OutgoingMessage::new(topic, serde_json::to_vec(params)?);
        message.qos = QoS::AtLeastOnce;
        message.properties.response_topic = Some(self.reply_to.clone());
        message.properties.correlation_data = Some(correlation.clone());

        let exchange = async {
            match self.client.publish(message).await {
                Ok(_) => {}
                Err(ClientError::PublishRefused(ReasonCode::NotAuthorized)) => {
                    bail!("not authorised: {command} needs the admin role");
                }
                Err(ClientError::PublishRefused(
                    ReasonCode::ImplementationSpecificError | ReasonCode::TopicNameInvalid,
                )) => {
                    bail!("the broker rejected the request for {command}: version mismatch?");
                }
                Err(err) => return Err(err.into()),
            }
            loop {
                let reply = self
                    .messages
                    .recv()
                    .await
                    .ok_or_else(|| anyhow!("the broker closed the connection"))?;
                if reply.properties.correlation_data.as_ref() == Some(&correlation) {
                    return Ok(reply.payload);
                }
            }
        };
        let payload = tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| {
                anyhow!(
                    "no reply to {command} within {}s (does this broker support $CONTROL, 0.2.0+?)",
                    self.timeout.as_secs()
                )
            })??;
        let reply: Reply<Value> = serde_json::from_slice(&payload)
            .with_context(|| format!("unexpected reply to {command}"))?;
        if reply.ok {
            return Ok(reply.data.unwrap_or(Value::Null));
        }
        match reply.error {
            Some(error) => Err(anyhow!(
                "{}: {}",
                describe(error.code),
                printable(&error.message)
            )),
            None => Err(anyhow!("{command} failed")),
        }
    }

    /// Every page of a list command, in the broker's order.
    async fn list<T: DeserializeOwned>(&mut self, command: &str) -> anyhow::Result<Vec<T>> {
        let mut items: Vec<T> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = Page {
                limit: Some(MAX_PAGE),
                after: after.clone(),
            };
            let data = self.request(command, &page).await?;
            let listing: Listing<T> = serde_json::from_value(data)
                .with_context(|| format!("unexpected reply to {command}"))?;
            items.extend(listing.items);
            let Some(next) = listing.next else {
                return Ok(items);
            };
            // A `next` that doesn't move forward would loop for ever.
            if after.as_ref().is_some_and(|previous| *previous >= next) {
                bail!("the broker's paging doesn't advance");
            }
            after = Some(next);
        }
    }

    async fn close(self) {
        // The answer is already here; a failed goodbye changes nothing.
        let _ = self.client.disconnect().await;
    }
}

fn unique_client_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("kestrel-admin-{}-{nanos:x}", std::process::id())
}

fn describe(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::UnknownCommand => "unknown command",
        ErrorCode::BadRequest => "bad request",
        ErrorCode::NotFound => "not found",
        ErrorCode::Conflict => "already exists",
        ErrorCode::ReadOnly => "read-only on this broker",
        ErrorCode::Internal => "the broker failed (see its log)",
    }
}

/// The new password of `users add` / `users passwd`, asked before connecting.
fn new_password(username: String, password_stdin: bool) -> anyhow::Result<UserPassword> {
    let password = if password_stdin {
        read_stdin_password()
    } else {
        prompt_password()
    }
    .map_err(|message| anyhow!(message))?;
    if password.expose_secret().is_empty() {
        return Err(usage("empty password"));
    }
    if password.expose_secret().chars().count() < 12 {
        eprintln!("warning: passwords shorter than 12 characters are easy to guess");
    }
    Ok(UserPassword {
        username,
        password: password.expose_secret().to_owned(),
    })
}

fn read_acl(file: &std::path::Path) -> anyhow::Result<AclDocument> {
    let text = if file.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading stdin")?
    } else {
        std::fs::read_to_string(file)
            .map_err(|err| usage(format!("cannot read {}: {err}", file.display())))?
    };
    serde_json::from_str(&text).map_err(|err| usage(format!("{}: {err}", file.display())))
}

fn user_or_anonymous(username: Option<&str>) -> String {
    username.map_or_else(|| "(anonymous)".to_owned(), printable)
}

/// Client ids and user names come from other people: control characters are
/// escaped so they can't drive the operator's terminal.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

fn print_lines(lines: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    for line in lines {
        match writeln!(out, "{line}") {
            // `… | head` closing the pipe is not an error.
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            other => other.context("writing to stdout")?,
        }
    }
    Ok(())
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    print_lines(std::iter::once(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(printable("a\u{1b}[2J\nb"), "a\\u{1b}[2J\\u{a}b");
        assert_eq!(printable("sensor-ü"), "sensor-ü");
    }
}
