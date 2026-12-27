mod api;
mod cmd;
mod config;
mod devcontainer;
mod doctor;
mod files;
mod pty;
mod sse;

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

const AFTER_HELP: &str = "\
The server URL and API key come from --url and --key, then from
SPAWNBOX_URL and SPAWNBOX_API_KEY, then from `spawnbox login`.
The default URL is http://127.0.0.1:8080.";

#[derive(Parser)]
#[command(name = "spawnbox", version, after_help = AFTER_HELP)]
pub struct Cli {
    #[arg(long, env = "SPAWNBOX_URL", global = true)]
    pub url: Option<String>,
    #[arg(long, env = "SPAWNBOX_API_KEY", global = true, hide_env_values = true)]
    pub key: Option<String>,
    #[arg(long, env = "SPAWNBOX_STEP", global = true)]
    pub step: Option<String>,
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    Login,
    Create(CreateArgs),
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
    },
    Get {
        id: String,
    },
    #[command(alias = "rm")]
    Kill {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    Pause {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    Resume {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    Fork {
        id: String,
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    Snapshot {
        id: String,
        #[arg(long)]
        name: String,
    },
    Exec(ExecArgs),
    #[command(subcommand, alias = "job")]
    Jobs(JobsCommand),
    Sh {
        id: String,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        cmd: Option<String>,
    },
    Cp {
        from: String,
        to: String,
        #[arg(long)]
        user: Option<String>,
    },
    Clone {
        id: String,
        repo: String,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        depth: Option<u32>,
        #[arg(long)]
        user: Option<String>,
    },
    #[command(subcommand)]
    Ports(PortsCommand),
    #[command(alias = "service", args_conflicts_with_subcommands = true)]
    Services(ServicesArgs),
    #[command(subcommand, alias = "template")]
    Templates(TemplatesCommand),
    #[command(subcommand, alias = "secret")]
    Secrets(SecretsCommand),
    #[command(subcommand, alias = "volume")]
    Volumes(VolumesCommand),
    #[command(subcommand, alias = "tenant")]
    Tenants(TenantsCommand),
    #[command(subcommand, alias = "node")]
    Nodes(NodesCommand),
    #[command(subcommand, alias = "key")]
    Keys(KeysCommand),
    Events(EventsArgs),
    Usage {
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        by_sandbox: bool,
    },
    Doctor {
        #[arg(long, default_value = "/var/lib/spawnbox")]
        data_dir: std::path::PathBuf,
    },
}

#[derive(Args)]
pub struct CreateArgs {
    #[arg(long)]
    pub template: Option<String>,
    #[arg(long)]
    pub tenant: Option<String>,
    #[arg(long)]
    pub timeout: Option<u64>,
    #[arg(long)]
    pub idle_pause: Option<u64>,
    #[arg(long, conflicts_with = "timeout")]
    pub persistent: bool,
    #[arg(long = "env", short = 'e', value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub labels: Vec<String>,
    #[arg(long = "secret", value_name = "NAME")]
    pub secrets: Vec<String>,
    #[arg(long = "volume", short = 'v', value_name = "NAME:PATH[:ro]")]
    pub volumes: Vec<String>,
    #[arg(long = "service", value_name = "JSON")]
    pub services: Vec<String>,
    #[arg(long, value_name = "PATH")]
    pub service_file: Option<std::path::PathBuf>,
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
    #[command(flatten)]
    pub egress: EgressArgs,
}

#[derive(Args)]
pub struct EgressArgs {
    #[arg(long)]
    pub egress: Option<String>,
    #[arg(long = "allow", value_name = "HOST")]
    pub allow: Vec<String>,
    #[arg(long = "deny", value_name = "HOST")]
    pub deny: Vec<String>,
}

#[derive(Args)]
pub struct ExecArgs {
    pub id: String,
    #[arg(long)]
    pub cwd: Option<String>,
    #[arg(long)]
    pub user: Option<String>,
    #[arg(long = "env", short = 'e', value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    #[arg(long)]
    pub timeout: Option<u32>,
    #[arg(long, short = 'i')]
    pub stdin: bool,
    #[arg(last = true, required = true)]
    pub cmd: Vec<String>,
}

#[derive(Subcommand)]
pub enum JobsCommand {
    Start(StartJobArgs),
    Ls {
        id: String,
    },
    Get {
        id: String,
        job: String,
    },
    Cancel {
        id: String,
        job: String,
    },
    Logs {
        id: String,
        job: String,
        #[arg(long)]
        stderr: bool,
        #[arg(long, short = 'f')]
        follow: bool,
    },
    Attach {
        id: String,
        job: String,
        #[arg(long)]
        view: bool,
    },
}

#[derive(Args)]
pub struct StartJobArgs {
    pub id: String,
    #[arg(long, value_name = "ID")]
    pub job: Option<String>,
    #[arg(long)]
    pub cwd: Option<String>,
    #[arg(long)]
    pub user: Option<String>,
    #[arg(long = "env", short = 'e', value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    #[arg(long)]
    pub timeout: Option<u32>,
    #[arg(long)]
    pub tty: bool,
    #[arg(long, requires = "tty")]
    pub attach: bool,
    #[arg(last = true, required = true)]
    pub cmd: Vec<String>,
}

#[derive(Subcommand)]
pub enum PortsCommand {
    Publish {
        id: String,
        port: u16,
        #[arg(long)]
        access: Option<String>,
        #[arg(long)]
        ttl: Option<u64>,
    },
    Ls {
        id: String,
    },
    Rm {
        id: String,
        port: u16,
    },
}

#[derive(Args)]
pub struct ServicesArgs {
    pub id: Option<String>,
    #[command(subcommand)]
    pub command: Option<ServicesCommand>,
}

#[derive(Subcommand)]
pub enum ServicesCommand {
    Ls {
        id: String,
    },
    Restart {
        id: String,
        name: String,
    },
    Logs {
        id: String,
        name: String,
        #[arg(long, short = 'f')]
        follow: bool,
    },
}

#[derive(Subcommand)]
pub enum TemplatesCommand {
    Build {
        file: std::path::PathBuf,
        #[arg(long)]
        devcontainer: bool,
        #[arg(long, requires = "devcontainer")]
        name: Option<String>,
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        no_wait: bool,
    },
    Ls {
        #[arg(long)]
        tenant: Option<String>,
    },
    Get {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Logs {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Rm {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SecretsCommand {
    Set {
        name: String,
        #[arg(long = "type")]
        kind: Option<String>,
        #[arg(long, value_delimiter = ',')]
        hosts: Vec<String>,
        #[arg(long)]
        env: Option<String>,
        #[arg(long)]
        header: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long, value_name = "VAR")]
        from_env: Option<String>,
        #[arg(long, conflicts_with = "from_env")]
        keep_value: bool,
        #[arg(long)]
        tenant: Option<String>,
    },
    Ls {
        #[arg(long)]
        tenant: Option<String>,
    },
    Get {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Rm {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum VolumesCommand {
    Create {
        name: String,
        #[arg(long)]
        size: Option<u32>,
        #[arg(long, value_name = "BACKUP")]
        from_backup: Option<String>,
        #[arg(long, requires = "from_backup")]
        wait: bool,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        #[arg(long)]
        tenant: Option<String>,
    },
    Backup {
        name: String,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        #[arg(long)]
        tenant: Option<String>,
    },
    Backups {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Restore {
        name: String,
        backup: String,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        #[arg(long)]
        tenant: Option<String>,
    },
    RmBackup {
        name: String,
        backup: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Ls {
        #[arg(long)]
        tenant: Option<String>,
    },
    Get {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    Rm {
        name: String,
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum NodesCommand {
    Ls,
    Get {
        id: String,
    },
    Drain {
        id: String,
        #[arg(long)]
        no_move: bool,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
    },
    Undrain {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum TenantsCommand {
    Create {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "quota", value_name = "NAME=VALUE")]
        quotas: Vec<String>,
        #[command(flatten)]
        egress: EgressArgs,
    },
    Ls,
    Get {
        id: String,
    },
    Set {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "quota", value_name = "NAME=VALUE")]
        quotas: Vec<String>,
        #[command(flatten)]
        egress: EgressArgs,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum KeysCommand {
    Create {
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "scope")]
        scopes: Vec<String>,
    },
    Ls,
    Rm {
        id: String,
    },
}

#[derive(Args)]
pub struct EventsArgs {
    pub id: Option<String>,
    #[arg(long)]
    pub tenant: Option<String>,
    #[arg(long = "type")]
    pub kind: Option<String>,
    #[arg(long)]
    pub step_id: Option<String>,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub until: Option<String>,
    #[arg(long)]
    pub limit: Option<u32>,
    #[arg(long, short = 'f')]
    pub follow: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Doctor { data_dir } = &cli.command {
        return doctor::run(data_dir);
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(cmd::run(cli)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            1
        }
    };
    std::process::exit(code);
}
