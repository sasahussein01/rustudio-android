//! Built-in pure-Rust public reverse tunnel + permanent relay registration for
//! the MCP server (no Termux, no external binaries).
//! Uses `https://localtunnel.me/?new` and bridges incoming HTTP/SSE connections
//! straight to `127.0.0.1:<local_port>`, while MCP's Bearer token enforces
//! authentication on every request. Once live, automatically registers the
//! tunnel with the configured permanent relay so Claude and ChatGPT can use a
//! stable URL and Connect Code.

use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::settings::normalize_relay_url;

/// Re-register with the relay every 30 minutes so the mapping TTL never expires.
const RELAY_REREGISTER_INTERVAL: Duration = Duration::from_secs(30 * 60);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);
const RELAY_DELETE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default)]
pub struct TunnelState {
    pub running: bool,
    pub connecting: bool,
    pub public_url: Option<String>,
    pub error: Option<String>,
    pub permanent_url: Option<String>,
    pub relay_registered: bool,
    pub relay_error: Option<String>,
    /// The last self-check through the public URL: when it ran, and whether
    /// the URL answered. This is the keep-alive that notices a dead tunnel.
    pub last_check_at: Option<Instant>,
    pub last_check_ok: bool,
}

#[derive(Clone, Debug)]
struct RelayConfig {
    relay_url: String,
    connect_code: String,
    bearer_token: String,
}

impl RelayConfig {
    fn permanent_url(&self) -> String {
        let base = normalize_relay_url(&self.relay_url);
        format!("{}/api/mcp/{}", base.trim_end_matches('/'), self.connect_code)
    }

    fn register_endpoint(&self) -> String {
        let base = normalize_relay_url(&self.relay_url);
        format!("{}/api/register", base.trim_end_matches('/'))
    }
}

pub struct PublicTunnel {
    stop: Arc<AtomicBool>,
    unregistered: Arc<AtomicBool>,
    reregister_now: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    relay: Arc<Mutex<RelayConfig>>,
    local_port: u16,
}

impl PublicTunnel {
    pub fn start(
        local_port: u16,
        relay_url: String,
        connect_code: String,
        bearer_token: String,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let unregistered = Arc::new(AtomicBool::new(false));
        let reregister_now = Arc::new(AtomicBool::new(false));
        let cfg = RelayConfig {
            relay_url: normalize_relay_url(&relay_url),
            connect_code,
            bearer_token,
        };
        let permanent_url = Some(cfg.permanent_url());
        let state = Arc::new(Mutex::new(TunnelState {
            running: true,
            connecting: true,
            public_url: None,
            error: None,
            permanent_url,
            relay_registered: false,
            relay_error: None,
            last_check_at: None,
            last_check_ok: false,
        }));
        let relay = Arc::new(Mutex::new(cfg));

        let stop_bg = stop.clone();
        let rereg_bg = reregister_now.clone();
        let state_bg = state.clone();
        let relay_bg = relay.clone();
        thread::Builder::new()
            .name("mcp-public-tunnel".into())
            .spawn(move || run_tunnel(local_port, stop_bg, rereg_bg, state_bg, relay_bg))
            .ok();

        android_tunnel_service(true);
        Self {
            stop,
            unregistered,
            reregister_now,
            state,
            relay,
            local_port,
        }
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn snapshot(&self) -> TunnelState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Updates relay configuration (e.g. after regenerating `connect_code`,
    /// editing `relay_url`, or rotating the bearer token) and triggers an
    /// immediate re-registration while keeping the active tunnel running.
    pub fn update_relay(&self, relay_url: String, connect_code: String, bearer_token: String) {
        let new_cfg = RelayConfig {
            relay_url: normalize_relay_url(&relay_url),
            connect_code,
            bearer_token,
        };
        let old_cfg = if let Ok(mut guard) = self.relay.lock() {
            let prev = guard.clone();
            *guard = new_cfg.clone();
            Some(prev)
        } else {
            None
        };

        let was_registered = if let Ok(mut g) = self.state.lock() {
            let prev_reg = g.relay_registered;
            g.permanent_url = Some(new_cfg.permanent_url());
            g.relay_registered = false;
            g.relay_error = None;
            prev_reg
        } else {
            false
        };

        // Best-effort cleanup of the old key if key or relay changed.
        if was_registered {
            if let Some(old) = old_cfg {
                if old.connect_code != new_cfg.connect_code || old.relay_url != new_cfg.relay_url {
                    spawn_unregister(old);
                }
            }
        }

        self.reregister_now.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        android_tunnel_service(false);
        self.stop.store(true, Ordering::Relaxed);
        let was_registered = if let Ok(mut g) = self.state.lock() {
            let prev = g.relay_registered;
            g.running = false;
            g.connecting = false;
            g.relay_registered = false;
            prev
        } else {
            false
        };
        if !self.unregistered.swap(true, Ordering::Relaxed) && was_registered {
            if let Ok(cfg) = self.relay.lock() {
                spawn_unregister(cfg.clone());
            }
        }
    }
}

impl Drop for PublicTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Keeps the tunnel alive in the background: an Android foreground service
/// with a notification, a stop action and a partial wake lock
/// (McpTunnelService.java), started and stopped with the tunnel.
#[cfg(target_os = "android")]
fn android_tunnel_service(active: bool) {
    use jni::objects::JValue;
    use jni::{jni_sig, jni_str};
    let res = crate::android::jni::with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("setMcpTunnelServiceActive"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(active)],
        )?;
        Ok(())
    });
    if let Err(e) = res {
        log::warn!("mcp tunnel: could not update the foreground service (active={active}): {e}");
    } else {
        log::info!("mcp tunnel: foreground service active={active}");
    }
}

#[cfg(not(target_os = "android"))]
fn android_tunnel_service(_active: bool) {}

/// Opens Android's battery-optimisation page for this app: the setting that
/// decides whether the tunnel service survives with the screen off.
#[cfg(target_os = "android")]
pub fn open_battery_settings() {
    use jni::{jni_sig, jni_str};
    let res = crate::android::jni::with_activity(|env, activity| {
        env.call_method(activity, jni_str!("openBatteryOptimizationSettings"), jni_sig!("()V"), &[])?;
        Ok(())
    });
    if let Err(e) = res {
        log::warn!("mcp tunnel: could not open the battery settings: {e}");
    }
}

#[cfg(not(target_os = "android"))]
pub fn open_battery_settings() {}

fn run_tunnel(
    local_port: u16,
    stop: Arc<AtomicBool>,
    reregister_now: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    relay: Arc<Mutex<RelayConfig>>,
) {
    // Registration retries with a growing wait; a tunnel that stops answering
    // is rebuilt (a new public URL, and the relay hears about it).
    let mut backoff = Duration::from_secs(2);
    let desired = relay.lock().ok().and_then(|c| stable_subdomain(&c.connect_code));
    while !stop.load(Ordering::Relaxed) {
        match register_tunnel(desired.as_deref()) {
            Ok(reg) => {
                backoff = Duration::from_secs(2);
                if let Some(want) = desired.as_deref() {
                    if !reg.2.contains(&format!("//{want}.")) {
                        if let Ok(mut g) = state.lock() {
                            g.error = Some(format!(
                                "The tunnel could not get its usual address ({want}), so it is {} now. The permanent relay link still works; a direct link to the old address does not.",
                                reg.2
                            ));
                        }
                    }
                }
                run_session(reg, local_port, &stop, &reregister_now, &state, &relay);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(mut g) = state.lock() {
                    g.public_url = None;
                    g.connecting = true;
                    g.error = Some("The public tunnel stopped answering; opening a new one (the link's address changes).".into());
                }
            }
            Err(e) => {
                if let Ok(mut g) = state.lock() {
                    g.connecting = true;
                    g.error = Some(format!("{e}; retrying in {} s", backoff.as_secs()));
                }
                let until = Instant::now() + backoff;
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
    if let Ok(mut g) = state.lock() {
        g.running = false;
        g.connecting = false;
    }
}

/// Whether the public URL still reaches this window: our server answers a
/// token-less GET with 401 (or 405); localtunnel's own errors are 404/5xx.
fn public_url_healthy(mcp_url: &str) -> bool {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .into();
    match agent.get(mcp_url).header("bypass-tunnel-reminder", "true").call() {
        Ok(r) => matches!(r.status().as_u16(), 200 | 202 | 401 | 405),
        Err(_) => false,
    }
}

fn run_session(
    reg: (String, u16, String, usize),
    local_port: u16,
    stop: &Arc<AtomicBool>,
    reregister_now: &Arc<AtomicBool>,
    state: &Arc<Mutex<TunnelState>>,
    relay: &Arc<Mutex<RelayConfig>>,
) {
    let (host, remote_port, url, max_conn) = reg;
    let mcp_url = format!("{}/mcp", url.trim_end_matches('/'));
    let perm_url = relay.lock().ok().map(|c| c.permanent_url());
    if let Ok(mut g) = state.lock() {
        g.connecting = false;
        g.public_url = Some(mcp_url.clone());
        g.permanent_url = perm_url;
        g.error = None;
    }
    // Set when the session is over (stop, or the tunnel died): the workers
    // and the relay keeper watch this one.
    let sess = Arc::new(AtomicBool::new(false));

    // Dedicated relay keeper thread: registers immediately, refreshes every
    // 30 minutes so TTL never expires, and re-registers on config updates.
    // Relay errors never tear down the direct localtunnel bridge.
    let sess_relay = sess.clone();
    let rereg_relay = reregister_now.clone();
    let state_relay = state.clone();
    let relay_cfg = relay.clone();
    let mcp_url_relay = mcp_url.clone();
    let relay_handle = thread::Builder::new()
        .name("mcp-relay-keeper".into())
        .spawn(move || {
            run_relay_keeper(&mcp_url_relay, &sess_relay, &rereg_relay, &state_relay, &relay_cfg)
        })
        .ok();

    let pool_size = max_conn.clamp(1, 6);
    let mut workers = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        let sess_w = sess.clone();
        let host_w = host.clone();
        workers.push(thread::spawn(move || {
            while !sess_w.load(Ordering::Relaxed) {
                match TcpStream::connect((host_w.as_str(), remote_port)) {
                    Ok(remote) => {
                        let _ = remote.set_nodelay(true);
                        if bridge_once(remote, local_port, &sess_w).is_err() {
                            thread::sleep(Duration::from_millis(250));
                        }
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(600));
                    }
                }
            }
        }));
    }

    // Health watch: after a short grace, ask the public URL every 45 s; three
    // misses in a row end the session so run_tunnel opens a fresh one.
    let started = Instant::now();
    let mut last_check = Instant::now();
    let mut misses = 0u32;
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(250));
        if started.elapsed() < Duration::from_secs(20) || last_check.elapsed() < Duration::from_secs(45) {
            continue;
        }
        last_check = Instant::now();
        let healthy = public_url_healthy(&mcp_url);
        if let Ok(mut g) = state.lock() {
            g.last_check_at = Some(Instant::now());
            g.last_check_ok = healthy;
        }
        if healthy {
            misses = 0;
            if let Ok(mut g) = state.lock() {
                if g.error.is_some() {
                    g.error = None;
                }
            }
        } else {
            misses += 1;
            if let Ok(mut g) = state.lock() {
                g.error = Some(format!("The public URL did not answer ({misses}/3)"));
            }
            if misses >= 3 {
                break;
            }
        }
    }
    sess.store(true, Ordering::Relaxed);
    for w in workers {
        let _ = w.join();
    }
    if let Some(h) = relay_handle {
        let _ = h.join();
    }
}

fn run_relay_keeper(
    mcp_url: &str,
    stop: &AtomicBool,
    reregister_now: &AtomicBool,
    state: &Mutex<TunnelState>,
    relay: &Mutex<RelayConfig>,
) {
    let mut last_attempt: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let forced = reregister_now.swap(false, Ordering::Relaxed);
        let due = last_attempt.map_or(true, |t| t.elapsed() >= RELAY_REREGISTER_INTERVAL);
        if forced || due {
            let cfg = match relay.lock() {
                Ok(g) => g.clone(),
                Err(_) => break,
            };
            let res = register_with_relay(&cfg, mcp_url);
            last_attempt = Some(Instant::now());
            if !stop.load(Ordering::Relaxed) {
                if let Ok(mut g) = state.lock() {
                    g.permanent_url = Some(cfg.permanent_url());
                    match res {
                        Ok(()) => {
                            g.relay_registered = true;
                            g.relay_error = None;
                        }
                        Err(e) => {
                            g.relay_registered = false;
                            g.relay_error = Some(e);
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn register_with_relay(cfg: &RelayConfig, mcp_url: &str) -> Result<(), String> {
    if cfg.connect_code.is_empty() {
        return Err("Connect code is empty".into());
    }
    let endpoint = cfg.register_endpoint();
    let mut payload = serde_json::json!({
        "key": cfg.connect_code,
        "tunnelUrl": mcp_url,
    });
    // The token goes to the relay only when the person chose that.
    if !cfg.bearer_token.is_empty() {
        payload["token"] = serde_json::Value::String(cfg.bearer_token.clone());
    }
    let body = serde_json::to_string(&payload).map_err(|e| format!("JSON encode error: {e}"))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(RELAY_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let resp = agent
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| format!("Relay unreachable ({endpoint}): {e}"))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("Relay returned HTTP {status} ({endpoint})"))
    }
}

fn spawn_unregister(cfg: RelayConfig) {
    if cfg.connect_code.is_empty() {
        return;
    }
    thread::Builder::new()
        .name("mcp-relay-unregister".into())
        .spawn(move || {
            let endpoint = format!("{}?key={}", cfg.register_endpoint(), cfg.connect_code);
            let body = serde_json::json!({ "key": cfg.connect_code }).to_string();
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(RELAY_DELETE_TIMEOUT))
                .http_status_as_error(false)
                .build()
                .into();
            if let Ok(req) = ureq::http::Request::builder()
                .method("DELETE")
                .uri(&endpoint)
                .header("Content-Type", "application/json")
                .body(body)
            {
                let _ = agent.run(req);
            }
        })
        .ok();
}

/// The address this window asks localtunnel for on every reconnect, so the
/// link an agent was given keeps working: derived from the connect code, which
/// is stable for this install.
fn stable_subdomain(connect_code: &str) -> Option<String> {
    let mut s: String = connect_code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    if s.len() < 4 {
        return None;
    }
    s.truncate(14);
    Some(format!("rustudio-{s}"))
}

fn register_tunnel(desired: Option<&str>) -> Result<(String, u16, String, usize), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .into();
    let mut last_err = String::new();
    let mut endpoints: Vec<(&str, String)> = Vec::new();
    if let Some(sub) = desired {
        // Ask for the same name first: a reconnect that keeps the address is
        // the difference between an agent that stays connected and one that
        // is pointing at a dead URL.
        endpoints.push(("localtunnel.me", format!("https://localtunnel.me/?subdomain={sub}")));
        endpoints.push(("loca.lt", format!("https://loca.lt/?subdomain={sub}")));
    }
    endpoints.push(("localtunnel.me", "https://localtunnel.me/?new".to_string()));
    endpoints.push(("loca.lt", "https://loca.lt/?new".to_string()));
    for (host, endpoint) in endpoints {
        match agent.get(&endpoint).call() {
            Ok(mut resp) => {
                let body: serde_json::Value = resp
                    .body_mut()
                    .read_json()
                    .map_err(|e| format!("Invalid tunnel response: {e}"))?;
                let url = body
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Tunnel response missing url".to_string())?
                    .to_string();
                let port = body
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .ok_or_else(|| "Tunnel response missing port".to_string())?;
                let max_conn = body
                    .get("max_conn_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4) as usize;
                return Ok((host.to_string(), port, url, max_conn));
            }
            Err(e) => {
                last_err = format!("{endpoint}: {e}");
            }
        }
    }
    Err(format!("Could not open public tunnel ({last_err})"))
}

fn bridge_once(mut remote: TcpStream, local_port: u16, stop: &AtomicBool) -> io::Result<()> {
    use std::io::{Read, Write};
    // Wait for the first bytes from the remote client before connecting to the local MCP server.
    // Connecting eagerly causes the local HTTP server to time out idle pool sockets and drop the tunnel (503).
    let _ = remote.set_read_timeout(Some(Duration::from_millis(500)));
    let mut first = [0u8; 4096];
    let first_n = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match remote.read(&mut first) {
            Ok(0) => return Ok(()),
            Ok(n) => break n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    };
    let _ = remote.set_read_timeout(None);
    let mut local = TcpStream::connect(("127.0.0.1", local_port))?;
    let _ = local.set_nodelay(true);
    local.write_all(&first[..first_n])?;
    let mut r_in = remote.try_clone()?;
    let mut l_out = local.try_clone()?;
    let mut l_in = local;
    let mut r_out = remote;
    let t = thread::spawn(move || {
        let _ = io::copy(&mut r_in, &mut l_out);
        let _ = l_out.shutdown(std::net::Shutdown::Write);
    });
    if !stop.load(Ordering::Relaxed) {
        let _ = io::copy(&mut l_in, &mut r_out);
        let _ = r_out.shutdown(std::net::Shutdown::Write);
    }
    let _ = t.join();
    Ok(())
}
