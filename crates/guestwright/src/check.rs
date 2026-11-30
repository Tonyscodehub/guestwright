//! `guestwright check`: is this host ready?

use std::process::ExitCode;

use gw_core::hostcheck::{self, Status};

pub fn run() -> ExitCode {
    println!("Guestwright host check\n");
    let items = hostcheck::run();
    for i in &items {
        let tag = match i.status {
            Status::Ok => "[ok]  ",
            Status::Warn => "[warn]",
            Status::Fail => "[FAIL]",
        };
        if i.detail.is_empty() {
            println!("  {tag} {}", i.what);
        } else {
            println!("  {tag} {} – {}", i.what, i.detail);
        }
    }
    println!();
    if hostcheck::can_run_vms(&items) {
        println!("This host can run Guestwright VMs.");
        ExitCode::SUCCESS
    } else {
        println!("This host cannot run VMs yet. Fix the FAIL items above.");
        ExitCode::FAILURE
    }
}
