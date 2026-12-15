//! The system clipboard, which the REPL's vi keys share as Vim's `clipboard=unnamedplus`
//! does: `y`, `d` and `c` copy to it, and `p` and `P` paste from it.
//!
//! Glossary:
//!   remote   a session over SSH, as `SSH_TTY` or `SSH_CONNECTION` says, where a command
//!            such as `wl-copy` would reach the clipboard of the wrong machine
//!   OSC 52   the escape sequence with which a program sets the terminal's clipboard,
//!            e.g. `ESC ] 52 ; c ; <base64> BEL`
//!
//! Copying runs the platform's command unless the session is remote, and writes OSC 52
//! otherwise. Pasting runs the platform's command, and gives `None` in a remote session
//! or where no command works, so that `p` puts the vi register.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;

/// How long a command may take before the clipboard counts as out of reach.
const PATIENCE: Duration = Duration::from_millis(500);

fn remote() -> bool {
    std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some()
}

/// The commands that copy, which read the text on their input, and those that paste,
/// which write it, for the platform and display at hand, in the order tried.
fn commands(copying: bool) -> Vec<&'static [&'static str]> {
    let mut commands: Vec<&'static [&'static str]> = Vec::new();
    if cfg!(target_os = "macos") {
        commands.push(if copying { &["pbcopy"] } else { &["pbpaste"] });
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        commands.push(if copying {
            &["wl-copy"]
        } else {
            &["wl-paste", "--no-newline"]
        });
    }
    if std::env::var_os("DISPLAY").is_some() {
        commands.push(match copying {
            true => &["xclip", "-selection", "clipboard"],
            false => &["xclip", "-selection", "clipboard", "-o"],
        });
        commands.push(match copying {
            true => &["xsel", "--clipboard", "--input"],
            false => &["xsel", "--clipboard", "--output"],
        });
    }
    commands
}

/// Runs `command` with `input` on its standard input, and gives its output if it
/// succeeds within `PATIENCE`.
fn run(command: &[&str], input: Option<&str>) -> Option<String> {
    let mut child = Command::new(command[0])
        .args(&command[1..])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(if input.is_some() { Stdio::null() } else { Stdio::piped() })
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take()?;
        stdin.write_all(input.as_bytes()).ok()?;
    }
    // NOTE: the output is read while the command runs, so that one larger than a pipe
    // holds does not stall it.
    let reading = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut output = String::new();
            stdout.read_to_string(&mut output).map(|_| output)
        })
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if started.elapsed() > PATIENCE => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    match reading {
        Some(reading) => reading.join().ok()?.ok(),
        None => Some(String::new()),
    }
}

/// Puts `text` on the system clipboard.
pub fn copy(text: &str) {
    if !remote()
        && commands(true)
            .into_iter()
            .any(|command| run(command, Some(text)).is_some())
    {
        return;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    let _ = out.flush();
}

/// The text on the system clipboard, or `None` if it cannot be read or is empty.
pub fn paste() -> Option<String> {
    if remote() {
        return None;
    }
    commands(false)
        .into_iter()
        .find_map(|command| run(command, None))
        .filter(|text| !text.is_empty())
}
