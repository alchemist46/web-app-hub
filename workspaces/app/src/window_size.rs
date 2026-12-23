//! Window handling for non-isolated Chromium web apps: size memory and the
//! window class the desktop uses to group windows.
//!
//! These open inside the user's own browser, which neither restores the size of
//! `--app` windows nor honors `--window-size` when it is already running. It
//! also gives every window the `--class` it was *started* with, so all apps
//! would be grouped under whichever one started it. So `launch` stays alive
//! next to the window: it finds it over X11 (the desktop files force
//! `--ozone-platform=x11`), sets its class, restores the saved size and records
//! changes until the window is closed.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConfigureWindowAux, ConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const POLL: Duration = Duration::from_millis(500);
/// Short, so the window is resized before it is noticed at its default size.
const FAST_POLL: Duration = Duration::from_millis(10);
/// How long the browser may still override the restored size.
const SETTLE_TIME: Duration = Duration::from_secs(1);
const FIND_TIMEOUT: Duration = Duration::from_secs(30);

/// Start the browser, then give the app window it opens its own class and
/// remember its size (unless it starts maximized). Returns `false` without starting anything when that is not possible, so the caller
/// can `exec` the browser as usual.
pub fn run(browser_cmd: &[String]) -> bool {
    let maximized = browser_cmd.iter().any(|arg| arg == "--start-maximized");
    // Set on the app window only: passed to the browser, it would stick to all
    // its windows if this launch starts it.
    let class = browser_cmd
        .iter()
        .find_map(|arg| arg.strip_prefix("--class="));
    let Some(name) = window_name(browser_cmd) else {
        return false;
    };
    let Some(file) = size_file(&name) else {
        return false;
    };
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return false;
    };
    let root = conn.setup().roots[screen].root;

    let existing = find_windows(&conn, root, &name);
    let Ok(mut browser) = Command::new(&browser_cmd[0])
        .args(
            browser_cmd[1..]
                .iter()
                .filter(|arg| !arg.starts_with("--class=") && !arg.starts_with("--name=")),
        )
        .spawn()
    else {
        return false;
    };

    let started = Instant::now();
    let window = loop {
        let found = find_windows(&conn, root, &name);
        if let Some(window) = found.difference(&existing).next() {
            break Some(*window);
        }
        if started.elapsed() > FIND_TIMEOUT {
            break None;
        }
        sleep(FAST_POLL);
    };

    if let Some(window) = window {
        if let Some(class) = class {
            set_class(&conn, window, class);
        }
        if !maximized {
            track(&conn, window, &file);
        }
    }

    // When this launch started the browser itself, stay until it exits so the
    // desktop launcher keeps tracking it.
    let _ = browser.wait();
    true
}

/// Matches the `StartupWMClass` of the desktop file.
fn set_class(conn: &RustConnection, window: Window, class: &str) {
    // `WM_CLASS` holds the instance and class names, each null terminated.
    let value = format!("{class}\0{class}\0");
    let changed = conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        value.as_bytes(),
    );
    if changed.is_ok() {
        let _ = conn.flush();
    }
}

fn track(conn: &RustConnection, window: Window, file: &PathBuf) {
    let saved = std::fs::read_to_string(file)
        .ok()
        .and_then(|content| parse_size(&content));
    if let Some(size) = saved {
        restore(conn, window, size);
    }

    let mut last = saved;
    // Ends when the window is gone and its geometry can't be read anymore.
    while let Some(size) = geometry(conn, window) {
        if Some(size) != last && !is_maximized(conn, window) {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::write(file, format!("{}x{}", size.0, size.1)).is_ok() {
                last = Some(size);
            }
        }
        sleep(POLL);
    }
}

/// Resize right away, and again whenever the browser applies its own initial
/// bounds on top of it.
fn restore(conn: &RustConnection, window: Window, (width, height): (u32, u32)) {
    let aux = ConfigureWindowAux::new().width(width).height(height);
    let started = Instant::now();

    while started.elapsed() < SETTLE_TIME {
        match geometry(conn, window) {
            None => return,
            Some(size) if size != (width, height) => {
                if conn.configure_window(window, &aux).is_ok() {
                    let _ = conn.flush();
                }
            }
            Some(_) => {}
        }
        sleep(FAST_POLL);
    }
}

fn geometry(conn: &RustConnection, window: Window) -> Option<(u32, u32)> {
    let reply = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((u32::from(reply.width), u32::from(reply.height)))
}

/// Maximized, tiled vertically or fullscreen: not a size worth restoring.
fn is_maximized(conn: &RustConnection, window: Window) -> bool {
    let atom = |name: &str| {
        let reply = conn.intern_atom(false, name.as_bytes()).ok()?;
        Some(reply.reply().ok()?.atom)
    };
    let Some(state) = atom("_NET_WM_STATE") else {
        return false;
    };
    let states = [
        atom("_NET_WM_STATE_MAXIMIZED_VERT"),
        atom("_NET_WM_STATE_MAXIMIZED_HORZ"),
        atom("_NET_WM_STATE_FULLSCREEN"),
    ];
    conn.get_property(false, window, state, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| {
            reply
                .value32()
                .map(|mut values| values.any(|value| states.contains(&Some(value))))
        })
        .unwrap_or(false)
}

/// All windows below `root` whose `WM_CLASS` instance name belongs to the app.
fn find_windows(conn: &RustConnection, root: Window, name: &str) -> HashSet<Window> {
    let mut found = HashSet::new();
    let mut stack = vec![root];

    while let Some(window) = stack.pop() {
        let class = conn
            .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        if let Some(class) = class
            && let Some(instance) = class.value.split(|byte| *byte == 0).next()
            && String::from_utf8_lossy(instance).trim_end_matches('_') == name
        {
            found.insert(window);
        }
        if let Some(tree) = conn
            .query_tree(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            stack.extend(tree.children);
        }
    }

    found
}

/// The instance name Chromium gives the window of `--app=<url>`: the host and
/// path joined by `_`, with `/` replaced and trailing `_` dropped.
fn window_name(browser_cmd: &[String]) -> Option<String> {
    let url = browser_cmd
        .iter()
        .find_map(|arg| arg.strip_prefix("--app="))?;
    let url = url::Url::parse(url).ok()?;
    let name = format!("{}_{}", url.host_str()?, url.path()).replace('/', "_");
    Some(name.trim_end_matches('_').to_string())
}

fn size_file(name: &str) -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    Some(data_home.join("web-app-hub/window-sizes").join(name))
}

fn parse_size(content: &str) -> Option<(u32, u32)> {
    let (width, height) = content.trim().split_once('x')?;
    let size = (width.parse().ok()?, height.parse().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(url: &str) -> Option<String> {
        window_name(&["brave".to_string(), format!("--app={url}")])
    }

    #[test]
    fn names_windows_like_chromium() {
        assert_eq!(
            name("https://web.whatsapp.com").as_deref(),
            Some("web.whatsapp.com")
        );
        assert_eq!(
            name("https://mail.proton.me/u/1/inbox#category=primary").as_deref(),
            Some("mail.proton.me__u_1_inbox")
        );
    }

    #[test]
    fn parses_saved_size() {
        assert_eq!(parse_size("1600x1200\n"), Some((1600, 1200)));
        assert_eq!(parse_size("0x10"), None);
        assert_eq!(parse_size("garbage"), None);
    }
}
