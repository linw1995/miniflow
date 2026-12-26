use snafu::{ResultExt, Snafu};
use std::{
    env,
    ffi::OsStr,
    io::{self, IsTerminal, Write},
    process::{Command, Stdio},
};

/// Upper bound on raw bytes sent via OSC 52 so a terminal emulator does not stall
/// on multi-megabyte payloads when no native clipboard utility is available.
const MAX_OSC52_BYTES: usize = 512 * 1024;

#[derive(Debug, Snafu)]
pub enum ClipboardError {
    #[snafu(display("no clipboard backend available"))]
    Unavailable,
    #[snafu(display(
        "message is too large for terminal clipboard ({bytes} bytes) and no native clipboard is available"
    ))]
    TooLargeForOsc52 { bytes: usize },
    #[snafu(display("terminal clipboard write failed: {source}"))]
    Osc52Write { source: io::Error },
}

pub trait Clipboard {
    fn copy(&mut self, text: &str) -> Result<(), ClipboardError>;
}

#[derive(Default)]
pub struct SystemClipboard;

impl Clipboard for SystemClipboard {
    fn copy(&mut self, text: &str) -> Result<(), ClipboardError> {
        copy_with(
            text,
            is_remote_from(
                env::var_os("SSH_TTY").as_deref(),
                env::var_os("SSH_CONNECTION").as_deref(),
            ),
            try_native_clipboard,
            try_osc52_stderr,
        )
    }
}

fn copy_with(
    text: &str,
    remote: bool,
    native: impl FnOnce(&str) -> bool,
    osc52: impl FnOnce(&str) -> Result<bool, ClipboardError>,
) -> Result<(), ClipboardError> {
    if remote {
        match osc52(text) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                if native(text) {
                    return Ok(());
                }
                return Err(error);
            }
        }
        if native(text) {
            return Ok(());
        }
        return UnavailableSnafu.fail();
    }

    if native(text) {
        return Ok(());
    }
    if osc52(text)? {
        return Ok(());
    }
    UnavailableSnafu.fail()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Multiplexer {
    None,
    Tmux,
    Screen,
}

fn detect_multiplexer_from(tmux: Option<&OsStr>, sty: Option<&OsStr>) -> Multiplexer {
    if tmux.is_some_and(|value| !value.is_empty()) {
        Multiplexer::Tmux
    } else if sty.is_some_and(|value| !value.is_empty()) {
        Multiplexer::Screen
    } else {
        Multiplexer::None
    }
}

fn is_remote_from(ssh_tty: Option<&OsStr>, ssh_connection: Option<&OsStr>) -> bool {
    ssh_tty.is_some_and(|value| !value.is_empty())
        || ssh_connection.is_some_and(|value| !value.is_empty())
}

fn try_osc52_stderr(text: &str) -> Result<bool, ClipboardError> {
    let mut stderr = io::stderr();
    if !stderr.is_terminal() {
        return Ok(false);
    }
    let mux = detect_multiplexer_from(
        env::var_os("TMUX").as_deref(),
        env::var_os("STY").as_deref(),
    );
    write_osc52(&mut stderr, text, mux)?;
    Ok(true)
}

fn write_osc52(
    writer: &mut dyn Write,
    text: &str,
    multiplexer: Multiplexer,
) -> Result<(), ClipboardError> {
    if text.len() > MAX_OSC52_BYTES {
        return TooLargeForOsc52Snafu { bytes: text.len() }.fail();
    }
    let sequence = osc52_sequence(text, multiplexer);
    writer
        .write_all(sequence.as_bytes())
        .context(Osc52WriteSnafu)?;
    writer.flush().context(Osc52WriteSnafu)?;
    Ok(())
}

fn osc52_sequence(text: &str, multiplexer: Multiplexer) -> String {
    let encoded = encode_base64(text.as_bytes());
    match multiplexer {
        Multiplexer::None => format!("\x1b]52;c;{encoded}\x07"),
        Multiplexer::Tmux => format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\"),
        Multiplexer::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn run_clipboard_command(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    let status = child.wait().ok();
    wrote && status.is_some_and(|status| status.success())
}

fn unix_native_commands(
    macos: bool,
    wayland_display: Option<&OsStr>,
    x_display: Option<&OsStr>,
) -> Vec<(&'static str, &'static [&'static str])> {
    if macos {
        return vec![("pbcopy", &[])];
    }
    let mut commands: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if wayland_display.is_some_and(|value| !value.is_empty()) {
        commands.push(("wl-copy", &[]));
    }
    if x_display.is_some_and(|value| !value.is_empty()) {
        commands.push(("xclip", &["-selection", "clipboard"]));
        commands.push(("xsel", &["--clipboard", "--input"]));
    }
    commands
}

fn try_native_clipboard(text: &str) -> bool {
    let commands = unix_native_commands(
        cfg!(target_os = "macos"),
        env::var_os("WAYLAND_DISPLAY").as_deref(),
        env::var_os("DISPLAY").as_deref(),
    );
    commands
        .into_iter()
        .any(|(program, args)| run_clipboard_command(program, args, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_rfc4648_vectors_and_utf8() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("你好🦀", "5L2g5aW98J+mgA=="),
        ] {
            assert_eq!(encode_base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn osc52_wraps_sequences_for_direct_tmux_and_screen() {
        assert_eq!(
            osc52_sequence("hello", Multiplexer::None),
            "\x1b]52;c;aGVsbG8=\x07"
        );
        assert_eq!(
            osc52_sequence("hello", Multiplexer::Tmux),
            "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
        );
        assert_eq!(
            osc52_sequence("hello", Multiplexer::Screen),
            "\x1bP\x1b]52;c;aGVsbG8=\x07\x1b\\"
        );
    }

    #[test]
    fn environment_helpers_detect_multiplexers_ssh_and_native_candidates() {
        assert_eq!(detect_multiplexer_from(None, None), Multiplexer::None);
        assert_eq!(
            detect_multiplexer_from(Some(OsStr::new("")), Some(OsStr::new(""))),
            Multiplexer::None
        );
        assert_eq!(
            detect_multiplexer_from(Some(OsStr::new("/tmp/tmux")), None),
            Multiplexer::Tmux
        );
        assert_eq!(
            detect_multiplexer_from(None, Some(OsStr::new("1234.pts"))),
            Multiplexer::Screen
        );
        assert!(!is_remote_from(None, None));
        assert!(!is_remote_from(Some(OsStr::new("")), Some(OsStr::new(""))));
        assert!(is_remote_from(Some(OsStr::new("/dev/pts/0")), None));
        assert!(is_remote_from(None, Some(OsStr::new("1.2.3.4 22"))));

        assert_eq!(
            unix_native_commands(true, None, None),
            vec![("pbcopy", &[][..])]
        );
        assert!(unix_native_commands(false, None, None).is_empty());
        assert_eq!(
            unix_native_commands(false, Some(OsStr::new("wayland-0")), None),
            vec![("wl-copy", &[][..])]
        );
        assert_eq!(
            unix_native_commands(false, None, Some(OsStr::new(":0"))),
            vec![
                ("xclip", &["-selection", "clipboard"][..]),
                ("xsel", &["--clipboard", "--input"][..]),
            ]
        );
    }

    #[test]
    fn osc52_writer_writes_payload_and_enforces_size_limit() {
        let mut out = Vec::new();
        write_osc52(&mut out, "copied text", Multiplexer::None).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b]52;c;Y29waWVkIHRleHQ=\x07"
        );

        let oversized = "x".repeat(MAX_OSC52_BYTES + 1);
        let mut out = Vec::new();
        let error = write_osc52(&mut out, &oversized, Multiplexer::None).unwrap_err();
        assert!(matches!(error, ClipboardError::TooLargeForOsc52 { .. }));
        assert!(out.is_empty());

        if !io::stderr().is_terminal() {
            assert!(!try_osc52_stderr("non-tty").unwrap());
        }
    }

    #[test]
    fn copy_with_selects_native_and_osc52_fallbacks_for_local_and_remote() {
        assert!(copy_with("a", false, |_| true, |_| unreachable!()).is_ok());
        assert!(copy_with("a", false, |_| false, |_| Ok(true)).is_ok());
        assert!(matches!(
            copy_with("a", false, |_| false, |_| Ok(false)),
            Err(ClipboardError::Unavailable)
        ));
        assert!(matches!(
            copy_with(
                "a",
                false,
                |_| false,
                |_| Err(ClipboardError::TooLargeForOsc52 { bytes: 999_999 })
            ),
            Err(ClipboardError::TooLargeForOsc52 { .. })
        ));

        assert!(copy_with("a", true, |_| unreachable!(), |_| Ok(true)).is_ok());
        assert!(copy_with("a", true, |_| true, |_| Ok(false)).is_ok());
        assert!(
            copy_with(
                "a",
                true,
                |_| true,
                |_| Err(ClipboardError::TooLargeForOsc52 { bytes: 999_999 })
            )
            .is_ok()
        );
        assert!(matches!(
            copy_with("a", true, |_| false, |_| Ok(false)),
            Err(ClipboardError::Unavailable)
        ));
        assert!(matches!(
            copy_with(
                "a",
                true,
                |_| false,
                |_| Err(ClipboardError::TooLargeForOsc52 { bytes: 999_999 })
            ),
            Err(ClipboardError::TooLargeForOsc52 { .. })
        ));
    }

    #[test]
    fn run_clipboard_command_handles_success_failure_and_missing_binary() {
        assert!(run_clipboard_command("cat", &[], "payload"));
        assert!(!run_clipboard_command("false", &[], "payload"));
        assert!(!run_clipboard_command(
            "definitely-nonexistent-clipboard-command-miniflow",
            &[],
            "payload"
        ));
    }
}
