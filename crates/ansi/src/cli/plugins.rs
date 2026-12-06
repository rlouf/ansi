//! The `ansi plugins` commands: add, configure, doctor, install, connect, inspect, and remove.

mod add;
mod auth;
mod cache;
mod configure;
mod doctor;
mod inspect;
mod inventory;
mod lifecycle;
mod live;
mod manifest_io;
mod picker;

use super::{CliError, OutputFormat};
pub(super) use inventory::{offline_plugin_checks, ready_mcp_plugins};

/// The plugins that ship with ansi.
pub(super) const BUNDLED: &[(&str, &str)] = &[
    (
        "drive",
        include_str!("../../../../plugins/drive/plugin.yaml"),
    ),
    (
        "gmail",
        include_str!("../../../../plugins/gmail/plugin.yaml"),
    ),
    (
        "granola",
        include_str!("../../../../plugins/granola/plugin.yaml"),
    ),
    (
        "linear",
        include_str!("../../../../plugins/linear/plugin.yaml"),
    ),
];

pub(super) use ansi_cli::cli::plugins::*;
pub(super) fn run_plugins(args: PluginsArgs) -> Result<u8, CliError> {
    match args.command {
        PluginsCommand::List(args) => inspect::list(OutputFormat::from_json_flag(args.json)),
        PluginsCommand::Show(args) => inspect::show(&args),
        PluginsCommand::Add(args) => add::run_add(args),
        PluginsCommand::Configure(args) => configure::run_configure(args),
        PluginsCommand::Doctor(args) => doctor::run_doctor(args),
        PluginsCommand::Install(args) => {
            let then = if args.no_connect {
                lifecycle::AfterInstall::Stop
            } else {
                lifecycle::AfterInstall::Connect
            };
            lifecycle::install(&args.source, then)
        }
        PluginsCommand::Remove(args) => lifecycle::remove(&args.name),
        PluginsCommand::Connect(args) => auth::connect(
            &args.name,
            args.account.as_deref(),
            args.token.as_deref(),
            args.token_stdin,
            args.webhook_secret.as_deref(),
            args.default,
        ),
        PluginsCommand::Disconnect(args) => auth::disconnect(&args.name, args.account.as_deref()),
        PluginsCommand::Accounts(args) => {
            auth::accounts(&args.name, OutputFormat::from_json_flag(args.json))
        }
        PluginsCommand::Default(args) => {
            auth::default_account(&args.name, args.account.as_deref(), args.clear)
        }
    }
}
