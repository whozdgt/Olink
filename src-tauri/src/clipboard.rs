//! The desktop clipboard, through the command-line tools Linux desktops use.
//!
//! - **Wayland:** wl-clipboard (`wl-copy`, `wl-paste`).
//! - **X11, and XWayland on a Wayland desktop:** `xclip`.
//!
//! Watching for changes (`wl-paste --watch`) needs the compositor's
//! data-control protocol. Hyprland, Sway and the other wlroots compositors
//! have it; GNOME doesn't, and KDE Plasma 6.5+ only offers the newer
//! ext-data-control, which older wl-clipboard builds can't use. Without it,
//! wl-clipboard can only reach the clipboard by flashing a tiny window to get
//! focus: fine for a single copy, but it must never be polled. Where watching
//! isn't possible, Olink polls through xclip instead, which reads the same
//! clipboard through XWayland without opening anything.
//!
//! Every call checks that the tool really worked and moves on to the next one
//! if it didn't (an installed `wl-copy` on an X11 session starts, then fails),
//! and nothing waits on a tool for more than a couple of seconds.
//!
//! Only std and tokio here: what to tell the user is up to the callers
//! (`scp::pcclip`, `discovery::qr_probe`).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long a one-off clipboard command may take.
const TIMEOUT: Duration = Duration::from_secs(2);

/// Password managers mark secrets with this type (KDE's convention, also
/// honoured by clipboard managers).
pub const SECRET_HINT: &str = "x-kde-passwordManagerHint";

/// A program, with any arguments that go before the tool's own (the tests
/// run fake tools as `sh fake-tool`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prog {
    pub path: PathBuf,
    pub pre: Vec<String>,
}

impl Prog {
    pub fn new(path: PathBuf) -> Self {
        Prog { path, pre: Vec::new() }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.path);
        c.args(&self.pre).args(args);
        c
    }
}

/// One way to reach the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tool {
    /// wl-clipboard, on Wayland.
    Wl { copy: Prog, paste: Prog },
    /// xclip, on X11 or through XWayland.
    Xclip(Prog),
}

impl Tool {
    pub fn name(&self) -> &'static str {
        match self {
            Tool::Wl { .. } => "wl-clipboard",
            Tool::Xclip(_) => "xclip",
        }
    }
}

/// The tools this session can use, best first.
pub fn detect() -> Vec<Tool> {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    let wayland = set("WAYLAND_DISPLAY") || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    order(wayland, set("DISPLAY"), find("wl-copy").zip(find("wl-paste")), find("xclip"))
}

/// Which tools to use, given the session and what's installed: wl-clipboard
/// then xclip (through XWayland) on Wayland, xclip on X11. wl-clipboard is
/// left out of X11 sessions, where it can only fail.
pub fn order(wayland: bool, x11: bool, wl: Option<(PathBuf, PathBuf)>, xclip: Option<PathBuf>) -> Vec<Tool> {
    let mut tools = Vec::new();
    if let (true, Some((copy, paste))) = (wayland, wl) {
        tools.push(Tool::Wl { copy: Prog::new(copy), paste: Prog::new(paste) });
    }
    if let (true, Some(x)) = (x11, xclip) {
        tools.push(Tool::Xclip(Prog::new(x)));
    }
    tools
}

/// The first executable called `name` on PATH.
fn find(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Put `text` on the clipboard with the first tool that manages it, and say
/// which one did. The error lists what was tried, for the log.
pub fn write(tools: &[Tool], text: &str) -> Result<&'static str, String> {
    write_bytes(tools, "text/plain;charset=utf-8", text.as_bytes())
}

pub fn write_bytes(tools: &[Tool], mime: &str, bytes: &[u8]) -> Result<&'static str, String> {
    if tools.is_empty() {
        return Err("no clipboard tool for this session (install wl-clipboard or xclip)".into());
    }
    let mut tried = Vec::new();
    for tool in tools {
        let cmd = match tool {
            Tool::Wl { copy, .. } => copy.command(&["--type", mime]),
            Tool::Xclip(x) if mime.starts_with("image/") => x.command(&["-selection", "clipboard", "-t", mime]),
            Tool::Xclip(x) => x.command(&["-selection", "clipboard"]),
        };
        match feed(cmd, bytes) {
            Ok(()) => return Ok(tool.name()),
            Err(e) => tried.push(format!("{}: {e}", tool.name())),
        }
    }
    Err(tried.join("; "))
}

pub const MAX_CLIP: usize = 7 << 20;

pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { Some("image/png") }
    else if bytes.starts_with(&[0xff, 0xd8, 0xff]) { Some("image/jpeg") }
    else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") { Some("image/webp") }
    else { None }
}

/// The clipboard as text, for sending to the phone. Nothing for a secret, nor
/// for a picture alone: the phone's clipboard link carries only text (see
/// `scp::pcclip`). Things copied as both (spreadsheet cells) go as text.
pub fn read_clip(tool: &Tool) -> Option<Vec<u8>> {
    if is_secret(tool) {
        return None;
    }
    read(tool).map(String::into_bytes)
}

/// The clipboard as text, if there's any.
pub fn read(tool: &Tool) -> Option<String> {
    let cmd = match tool {
        Tool::Wl { paste, .. } => paste.command(&["-n", "-t", "text"]),
        Tool::Xclip(x) => x.command(&["-selection", "clipboard", "-o"]),
    };
    let (status, out) = run(cmd)?;
    let text = String::from_utf8(out).ok()?;
    (status.success() && !text.is_empty()).then_some(text)
}

/// Whether the clipboard holds a password-manager secret ([`SECRET_HINT`]).
/// A tool that can't be asked counts as "no", as before; the caller treats a
/// failure of its own as "yes".
pub fn is_secret(tool: &Tool) -> bool {
    let cmd = match tool {
        Tool::Wl { paste, .. } => paste.command(&["--list-types"]),
        Tool::Xclip(x) => x.command(&["-selection", "clipboard", "-o", "-t", "TARGETS"]),
    };
    run(cmd).is_some_and(|(_, out)| String::from_utf8_lossy(&out).lines().any(|l| l.trim() == SECRET_HINT))
}

/// Run `cmd` with `input` on stdin and wait for it to report success.
/// wl-copy and xclip fork a helper that goes on serving the clipboard and exit
/// once it's set, so their exit status is the answer. Their output goes
/// nowhere: the helper would hold a pipe open for as long as it runs.
fn feed(mut cmd: Command, input: &[u8]) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Written and closed here; a tool that already quit makes this fail,
    // and its exit status below says why.
    let _ = child.stdin.take().map(|mut stdin| stdin.write_all(input));
    match wait(&mut child) {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(format!("exited with {status}")),
        None => Err("timed out".into()),
    }
}

/// Run `cmd` and collect its stdout, read on another thread so a large
/// clipboard can't fill the pipe and stall the tool.
fn run(mut cmd: Command) -> Option<(ExitStatus, Vec<u8>)> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_CLIP as u64 + 1).read_to_end(&mut buf);
        buf
    });
    let status = wait(&mut child);
    let out = reader.join().unwrap_or_default();
    if out.len() > MAX_CLIP { return None; }
    Some((status?, out))
}

/// Wait up to [`TIMEOUT`] for `child` to exit; kill it if it doesn't.
fn wait(child: &mut std::process::Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

// ---- Following changes (tokio) ------------------------------------------

/// The lines `wl-paste --watch echo` prints, one per change.
pub type WatchLines = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>;

/// How [`watch`] follows clipboard changes on this desktop.
pub enum Watch {
    /// `wl-paste --watch echo`: a line per change, no polling. Dropping
    /// `child` stops it.
    Events {
        child: tokio::process::Child,
        lines: WatchLines,
        tool: Tool,
    },
    /// No change events here; poll this tool, which doesn't flash a window.
    Poll(Tool),
}

/// Why [`watch`] can't follow the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub enum Unwatchable {
    /// No clipboard tool at all.
    NoTool,
    /// wl-clipboard can't watch on this desktop and there's no xclip to
    /// poll with. Holds what wl-paste said.
    NeedsXclip(String),
}

/// How long `wl-paste --watch` gets to fail before it's taken as working.
/// Where it can't watch it stops straight away, saying the compositor lacks
/// the data-control protocol.
const WATCH_GRACE: Duration = Duration::from_millis(400);

/// Follow clipboard changes the best way this desktop allows:
/// `wl-paste --watch` where the compositor supports it, else polling xclip.
pub async fn watch(tools: &[Tool]) -> Result<Watch, Unwatchable> {
    let mut why = None;
    if let Some((tool, paste)) = tools.iter().find_map(|t| match t {
        Tool::Wl { paste, .. } => Some((t, paste)),
        _ => None,
    }) {
        match watch_events(paste).await {
            Ok((child, lines)) => return Ok(Watch::Events { child, lines, tool: tool.clone() }),
            Err(e) => why = Some(e),
        }
    }
    if let Some(xclip) = tools.iter().find(|t| matches!(t, Tool::Xclip(_))) {
        return Ok(Watch::Poll(xclip.clone()));
    }
    Err(match why {
        Some(e) => Unwatchable::NeedsXclip(e),
        None => Unwatchable::NoTool,
    })
}

/// Start `wl-paste --watch echo` and see whether it keeps running.
async fn watch_events(paste: &Prog) -> Result<(tokio::process::Child, WatchLines), String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut child = tokio::process::Command::new(&paste.path)
        .args(&paste.pre)
        .args(["--watch", "echo"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let waited = tokio::time::timeout(WATCH_GRACE, child.wait()).await;
    match waited {
        Err(_) => {
            // Still running: it can watch. Keep draining its stderr into the
            // log, so a warning can never fill the pipe and stall it.
            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(async move {
                    let mut lines = tokio::io::BufReader::new(stderr).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        println!("  wl-paste: {l}");
                    }
                });
            }
            let stdout = child.stdout.take().ok_or("wl-paste has no stdout")?;
            Ok((child, tokio::io::BufReader::new(stdout).lines()))
        }
        Ok(status) => {
            let mut said = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut said).await;
            }
            let said = said.trim();
            Err(match status {
                _ if !said.is_empty() => said.to_string(),
                Ok(s) => format!("wl-paste --watch exited with {s}"),
                Err(e) => e.to_string(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A fresh directory for one test's fake tools.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("olink-clipboard-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fake tool: a shell script run through `sh`, so the test never execs
    /// a file it has just written (which can fail with "text file busy").
    fn fake(dir: &Path, name: &str, script: &str) -> Prog {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        Prog { path: PathBuf::from("/bin/sh"), pre: vec![path.to_string_lossy().into_owned()] }
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn wayland_prefers_wl_clipboard_then_xclip() {
        let t = order(true, true, Some((p("/wl-copy"), p("/wl-paste"))), Some(p("/xclip")));
        assert_eq!(t.iter().map(Tool::name).collect::<Vec<_>>(), ["wl-clipboard", "xclip"]);
    }

    #[test]
    fn x11_never_uses_wl_clipboard() {
        let t = order(false, true, Some((p("/wl-copy"), p("/wl-paste"))), Some(p("/xclip")));
        assert_eq!(t.iter().map(Tool::name).collect::<Vec<_>>(), ["xclip"]);
    }

    #[test]
    fn xclip_needs_an_x_server() {
        // Wayland without XWayland: xclip can't reach anything.
        let t = order(true, false, None, Some(p("/xclip")));
        assert!(t.is_empty());
    }

    #[test]
    fn nothing_installed_means_no_tools() {
        assert!(order(true, true, None, None).is_empty());
        assert!(write(&[], "hi").is_err());
    }

    #[test]
    fn wayland_write_sets_utf8_text_mime_type() {
        // Without --type, wl-copy sniffs short strings (e.g. "h") as
        // application/octet-stream and Linux apps refuse to paste them.
        let dir = scratch("wl-type");
        let args_out = dir.join("args");
        let body_out = dir.join("body");
        let wl = Tool::Wl {
            copy: fake(
                &dir,
                "wl-copy",
                &format!("printf '%s\\n' \"$@\" > '{}'; cat > '{}'", args_out.display(), body_out.display()),
            ),
            paste: fake(&dir, "wl-paste", "exit 1"),
        };
        assert_eq!(write(&[wl], "h"), Ok("wl-clipboard"));
        assert_eq!(std::fs::read_to_string(&args_out).unwrap(), "--type\ntext/plain;charset=utf-8\n");
        assert_eq!(std::fs::read_to_string(&body_out).unwrap(), "h");
    }

    #[test]
    fn write_moves_on_when_a_tool_fails() {
        // wl-copy is installed but fails (an X11 session, or no compositor
        // support), so xclip must take over: the bug in issue #4.
        let dir = scratch("write-fallback");
        let out = dir.join("xclip-got");
        let wl = Tool::Wl { copy: fake(&dir, "wl-copy", "cat >/dev/null; exit 1"), paste: fake(&dir, "wl-paste", "exit 1") };
        let x = Tool::Xclip(fake(&dir, "xclip", &format!("cat > '{}'", out.display())));
        assert_eq!(write(&[wl, x], "from the phone"), Ok("xclip"));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "from the phone");
    }

    #[test]
    fn write_reports_every_failure() {
        let dir = scratch("write-fail");
        let wl = Tool::Wl { copy: fake(&dir, "wl-copy", "exit 1"), paste: fake(&dir, "wl-paste", "exit 1") };
        let x = Tool::Xclip(fake(&dir, "xclip", "exit 2"));
        let e = write(&[wl, x], "hi").unwrap_err();
        assert!(e.contains("wl-clipboard") && e.contains("xclip"), "{e}");
    }

    #[test]
    fn write_gives_up_on_a_tool_that_hangs() {
        let dir = scratch("write-hang");
        let x = Tool::Xclip(fake(&dir, "xclip", "exec sleep 30"));
        let started = Instant::now();
        assert!(write(&[x], "hi").unwrap_err().contains("timed out"));
        assert!(started.elapsed() < TIMEOUT + Duration::from_secs(2));
    }

    #[test]
    fn read_returns_text_only_on_success() {
        let dir = scratch("read");
        assert_eq!(read(&Tool::Xclip(fake(&dir, "ok", "printf 'copied text'"))).as_deref(), Some("copied text"));
        assert_eq!(read(&Tool::Xclip(fake(&dir, "empty", "true"))), None);
        assert_eq!(read(&Tool::Xclip(fake(&dir, "fails", "printf partial; exit 1"))), None);
    }

    #[test]
    fn read_handles_a_large_clipboard() {
        // More than a pipe buffer: the tool must not stall writing it.
        let dir = scratch("read-large");
        let x = Tool::Xclip(fake(&dir, "xclip", "head -c 1000000 /dev/zero | tr '\\0' a"));
        assert_eq!(read(&x).map(|s| s.len()), Some(1_000_000));
    }

    #[test]
    fn pictures_are_not_sent_but_their_text_is() {
        let dir = scratch("read-clip");
        // Spreadsheet cells: offered as a picture and as text.
        let cells = "case \"$*\" in *TARGETS*) printf 'image/png\\nUTF8_STRING\\n';; *image*) printf PNG;; *) printf 'a\\tb';; esac";
        assert_eq!(read_clip(&Tool::Xclip(fake(&dir, "cells", cells))).as_deref(), Some(&b"a\tb"[..]));
        let picture = "case \"$*\" in *TARGETS*) printf 'image/png\\n';; *image*) printf PNG;; *) exit 1;; esac";
        assert_eq!(read_clip(&Tool::Xclip(fake(&dir, "picture", picture))), None);
    }

    #[test]
    fn secret_hint_is_recognised() {
        let dir = scratch("secret");
        let secret = Tool::Xclip(fake(&dir, "secret", &format!("printf 'TARGETS\\nUTF8_STRING\\n{SECRET_HINT}\\n'")));
        let plain = Tool::Xclip(fake(&dir, "plain", "printf 'TARGETS\\nUTF8_STRING\\n'"));
        assert!(is_secret(&secret));
        assert!(!is_secret(&plain));
    }

    /// wl-paste on GNOME, or on KDE Plasma 6.5+ with an older wl-clipboard.
    const NO_DATA_CONTROL: &str =
        "echo 'Watch mode requires a compositor that supports the wlroots data-control protocol' >&2; exit 1";

    #[tokio::test]
    async fn watch_falls_back_to_polling_xclip() {
        let dir = scratch("watch-fallback");
        let wl = Tool::Wl { copy: fake(&dir, "wl-copy", "exit 0"), paste: fake(&dir, "wl-paste", NO_DATA_CONTROL) };
        let x = Tool::Xclip(fake(&dir, "xclip", "true"));
        match watch(&[wl, x.clone()]).await {
            Ok(Watch::Poll(t)) => assert_eq!(t, x),
            _ => panic!("expected polling through xclip"),
        }
    }

    #[tokio::test]
    async fn watch_without_xclip_says_why() {
        let dir = scratch("watch-needs-xclip");
        let wl = Tool::Wl { copy: fake(&dir, "wl-copy", "exit 0"), paste: fake(&dir, "wl-paste", NO_DATA_CONTROL) };
        match watch(&[wl]).await {
            Err(Unwatchable::NeedsXclip(why)) => assert!(why.contains("data-control"), "{why}"),
            _ => panic!("expected NeedsXclip"),
        }
        assert!(matches!(watch(&[]).await, Err(Unwatchable::NoTool)));
    }

    #[tokio::test]
    async fn watch_uses_events_where_supported() {
        let dir = scratch("watch-events");
        // Prints a line per change and keeps running, like the real thing.
        let wl = Tool::Wl { copy: fake(&dir, "wl-copy", "exit 0"), paste: fake(&dir, "wl-paste", "echo; exec sleep 30") };
        match watch(&[wl]).await {
            Ok(Watch::Events { mut lines, child, .. }) => {
                assert_eq!(lines.next_line().await.unwrap(), Some(String::new()));
                drop(child); // kill_on_drop stops it
            }
            _ => panic!("expected change events"),
        }
    }
}
