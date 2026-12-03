//! Guestwright Tools for Windows: the guest agent.
//!
//! Run from the Guest Tools disc, it installs itself for the current user
//! (a copy in %LOCALAPPDATA%\Guestwright, started at sign-in). Installed, it
//! talks to Guestwright over COM2 and keeps the Windows clipboard and the
//! host's in step (text, for now).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod apps;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod seamless;
#[cfg(windows)]
mod share;
#[cfg(windows)]
mod shm;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    win::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("gw-agent runs inside Windows guests; build it for x86_64-pc-windows-gnu.");
    std::process::exit(1);
}
