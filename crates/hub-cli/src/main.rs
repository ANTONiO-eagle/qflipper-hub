use clap::{Parser, Subcommand};
use hub_core::{
    action_bus::HubAction,
    ipc::{self, Reply, Request},
};
use std::{
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about = "Local command-line client for qFlipper Hub")]
struct Options {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Status,
    Ping,
    Ls {
        path: String,
    },
    Search {
        root: String,
        query: String,
    },
    Apps,
    Logs,
    /// Submit a typed HubAction as a JSON object; critical actions prompt on a terminal.
    Action {
        json: String,
    },
}
fn send(path: &Path, cmd: Request) -> Result<Reply, Box<dyn std::error::Error>> {
    let mut bytes = serde_json::to_vec(&cmd)?;
    if bytes.len() >= ipc::MAX_REQUEST {
        return Err(io::Error::other("Request too long").into());
    }
    bytes.push(b'\n');
    let mut stream = UnixStream::connect(path)?;
    stream.write_all(&bytes)?;
    let mut line = Vec::new();
    BufReader::new(stream.take(ipc::MAX_REPLY as u64 + 1)).read_until(b'\n', &mut line)?;
    if line.len() > ipc::MAX_REPLY || line.last() != Some(&b'\n') {
        return Err(io::Error::other("Missing or oversized response").into());
    }
    Ok(serde_json::from_slice(&line)?)
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let opts = Options::parse();
    let path = opts.socket.unwrap_or_else(ipc::socket_path);
    let action = match opts.command {
        Command::Status => HubAction::Status,
        Command::Ping => HubAction::Ping,
        Command::Ls { path } => HubAction::List { path },
        Command::Search { root, query } => HubAction::Search { root, query },
        Command::Apps => HubAction::Apps,
        Command::Logs => HubAction::Logs,
        Command::Action { json } => serde_json::from_str(&json)?,
    };
    let display = serde_json::to_string_pretty(&action)?;
    let mut reply = send(&path, Request::Run { action })?;
    if let Reply::Confirmation { id } = reply {
        if !io::stdin().is_terminal() {
            let _ = send(&path, Request::Decide { id, approve: false });
            return Err(
                io::Error::other("Critical actions require interactive confirmation").into(),
            );
        }
        eprintln!("{display}\nConfirm this operation? Type yes to proceed: ");
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let approve = line.trim() == "yes";
        reply = send(&path, Request::Decide { id, approve })?;
        if !approve {
            return Err(io::Error::other("Operation cancelled").into());
        }
    }
    match reply {
        Reply::Result { data } => println!("{}", serde_json::to_string_pretty(&data)?),
        Reply::Error { message } => return Err(io::Error::other(message).into()),
        Reply::Confirmation { .. } => {
            return Err(io::Error::other("Unexpected repeated confirmation").into())
        }
    }
    Ok(())
}
