//! Standalone Language Server — spawn and lifecycle management.
//!
//! Launches an isolated LS instance as a child process that the proxy fully owns.
//! In **headless** mode, the LS runs completely independently — no running
//! Antigravity app required. Extension server is disabled (`port=0`), CSRF is
//! self-generated, and MITM uses `HTTPS_PROXY` instead of iptables.

mod discovery;
mod spawn;
mod stub;

use std::process::Command;
use tracing::info;
use uuid::Uuid;

// Re-export public API
pub use spawn::StandaloneLS;

/// Default path to the LS binary.
const LS_BINARY_PATH: &str =
    "/usr/share/antigravity/resources/app/extensions/antigravity/bin/language_server_linux_x64";

/// App root for ANTIGRAVITY_EDITOR_APP_ROOT env var.
const APP_ROOT: &str = "/usr/share/antigravity/resources/app";

/// Data directory for the standalone LS.
const DATA_DIR: &str = "/tmp/antigravity-standalone";

/// System user for UID-scoped iptables isolation.
const LS_USER: &str = "antigravity-ls";

/// Path for the compiled dns_redirect.so preload library.
const DNS_REDIRECT_SO_PATH: &str = "/tmp/antigravity-dns-redirect.so";

/// Source file for the DNS redirect preload library (relative to binary).
const DNS_REDIRECT_C_SOURCE: &str = include_str!("../mitm/dns_redirect.c");

/// Config needed to bootstrap the standalone LS.
///
/// In normal mode, discovered from the running main LS.
/// In headless mode, generated entirely by the proxy.
pub struct MainLSConfig {
    pub extension_server_port: String,
    pub csrf: String,
}

/// Optional MITM proxy config for the standalone LS.
pub struct StandaloneMitmConfig {
    pub proxy_addr: String,   // Full URL with scheme, e.g. "http://127.0.0.1:8742"
    pub ca_cert_path: String, // path to MITM CA .pem
}

/// Generate a fully self-contained config for headless mode.
///
/// No running Antigravity instance needed — extension server is disabled
/// and CSRF is a random UUID.
pub fn generate_standalone_config() -> MainLSConfig {
    let csrf = Uuid::new_v4().to_string();
    info!(
        csrf_len = csrf.len(),
        "Generated standalone config (headless)"
    );
    MainLSConfig {
        extension_server_port: "0".to_string(), // disables extension server
        csrf,
    }
}

/// Discover only the extension_server_port and csrf_token from the running main LS.
///
/// This does NOT discover the HTTPS port — we don't need to talk to the real LS,
/// only steal its extension server connection info.
pub fn discover_main_ls_config() -> Result<MainLSConfig, String> {
    discovery::discover_main_ls_config()
}

/// Build the dns_redirect.so preload library if it doesn't already exist.
///
/// The library hooks `getaddrinfo()` via LD_PRELOAD to redirect Google API
/// domain lookups to 127.0.0.1. This is needed because the LS binary uses
/// CGO for DNS resolution (libc getaddrinfo) but raw syscalls for connect(),
/// so only DNS can be intercepted via LD_PRELOAD.
///
/// Returns the path to the .so on success, None on failure.
fn build_dns_redirect_so() -> Option<String> {
    let so_path = DNS_REDIRECT_SO_PATH;

    // Skip rebuild if already exists
    if std::path::Path::new(so_path).exists() {
        return Some(so_path.to_string());
    }

    // Write C source to a temp file
    let c_path = format!("{so_path}.c");
    if let Err(e) = std::fs::write(&c_path, DNS_REDIRECT_C_SOURCE) {
        tracing::warn!("Failed to write dns_redirect.c: {e}");
        return None;
    }

    // Compile: gcc -shared -fPIC -o dns_redirect.so dns_redirect.c -ldl
    let output = Command::new("gcc")
        .args(["-shared", "-fPIC", "-o", so_path, &c_path, "-ldl"])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            info!("Built dns_redirect.so at {so_path}");
            // Clean up source
            let _ = std::fs::remove_file(&c_path);
            Some(so_path.to_string())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::warn!("Failed to compile dns_redirect.so: {stderr}");
            None
        }
        Err(e) => {
            tracing::warn!("gcc not found, cannot build dns_redirect.so: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::discovery::find_free_port;
    use std::net::TcpListener;

    #[test]
    fn test_find_free_port() {
        let port = find_free_port().unwrap();
        assert!(port > 0);
        // Port should be available — try binding to it
        let listener = TcpListener::bind(format!("127.0.0.1:{port}"));
        assert!(listener.is_ok(), "Port {port} should be free");
    }
}
