use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{
    io::{self, Seek},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    path::PathBuf,
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "cargo xtask console send",
    about = "Send an ELF to an already-running PS5 loader."
)]
struct Send {
    payload: PathBuf,
    #[arg(long)]
    host: String,
    #[arg(long,default_value_t=9021,value_parser=clap::value_parser!(u16).range(1..))]
    port: u16,
    #[arg(long)]
    confirm_console_execution: bool,
}

pub fn send(args: &[&str]) -> Result<()> {
    let args = Send::parse_from(std::iter::once("send").chain(args.iter().copied()));
    ensure!(
        args.confirm_console_execution,
        "console execution requires --confirm-console-execution"
    );
    let mut snapshot = tempfile::tempfile()?;
    let payload = crate::elf::inspect(&args.payload, Some(&mut snapshot), None)?;
    snapshot.rewind()?;
    println!("Artifact SHA-256: {}", payload.sha256);
    let timeout = Duration::from_secs(15);
    let mut last = None;
    let mut stream = None;
    for addr in (args.host.as_str(), args.port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let mut stream = stream
        .with_context(|| last.map_or("host resolved to no addresses".into(), |e| e.to_string()))?;
    stream.set_write_timeout(Some(timeout))?;
    let sent = io::copy(&mut snapshot, &mut stream)?;
    ensure!(sent == payload.size, "incomplete ELF snapshot");
    stream.shutdown(Shutdown::Write)?;
    println!("Sent {sent} bytes. Verify execution on the console.");
    Ok(())
}
