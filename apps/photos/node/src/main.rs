//! `photos run --device <name> --mesh-dir <dir> [--network loopback|lan] [--headless] [--auto-thumbs]`.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use myko_photos::app::{App, MeshDir, ThumbMode};
use myko_photos_core::Device;
use myko_photos_harness::Network;

#[derive(Parser)]
#[command(
    name = "photos",
    about = "Shared photo library node for exercising Myko federation"
)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Open (or reopen) one device's node and drive it.
    Run(RunArgs),
}

#[derive(Clone, Copy, ValueEnum)]
enum DeviceArg {
    Phone,
    Laptop,
    HomeBox,
    GpuBox,
    Tv,
}

impl From<DeviceArg> for Device {
    fn from(arg: DeviceArg) -> Self {
        match arg {
            DeviceArg::Phone => Self::Phone,
            DeviceArg::Laptop => Self::Laptop,
            DeviceArg::HomeBox => Self::HomeBox,
            DeviceArg::GpuBox => Self::GpuBox,
            DeviceArg::Tv => Self::Tv,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum NetworkArg {
    Loopback,
    Lan,
}

impl From<NetworkArg> for Network {
    fn from(arg: NetworkArg) -> Self {
        match arg {
            NetworkArg::Loopback => Self::Loopback,
            NetworkArg::Lan => Self::Lan,
        }
    }
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(long, value_enum)]
    device: DeviceArg,
    /// Shared directory: `<dir>/<device>/` holds the node, `<dir>/<device>.peer` its descriptor.
    #[arg(long)]
    mesh_dir: PathBuf,
    /// `loopback` listens on 127.0.0.1 only; `lan` listens so other machines can reach it (see `whoami`).
    #[arg(long, value_enum, default_value_t = NetworkArg::Loopback)]
    network: NetworkArg,
    /// Folder `add next` takes photos from. Defaults to `photos/` beside the mesh dir.
    #[arg(long)]
    photos_dir: Option<PathBuf>,
    /// Read commands from stdin, one per line, instead of drawing the terminal UI.
    #[arg(long)]
    headless: bool,
    /// Make thumbnails for the work list as photos arrive (stand-in for claims, which are not built).
    #[arg(long)]
    auto_thumbs: bool,
}

/// NOTE(ts): clap flags are bools at the edge; they become enums here and nothing past this point sees a bool.
#[derive(Clone, Copy)]
enum UiMode {
    Terminal,
    Headless,
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let CliCommand::Run(args) = Cli::parse().command;
    let device = Device::from(args.device);
    let ui = if args.headless {
        UiMode::Headless
    } else {
        UiMode::Terminal
    };
    let thumbs = if args.auto_thumbs {
        ThumbMode::Auto
    } else {
        ThumbMode::Manual
    };
    let photos_dir = args.photos_dir.unwrap_or_else(|| {
        args.mesh_dir
            .parent()
            .map_or_else(|| PathBuf::from("photos"), |parent| parent.join("photos"))
    });
    let app = App::open(
        device,
        MeshDir::new(args.mesh_dir),
        photos_dir,
        thumbs,
        args.network.into(),
        device.name().to_owned(),
    )
    .await?;
    match ui {
        UiMode::Terminal => myko_photos::run_terminal(app).await,
        UiMode::Headless => myko_photos::run_headless(app).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(extra: &[&str]) -> Result<Network, clap::Error> {
        let base = ["photos", "run", "--device", "laptop", "--mesh-dir", "m"];
        let cli = Cli::try_parse_from(base.iter().chain(extra))?;
        let CliCommand::Run(args) = cli.command;
        Ok(args.network.into())
    }

    #[test]
    fn network_flag_defaults_to_loopback_and_accepts_lan() {
        assert_eq!(network(&[]).ok(), Some(Network::Loopback));
        assert_eq!(network(&["--network", "lan"]).ok(), Some(Network::Lan));
        assert_eq!(
            network(&["--network", "loopback"]).ok(),
            Some(Network::Loopback)
        );
        assert!(network(&["--network", "wifi"]).is_err());
    }
}
