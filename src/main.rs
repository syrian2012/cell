mod cgroup;
mod config;
mod error;
mod firewall;
mod image;
mod init;
mod lifecycle;
mod manifest;
mod netlink;
mod paths;
mod rootfs;
mod state;
mod sys;
mod timing;
mod up;

use clap::{Parser, Subcommand};
use std::ffi::OsStr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "cell",
    version,
    about = "Cell: lightweight host-based container runtime (MVP)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage imported images
    Image {
        #[command(subcommand)]
        cmd: ImageCmd,
    },
    /// Start cells from a cells.yaml file
    Up {
        #[arg(short = 'f', long = "file", default_value = "cells.yaml")]
        file: PathBuf,
        /// Print per-phase startup timings (microseconds)
        #[arg(long)]
        timing: bool,
        /// Do not load the in-cell nftables firewall (benchmarking only)
        #[arg(long)]
        no_firewall: bool,
        /// Cells to start (default: all cells in the file)
        names: Vec<String>,
    },
    /// Stop cells and remove their runtime state
    Down {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// List cells
    Ps,
    /// Run a command inside a running cell
    Exec {
        name: String,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Print process logs of a cell
    Logs {
        name: String,
        #[arg(value_name = "PROC")]
        proc_id: Option<String>,
    },
    #[command(name = "__init", hide = true)]
    Init,
}

#[derive(Subcommand)]
enum ImageCmd {
    /// Import a built image directory (manifest.json + layer)
    Import { dir: PathBuf },
    /// List imported images
    Ls,
    /// Remove an imported image (name or name@id)
    Rm { image: String },
}

fn main() {
    // Fast path: the in-cell init must stay small, so it skips clap entirely.
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("__init")) {
        std::process::exit(init::main());
    }
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Image { cmd } => match cmd {
            ImageCmd::Import { dir } => image::import(&dir).map(|_| 0),
            ImageCmd::Ls => image::list().map(|_| 0),
            ImageCmd::Rm { image } => image::remove(&image).map(|_| 0),
        },
        Cmd::Up {
            file,
            timing,
            no_firewall,
            names,
        } => up::up(&file, &names, timing, !no_firewall),
        Cmd::Down { names } => lifecycle::down(&names),
        Cmd::Ps => lifecycle::ps().map(|_| 0),
        Cmd::Exec { name, cmd } => lifecycle::exec(&name, &cmd),
        Cmd::Logs { name, proc_id } => lifecycle::logs(&name, proc_id.as_deref()).map(|_| 0),
        Cmd::Init => Ok(init::main()),
    };
    match res {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("cell: error: {e:#}");
            std::process::exit(1);
        }
    }
}
