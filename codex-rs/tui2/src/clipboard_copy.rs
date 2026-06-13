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

/// Send an OSC 52 clipboard-set escape sequence to the terminal.
///
/// OSC 52 base64-encodes the payload, so the terminal emulator receives pure
/// ASCII over the wire and decodes it back to the original UTF-8 bytes before
/// writing to the system clipboard.  This sidesteps the charset-mismatch that
/// arboard's Linux Wayland backend can cause: wl-clipboard-rs advertises the
/// `STRING` MIME type (conventionally Latin-1 in X11) with the raw UTF-8 bytes,
/// and clipboard managers or XWayland-backed apps that request `STRING` then
/// mis-decode multi-byte sequences (e.g. 我 → æ + two control chars).
///
/// OSC 52 is supported by most modern terminal emulators (kitty, alacritty,
/// wezterm, foot, gnome-terminal ≥ 3.46, iTerm2, Windows Terminal, …).
/// Terminals that do not recognise it silently discard the sequence, so this is
/// safe to call unconditionally.  Inside tmux the user must have
/// `set -g set-clipboard on` (or `external`) in their config for the sequence
/// to be forwarded to the outer terminal.
fn write_osc52(text: &str) {
    use base64::Engine as _;
    use std::io::Write as _;

    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    // `c` selects the CLIPBOARD selection (as opposed to `p` for PRIMARY).
    let seq = format!("\x1b]52;c;{encoded}\x07");
    let mut stdout = std::io::stdout().lock();
    // Errors here are best-effort; arboard remains the primary path.
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();
}

pub fn copy_text(text: String) -> Result<(), ClipboardError> {
    // Write an OSC 52 sequence first so that terminal emulators that support it
    // receive a correctly-encoded, base64-wrapped payload regardless of the
    // system clipboard backend.  This fixes garbled multi-byte (e.g. CJK) text
    // that arboard's Wayland path can produce when clipboard managers request
    // the `STRING` (Latin-1) MIME type.
    write_osc52(&text);

    let mut manager = ArboardClipboardManager::new();
    manager.set_text(text)
}
