use std::fmt;
use std::io;
use std::io::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use crossterm::Command;
use crossterm::queue;
use tracing::error;

#[derive(Debug)]
pub enum ClipboardError {
    ClipboardUnavailable(String),
    WriteFailed(String),
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipboardError::ClipboardUnavailable(msg) => {
                write!(f, "clipboard unavailable: {msg}")
            }
            ClipboardError::WriteFailed(msg) => write!(f, "failed to write to clipboard: {msg}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

pub trait ClipboardManager {
    fn set_text(&mut self, text: String) -> Result<(), ClipboardError>;
}

#[cfg(not(target_os = "android"))]
pub struct ArboardClipboardManager {
    inner: Option<arboard::Clipboard>,
}

#[cfg(not(target_os = "android"))]
impl ArboardClipboardManager {
    pub fn new() -> Self {
        match arboard::Clipboard::new() {
            Ok(cb) => Self { inner: Some(cb) },
            Err(err) => {
                error!(error = %err, "failed to initialize clipboard");
                Self { inner: None }
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
impl ClipboardManager for ArboardClipboardManager {
    fn set_text(&mut self, text: String) -> Result<(), ClipboardError> {
        let Some(cb) = &mut self.inner else {
            return Err(ClipboardError::ClipboardUnavailable(
                "clipboard is not available in this environment".to_string(),
            ));
        };
        cb.set_text(text)
            .map_err(|e| ClipboardError::WriteFailed(e.to_string()))
    }
}

#[cfg(target_os = "android")]
pub struct ArboardClipboardManager;

#[cfg(target_os = "android")]
impl ArboardClipboardManager {
    pub fn new() -> Self {
        ArboardClipboardManager
    }
}

#[cfg(target_os = "android")]
impl ClipboardManager for ArboardClipboardManager {
    fn set_text(&mut self, _text: String) -> Result<(), ClipboardError> {
        Err(ClipboardError::ClipboardUnavailable(
            "clipboard text copy is unsupported on Android".to_string(),
        ))
    }
}

/// OSC 52 sequence that asks the host terminal to set its clipboard to the
/// given UTF-8 text. The payload is base64-encoded so multi-byte characters
/// survive transports that mishandle arbitrary bytes, and the terminal
/// re-emits the raw UTF-8 bytes into the system clipboard with explicit
/// UTF-8 framing.
///
/// This avoids a class of "UTF-8 bytes decoded as Latin-1" mojibake that can
/// occur when going through `arboard` on Linux/X11 with clipboard managers
/// that don't honor the UTF-8 MIME type for the `STRING` target.
#[derive(Debug, Clone)]
pub struct Osc52SetClipboard(pub String);

impl Command for Osc52SetClipboard {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        let encoded = BASE64.encode(self.0.as_bytes());
        write!(f, "\x1b]52;c;{encoded}\x07")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Err(io::Error::other(
            "tried to execute Osc52SetClipboard using WinAPI; use ANSI instead",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

/// Ask the host terminal to set its clipboard to `text` via OSC 52. Returns
/// `Ok(())` if the escape sequence was written; the terminal silently ignores
/// the sequence if it does not support OSC 52, which is fine — we always pair
/// this with the native `arboard` path so either mechanism can deliver the
/// clipboard.
fn write_osc52_clipboard(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    queue!(stdout, Osc52SetClipboard(text.to_string()))?;
    stdout.flush()
}

pub fn copy_text(text: String) -> Result<(), ClipboardError> {
    // Best-effort: ask the host terminal to set its clipboard directly via
    // OSC 52. Terminals that support OSC 52 forward the base64-decoded UTF-8
    // bytes verbatim to the system clipboard, which avoids mojibake from
    // legacy clipboard managers that decode raw `STRING` selections as
    // Latin-1. Failures here are non-fatal: the system clipboard write below
    // is the canonical path.
    if let Err(err) = write_osc52_clipboard(&text) {
        tracing::debug!(error = %err, "OSC 52 clipboard write failed (non-fatal)");
    }

    let mut manager = ArboardClipboardManager::new();
    manager.set_text(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osc52_payload(text: &str) -> String {
        let mut buf = String::new();
        Osc52SetClipboard(text.to_string())
            .write_ansi(&mut buf)
            .expect("OSC 52 must format");
        buf
    }

    #[test]
    fn osc52_round_trips_cjk_text_as_base64() {
        let cjk = "我建议下一步";
        let payload = osc52_payload(cjk);
        // OSC 52 framing: ESC ] 52 ; c ; <base64> BEL.
        assert!(payload.starts_with("\x1b]52;c;"), "got: {payload:?}");
        assert!(payload.ends_with('\x07'), "got: {payload:?}");

        let b64 = &payload["\x1b]52;c;".len()..payload.len() - 1];
        let decoded = BASE64.decode(b64).expect("decode base64");
        assert_eq!(decoded, cjk.as_bytes());
        assert_eq!(String::from_utf8(decoded).unwrap(), cjk);
    }

    #[test]
    fn osc52_round_trips_long_mixed_text() {
        let mixed = "Mixed text: 我建议下一步 with 한글 と 日本語 — emoji 🚀 done.";
        let payload = osc52_payload(mixed);
        let b64 = &payload["\x1b]52;c;".len()..payload.len() - 1];
        let decoded = BASE64.decode(b64).expect("decode base64");
        assert_eq!(String::from_utf8(decoded).unwrap(), mixed);
    }
}
