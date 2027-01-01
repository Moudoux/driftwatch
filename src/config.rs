use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::jobs::PortRange;

#[derive(Parser, Debug)]
#[command(
    name = "driftwatch",
    version,
    about = "Live Docker logs from every machine, over Tailscale and mutual TLS"
)]
pub struct Cli {
    /// Run as a log agent, as the control server, or as the process that
    /// starts job containers for the agent next to it.
    #[arg(
        long,
        env = "DRIFTWATCH_MODE",
        value_enum,
        default_value = "agent",
        global = true
    )]
    pub mode: Mode,

    /// Directory with the state of the machine's collector (logins, waiting
    /// updates, failed services), mounted read-only. An agent reads it for
    /// its machine, the control server for its local one. Unset: no host
    /// alerts for the machine.
    #[arg(long = "host-state", env = "DRIFTWATCH_HOST_STATE", global = true)]
    pub host_state: Option<PathBuf>,

    #[command(flatten)]
    pub agent: AgentConfig,

    #[command(flatten)]
    pub control: ControlConfig,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Agent,
    Control,
    DockerJobs,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the server (the default).
    Serve,
    /// Control only: print a one-time link that registers a new passkey.
    /// Run it interactively, e.g. `docker exec -it driftwatch driftwatch invite`.
    Invite {
        /// How long the link stays valid.
        #[arg(long, default_value_t = 30)]
        minutes: u32,
    },
    /// Exit 0 if the server port accepts connections (used by the image HEALTHCHECK).
    Healthcheck,
    /// Inside the container next to a job: watches over its mounts. Started by
    /// docker-jobs.
    #[command(hide = true)]
    Keeper {
        #[arg(long)]
        mounts: usize,
        #[arg(long)]
        scratch: usize,
    },
    /// Inside the container of a test of a machine: reads and writes the files
    /// that Driftwatch serves. Started by docker-jobs.
    #[command(hide = true)]
    JobTest,
    /// Print the version.
    Version,
}

#[derive(Args, Debug, Clone)]
pub struct AgentConfig {
    /// Address the agent's mTLS server listens on.
    #[arg(
        long = "listen",
        env = "DRIFTWATCH_LISTEN",
        default_value = "0.0.0.0:7443",
        global = true
    )]
    pub listen: SocketAddr,

    /// CA certificate (PEM, or base64 of PEM) issued by the control server.
    #[arg(
        long = "ca",
        env = "DRIFTWATCH_CA",
        hide_env_values = true,
        global = true
    )]
    pub ca: Option<String>,

    /// This agent's certificate (PEM, or base64 of PEM).
    #[arg(
        long = "cert",
        env = "DRIFTWATCH_CERT",
        hide_env_values = true,
        global = true
    )]
    pub cert: Option<String>,

    /// This agent's private key (PEM, or base64 of PEM).
    #[arg(
        long = "key",
        env = "DRIFTWATCH_KEY",
        hide_env_values = true,
        global = true
    )]
    pub key: Option<String>,

    /// File with this agent's private key, instead of DRIFTWATCH_KEY: keeps
    /// it out of the container's environment, which `docker inspect` shows.
    #[arg(long = "key-file", env = "DRIFTWATCH_KEY_FILE", global = true)]
    pub key_file: Option<PathBuf>,

    /// Docker endpoint: a unix socket path, unix://path, or tcp://host:port
    /// (for example a docker-socket-proxy).
    #[arg(
        long = "docker",
        env = "DRIFTWATCH_DOCKER",
        default_value = "/var/run/docker.sock",
        global = true
    )]
    pub docker: String,

    /// The Unix socket between docker-jobs, which creates it, and the agent.
    /// Unset: the agent can't run jobs.
    #[arg(long = "jobs-docker", env = "DRIFTWATCH_JOBS_DOCKER", global = true)]
    pub jobs_docker: Option<PathBuf>,

    /// The agent's fixed IPv4 address on its own Docker network, where jobs
    /// mount their files from. The same for the agent and docker-jobs.
    #[arg(long = "jobs-address", env = "DRIFTWATCH_JOBS_ADDRESS", global = true)]
    pub jobs_address: Option<Ipv4Addr>,

    /// The agent's ports for these mounts. The same for both.
    #[arg(
        long = "jobs-ports",
        env = "DRIFTWATCH_JOBS_PORTS",
        default_value = "20490-20505",
        global = true
    )]
    pub jobs_ports: PortRange,
}

impl AgentConfig {
    /// The socket, address and ports for jobs, or `None` without a socket.
    pub fn jobs(&self) -> Result<Option<(PathBuf, Ipv4Addr, PortRange)>> {
        let socket = self.jobs_docker.as_ref();
        let Some(socket) = socket.filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(None);
        };
        let address = self.jobs_address.filter(|a| !a.is_unspecified()).context(
            "DRIFTWATCH_JOBS_DOCKER needs DRIFTWATCH_JOBS_ADDRESS, the agent's own fixed address",
        )?;
        Ok(Some((socket.clone(), address, self.jobs_ports)))
    }
}

#[derive(Args, Debug, Clone)]
pub struct ControlConfig {
    /// Address the web UI / API listens on.
    #[arg(
        long = "http-listen",
        env = "DRIFTWATCH_HTTP_LISTEN",
        default_value = "0.0.0.0:8080",
        global = true
    )]
    pub http_listen: SocketAddr,

    /// The URL you open in the browser. Passkeys are bound to its host name.
    #[arg(
        long = "public-url",
        env = "DRIFTWATCH_PUBLIC_URL",
        default_value = "http://localhost:8080",
        global = true
    )]
    pub public_url: String,

    /// Where the SQLite database lives.
    #[arg(
        long = "data-dir",
        env = "DRIFTWATCH_DATA_DIR",
        default_value = "/data",
        global = true
    )]
    pub data_dir: PathBuf,

    /// Also collect logs from this machine's Docker socket.
    #[arg(
        long = "local",
        env = "DRIFTWATCH_LOCAL",
        default_value_t = false,
        global = true
    )]
    pub local: bool,

    /// Display name for the local machine (defaults to the Docker host name).
    #[arg(long = "local-name", env = "DRIFTWATCH_LOCAL_NAME", global = true)]
    pub local_name: Option<String>,

    /// Docker endpoint for local collection.
    #[arg(
        long = "local-docker",
        env = "DRIFTWATCH_LOCAL_DOCKER",
        default_value = "/var/run/docker.sock",
        global = true
    )]
    pub local_docker: String,

    /// DNS server used to resolve agent host names, e.g. 100.100.100.100
    /// for Tailscale MagicDNS. Falls back to the system resolver.
    #[arg(long = "dns", env = "DRIFTWATCH_DNS", global = true)]
    pub dns: Option<std::net::IpAddr>,

    /// Tailnet DNS suffix (e.g. tail1234.ts.net) appended to short agent
    /// names. Derived from DRIFTWATCH_PUBLIC_URL when that is a ts.net name.
    #[arg(long = "tailnet", env = "DRIFTWATCH_TAILNET", global = true)]
    pub tailnet: Option<String>,

    /// Image reference used in generated compose snippets.
    #[arg(
        long = "image",
        env = "DRIFTWATCH_IMAGE",
        default_value = "ghcr.io/moudoux/driftwatch:latest",
        global = true
    )]
    pub image: String,

    /// How often agents are polled for status and container lists, in seconds.
    #[arg(
        long = "poll-interval",
        env = "DRIFTWATCH_POLL_INTERVAL",
        default_value_t = 10,
        global = true
    )]
    pub poll_interval: u64,

    /// Days of each machine's CPU, memory and network usage to keep, sampled
    /// once a minute whether the UI is open or not. 0 turns the history off.
    #[arg(
        long = "usage-history-days",
        env = "DRIFTWATCH_USAGE_HISTORY_DAYS",
        default_value_t = 7,
        value_parser = clap::value_parser!(u32).range(0..=365),
        global = true
    )]
    pub usage_history_days: u32,

    /// Switchboard's address for notifications, such as
    /// http://switchboard:8080: https, or http to loopback or a container
    /// name. The source token is set in Settings. Unset: no notifications.
    #[arg(
        long = "switchboard-url",
        env = "DRIFTWATCH_SWITCHBOARD_URL",
        global = true
    )]
    pub switchboard_url: Option<String>,

    #[command(flatten)]
    pub oidc: OidcConfig,
}

/// Optional OpenID Connect sign-in. Off unless an issuer is set.
#[derive(Args, Debug, Clone)]
pub struct OidcConfig {
    /// OpenID Connect issuer URL, e.g. https://auth.example.lan. Endpoints are
    /// discovered from <issuer>/.well-known/openid-configuration.
    #[arg(long = "oidc-issuer", env = "DRIFTWATCH_OIDC_ISSUER", global = true)]
    pub issuer: Option<String>,

    /// Client ID registered with the provider.
    #[arg(
        long = "oidc-client-id",
        env = "DRIFTWATCH_OIDC_CLIENT_ID",
        global = true
    )]
    pub client_id: Option<String>,

    /// Client secret registered with the provider (confidential client).
    #[arg(
        long = "oidc-client-secret",
        env = "DRIFTWATCH_OIDC_CLIENT_SECRET",
        hide_env_values = true,
        global = true
    )]
    pub client_secret: Option<String>,

    /// File with the client secret, instead of DRIFTWATCH_OIDC_CLIENT_SECRET.
    #[arg(
        long = "oidc-client-secret-file",
        env = "DRIFTWATCH_OIDC_CLIENT_SECRET_FILE",
        global = true
    )]
    pub client_secret_file: Option<PathBuf>,

    /// Space-separated scopes to request. `openid` is always included.
    #[arg(
        long = "oidc-scopes",
        env = "DRIFTWATCH_OIDC_SCOPES",
        default_value = "openid profile email",
        global = true
    )]
    pub scopes: String,

    /// PEM file with extra CA certificates to trust (in addition to the
    /// built-in public roots) when talking to the issuer.
    #[arg(long = "oidc-ca-file", env = "DRIFTWATCH_OIDC_CA_FILE", global = true)]
    pub ca_file: Option<PathBuf>,

    /// Label of the single sign-on button on the login page.
    #[arg(
        long = "oidc-button-label",
        env = "DRIFTWATCH_OIDC_BUTTON_LABEL",
        default_value = "Sign in with SSO",
        global = true
    )]
    pub button_label: String,

    /// Link an identity that isn't linked yet on its first sign-in, so anyone
    /// the provider lets through gets in. Off by default: then only identities
    /// linked from the settings page or through an invite can sign in.
    #[arg(
        long = "oidc-auto-register",
        env = "DRIFTWATCH_OIDC_AUTO_REGISTER",
        default_value_t = false,
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    pub auto_register: bool,

    /// Comma-separated group names. When set, signing in (and auto-linking)
    /// needs at least one of them in the ID token's `groups` claim, and the
    /// `groups` scope is requested.
    #[arg(
        long = "oidc-allowed-groups",
        env = "DRIFTWATCH_OIDC_ALLOWED_GROUPS",
        global = true
    )]
    pub allowed_groups: Option<String>,

    /// Allow signing in with a passkey. Set to false to only offer single
    /// sign-on; this takes effect once an OIDC identity is linked, or right
    /// away with DRIFTWATCH_OIDC_AUTO_REGISTER=true.
    #[arg(
        long = "passkey-login",
        env = "DRIFTWATCH_PASSKEY_LOGIN",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    pub passkey_login: bool,
}

/// A secret from its variable `name`, or from the file `<name>_FILE` names.
/// Blank counts as unset, as in compose files that pass an empty variable.
pub fn read_secret(name: &str, value: Option<&str>, file: Option<&Path>) -> Result<Option<String>> {
    let value = value.map(str::trim).filter(|v| !v.is_empty());
    let Some(path) = file.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(value.map(String::from));
    };
    if value.is_some() {
        bail!("set {name} or {name}_FILE, not both");
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("read {name}_FILE {}", path.display()))?;
    let content = content.trim();
    if content.is_empty() {
        bail!("{name}_FILE {} is empty", path.display());
    }
    Ok(Some(content.to_string()))
}

/// Accepts either a raw PEM string or base64 of a PEM string (handy for
/// single-line environment variables).
pub fn decode_pem(name: &str, value: Option<&str>) -> Result<String> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .with_context(|| format!("{name} is not set"))?;
    if value.starts_with("-----BEGIN") {
        return Ok(value.replace("\\n", "\n"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.as_bytes())
        .with_context(|| format!("{name} is neither PEM nor base64"))?;
    let pem = String::from_utf8(bytes).with_context(|| format!("{name} is not valid UTF-8"))?;
    if !pem.trim_start().starts_with("-----BEGIN") {
        bail!("{name} does not contain a PEM block");
    }
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_from_files() {
        let path = std::env::temp_dir().join(format!("driftwatch-secret-{}", std::process::id()));
        let read = |value, file| read_secret("X", value, file);

        assert_eq!(read(None, None).unwrap(), None);
        assert_eq!(read(Some(" env "), None).unwrap().as_deref(), Some("env"));
        assert_eq!(read(Some(""), None).unwrap(), None);
        assert!(read(None, Some(&path)).is_err(), "no such file");
        std::fs::write(&path, "from-file\n").unwrap();
        assert_eq!(
            read(Some(""), Some(&path)).unwrap().as_deref(),
            Some("from-file")
        );
        let both = read(Some("env"), Some(&path)).unwrap_err();
        assert!(!format!("{both:#}").contains("from-file"));
        std::fs::write(&path, " \n").unwrap();
        assert!(read(None, Some(&path)).is_err(), "empty file");
        std::fs::remove_file(&path).unwrap();
    }
}
