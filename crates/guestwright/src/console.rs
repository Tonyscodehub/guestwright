//! Terminal handling for the serial console.

use std::io::{IsTerminal, Read};
use std::sync::{Arc, Mutex};

use gw_vmm::devices::legacy::SerialPort;
use gw_vmm::VmControl;

/// Puts stdin into raw mode for as long as it lives.
pub struct RawTerminal {
    saved: Option<libc::termios>,
}

impl RawTerminal {
    pub fn enter() -> Self {
        if !std::io::stdin().is_terminal() {
            return Self { saved: None };
        }
        // SAFETY: tcgetattr/tcsetattr on fd 0 with valid termios pointers.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Self { saved: None };
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            // Keep output post-processing so the host terminal still handles \n.
            t.c_oflag |= libc::OPOST;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Self { saved: Some(saved) }
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(t) = self.saved {
            // SAFETY: restoring the attributes we read in enter().
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &t);
            }
        }
    }
}

const CTRL_A: u8 = 0x01;

/// Escape-sequence filter: Ctrl-A X stops the VM, Ctrl-A Ctrl-A sends a literal Ctrl-A.
#[derive(Default)]
pub struct Escape {
    pending: bool,
}

pub enum Action {
    Send(Vec<u8>),
    Stop,
}

impl Escape {
    pub fn feed(&mut self, input: &[u8]) -> Action {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            if self.pending {
                self.pending = false;
                match b {
                    b'x' | b'X' => return Action::Stop,
                    CTRL_A => out.push(CTRL_A),
                    other => {
                        out.push(CTRL_A);
                        out.push(other);
                    }
                }
            } else if b == CTRL_A {
                self.pending = true;
            } else {
                out.push(b);
            }
        }
        Action::Send(out)
    }
}

pub fn spawn_input<W>(serial: Arc<Mutex<SerialPort<W>>>, control: Arc<VmControl>)
where
    W: std::io::Write + Send + 'static,
{
    std::thread::Builder::new()
        .name("console-in".into())
        .spawn(move || {
            let mut stdin = std::io::stdin();
            let mut esc = Escape::default();
            let mut buf = [0u8; 64];
            loop {
                let n = match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                match esc.feed(&buf[..n]) {
                    Action::Stop => {
                        control.request_stop();
                        return;
                    }
                    Action::Send(bytes) => {
                        // The 16550 FIFO is small; trickle input in when it is full.
                        let mut rest = &bytes[..];
                        while !rest.is_empty() {
                            let taken = {
                                let mut s = serial.lock().unwrap();
                                let room = s.fifo_capacity().min(rest.len());
                                s.enqueue(&rest[..room]);
                                room
                            };
                            rest = &rest[taken..];
                            if taken == 0 {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                    }
                }
            }
        })
        .expect("spawn console thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(a: Action) -> Vec<u8> {
        match a {
            Action::Send(v) => v,
            Action::Stop => panic!("unexpected stop"),
        }
    }

    #[test]
    fn plain_bytes_pass_through() {
        assert_eq!(sent(Escape::default().feed(b"ls\r")), b"ls\r");
    }

    #[test]
    fn ctrl_a_x_stops_even_across_reads() {
        let mut e = Escape::default();
        assert_eq!(sent(e.feed(&[b'a', CTRL_A])), b"a");
        assert!(matches!(e.feed(b"x"), Action::Stop));
    }

    #[test]
    fn double_ctrl_a_is_literal() {
        assert_eq!(sent(Escape::default().feed(&[CTRL_A, CTRL_A])), vec![CTRL_A]);
        assert_eq!(sent(Escape::default().feed(&[CTRL_A, b'q'])), vec![CTRL_A, b'q']);
    }
}
