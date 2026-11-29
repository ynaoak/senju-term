//! SSH shell sessions backed by russh (pure Rust — no OpenSSL/libssh2 to
//! link, which keeps Windows/macOS/Linux builds uniform).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use russh::client::{self, Handle};
use russh::keys::known_hosts::learn_known_hosts_path;
use russh::keys::{check_known_hosts_path, load_secret_key, HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh::{Channel, ChannelMsg, ChannelStream, Disconnect};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

use super::forward::{parse_forward_spec, ForwardSpec};
use super::{EventSink, SessionError, SessionMap, SshSecrets};
use crate::models::{SshAuthMethod, SshHost};

/// Write side of an established SSH shell. Shared so the manager can await
/// writes without holding the session-map lock.
pub(crate) struct SshWriter {
    write_half: russh::ChannelWriteHalf<client::Msg>,
    handle: Handle<Client>,
}

/// The channel's read half, handed back rather than pumped immediately so
/// `SessionManager` can register the session before any `data`/`exit` event
/// can fire. See [`super::local::LocalReader`] for why that ordering matters
/// (the reader is what removes the session from the map, so running it first
/// would strand the entry there permanently).
pub(crate) struct SshReader {
    read_half: russh::ChannelReadHalf,
}

impl SshReader {
    /// Pumps channel output to the sink until the channel closes, then drops
    /// the session from the map and announces the exit. Call only after the
    /// session has been inserted into `sessions`.
    pub fn start(self, id: String, sink: Arc<dyn EventSink>, sessions: SessionMap) {
        let mut read_half = self.read_half;
        tokio::spawn(async move {
            let mut code = 0i32;
            let mut saw_exit_status = false;
            while let Some(msg) = read_half.wait().await {
                match msg {
                    ChannelMsg::Data { data } => sink.data(&id, &data),
                    ChannelMsg::ExtendedData { data, .. } => sink.data(&id, &data),
                    ChannelMsg::ExitStatus { exit_status } => {
                        code = exit_status as i32;
                        saw_exit_status = true;
                    }
                    _ => {}
                }
            }
            // If the channel closed without the server sending an exit status,
            // the connection dropped rather than the shell exiting cleanly.
            // Report a sentinel so the UI can distinguish "disconnected" from a
            // normal exit instead of showing a misleading code 0.
            let final_code = if saw_exit_status { code } else { -1 };
            sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            sink.exit(&id, final_code);
        });
    }
}

pub(crate) struct SshSession {
    writer: Arc<AsyncMutex<SshWriter>>,
    /// The Tokio runtime handle captured at connect time (inside the async
    /// context). `kill` spawns the graceful-disconnect task onto this handle
    /// rather than the ambient runtime, so it is safe to call from a plain
    /// thread — e.g. Tauri's window `Destroyed` handler, which runs on the
    /// GUI thread outside any runtime. Using `tokio::spawn` there would panic
    /// with "there is no reactor running".
    runtime: tokio::runtime::Handle,
    /// Listener tasks for this session's locally-bound forwards (`-L`, `-D`).
    /// Aborted on drop, so forwards stop both on explicit kill and when the
    /// channel closes on its own (the reader task removes the session from
    /// the map, dropping this struct).
    ///
    /// `-R` has nothing here on purpose: its listener belongs to the server,
    /// which drops it when the connection goes away. There is no local task
    /// to abort and no `cancel_tcpip_forward` to send — by the time this
    /// struct drops, the connection carrying that request is already gone.
    forward_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Intermediate jump-host handles for a multi-hop connection, kept alive
    /// so their tunnels stay open for the session's lifetime. Dropping them
    /// (on session close) tears the tunnels down; the target handle in
    /// `writer` drops first (declared earlier), closing the shell channel
    /// before its underlying tunnel goes away.
    #[allow(dead_code)]
    jump_handles: Vec<Handle<Client>>,
}

impl Drop for SshSession {
    fn drop(&mut self) {
        for task in &self.forward_tasks {
            task.abort();
        }
    }
}

/// Outcome of the known_hosts check for the key presented during key
/// exchange. Stashed by `Client::check_server_key` (which can only return a
/// bool/`russh::Error`) so `SshSession::connect` can turn a failed handshake
/// into a precise, user-facing `SessionError` afterwards.
enum HostKeyOutcome {
    /// The host is not present in known_hosts at all.
    Unknown { key_type: String, fingerprint: String },
    /// The host is present, but under a *different* key — a possible MITM.
    Mismatch {
        line: usize,
        key_type: String,
        fingerprint: String,
    },
    /// The host is still unknown, and the caller supplied a fingerprint the
    /// user approved during a *previous* handshake (the first TOFU prompt
    /// round-trip), but the key presented THIS handshake doesn't match it.
    /// This is exactly the TOCTOU window a MITM could exploit by relaying the
    /// real key on the first handshake and substituting its own on the
    /// second — so it is never learned and never accepted.
    FingerprintMismatch {
        key_type: String,
        expected: String,
        actual: String,
    },
    /// known_hosts could not be read/parsed/written for some other reason.
    VerifyError(String),
}

/// Result of comparing a presented key against a known_hosts file, isolated
/// from russh's `Handler` plumbing so the matching logic can be unit tested
/// directly against a temp file.
#[derive(Debug, PartialEq)]
enum HostKeyCheck {
    Match,
    Unknown,
    Mismatch { line: usize },
    VerifyError(String),
}

fn check_host_key(host: &str, port: u16, pubkey: &PublicKey, known_hosts_path: &Path) -> HostKeyCheck {
    match check_known_hosts_path(host, port, pubkey, known_hosts_path) {
        Ok(true) => HostKeyCheck::Match,
        Ok(false) => HostKeyCheck::Unknown,
        Err(russh::keys::Error::KeyChanged { line }) => HostKeyCheck::Mismatch { line },
        Err(e) => HostKeyCheck::VerifyError(e.to_string()),
    }
}

/// Result of resolving a `HostKeyCheck::Unknown` host against an
/// `expected_fingerprint` (or the lack of one). This is the crux of the
/// TOCTOU fix: it is a plain, synchronous function — independent of russh's
/// async `Handler` plumbing — so the fingerprint-matching logic itself can
/// be unit tested directly against a temp known_hosts file, with no fake SSH
/// server required.
#[derive(Debug, PartialEq)]
enum UnknownHostResolution {
    /// The presented key's own SHA256 fingerprint matched
    /// `expected_fingerprint` exactly; it has been learned into known_hosts.
    Learned,
    /// No `expected_fingerprint` was supplied at all: report the key back to
    /// the caller (typically to show a TOFU confirmation prompt) rather than
    /// auto-trusting it.
    ReportUnknown { key_type: String, fingerprint: String },
    /// An `expected_fingerprint` was supplied but did NOT match the key
    /// actually presented. **Fail closed**: nothing is learned or accepted.
    /// This is exactly the case a MITM hits by relaying the real key on a
    /// first handshake (which the user approves) and substituting its own
    /// key on the second.
    FingerprintMismatch {
        key_type: String,
        expected: String,
        actual: String,
    },
    /// known_hosts could not be written.
    WriteError(String),
}

fn resolve_unknown_host(
    host: &str,
    port: u16,
    pubkey: &PublicKey,
    known_hosts_path: &Path,
    expected_fingerprint: Option<&str>,
) -> UnknownHostResolution {
    let (key_type, actual_fingerprint) = describe_key(pubkey);
    match expected_fingerprint {
        Some(expected) if expected == actual_fingerprint => {
            match learn_known_hosts_path(host, port, pubkey, known_hosts_path) {
                Ok(()) => UnknownHostResolution::Learned,
                Err(e) => UnknownHostResolution::WriteError(format!(
                    "known_hosts への書き込みに失敗しました: {e}"
                )),
            }
        }
        Some(expected) => UnknownHostResolution::FingerprintMismatch {
            key_type,
            expected: expected.to_string(),
            actual: actual_fingerprint,
        },
        None => UnknownHostResolution::ReportUnknown {
            key_type,
            fingerprint: actual_fingerprint,
        },
    }
}

/// `ssh-ed25519` style algorithm name and `SHA256:...` fingerprint, the same
/// shorthand OpenSSH prints when it meets an unfamiliar host key.
fn describe_key(pubkey: &PublicKey) -> (String, String) {
    (
        pubkey.algorithm().to_string(),
        pubkey.fingerprint(HashAlg::Sha256).to_string(),
    )
}

/// Default known_hosts location (`~/.ssh/known_hosts`), used whenever the
/// caller doesn't supply an explicit path (tests use a tempfile instead so
/// they never touch a real home directory).
pub(crate) fn default_known_hosts_path() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".ssh").join("known_hosts")
}

/// Upper bound on the TCP connect + SSH handshake, and separately on the
/// authentication exchange. Keepalive only starts once the session is up, so
/// without this a black-holed IP or a hung/malicious server would stall the
/// connect and "接続テスト" buttons indefinitely.
const SSH_STAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Where a `-R` forward should deliver: the local address this side connects
/// to when the server hands us a connection it accepted.
#[derive(Debug, Clone)]
struct RemoteTarget {
    host: String,
    port: u16,
}

/// Remote forwards active on one hop's connection, keyed by the port the
/// **server** is listening on.
///
/// It has to be shared rather than owned because of the order russh forces:
/// the handler is moved into the session at connect time, but `tcpip_forward`
/// — which is what tells us the server actually granted the port — can only be
/// called afterwards, on the `Handle`. So the handler holds one end and
/// `finish_shell_session` fills in the other once the requests succeed.
type RemoteForwards = Arc<StdMutex<HashMap<u32, RemoteTarget>>>;

struct Client {
    host: String,
    port: u16,
    /// `-R` targets for this connection; empty for jump hops, which never
    /// carry forwards of their own.
    remote_forwards: RemoteForwards,
    /// `Some(fp)` means: the host was unknown on a *prior* handshake, the UI
    /// showed the user fingerprint `fp`, and the user approved it. The key
    /// presented on THIS handshake is only trusted (and learned) if its own
    /// SHA256 fingerprint matches `fp` exactly — this is what closes the
    /// TOCTOU gap between "user looked at a fingerprint" and "we saved a
    /// key". `None` means no prior approval exists; an unknown host must be
    /// reported back to the UI instead of being auto-trusted.
    expected_fingerprint: Option<String>,
    known_hosts_path: PathBuf,
    outcome: Arc<StdMutex<Option<HostKeyOutcome>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    /// A connection arrived on a port the server is forwarding for us
    /// (`ssh -R`). Connect to the matching local target and pump.
    ///
    /// The port is looked up rather than trusted: a server can open a
    /// forwarded-tcpip channel naming any port it likes, and honouring one we
    /// never requested would let it reach arbitrary services on this machine
    /// through a tunnel the user only meant to point at one of them. An
    /// unknown port drops the channel.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        // `connected_port` is what the server bound. When the request asked
        // for a fixed port that is the port we asked for; the lookup is what
        // makes an unrequested one a no-op.
        let target = self
            .remote_forwards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&connected_port)
            .cloned();
        let Some(target) = target else {
            // Dropping the channel is the whole defence: say nothing, connect
            // nowhere. There is no session sink to report to at this layer.
            return Ok(());
        };
        tokio::spawn(async move {
            // A refused local connection just drops the channel, the same
            // thing OpenSSH does when nothing is listening on the target.
            if let Ok(mut tcp) =
                tokio::net::TcpStream::connect((target.host.as_str(), target.port)).await
            {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
            }
        });
        Ok(())
    }

    /// OpenSSH-compatible known_hosts (TOFU) verification:
    /// - key matches the recorded entry → accept
    /// - key present under a different key → **always** reject (possible
    ///   MITM), regardless of `expected_fingerprint`
    /// - host not recorded at all:
    ///   - `expected_fingerprint` is `Some(fp)` and the presented key's own
    ///     SHA256 fingerprint equals `fp` exactly → learn it and accept
    ///     (the key the user approved is provably the key we are about to
    ///     trust)
    ///   - `expected_fingerprint` is `Some(fp)` but the fingerprints differ →
    ///     **fail closed**: never learn, never accept. This is the case a
    ///     MITM would hit by presenting a different key on the second
    ///     handshake than the one relayed (and approved) on the first.
    ///   - `expected_fingerprint` is `None` → reject with enough detail
    ///     (algorithm + SHA256 fingerprint) for the caller to prompt the user
    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        match check_host_key(&self.host, self.port, server_public_key, &self.known_hosts_path) {
            HostKeyCheck::Match => Ok(true),
            HostKeyCheck::Mismatch { line } => {
                let (key_type, fingerprint) = describe_key(server_public_key);
                *self.outcome.lock().unwrap() = Some(HostKeyOutcome::Mismatch {
                    line,
                    key_type,
                    fingerprint,
                });
                Err(russh::Error::KeyChanged { line })
            }
            HostKeyCheck::VerifyError(msg) => {
                *self.outcome.lock().unwrap() = Some(HostKeyOutcome::VerifyError(msg));
                Ok(false)
            }
            HostKeyCheck::Unknown => match resolve_unknown_host(
                &self.host,
                self.port,
                server_public_key,
                &self.known_hosts_path,
                self.expected_fingerprint.as_deref(),
            ) {
                UnknownHostResolution::Learned => Ok(true),
                UnknownHostResolution::FingerprintMismatch {
                    key_type,
                    expected,
                    actual,
                } => {
                    // The key presented now does NOT match the fingerprint
                    // the user approved earlier. Never learn it, never
                    // accept it — no `Ok(true)` fallback here.
                    *self.outcome.lock().unwrap() = Some(HostKeyOutcome::FingerprintMismatch {
                        key_type,
                        expected,
                        actual,
                    });
                    Ok(false)
                }
                UnknownHostResolution::ReportUnknown { key_type, fingerprint } => {
                    *self.outcome.lock().unwrap() = Some(HostKeyOutcome::Unknown {
                        key_type,
                        fingerprint,
                    });
                    Ok(false)
                }
                UnknownHostResolution::WriteError(msg) => {
                    *self.outcome.lock().unwrap() = Some(HostKeyOutcome::VerifyError(msg.clone()));
                    Err(russh::Error::from(std::io::Error::other(msg)))
                }
            },
        }
    }
}

/// Turns a failed `client::connect` (whose only signal is `check_server_key`
/// returning `false`/`Err`) into the precise `SessionError` the UI needs,
/// using the details `Client::check_server_key` stashed along the way plus the
/// hop identity (`host_id`/`host`/`port`) so a multi-hop trust prompt can name
/// and re-approve exactly the hop that was unknown.
fn host_key_error(
    e: russh::Error,
    outcome: &StdMutex<Option<HostKeyOutcome>>,
    host_id: &str,
    host: &str,
    port: u16,
) -> SessionError {
    match outcome.lock().unwrap().take() {
        Some(HostKeyOutcome::Unknown { key_type, fingerprint }) => SessionError::UnknownHostKey {
            host_id: host_id.into(),
            host: host.into(),
            port,
            key_type,
            fingerprint,
        },
        Some(HostKeyOutcome::Mismatch {
            line,
            key_type,
            fingerprint,
        }) => SessionError::HostKeyMismatch {
            host_id: host_id.into(),
            host: host.into(),
            port,
            line,
            key_type,
            fingerprint,
        },
        Some(HostKeyOutcome::FingerprintMismatch {
            key_type,
            expected,
            actual,
        }) => SessionError::FingerprintMismatch {
            host_id: host_id.into(),
            host: host.into(),
            port,
            key_type,
            expected,
            actual,
        },
        Some(HostKeyOutcome::VerifyError(msg)) => {
            SessionError::Ssh(format!("known_hosts の検証に失敗しました: {msg}"))
        }
        None => SessionError::Ssh(format!("connect failed: {e}")),
    }
}

/// One resolved hop in a connection chain: the host to reach, the secrets to
/// authenticate with, and (for a re-connect after a TOFU prompt) the
/// fingerprint the user approved for this exact host.
pub(crate) struct ChainHop {
    pub host: SshHost,
    pub secrets: SshSecrets,
    pub expected_fingerprint: Option<String>,
}

/// A hop's transport: the first hop dials a real TCP socket; every later hop
/// rides a direct-tcpip channel opened on the previous hop (nested tunnels —
/// this is what makes multi-hop / ProxyJump work).
enum HopTransport {
    Tcp,
    /// Boxed: a channel stream is far larger than the unit `Tcp` variant, so
    /// storing it inline would bloat every `HopTransport`.
    Stream(Box<ChannelStream<client::Msg>>),
}

fn ssh_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        keepalive_interval: Some(std::time::Duration::from_secs(30)),
        ..Default::default()
    })
}

/// Connects to and authenticates one hop, verifying its host key against
/// known_hosts (same fail-closed TOFU rules as a direct connect). Returns the
/// live `Handle` on success.
async fn establish_hop(
    hop: &ChainHop,
    known_hosts_path: PathBuf,
    transport: HopTransport,
) -> Result<(Handle<Client>, RemoteForwards), SessionError> {
    let host = &hop.host;
    let outcome = Arc::new(StdMutex::new(None));
    // Empty for now; only the target hop's copy is ever filled in, once
    // `finish_shell_session` knows which ports the server granted.
    let remote_forwards: RemoteForwards = Arc::new(StdMutex::new(HashMap::new()));
    let handler = Client {
        host: host.host.clone(),
        port: host.port,
        remote_forwards: remote_forwards.clone(),
        expected_fingerprint: hop.expected_fingerprint.clone(),
        known_hosts_path,
        outcome: outcome.clone(),
    };

    let connect = async {
        match transport {
            HopTransport::Tcp => {
                client::connect(ssh_config(), (host.host.as_str(), host.port), handler).await
            }
            HopTransport::Stream(stream) => {
                client::connect_stream(ssh_config(), *stream, handler).await
            }
        }
    };

    let mut handle = match tokio::time::timeout(SSH_STAGE_TIMEOUT, connect).await {
        Ok(res) => res.map_err(|e| host_key_error(e, &outcome, &host.id, &host.host, host.port))?,
        Err(_) => return Err(SessionError::Ssh("接続がタイムアウトしました".into())),
    };

    match tokio::time::timeout(SSH_STAGE_TIMEOUT, authenticate(&mut handle, host, &hop.secrets)).await
    {
        Ok(res) => res?,
        Err(_) => return Err(SessionError::Ssh("認証がタイムアウトしました".into())),
    }
    Ok((handle, remote_forwards))
}

impl SshSession {
    /// Direct (single-hop) connect. Connects, authenticates, opens a shell
    /// channel and starts the host's local port forwards. Returns the session,
    /// the not-yet-running [`SshReader`] — see that type for why output
    /// pumping only begins once the caller has registered the session — and
    /// any port-forward banner lines to show in the terminal.
    pub async fn connect(
        host: &SshHost,
        secrets: SshSecrets,
        cols: u16,
        rows: u16,
        expected_fingerprint: Option<String>,
        known_hosts_path: PathBuf,
    ) -> Result<(Self, SshReader, Vec<String>), SessionError> {
        let hop = ChainHop { host: host.clone(), secrets, expected_fingerprint };
        let (handle, remote_forwards) =
            establish_hop(&hop, known_hosts_path, HopTransport::Tcp).await?;
        Self::finish_shell_session(handle, remote_forwards, Vec::new(), host, cols, rows).await
    }

    /// Multi-hop connect (ProxyJump). `chain` is ordered `[jump1, .., jumpN,
    /// target]`; each hop after the first is reached over a direct-tcpip
    /// tunnel opened on the previous hop. Intermediate `Handle`s are kept
    /// alive for the session's lifetime so the tunnels stay open.
    pub async fn connect_chain(
        chain: Vec<ChainHop>,
        cols: u16,
        rows: u16,
        known_hosts_path: PathBuf,
    ) -> Result<(Self, SshReader, Vec<String>), SessionError> {
        assert!(!chain.is_empty(), "connect_chain requires at least the target");
        let mut handles: Vec<Handle<Client>> = Vec::with_capacity(chain.len());
        // Only the last hop's registry matters: forwards belong to the target
        // host, and jump hops never carry any of their own.
        let mut target_forwards: Option<RemoteForwards> = None;
        for (i, hop) in chain.iter().enumerate() {
            let transport = if i == 0 {
                HopTransport::Tcp
            } else {
                // Open the next hop's tunnel through the hop we just built.
                let prev = &handles[i - 1];
                let channel = prev
                    .channel_open_direct_tcpip(hop.host.host.as_str(), hop.host.port as u32, "127.0.0.1", 0)
                    .await
                    .map_err(|e| {
                        SessionError::Ssh(format!(
                            "踏み台 {} 経由のトンネルを開けません: {e}",
                            chain[i - 1].host.name.as_str()
                        ))
                    })?;
                HopTransport::Stream(Box::new(channel.into_stream()))
            };
            let (handle, remote_forwards) =
                establish_hop(hop, known_hosts_path.clone(), transport).await?;
            target_forwards = Some(remote_forwards);
            handles.push(handle);
        }
        // Last handle is the target; everything before it are the jump hops.
        let target_handle = handles.pop().expect("chain non-empty");
        let target_forwards = target_forwards.expect("chain non-empty");
        let target = &chain.last().expect("chain non-empty").host;
        Self::finish_shell_session(target_handle, target_forwards, handles, target, cols, rows)
            .await
    }

    /// Shared tail: opens the shell channel on the (already authenticated)
    /// target handle, starts local port forwards, and builds the session.
    /// `jump_handles` are the intermediate hops to keep alive (empty for a
    /// direct connect).
    async fn finish_shell_session(
        handle: Handle<Client>,
        remote_forwards: RemoteForwards,
        jump_handles: Vec<Handle<Client>>,
        host: &SshHost,
        cols: u16,
        rows: u16,
    ) -> Result<(Self, SshReader, Vec<String>), SessionError> {
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|e| SessionError::Ssh(format!("channel open failed: {e}")))?;
        channel
            .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
            .await
            .map_err(|e| SessionError::Ssh(format!("pty request failed: {e}")))?;
        channel
            .request_shell(false)
            .await
            .map_err(|e| SessionError::Ssh(format!("shell request failed: {e}")))?;

        let (read_half, write_half) = channel.split();

        let writer = Arc::new(AsyncMutex::new(SshWriter { write_half, handle }));

        // Port forwards (ssh -L / -R / -D). Failures never fail the session —
        // they are reported as banner lines in the terminal, mirroring how
        // OpenSSH complains but keeps the shell.
        //
        // The lines are returned rather than written to the sink here: at this
        // point the session is not yet in the map and the frontend does not
        // even know its id, so `SessionManager` emits them once it has
        // registered the session (see `emit_banners`).
        let mut banners = Vec::new();
        let mut forward_tasks = Vec::new();
        for raw in host.forwards.iter().filter(|s| !s.trim().is_empty()) {
            let spec = match parse_forward_spec(raw) {
                Ok(spec) => spec,
                Err(err) => {
                    banners.push(err_banner(format!("ポートフォワード設定が不正です: {err}")));
                    continue;
                }
            };
            match spec {
                ForwardSpec::Local { local_port, ref remote_host, remote_port } => {
                    match tokio::net::TcpListener::bind((LOOPBACK_V4, local_port)).await {
                        Ok(listener) => {
                            banners.push(ok_banner(format!(
                                "ポートフォワード (-L) 127.0.0.1:{local_port} → {remote_host}:{remote_port}"
                            )));
                            forward_tasks.push(tokio::spawn(run_local_forward(
                                writer.clone(),
                                local_port,
                                remote_host.clone(),
                                remote_port,
                                listener,
                            )));
                        }
                        Err(e) => banners
                            .push(err_banner(format!("ポートフォワード {spec} を開始できません: {e}"))),
                    }
                }
                ForwardSpec::Dynamic { local_port } => {
                    match tokio::net::TcpListener::bind((LOOPBACK_V4, local_port)).await {
                        Ok(listener) => {
                            banners.push(ok_banner(format!(
                                "動的フォワード (-D) SOCKS5 127.0.0.1:{local_port}"
                            )));
                            forward_tasks
                                .push(tokio::spawn(run_socks_forward(writer.clone(), local_port, listener)));
                        }
                        Err(e) => banners
                            .push(err_banner(format!("動的フォワード {spec} を開始できません: {e}"))),
                    }
                }
                ForwardSpec::Remote { remote_port, ref local_host, local_port } => {
                    // The listener is the server's, so there is nothing to
                    // spawn here: register the target first, then ask. Doing
                    // it in that order means a connection arriving in the gap
                    // between the request being granted and us recording it
                    // still finds its target instead of being dropped.
                    remote_forwards
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(remote_port as u32, RemoteTarget {
                            host: local_host.clone(),
                            port: local_port,
                        });
                    // Bound to loopback on the server, matching OpenSSH's
                    // default (`GatewayPorts no`): the tunnel is for whoever
                    // is on that host, not for its whole network. Reached
                    // through the writer because `Handle` is not `Clone` and
                    // has already moved in there; the lock is held for the
                    // request alone.
                    let requested = {
                        let mut guard = writer.lock().await;
                        guard.handle.tcpip_forward(REMOTE_BIND, remote_port as u32).await
                    };
                    match requested {
                        Ok(_) => banners.push(ok_banner(format!(
                            "リモートフォワード (-R) {REMOTE_BIND}:{remote_port} (リモート) → {local_host}:{local_port}"
                        ))),
                        Err(e) => {
                            remote_forwards
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&(remote_port as u32));
                            banners.push(err_banner(format!(
                                "リモートフォワード {spec} をサーバーが受け付けませんでした: {e}"
                            )));
                        }
                    }
                }
            }
        }

        Ok((
            Self {
                writer,
                runtime: tokio::runtime::Handle::current(),
                forward_tasks,
                jump_handles,
            },
            SshReader { read_half },
            banners,
        ))
    }

    pub fn writer(&self) -> Arc<AsyncMutex<SshWriter>> {
        self.writer.clone()
    }

    pub async fn write(writer: &AsyncMutex<SshWriter>, data: &[u8]) -> Result<(), SessionError> {
        writer
            .lock()
            .await
            .write_half
            .data(data)
            .await
            .map_err(|e| SessionError::Ssh(e.to_string()))
    }

    pub async fn resize(
        writer: &AsyncMutex<SshWriter>,
        cols: u16,
        rows: u16,
    ) -> Result<(), SessionError> {
        writer
            .lock()
            .await
            .write_half
            .window_change(cols as u32, rows as u32, 0, 0)
            .await
            .map_err(|e| SessionError::Ssh(e.to_string()))
    }

    /// Sends a graceful SSH disconnect in the background. Safe to call from
    /// any thread, including outside a Tokio runtime (e.g. the GUI thread on
    /// window close): the disconnect is spawned onto the runtime handle
    /// captured at connect time, not the ambient one. Even if the spawned
    /// task never runs (e.g. the runtime is already shutting down at process
    /// exit), dropping `writer` closes the channel and connection.
    pub fn kill(self) {
        // Clone rather than move: SshSession has a Drop impl (it aborts the
        // port-forward listener tasks), so fields can't be moved out of self.
        let writer = self.writer.clone();
        self.runtime.spawn(async move {
            let guard = writer.lock().await;
            let _ = guard
                .handle
                .disconnect(Disconnect::ByApplication, "closed by user", "")
                .await;
        });
        // self drops here → Drop aborts the forward listeners.
    }
}

/// Opens an SFTP channel on an already-authenticated session.
///
/// A second channel on the same connection, not a second connection: no
/// re-authentication, no extra host key to trust, and a jump-host chain is
/// followed for free because the channel opens on the far end of it.
///
/// Servers with `Subsystem sftp` disabled reject the request, which surfaces
/// as a plain error rather than a hang.
pub(crate) async fn open_sftp(
    writer: &AsyncMutex<SshWriter>,
) -> Result<russh_sftp::client::SftpSession, SessionError> {
    let channel = {
        let guard = writer.lock().await;
        guard
            .handle
            .channel_open_session()
            .await
            .map_err(|e| SessionError::Ssh(format!("SFTP チャネルを開けません: {e}")))?
    };
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| SessionError::Ssh(format!("SFTP サブシステムを開始できません: {e}")))?;
    russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| SessionError::Ssh(format!("SFTP セッションを開始できません: {e}")))
}

/// Writes app-generated status lines (the port-forward banners from
/// [`SshSession::connect`]) into the session's terminal stream. Called by
/// `SessionManager` after the session is in the map, so the lines land ahead
/// of the shell's own first output.
pub(crate) fn emit_banners(sink: &Arc<dyn EventSink>, id: &str, lines: &[String]) {
    for line in lines {
        sink.data(id, format!("\r\n{line}\r\n").as_bytes());
    }
}

/// The address every locally-bound forward listens on, and the one the server
/// is asked to bind for `-R`. Never `0.0.0.0` — see the `forward` module docs.
const LOOPBACK_V4: &str = "127.0.0.1";
const REMOTE_BIND: &str = "127.0.0.1";

fn ok_banner(msg: String) -> String {
    format!("\x1b[36m[senju] {msg}\x1b[0m")
}

fn err_banner(msg: String) -> String {
    format!("\x1b[31m[senju] {msg}\x1b[0m")
}

/// Opens one direct-tcpip channel and pumps `tcp` through it until either
/// side closes. Shared by `-L` (fixed target) and `-D` (target per request).
/// A failed open — the usual case being the remote refusing the connection —
/// just drops the local socket, like OpenSSH.
async fn tunnel_through(
    writer: &AsyncMutex<SshWriter>,
    mut tcp: tokio::net::TcpStream,
    target_host: &str,
    target_port: u16,
    originator_port: u16,
) {
    // Hold the writer lock only for the channel-open handshake, not for the
    // lifetime of the tunnel.
    let opened = {
        let guard = writer.lock().await;
        guard
            .handle
            .channel_open_direct_tcpip(
                target_host,
                target_port as u32,
                LOOPBACK_V4,
                originator_port as u32,
            )
            .await
    };
    if let Ok(channel) = opened {
        let mut stream = channel.into_stream();
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
    }
}

/// Accept loop for one `-L` forward: every local connection is tunnelled to
/// the same fixed `remote_host:remote_port`.
async fn run_local_forward(
    writer: Arc<AsyncMutex<SshWriter>>,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
    listener: tokio::net::TcpListener,
) {
    loop {
        let Ok((tcp, _peer)) = listener.accept().await else {
            break;
        };
        let writer = writer.clone();
        let remote_host = remote_host.clone();
        tokio::spawn(async move {
            tunnel_through(&writer, tcp, &remote_host, remote_port, local_port).await;
        });
    }
}

/// Accept loop for one `-D` forward: a SOCKS5 proxy where the target comes
/// from each client's own CONNECT request instead of the host config.
async fn run_socks_forward(
    writer: Arc<AsyncMutex<SshWriter>>,
    local_port: u16,
    listener: tokio::net::TcpListener,
) {
    loop {
        let Ok((mut tcp, _peer)) = listener.accept().await else {
            break;
        };
        let writer = writer.clone();
        tokio::spawn(async move {
            // A client that cannot complete the handshake gets nothing but a
            // closed socket; there is no session sink down here to report to.
            let Ok((host, port)) = socks5_handshake(&mut tcp).await else {
                return;
            };
            tunnel_through(&writer, tcp, &host, port, local_port).await;
        });
    }
}

/// Minimal SOCKS5 server side: no authentication, CONNECT only.
///
/// No-auth is safe here only because the listener is bound to loopback (the
/// same reasoning OpenSSH's `-D` uses); it would not be on any other address.
/// BIND and UDP ASSOCIATE are refused rather than half-implemented — a proxy
/// that accepts a request it cannot honour is worse than one that says no.
///
/// Returns the requested target on success, having already written the reply.
async fn socks5_handshake(tcp: &mut tokio::net::TcpStream) -> std::io::Result<(String, u16)> {
    const VER: u8 = 5;
    const CMD_CONNECT: u8 = 1;
    const ATYP_V4: u8 = 1;
    const ATYP_DOMAIN: u8 = 3;
    const ATYP_V6: u8 = 4;
    const REP_OK: u8 = 0;
    const REP_CMD_UNSUPPORTED: u8 = 7;
    const REP_ATYP_UNSUPPORTED: u8 = 8;

    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string());

    // Greeting: version, method count, methods.
    let mut head = [0u8; 2];
    tcp.read_exact(&mut head).await?;
    if head[0] != VER {
        return Err(invalid("not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    tcp.read_exact(&mut methods).await?;
    // 0x00 = no authentication required. Selecting a method the client never
    // offered is a protocol violation, so a client that insists on
    // authenticating is told there is no common method (0xFF) instead.
    const METHOD_NONE: u8 = 0x00;
    const METHOD_UNACCEPTABLE: u8 = 0xFF;
    if !methods.contains(&METHOD_NONE) {
        tcp.write_all(&[VER, METHOD_UNACCEPTABLE]).await?;
        return Err(invalid("client requires an authentication method"));
    }
    tcp.write_all(&[VER, METHOD_NONE]).await?;

    // Request: version, command, reserved, address type.
    let mut req = [0u8; 4];
    tcp.read_exact(&mut req).await?;
    if req[0] != VER {
        return Err(invalid("not SOCKS5"));
    }

    let host = match req[3] {
        ATYP_V4 => {
            let mut b = [0u8; 4];
            tcp.read_exact(&mut b).await?;
            IpAddr::V4(Ipv4Addr::from(b)).to_string()
        }
        ATYP_V6 => {
            let mut b = [0u8; 16];
            tcp.read_exact(&mut b).await?;
            IpAddr::V6(Ipv6Addr::from(b)).to_string()
        }
        ATYP_DOMAIN => {
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            tcp.read_exact(&mut name).await?;
            // The name is resolved by the SSH server, not here — that is the
            // point of a dynamic forward, and resolving locally would leak
            // every hostname to this machine's DNS.
            String::from_utf8(name).map_err(|_| invalid("domain name is not UTF-8"))?
        }
        _ => {
            let _ = socks5_reply(tcp, REP_ATYP_UNSUPPORTED).await;
            return Err(invalid("unsupported address type"));
        }
    };

    let mut port = [0u8; 2];
    tcp.read_exact(&mut port).await?;
    let port = u16::from_be_bytes(port);

    // The command is checked only now, with the whole request consumed:
    // closing a socket that still has unread bytes makes the kernel send RST
    // instead of FIN, and the RST can discard the refusal before the client
    // reads it.
    if req[1] != CMD_CONNECT {
        // Reply before giving up so the client sees a refusal, not a hang.
        let _ = socks5_reply(tcp, REP_CMD_UNSUPPORTED).await;
        return Err(invalid("only CONNECT is supported"));
    }

    // Success is reported before the tunnel exists. Opening the channel first
    // would be more truthful, but it also needs the writer lock, and holding
    // that across a client handshake stalls every other forward on the
    // session. A target that turns out to be unreachable shows up as the
    // connection closing immediately, which is what SSH gives us anyway.
    socks5_reply(tcp, REP_OK).await?;
    Ok((host, port))
}

/// Writes a SOCKS5 reply with an all-zero IPv4 bound address. Clients ignore
/// that field for CONNECT, and inventing one would be a lie either way.
async fn socks5_reply(tcp: &mut tokio::net::TcpStream, code: u8) -> std::io::Result<()> {
    tcp.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

// Generic over the handler so both the real session (`Client`) and the
// pre-save connection test (`TestClient`) share one authentication path.
async fn authenticate<H: client::Handler>(
    handle: &mut Handle<H>,
    host: &SshHost,
    secrets: &SshSecrets,
) -> Result<(), SessionError> {
    let auth = match host.auth_method {
        SshAuthMethod::Password => {
            let password = secrets.password.clone().unwrap_or_default();
            handle
                .authenticate_password(&host.username, password)
                .await
                .map_err(|e| SessionError::Ssh(format!("auth failed: {e}")))?
        }
        SshAuthMethod::Key => {
            publickey_step(handle, host, secrets.passphrase.as_deref()).await?
        }
        SshAuthMethod::Agent => {
            return authenticate_with_agent(handle, host).await;
        }
        SshAuthMethod::KeyPassword => {
            // Multi-step auth for servers with `AuthenticationMethods
            // publickey,password`. Offer the public key first; if the server
            // is fully satisfied, we're done. Otherwise (partial success —
            // it accepted the key but still wants a password) continue with
            // the password to complete authentication.
            let r = publickey_step(handle, host, secrets.passphrase.as_deref()).await?;
            if r.success() {
                return Ok(());
            }
            let password = secrets.password.clone().unwrap_or_default();
            handle
                .authenticate_password(&host.username, password)
                .await
                .map_err(|e| SessionError::Ssh(format!("auth failed: {e}")))?
        }
    };
    if auth.success() {
        Ok(())
    } else {
        Err(SessionError::Ssh("authentication rejected".into()))
    }
}

/// Loads the host's private key (honoring `passphrase` for encrypted keys)
/// and offers it for public-key authentication, returning the server's
/// `AuthResult`. Shared by the `Key` and `KeyPassword` methods.
async fn publickey_step<H: client::Handler>(
    handle: &mut Handle<H>,
    host: &SshHost,
    passphrase: Option<&str>,
) -> Result<client::AuthResult, SessionError> {
    let path = expand_home(&host.key_path);
    let key = load_secret_key(&path, passphrase)
        .map_err(|e| SessionError::Ssh(format!("cannot load key {path}: {e}")))?;
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|e| SessionError::Ssh(e.to_string()))?
        .flatten();
    handle
        .authenticate_publickey(
            &host.username,
            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
        )
        .await
        .map_err(|e| SessionError::Ssh(format!("auth failed: {e}")))
}

async fn authenticate_with_agent<H: client::Handler>(
    handle: &mut Handle<H>,
    host: &SshHost,
) -> Result<(), SessionError> {
    #[cfg(unix)]
    let mut agent = russh::keys::agent::client::AgentClient::connect_env()
        .await
        .map_err(|e| SessionError::Ssh(format!("cannot reach ssh-agent: {e}")))?;
    // On Windows, OpenSSH's ssh-agent service listens on a named pipe rather
    // than a unix socket, so russh has no connect_env there.
    #[cfg(windows)]
    let mut agent = {
        let pipe_name = std::env::var("SSH_AUTH_SOCK")
            .unwrap_or_else(|_| r"\\.\pipe\openssh-ssh-agent".to_string());
        let pipe = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe_name)
            .map_err(|e| {
                SessionError::Ssh(format!("cannot reach ssh-agent at {pipe_name}: {e}"))
            })?;
        russh::keys::agent::client::AgentClient::connect(pipe)
    };
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| SessionError::Ssh(format!("ssh-agent error: {e}")))?;
    if identities.is_empty() {
        return Err(SessionError::Ssh("ssh-agent holds no identities".into()));
    }
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|e| SessionError::Ssh(e.to_string()))?
        .flatten();
    for key in identities {
        let auth = handle
            .authenticate_publickey_with(&host.username, key, hash, &mut agent)
            .await
            .map_err(|e| SessionError::Ssh(format!("auth failed: {e}")))?;
        if auth.success() {
            return Ok(());
        }
    }
    Err(SessionError::Ssh(
        "no ssh-agent identity was accepted".into(),
    ))
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~") {
        if let Some(home) = dirs::home_dir() {
            return format!("{}{}", home.display(), rest);
        }
    }
    path.to_string()
}

/// Diagnostic result of a pre-save "test connection", surfaced to the SSH host
/// editor so the user can confirm reachability, credentials and the host key
/// before committing the host.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SshTestReport {
    /// The server host key's algorithm (e.g. `ssh-ed25519`).
    pub key_type: String,
    /// The server host key's `SHA256:...` fingerprint.
    pub fingerprint: String,
    /// True if this key already matched a known_hosts entry; false if the host
    /// is new (the test does NOT record it — that only happens on a real
    /// connect after the user approves the TOFU prompt).
    pub host_key_known: bool,
}

/// Host-key handler for the pre-save connection test. It applies the SAME
/// fail-closed verification as the real [`Client`] — authentication (and the
/// password it may carry) only ever happens over a channel whose host key is
/// already known, or whose fingerprint the user explicitly approved this
/// round. The only difference from `Client` is that it never *writes*
/// known_hosts (a test must not silently trust a host). `observed` records the
/// key of an accepted channel so the report can show its fingerprint.
struct TestClient {
    host: String,
    port: u16,
    /// `Some(fp)` when the UI already showed the user this SHA256 fingerprint
    /// (from a prior `UnknownHostKey` rejection) and they approved it; the key
    /// presented now is only accepted if it matches exactly. `None` means no
    /// prior approval — an unknown host is reported back, never authenticated.
    expected_fingerprint: Option<String>,
    known_hosts_path: PathBuf,
    outcome: Arc<StdMutex<Option<HostKeyOutcome>>>,
    /// `(key_type, fingerprint, was_already_known)` of an accepted key.
    observed: Arc<StdMutex<Option<(String, String, bool)>>>,
}

impl client::Handler for TestClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        match check_host_key(&self.host, self.port, server_public_key, &self.known_hosts_path) {
            HostKeyCheck::Match => {
                let (key_type, fingerprint) = describe_key(server_public_key);
                *self.observed.lock().unwrap() = Some((key_type, fingerprint, true));
                Ok(true)
            }
            HostKeyCheck::Mismatch { line } => {
                let (key_type, fingerprint) = describe_key(server_public_key);
                *self.outcome.lock().unwrap() = Some(HostKeyOutcome::Mismatch {
                    line,
                    key_type,
                    fingerprint,
                });
                Err(russh::Error::KeyChanged { line })
            }
            // Fail closed: never authenticate over a channel we couldn't
            // verify. (The real Client does the same — SEC review S2/S3.)
            HostKeyCheck::VerifyError(msg) => {
                *self.outcome.lock().unwrap() = Some(HostKeyOutcome::VerifyError(msg));
                Ok(false)
            }
            HostKeyCheck::Unknown => {
                let (key_type, actual) = describe_key(server_public_key);
                match &self.expected_fingerprint {
                    // User approved exactly this fingerprint on a prior round:
                    // accept for the probe (but do NOT learn it).
                    Some(expected) if *expected == actual => {
                        *self.observed.lock().unwrap() = Some((key_type, actual, false));
                        Ok(true)
                    }
                    // Approved a different fingerprint — possible MITM swap.
                    Some(expected) => {
                        *self.outcome.lock().unwrap() = Some(HostKeyOutcome::FingerprintMismatch {
                            key_type,
                            expected: expected.clone(),
                            actual,
                        });
                        Ok(false)
                    }
                    // First contact: report the key so the UI can prompt. Do
                    // NOT authenticate — that would leak the password to an
                    // unverified host (SEC review S1).
                    None => {
                        *self.outcome.lock().unwrap() = Some(HostKeyOutcome::Unknown {
                            key_type,
                            fingerprint: actual,
                        });
                        Ok(false)
                    }
                }
            }
        }
    }
}

/// Probes a host WITHOUT creating a persistent session or learning the host
/// key: verifies the host key (fail-closed, same as a real connect), then —
/// only if the key is known or the caller-approved `expected_fingerprint`
/// matches — authenticates and opens a session channel, then disconnects.
/// Backs the "接続テスト" button in the SSH host editor.
///
/// On first contact with an unrecorded host this returns
/// [`SessionError::UnknownHostKey`] (with the fingerprint) *before* sending any
/// credentials, so the UI can show a trust prompt and retry with
/// `expected_fingerprint = Some(that_fingerprint)`.
pub async fn test_connection(
    host: &SshHost,
    secrets: SshSecrets,
    expected_fingerprint: Option<String>,
    known_hosts_path: PathBuf,
) -> Result<SshTestReport, SessionError> {
    let outcome = Arc::new(StdMutex::new(None));
    let observed = Arc::new(StdMutex::new(None));
    let handler = TestClient {
        host: host.host.clone(),
        port: host.port,
        expected_fingerprint,
        known_hosts_path,
        outcome: outcome.clone(),
        observed: observed.clone(),
    };

    let mut handle = match tokio::time::timeout(
        SSH_STAGE_TIMEOUT,
        client::connect(ssh_config(), (host.host.as_str(), host.port), handler),
    )
    .await
    {
        Ok(res) => res.map_err(|e| host_key_error(e, &outcome, &host.id, &host.host, host.port))?,
        Err(_) => return Err(SessionError::Ssh("接続がタイムアウトしました".into())),
    };

    match tokio::time::timeout(SSH_STAGE_TIMEOUT, authenticate(&mut handle, host, &secrets)).await {
        Ok(res) => res?,
        Err(_) => return Err(SessionError::Ssh("認証がタイムアウトしました".into())),
    }

    // Confirm a shell channel can actually be opened, then disconnect — the
    // test leaves no session behind.
    handle
        .channel_open_session()
        .await
        .map_err(|e| SessionError::Ssh(format!("チャネルを開けませんでした: {e}")))?;
    let _ = handle
        .disconnect(Disconnect::ByApplication, "connection test", "")
        .await;

    let (key_type, fingerprint, host_key_known) =
        observed.lock().unwrap().clone().unwrap_or_default();
    Ok(SshTestReport {
        key_type,
        fingerprint,
        host_key_known,
    })
}

#[cfg(test)]
mod known_hosts_tests {
    use super::*;
    use std::io::Write;
    use russh::keys::parse_public_key_base64;

    // Two arbitrary, unrelated ed25519 public keys (base64 payload only, no
    // matching private key needed for these tests).
    const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    fn key(b64: &str) -> PublicKey {
        parse_public_key_base64(b64).unwrap()
    }

    fn known_hosts_with(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        (dir, path)
    }

    #[test]
    fn unknown_host_when_known_hosts_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let check = check_host_key("example.com", 22, &key(KEY_A), &path);
        assert_eq!(check, HostKeyCheck::Unknown);
    }

    #[test]
    fn unknown_host_when_no_entry_matches() {
        let (_dir, path) = known_hosts_with(&format!("otherhost ssh-ed25519 {KEY_A}\n"));
        let check = check_host_key("example.com", 22, &key(KEY_A), &path);
        assert_eq!(check, HostKeyCheck::Unknown);
    }

    #[test]
    fn matches_recorded_key() {
        let (_dir, path) = known_hosts_with(&format!("example.com ssh-ed25519 {KEY_A}\n"));
        let check = check_host_key("example.com", 22, &key(KEY_A), &path);
        assert_eq!(check, HostKeyCheck::Match);
    }

    #[test]
    fn matches_recorded_key_on_nonstandard_port() {
        let (_dir, path) = known_hosts_with(&format!("[example.com]:2222 ssh-ed25519 {KEY_A}\n"));
        let check = check_host_key("example.com", 2222, &key(KEY_A), &path);
        assert_eq!(check, HostKeyCheck::Match);
    }

    #[test]
    fn mismatch_when_recorded_key_differs() {
        let (_dir, path) = known_hosts_with(&format!("example.com ssh-ed25519 {KEY_A}\n"));
        let check = check_host_key("example.com", 22, &key(KEY_B), &path);
        assert_eq!(check, HostKeyCheck::Mismatch { line: 1 });
    }

    #[test]
    fn mismatch_never_falls_back_to_accepting() {
        // A changed key must never be silently treated as a match or as an
        // unknown host — always a hard rejection.
        let (_dir, path) = known_hosts_with(&format!(
            "a.example ssh-ed25519 {KEY_A}\nexample.com ssh-ed25519 {KEY_A}\n"
        ));
        let check = check_host_key("example.com", 22, &key(KEY_B), &path);
        assert_eq!(check, HostKeyCheck::Mismatch { line: 2 });
    }

    #[test]
    fn describe_key_reports_algorithm_and_sha256_fingerprint() {
        let (key_type, fingerprint) = describe_key(&key(KEY_A));
        assert_eq!(key_type, "ssh-ed25519");
        assert!(
            fingerprint.starts_with("SHA256:"),
            "unexpected fingerprint format: {fingerprint}"
        );
    }

    #[test]
    fn learn_then_match() {
        let (_dir, path) = known_hosts_with("");
        assert_eq!(
            check_host_key("example.com", 22, &key(KEY_A), &path),
            HostKeyCheck::Unknown
        );
        learn_known_hosts_path("example.com", 22, &key(KEY_A), &path).unwrap();
        assert_eq!(
            check_host_key("example.com", 22, &key(KEY_A), &path),
            HostKeyCheck::Match
        );
        // A different key is still rejected as a mismatch once learned.
        // (`learn_known_hosts_path` prefixes the entry with a blank line when
        // starting from a completely empty file, so the entry lands on line 2.)
        assert_eq!(
            check_host_key("example.com", 22, &key(KEY_B), &path),
            HostKeyCheck::Mismatch { line: 2 }
        );
    }

    // -- TOFU TOCTOU fix: `resolve_unknown_host` ----------------------------
    //
    // These exercise the exact logic `Client::check_server_key` delegates to
    // for an unknown host, against a real (temp-file) known_hosts, without
    // needing a fake SSH server: does supplying the fingerprint the user
    // approved cause the key to be learned only when it truly matches what
    // was presented, and does a mismatch leave known_hosts untouched?

    #[test]
    fn expected_fingerprint_matching_learns_and_accepts() {
        let (_dir, path) = known_hosts_with("");
        let (_key_type, fingerprint) = describe_key(&key(KEY_A));

        let resolution =
            resolve_unknown_host("example.com", 22, &key(KEY_A), &path, Some(&fingerprint));
        assert_eq!(resolution, UnknownHostResolution::Learned);

        // The key must actually have been written and now verifies as a
        // match on a fresh check.
        assert_eq!(
            check_host_key("example.com", 22, &key(KEY_A), &path),
            HostKeyCheck::Match
        );
    }

    #[test]
    fn expected_fingerprint_mismatch_never_learns_or_accepts() {
        let (_dir, path) = known_hosts_with("");
        // `expected` is the fingerprint of KEY_A (what the user approved,
        // e.g. from a prior UNKNOWN_HOST_KEY prompt) but the server
        // presents KEY_B on this handshake — the TOCTOU/MITM scenario.
        let (_key_type, expected_fingerprint) = describe_key(&key(KEY_A));
        let (key_b_type, key_b_fingerprint) = describe_key(&key(KEY_B));

        let resolution = resolve_unknown_host(
            "example.com",
            22,
            &key(KEY_B),
            &path,
            Some(&expected_fingerprint),
        );
        assert_eq!(
            resolution,
            UnknownHostResolution::FingerprintMismatch {
                key_type: key_b_type,
                expected: expected_fingerprint,
                actual: key_b_fingerprint,
            }
        );

        // Nothing must have been written to known_hosts: the file must
        // either not exist, or (if it does) still report the host as
        // unknown rather than matching/mismatching a learned entry.
        assert!(
            !path.exists() || std::fs::read_to_string(&path).unwrap().trim().is_empty(),
            "known_hosts must not be written on a fingerprint mismatch"
        );
        assert_eq!(
            check_host_key("example.com", 22, &key(KEY_B), &path),
            HostKeyCheck::Unknown,
            "a rejected key must not have been learned"
        );
    }

    #[test]
    fn no_expected_fingerprint_reports_unknown_without_learning() {
        let (_dir, path) = known_hosts_with("");
        let (key_type, fingerprint) = describe_key(&key(KEY_A));

        let resolution = resolve_unknown_host("example.com", 22, &key(KEY_A), &path, None);
        assert_eq!(
            resolution,
            UnknownHostResolution::ReportUnknown {
                key_type,
                fingerprint,
            }
        );
        assert!(
            std::fs::read_to_string(&path).unwrap().trim().is_empty(),
            "known_hosts must not be written when no fingerprint has been approved yet"
        );
    }
}

#[cfg(test)]
mod socks_tests {
    use super::*;

    /// Runs `socks5_handshake` against a real loopback socket and returns
    /// what the server side decided plus every byte it wrote back. The
    /// handshake is byte-level protocol code, so the bytes are the assertion
    /// that matters — a length or offset mistake is invisible from the
    /// Rust-level result alone.
    async fn handshake(client_bytes: &[u8]) -> (Option<(String, u16)>, Vec<u8>) {
        let listener = tokio::net::TcpListener::bind((LOOPBACK_V4, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            socks5_handshake(&mut sock).await.ok()
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(client_bytes).await.unwrap();
        let outcome = server.await.unwrap();
        // The server side is done, so the peer is closed: read to EOF rather
        // than a fixed length, which also catches an over-long reply.
        let mut reply = Vec::new();
        let _ = client.read_to_end(&mut reply).await;
        (outcome, reply)
    }

    fn greeting_no_auth() -> Vec<u8> {
        vec![5, 1, 0]
    }

    #[tokio::test]
    async fn connect_to_a_domain_name_is_passed_through_unresolved() {
        let mut req = greeting_no_auth();
        // VER, CONNECT, RSV, ATYP=domain, len, "db.internal", port 5432
        req.extend_from_slice(&[5, 1, 0, 3, 11]);
        req.extend_from_slice(b"db.internal");
        req.extend_from_slice(&5432u16.to_be_bytes());
        let (outcome, reply) = handshake(&req).await;

        // The name must arrive verbatim: resolving it here would both leak
        // internal hostnames to this machine's DNS and resolve them on the
        // wrong side of the tunnel.
        assert_eq!(outcome, Some(("db.internal".to_string(), 5432)));
        assert_eq!(reply[0..2], [5, 0x00], "method selection: no auth");
        assert_eq!(reply[2..4], [5, 0], "reply: version, success");
    }

    #[tokio::test]
    async fn connect_to_an_ipv4_literal() {
        let mut req = greeting_no_auth();
        req.extend_from_slice(&[5, 1, 0, 1, 10, 0, 1, 11]);
        req.extend_from_slice(&22u16.to_be_bytes());
        let (outcome, _) = handshake(&req).await;
        assert_eq!(outcome, Some(("10.0.1.11".to_string(), 22)));
    }

    #[tokio::test]
    async fn connect_to_an_ipv6_literal() {
        let mut req = greeting_no_auth();
        req.extend_from_slice(&[5, 1, 0, 4]);
        req.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        req.extend_from_slice(&443u16.to_be_bytes());
        let (outcome, _) = handshake(&req).await;
        assert_eq!(outcome, Some(("::1".to_string(), 443)));
    }

    #[tokio::test]
    async fn a_client_that_cannot_do_no_auth_is_told_so_not_hung() {
        // Offers only 0x02 (username/password). Answering 0x00 anyway would
        // be a protocol violation; the client must get 0xFF.
        let (outcome, reply) = handshake(&[5, 1, 2]).await;
        assert_eq!(outcome, None);
        assert_eq!(reply, [5, 0xFF]);
    }

    #[tokio::test]
    async fn unsupported_commands_are_refused_with_a_reply() {
        // BIND (0x02) — refused rather than half-implemented, and the client
        // is told, so it fails fast instead of waiting on a dead tunnel.
        let mut req = greeting_no_auth();
        req.extend_from_slice(&[5, 2, 0, 1, 127, 0, 0, 1]);
        req.extend_from_slice(&80u16.to_be_bytes());
        let (outcome, reply) = handshake(&req).await;
        assert_eq!(outcome, None);
        assert_eq!(reply[0..2], [5, 0x00]);
        assert_eq!(reply[2..4], [5, 7], "reply: command not supported");
    }

    #[tokio::test]
    async fn a_non_socks5_client_is_rejected() {
        // SOCKS4 begins with 0x04. Nothing should be written back to it.
        let (outcome, reply) = handshake(&[4, 1, 0, 80]).await;
        assert_eq!(outcome, None);
        assert!(reply.is_empty(), "no reply is defined for a non-SOCKS5 greeting");
    }
}
