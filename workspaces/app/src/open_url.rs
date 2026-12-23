//! Self-invoked `open-url` native messaging host and Chromium extension
//! installer.
//!
//! When a user clicks a link that opens a new normal browser window (e.g.
//! `target="_blank"`, middle-click, `Ctrl+Click`) inside an isolated Chromium
//! web app, Chromium normally opens that window inside the same isolated
//! `--user-data-dir` profile.
//!
//! To send those windows to the operating system's default browser instead,
//! `launch` installs:
//! - a tiny MV3 extension inside `<profile>/.web-app-hub-external-links/`,
//! - a shared executable wrapper at `$XDG_DATA_HOME/web-app-hub/open-url-host`,
//! - a Native Messaging Host manifest in the browser's user-level
//!   `NativeMessagingHosts` directory under `$XDG_CONFIG_HOME` (Chromium on
//!   Linux ignores `<user-data-dir>/NativeMessagingHosts/` and always resolves
//!   user manifests from the browser's default config directory).
//!
//! The manifest restricts access strictly to our fixed extension ID, which is
//! only loaded via `--load-extension` in isolated Web App Hub windows.
//!
//! OAuth/SSO login popups (`window.type === "popup"`) and internal browser
//! pages (`chrome://`, `brave://`, `vivaldi://`, etc., opened via `Ctrl+T`)
//! stay inside the isolated profile.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

const SUBCOMMAND: &str = "open-url";
const HOST_NAME: &str = "org.pvermeer.webapp_hub.open_url";
const HOST_MANIFEST_FILE: &str = "org.pvermeer.webapp_hub.open_url.json";
const HOST_WRAPPER_FILE: &str = "open-url-host";
const HOST_DIR_NAME: &str = "NativeMessagingHosts";
const EXTENSION_DIR_NAME: &str = ".web-app-hub-external-links";
const EXTENSION_ID: &str = "dhigjiclgegmkhchednnmiclcnhnhdbg";
const EXTENSION_PUBLIC_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAkPSks8fgOarwYGShcPwmsFZNQH/4Sa1NI7DP48FnboPqhiG5wk1D49PY7PlWf7902xsvoG251PZUlrFuSYBnQKUJ1uDqYWM2ljLecqXa7YDMtF+2oZdKnp6z01+TEpyAxlo7HOQybqb39RKTlpOnDGj13ReXECkTKNJ/UdJSVUz7xHmcEAEVSNW0GDCqZTGcKmhFJ2gsIVuSWqFU1VJX6PBkmqrhECHSRqaISQ0n2ccSHqmqeuCmmXwgUnFTzHv3hma2BE6Xxc5XvIBc1p9rQDYJ/3qqe/F2DG4ZkneQPIkspYSIKbs3yBZ+tH9dWGWWUoBJAgTxi1NVcMt6wgBh0wIDAQAB";
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

const EXTENSION_MANIFEST: &str = concat!(
    "{\n",
    "  \"manifest_version\": 3,\n",
    "  \"name\": \"Web App Hub External Link Handler\",\n",
    "  \"version\": \"1.0.6\",\n",
    "  \"description\": \"Opens new browser windows from isolated web apps in the OS default browser.\",\n",
    "  \"key\": \"",
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAkPSks8fgOarwYGShcPwmsFZNQH/4Sa1NI7DP48FnboPqhiG5wk1D49PY7PlWf7902xsvoG251PZUlrFuSYBnQKUJ1uDqYWM2ljLecqXa7YDMtF+2oZdKnp6z01+TEpyAxlo7HOQybqb39RKTlpOnDGj13ReXECkTKNJ/UdJSVUz7xHmcEAEVSNW0GDCqZTGcKmhFJ2gsIVuSWqFU1VJX6PBkmqrhECHSRqaISQ0n2ccSHqmqeuCmmXwgUnFTzHv3hma2BE6Xxc5XvIBc1p9rQDYJ/3qqe/F2DG4ZkneQPIkspYSIKbs3yBZ+tH9dWGWWUoBJAgTxi1NVcMt6wgBh0wIDAQAB",
    "\",\n",
    "  \"permissions\": [\"tabs\", \"nativeMessaging\"],\n",
    "  \"background\": {\n",
    "    \"service_worker\": \"background.js\"\n",
    "  },\n",
    "  \"content_scripts\": [\n",
    "    {\n",
    "      \"matches\": [\"http://*/*\", \"https://*/*\"],\n",
    "      \"js\": [\"content.js\"],\n",
    "      \"run_at\": \"document_start\",\n",
    "      \"all_frames\": true,\n",
    "      \"match_about_blank\": true,\n",
    "      \"match_origin_as_fallback\": true\n",
    "    },\n",
    "    {\n",
    "      \"matches\": [\"http://*/*\", \"https://*/*\"],\n",
    "      \"js\": [\"main_world.js\"],\n",
    "      \"run_at\": \"document_start\",\n",
    "      \"all_frames\": true,\n",
    "      \"match_about_blank\": true,\n",
    "      \"match_origin_as_fallback\": true,\n",
    "      \"world\": \"MAIN\"\n",
    "    }\n",
    "  ]\n",
    "}\n",
);

const EXTENSION_CONTENT_JS: &str = r##"(() => {
  const OPEN_EVENT = "__web_app_hub_open_url__";

  function isExternalHttpUrl(url) {
    return typeof url === "string" && (url.startsWith("http://") || url.startsWith("https://"));
  }

  function getBaseTarget() {
    const base = document.querySelector("base[target]");
    return base ? (base.getAttribute("target") || "").trim() : "";
  }

  function findAnchor(event) {
    const path = typeof event.composedPath === "function" ? event.composedPath() : [];
    for (const node of path) {
      if (node && node.nodeType === 1 && typeof node.tagName === "string") {
        const tag = node.tagName.toUpperCase();
        if (tag === "A" || tag === "AREA") {
          return node;
        }
      }
    }
    if (event.target && event.target.nodeType === 1 && typeof event.target.closest === "function") {
      return event.target.closest("a, area");
    }
    return null;
  }

  function resolveAnchorUrl(anchor, hrefAttr) {
    if (typeof anchor.href === "string" && anchor.href.length > 0) {
      return anchor.href;
    }
    try {
      return new URL(hrefAttr, window.location.href).href;
    } catch {
      return "";
    }
  }

  function openInDefaultBrowser(url) {
    if (!isExternalHttpUrl(url)) {
      return;
    }
    chrome.runtime.sendMessage({ type: "open_url", url }, (response) => {
      const err = chrome.runtime.lastError;
      if (err || !response || response.ok !== true) {
        console.error("Failed to open link in default browser:", err ? err.message : response);
      }
    });
  }

  function targetOpensNewWindow(target) {
    if (!target || target === "_self" || target === "_parent" || target === "_top") {
      return false;
    }
    if (target === "_blank") {
      return true;
    }
    // Named targets (e.g. "_new", "external") open a new window unless a frame
    // with that name already exists in the document.
    try {
      const escaped = typeof CSS !== "undefined" && typeof CSS.escape === "function"
        ? CSS.escape(target)
        : target.replace(/["\\]/g, "\\$&");
      return !document.querySelector(`iframe[name="${escaped}"], frame[name="${escaped}"]`);
    } catch {
      return true;
    }
  }

  function handleClick(event) {
    if (event.defaultPrevented) {
      return;
    }

    const isMiddleClick = event.type === "auxclick" && event.button === 1;
    const isLeftClick = event.type === "click" && event.button === 0;
    if (!isMiddleClick && !isLeftClick) {
      return;
    }

    const anchor = findAnchor(event);
    if (!anchor || anchor.hasAttribute("download")) {
      return;
    }

    const hrefAttr = anchor.getAttribute("href");
    if (!hrefAttr || hrefAttr.startsWith("#")) {
      return;
    }

    const url = resolveAnchorUrl(anchor, hrefAttr);
    if (!isExternalHttpUrl(url)) {
      return;
    }

    const target = ((anchor.getAttribute("target") || "").trim() || getBaseTarget()).toLowerCase();
    const hasNewWindowModifier = event.ctrlKey || event.metaKey || event.shiftKey;
    const opensNewTab = isMiddleClick || hasNewWindowModifier || targetOpensNewWindow(target);
    if (!opensNewTab) {
      return;
    }

    event.preventDefault();
    event.stopPropagation();
    event.stopImmediatePropagation();
    openInDefaultBrowser(url);
  }

  window.addEventListener("click", handleClick, true);
  window.addEventListener("auxclick", handleClick, true);

  window.addEventListener(OPEN_EVENT, (event) => {
    if (!navigator.userActivation || !navigator.userActivation.isActive) {
      return;
    }
    const url = event instanceof CustomEvent ? event.detail : null;
    if (isExternalHttpUrl(url)) {
      openInDefaultBrowser(url);
    }
  });
})();
"##;

const EXTENSION_MAIN_WORLD_JS: &str = r##"(() => {
  const OPEN_EVENT = "__web_app_hub_open_url__";

  function isExternalHttpUrl(url) {
    return typeof url === "string" && (url.startsWith("http://") || url.startsWith("https://"));
  }

  function dispatchOpenUrl(url) {
    window.dispatchEvent(new CustomEvent(OPEN_EVENT, { detail: url }));
  }

  function requestsPopupWindow(features) {
    if (typeof features !== "string" || features.trim().length === 0) {
      return false;
    }

    const tokens = features.toLowerCase().split(/[,\s]+/);
    for (const token of tokens) {
      if (!token) {
        continue;
      }
      const [rawKey, rawValue] = token.split("=");
      const key = (rawKey || "").trim();
      const value = (rawValue || "").trim();
      if (key === "popup") {
        if (value === "0" || value === "no" || value === "false") {
          continue;
        }
        return true;
      }
      if (
        key === "width" ||
        key === "height" ||
        key === "innerwidth" ||
        key === "innerheight" ||
        key === "left" ||
        key === "top" ||
        key === "screenx" ||
        key === "screeny"
      ) {
        return true;
      }
    }
    return false;
  }

  // Stand-in for `window.open()` without a URL, which sites use to navigate the
  // new window afterwards. No window is created unless the site asks for its
  // document (e.g. to build a print view).
  function deferredWindow(openRealWindow) {
    let realWindow = null;
    let closed = false;

    function navigate(value) {
      if (closed) {
        return;
      }
      try {
        const resolved = new URL(String(value), window.location.href).href;
        if (isExternalHttpUrl(resolved)) {
          closed = true;
          dispatchOpenUrl(resolved);
        }
      } catch {
        // Ignore unparseable URLs.
      }
    }

    const location = {
      get href() {
        return "about:blank";
      },
      set href(value) {
        navigate(value);
      },
      assign: navigate,
      replace: navigate,
    };

    return {
      opener: window,
      get closed() {
        return realWindow ? realWindow.closed : closed;
      },
      get location() {
        return realWindow ? realWindow.location : location;
      },
      set location(value) {
        if (realWindow) {
          realWindow.location = value;
        } else {
          navigate(value);
        }
      },
      get document() {
        realWindow = realWindow || openRealWindow();
        return realWindow ? realWindow.document : undefined;
      },
      focus() {
        realWindow?.focus();
      },
      blur() {},
      print() {
        realWindow?.print();
      },
      close() {
        closed = true;
        realWindow?.close();
      },
    };
  }

  const originalOpen = window.open;
  if (typeof originalOpen === "function") {
    window.open = function (rawUrl, target, features) {
      const normalizedTarget = typeof target === "string" ? target.trim().toLowerCase() : "";
      const opensNewTab =
        normalizedTarget !== "_self" &&
        normalizedTarget !== "_parent" &&
        normalizedTarget !== "_top";

      if (
        opensNewTab &&
        !requestsPopupWindow(features) &&
        navigator.userActivation &&
        navigator.userActivation.isActive
      ) {
        const url = rawUrl === undefined || rawUrl === null ? "" : String(rawUrl);
        if (url === "" || url === "about:blank") {
          const args = arguments;
          return deferredWindow(() => originalOpen.apply(this, args));
        }
        try {
          const resolved = new URL(url, window.location.href).href;
          if (isExternalHttpUrl(resolved)) {
            dispatchOpenUrl(resolved);
            return null;
          }
        } catch {
          // Fall through to the original window.open for unparseable URLs.
        }
      }

      return originalOpen.apply(this, arguments);
    };
  }

  // Some web apps (e.g. Proton Mail) open external links by creating a
  // detached <a target="_blank"> element and calling .click() on it, which
  // bypasses window/document click listeners.
  const originalClick = HTMLElement.prototype.click;
  if (typeof originalClick === "function") {
    HTMLElement.prototype.click = function () {
      if (
        this &&
        typeof this.tagName === "string" &&
        (this.tagName === "A" || this.tagName === "AREA") &&
        !this.hasAttribute("download") &&
        navigator.userActivation &&
        navigator.userActivation.isActive
      ) {
        const target = (this.getAttribute("target") || "").trim().toLowerCase();
        const rawHref = this.getAttribute("href");
        const opensNewWindow =
          target.length > 0 &&
          target !== "_self" &&
          target !== "_parent" &&
          target !== "_top";
        if (opensNewWindow && rawHref && !rawHref.startsWith("#")) {
          try {
            const resolved = new URL(rawHref, window.location.href).href;
            if (isExternalHttpUrl(resolved)) {
              dispatchOpenUrl(resolved);
              return;
            }
          } catch {
            // Fall through to native click for unparseable URLs.
          }
        }
      }
      return originalClick.apply(this, arguments);
    };
  }
})();
"##;

const EXTENSION_BACKGROUND_JS: &str = r#"const HOST_NAME = "org.pvermeer.webapp_hub.open_url";

const INTERNAL_PREFIXES = [
  "chrome://",
  "brave://",
  "vivaldi://",
  "edge://",
  "opera://",
  "chrome-extension://",
  "devtools://",
  "view-source:",
  "chrome-search://",
  "brave-search://",
  "file://",
];

// Tabs opened manually to an internal page (e.g. Ctrl+T -> chrome://newtab)
// stay inside the isolated profile so settings/extensions remain reachable.
const allowedTabIds = new Set();
// Prevent double-dispatch when both onCreated and onUpdated see the URL.
const redirectedTabIds = new Set();
// Track tabs known to live in a normal (tabbed) browser window.
const candidateTabIds = new Set();

function isExternalHttpUrl(url) {
  return typeof url === "string" && (url.startsWith("http://") || url.startsWith("https://"));
}

function isInternalUrl(url) {
  if (typeof url !== "string" || url.length === 0) {
    return false;
  }
  if (url === "about:blank") {
    return false;
  }
  if (url.startsWith("about:")) {
    return true;
  }
  return INTERNAL_PREFIXES.some((prefix) => url.startsWith(prefix));
}

function openExternalUrl(url, onDone) {
  chrome.runtime.sendNativeMessage(HOST_NAME, { url }, (response) => {
    const err = chrome.runtime.lastError;
    if (err || !response || response.ok !== true) {
      console.error("Failed to open link in default browser:", err ? err.message : response);
      onDone(false);
      return;
    }
    onDone(true);
  });
}

function handleTabUrl(tabId, url) {
  if (allowedTabIds.has(tabId) || redirectedTabIds.has(tabId)) {
    return;
  }
  if (!url || url === "about:blank") {
    return;
  }
  if (isInternalUrl(url)) {
    allowedTabIds.add(tabId);
    candidateTabIds.delete(tabId);
    return;
  }
  if (!isExternalHttpUrl(url)) {
    return;
  }

  redirectedTabIds.add(tabId);
  candidateTabIds.delete(tabId);

  openExternalUrl(url, (ok) => {
    if (!ok) {
      // Keep the tab open so the user never silently loses the clicked link.
      return;
    }

    chrome.tabs.remove(tabId, () => {
      void chrome.runtime.lastError;
    });
  });
}

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (!message || message.type !== "open_url" || !isExternalHttpUrl(message.url)) {
    return false;
  }

  openExternalUrl(message.url, (ok) => {
    sendResponse({ ok });
  });
  return true;
});

chrome.tabs.onCreated.addListener((tab) => {
  if (typeof tab.id !== "number" || typeof tab.windowId !== "number") {
    return;
  }

  const initialUrl = tab.pendingUrl || tab.url || "";
  if (isInternalUrl(initialUrl)) {
    allowedTabIds.add(tab.id);
    return;
  }

  chrome.windows.get(tab.windowId, (win) => {
    if (chrome.runtime.lastError || !win || win.type !== "normal") {
      // App windows and OAuth/login popups stay inside the isolated profile.
      return;
    }

    candidateTabIds.add(tab.id);
    handleTabUrl(tab.id, initialUrl);
  });
});

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (!candidateTabIds.has(tabId)) {
    return;
  }

  const url = changeInfo.url || tab.pendingUrl || tab.url || "";
  handleTabUrl(tabId, url);
});

chrome.tabs.onRemoved.addListener((tabId) => {
  allowedTabIds.delete(tabId);
  redirectedTabIds.delete(tabId);
  candidateTabIds.delete(tabId);
});
"#;

#[derive(Deserialize)]
struct OpenUrlRequest {
    url: String,
}

#[derive(Serialize)]
struct OpenUrlResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct NativeHostManifest {
    name: &'static str,
    description: &'static str,
    path: String,
    #[serde(rename = "type")]
    host_type: &'static str,
    allowed_origins: [String; 1],
}

/// Intercept an `open-url` invocation before any GTK/i18n setup. Returns
/// `false` for a normal GUI start so `main` proceeds. On an `open-url`
/// invocation this never returns.
pub fn maybe_run() -> bool {
    if std::env::args().nth(1).as_deref() != Some(SUBCOMMAND) {
        return false;
    }

    run_native_host();
}

/// Install or refresh the external-link handler extension inside `profile` and
/// register its native messaging host in the browser's user config directory.
/// Returns the extension directory to pass to `--load-extension=<dir>`, or
/// `None` if setup is skipped (e.g. for Flatpak or unrecognized browsers) or
/// fails.
pub fn setup_for_profile(profile: &Path, browser_cmd: &[String]) -> Option<PathBuf> {
    let browser_bin = browser_cmd.first()?;
    if browser_bin == "flatpak" {
        return None;
    }

    let host_subdir = native_messaging_hosts_subdir(browser_bin)?;
    let Some(config_home) = xdg_dir("XDG_CONFIG_HOME", ".config") else {
        eprintln!("web-app-hub: could not resolve config directory for external link handler");
        return None;
    };
    let Some(data_home) = xdg_dir("XDG_DATA_HOME", ".local/share") else {
        eprintln!("web-app-hub: could not resolve data directory for external link handler");
        return None;
    };
    let Ok(self_bin) = std::env::current_exe() else {
        eprintln!("web-app-hub: could not resolve own executable path for external link handler");
        return None;
    };

    let host_dir = config_home.join(host_subdir);
    let wrapper_dir = data_home.join("web-app-hub");

    match install_files(profile, &host_dir, &wrapper_dir, &self_bin) {
        Ok(ext_dir) => Some(ext_dir),
        Err(error) => {
            eprintln!("web-app-hub: failed to set up external link handler: {error}");
            None
        }
    }
}

/// Map a Chromium-based browser executable name (or path) to the relative
/// `NativeMessagingHosts` directory under `$XDG_CONFIG_HOME`.
fn native_messaging_hosts_subdir(browser_bin: &str) -> Option<&'static str> {
    let name = Path::new(browser_bin).file_name()?.to_str()?;
    match name {
        "brave-browser" | "brave" | "brave-bin" => {
            Some("BraveSoftware/Brave-Browser/NativeMessagingHosts")
        }
        "brave-origin" | "brave-origin-stable" => {
            Some("BraveSoftware/Brave-Origin/NativeMessagingHosts")
        }
        "chromium" | "chromium-browser" | "chromium-bin" | "ungoogled-chromium" => {
            Some("chromium/NativeMessagingHosts")
        }
        "google-chrome" | "google-chrome-stable" => Some("google-chrome/NativeMessagingHosts"),
        "vivaldi" | "vivaldi-stable" => Some("vivaldi/NativeMessagingHosts"),
        _ => None,
    }
}

fn xdg_dir(env_var: &str, home_fallback: &str) -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(env_var) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }

    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(home_fallback))
}

fn install_files(
    profile: &Path,
    host_dir: &Path,
    wrapper_dir: &Path,
    self_bin: &Path,
) -> io::Result<PathBuf> {
    cleanup_legacy_profile_host(profile);

    let ext_dir = profile.join(EXTENSION_DIR_NAME);
    fs::create_dir_all(&ext_dir)?;
    write_if_changed(&ext_dir.join("manifest.json"), EXTENSION_MANIFEST)?;
    write_if_changed(&ext_dir.join("background.js"), EXTENSION_BACKGROUND_JS)?;
    write_if_changed(&ext_dir.join("content.js"), EXTENSION_CONTENT_JS)?;
    write_if_changed(&ext_dir.join("main_world.js"), EXTENSION_MAIN_WORLD_JS)?;

    fs::create_dir_all(wrapper_dir)?;
    let wrapper_path = wrapper_dir.join(HOST_WRAPPER_FILE);
    let wrapper_script = format!(
        "#!/bin/sh\nexec {} {SUBCOMMAND} \"$@\"\n",
        shell_single_quote(&self_bin.to_string_lossy())
    );
    write_if_changed(&wrapper_path, &wrapper_script)?;
    fs::set_permissions(&wrapper_path, fs::Permissions::from_mode(0o755))?;

    fs::create_dir_all(host_dir)?;
    let host_manifest = NativeHostManifest {
        name: HOST_NAME,
        description: "Open external web app links in the OS default browser",
        path: wrapper_path.to_string_lossy().to_string(),
        host_type: "stdio",
        allowed_origins: [format!("chrome-extension://{EXTENSION_ID}/")],
    };
    let manifest_json = serde_json::to_string_pretty(&host_manifest)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_if_changed(&host_dir.join(HOST_MANIFEST_FILE), &manifest_json)?;

    // Keep public key constant tied to manifest text in debug checks.
    debug_assert!(EXTENSION_MANIFEST.contains(EXTENSION_PUBLIC_KEY));

    Ok(ext_dir)
}

/// Remove the unused `<profile>/NativeMessagingHosts/` files written by the
/// previous revision (Chromium on Linux ignores that directory when
/// `--user-data-dir` is set).
fn cleanup_legacy_profile_host(profile: &Path) {
    let legacy_dir = profile.join(HOST_DIR_NAME);
    let _ = fs::remove_file(legacy_dir.join(HOST_WRAPPER_FILE));
    let _ = fs::remove_file(legacy_dir.join(HOST_MANIFEST_FILE));
    let _ = fs::remove_dir(legacy_dir);
}

fn write_if_changed(path: &Path, content: &str) -> io::Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    fs::write(path, content)
}

fn shell_single_quote(value: &str) -> String {
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn run_native_host() -> ! {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Ok(Some(payload)) = read_message(&mut reader) {
        let response = handle_request(&payload);
        if write_message(&mut writer, &response).is_err() {
            break;
        }
    }

    std::process::exit(0);
}

fn handle_request(payload: &[u8]) -> OpenUrlResponse {
    let Ok(request) = serde_json::from_slice::<OpenUrlRequest>(payload) else {
        return OpenUrlResponse {
            ok: false,
            error: Some("invalid request payload".to_string()),
        };
    };

    if !is_allowed_url(&request.url) {
        return OpenUrlResponse {
            ok: false,
            error: Some("unsupported URL scheme".to_string()),
        };
    }

    match spawn_default_browser(&request.url) {
        Ok(()) => OpenUrlResponse {
            ok: true,
            error: None,
        },
        Err(error) => OpenUrlResponse {
            ok: false,
            error: Some(error.to_string()),
        },
    }
}

fn is_allowed_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    !rest.is_empty() && !url.chars().any(char::is_control)
}

fn spawn_default_browser(url: &str) -> io::Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn read_message(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len_bytes = [0u8; 4];
    match reader.read_exact(&mut len_bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }

    let len = u32::from_ne_bytes(len_bytes) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message exceeds size limit",
        ));
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn write_message(writer: &mut impl Write, response: &OpenUrlResponse) -> io::Result<()> {
    let bytes = serde_json::to_vec(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let len = u32::try_from(bytes.len())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_http_and_https_urls() {
        assert!(is_allowed_url("https://example.com/path?a=1#hash"));
        assert!(is_allowed_url("http://localhost:8080"));
    }

    #[test]
    fn rejects_non_http_and_empty_urls() {
        assert!(!is_allowed_url("file:///etc/passwd"));
        assert!(!is_allowed_url("javascript:alert(1)"));
        assert!(!is_allowed_url("https://"));
        assert!(!is_allowed_url("--new-window"));
        assert!(!is_allowed_url("https://example.com\nfoo"));
    }

    #[test]
    fn shell_quotes_paths_with_spaces_and_apostrophes() {
        assert_eq!(
            shell_single_quote("/run/media/user/New Volume/web-app-hub"),
            "'/run/media/user/New Volume/web-app-hub'"
        );
        assert_eq!(shell_single_quote("/tmp/it's/bin"), "'/tmp/it'\\''s/bin'");
    }

    #[test]
    fn maps_chromium_browsers_to_native_messaging_dirs() {
        assert_eq!(
            native_messaging_hosts_subdir("brave-browser"),
            Some("BraveSoftware/Brave-Browser/NativeMessagingHosts")
        );
        assert_eq!(
            native_messaging_hosts_subdir("/usr/bin/brave-origin"),
            Some("BraveSoftware/Brave-Origin/NativeMessagingHosts")
        );
        assert_eq!(
            native_messaging_hosts_subdir("chromium"),
            Some("chromium/NativeMessagingHosts")
        );
        assert_eq!(
            native_messaging_hosts_subdir("ungoogled-chromium"),
            Some("chromium/NativeMessagingHosts")
        );
        assert_eq!(
            native_messaging_hosts_subdir("google-chrome-stable"),
            Some("google-chrome/NativeMessagingHosts")
        );
        assert_eq!(
            native_messaging_hosts_subdir("vivaldi-stable"),
            Some("vivaldi/NativeMessagingHosts")
        );
        assert_eq!(native_messaging_hosts_subdir("firefox"), None);
    }

    #[test]
    fn round_trips_native_message_framing() {
        let mut buf = Vec::new();
        let response = OpenUrlResponse {
            ok: true,
            error: None,
        };
        write_message(&mut buf, &response).expect("write failed");

        let mut cursor = io::Cursor::new(buf);
        let decoded = read_message(&mut cursor)
            .expect("read failed")
            .expect("missing payload");
        let parsed: serde_json::Value = serde_json::from_slice(&decoded).expect("invalid json");
        assert_eq!(parsed, serde_json::json!({ "ok": true }));
    }

    #[test]
    fn install_files_writes_expected_structure_and_cleans_legacy() {
        let base = std::env::temp_dir().join(format!("wah-open-url-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let profile = base.join("profile");
        let host_dir = base.join("config/BraveSoftware/Brave-Browser/NativeMessagingHosts");
        let wrapper_dir = base.join("data/web-app-hub");

        let legacy_dir = profile.join(HOST_DIR_NAME);
        fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        fs::write(legacy_dir.join(HOST_WRAPPER_FILE), "old").expect("write legacy wrapper");
        fs::write(legacy_dir.join(HOST_MANIFEST_FILE), "{}").expect("write legacy manifest");

        let ext_dir = install_files(
            &profile,
            &host_dir,
            &wrapper_dir,
            Path::new("/usr/bin/web-app-hub"),
        )
        .expect("install failed");
        assert!(ext_dir.join("manifest.json").is_file());
        assert!(ext_dir.join("background.js").is_file());
        assert!(ext_dir.join("content.js").is_file());
        assert!(ext_dir.join("main_world.js").is_file());
        assert!(!legacy_dir.exists());

        let wrapper = wrapper_dir.join(HOST_WRAPPER_FILE);
        let host_manifest_path = host_dir.join(HOST_MANIFEST_FILE);
        assert!(wrapper.is_file());
        assert!(host_manifest_path.is_file());

        let mode = fs::metadata(&wrapper)
            .expect("wrapper metadata")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);

        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&host_manifest_path).expect("read host manifest"),
        )
        .expect("parse host manifest");
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(manifest["path"], wrapper.to_string_lossy().as_ref());
        assert_eq!(
            manifest["allowed_origins"][0],
            format!("chrome-extension://{EXTENSION_ID}/")
        );

        let _ = fs::remove_dir_all(&base);
    }
}
