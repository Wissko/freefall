//! The bundled brain (public #1213).
//!
//! The MSI puts the client in `bin\` (on PATH) and the brain's Python one
//! folder up, in `brain\python\`. A client started by hand connected to a
//! brain nobody had started and stopped at "connection refused". Now, when
//! nothing listens at `--brain` and the bundled brain is there, the client
//! starts it, waits until it listens, and stops it when the run ends, as the
//! Linux AppImage's AppRun does. If the brain exits first, or never listens,
//! the error carries the brain's own output.
//!
//! The persistent app owns its brain instead ([`ensure_owned`]): it proves a
//! launcher's brain or starts its own on the asked port, and never shares a
//! Freefall brain someone else runs or moves to another port.
//!
//! OS-neutral: the tests stand a shell script (cmd.exe on Windows) in for
//! the brain's Python.

use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::owner::{self, Listener, Place};

/// How long a brain may take to listen. Its first start can be slow while
/// Windows scans the files; the Start menu entry waits as long.
pub const START_WAIT: Duration = Duration::from_secs(60);
/// The most brain output lines kept for an error (the last ones).
const KEEP_LINES: usize = 200;

/// The bundled brain's Python for the client at `exe`:
/// `<install>\bin\freefall-windows.exe` -> `<install>\brain\python\python.exe`.
/// None outside an install (a cargo build, a copied binary).
pub fn bundled_python(exe: &Path) -> Option<PathBuf> {
    let python = exe.parent()?.parent()?.join("brain").join("python").join("python.exe");
    python.is_file().then_some(python)
}

/// The brain command `freefall-brain.cmd` runs, on `addr`.
/// `token`: the owner token the brain proves to this client.
pub fn command(python: &Path, addr: SocketAddr, token: &str) -> Command {
    let mut cmd = Command::new(python);
    // -I: isolated, so user site-packages, PYTHONPATH and PYTHONUSERBASE
    // cannot load code into the brain (as freefall-brain.cmd).
    cmd.args(["-I", "-B", "-m", "freefall.cli", "serve", "--host"])
        .arg(addr.ip().to_string())
        .arg("--port")
        .arg(addr.port().to_string())
        // The brain keeps the shell's keys (the planner's key lives there),
        // but uses a hosted safety checker or speech-to-text only when the
        // user named one (config file, FREEFALL_DECIDER / _STT): a key
        // in the environment alone never sends anything to its company.
        .arg("--only-named-hosted")
        // The brain exits when its stdin closes: when this client exits,
        // even if it crashes, so no brain outlives the run.
        .env("FREEFALL_EXIT_WITH_APP", "1")
        // A brain given an owner token serves only the app holding it.
        // The brain reads it once and removes it from its environment.
        .env(owner::TOKEN_ENV, token);
    cmd
}

/// Whether something accepts connections at `addr`.
pub fn listening(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// A brain this client started. Dropping it stops the brain.
pub struct StartedBrain {
    child: Child,
    output: Arc<Mutex<Vec<String>>>,
    readers: Vec<JoinHandle<()>>,
}

impl StartedBrain {
    /// Start `cmd` and wait up to `wait` for it to listen at `addr`. The
    /// error says why it did not, with what the brain printed.
    pub fn start(mut cmd: Command, addr: SocketAddr, wait: Duration) -> Result<Self, String> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start the bundled brain ({}): {e}",
                    cmd.get_program().to_string_lossy()
                )
            })?;
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(read_lines(out, output.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(read_lines(err, output.clone()));
        }
        let mut brain = StartedBrain { child, output, readers };
        let start = Instant::now();
        loop {
            if let Ok(Some(status)) = brain.child.try_wait() {
                brain.stop();
                return Err(format!(
                    "the brain exited ({}) before it listened on {addr}.{}",
                    describe(status),
                    brain.printed()
                ));
            }
            if listening(addr) {
                return Ok(brain);
            }
            if start.elapsed() >= wait {
                brain.stop();
                return Err(format!(
                    "the brain did not listen on {addr} within {} s, so it was stopped.{}",
                    wait.as_secs(),
                    brain.printed()
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The brain's notes so far (missing keys, the checker it fell back to).
    pub fn notes(&self) -> Vec<String> {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().filter(|l| l.starts_with("note:")).cloned().collect()
    }

    /// When the brain has exited during the run: why, with its output.
    pub fn exited(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok().flatten()?;
        self.stop();
        Some(format!(
            "the brain exited ({}) during the run.{}",
            describe(status),
            self.printed()
        ))
    }

    /// Stop the brain and collect the rest of its output. Safe to repeat.
    fn stop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }

    /// What the brain printed, one `brain:` line each, for an error.
    fn printed(&self) -> String {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if lines.is_empty() {
            return " It printed nothing.".into();
        }
        let mut text = String::from(" Its output:");
        for line in lines.iter() {
            text.push_str("\nbrain: ");
            text.push_str(line);
        }
        text
    }
}

impl Drop for StartedBrain {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_lines(stream: impl Read + Send + 'static, output: Arc<Mutex<Vec<String>>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::new();
        while matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            let line = String::from_utf8_lossy(&buf).trim_end().to_string();
            buf.clear();
            let mut lines = output.lock().unwrap_or_else(|e| e.into_inner());
            lines.push(line);
            if lines.len() > KEEP_LINES {
                lines.remove(0);
            }
        }
    })
}

fn describe(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "stopped by a signal".into(),
    }
}

/// The brain a real run talks to.
pub struct Ensured {
    /// The brain this run started; dropping it stops the brain.
    pub started: Option<StartedBrain>,
    /// Where to connect: the asked URL, or the next free port when another
    /// program holds the asked one.
    pub url: String,
    /// The token the brain must prove (None: a brain this run did not start).
    pub owner_token: Option<String>,
}

/// How long one probe of the brain port may take.
const PROBE_WAIT: Duration = Duration::from_secs(1);

/// Before a run. A launcher (the Start menu entry) that started a brain for
/// `url` gave its token in the environment: while something listens there,
/// that brain must prove it. Otherwise,
/// in an install, start the bundled brain with a fresh owner token when
/// nothing listens at `url`, or on the next free port when another program
/// (not a Freefall brain) holds it. A Freefall brain someone else runs is
/// used as it is, unverified. Outside an install nothing is started.
pub fn ensure(url: &str, exe: &Path, wait: Duration) -> Result<Ensured, String> {
    ensure_with(url, exe, wait, owner::from_env(url))
}

/// [`ensure`] with the launcher's token for `url` (None: no launcher).
pub fn ensure_with(url: &str, exe: &Path, wait: Duration, launcher: Option<String>) -> Result<Ensured, String> {
    let unverified = || Ensured {
        started: None,
        url: url.to_string(),
        owner_token: None,
    };
    let addr = freefall_client_core::transport::loopback_addr(url)?;
    // The launcher's brain, while it still listens. If it has gone (its
    // window was closed), start our own below with a fresh token, as when no
    // launcher was involved.
    if let Some(token) = launcher
        && listening(addr)
    {
        return Ok(Ensured {
            owner_token: Some(token),
            ..unverified()
        });
    }
    let Some(python) = bundled_python(exe) else {
        return Ok(unverified());
    };
    match owner::place(addr, &|a| owner::listener(a, PROBE_WAIT))? {
        Place::Use(_) => Ok(unverified()),
        Place::Start { addr, moved } => {
            if let Some(note) = moved {
                eprintln!("{note}");
            }
            eprintln!("Starting the bundled brain on {addr}. It stops when this run ends.");
            let token = owner::random_hex()?;
            let started = StartedBrain::start(command(&python, addr, &token), addr, wait)?;
            Ok(Ensured {
                started: Some(started),
                url: owner::url(addr),
                owner_token: Some(token),
            })
        }
    }
}

/// The persistent app's brain ([`ensure_owned`]). Either way the app holds
/// the owner token and proves it, so the brain serves it alone and only it
/// can grant Drive.
pub enum OwnedBrain {
    /// The app started the bundled brain with this fresh owner token.
    /// Dropping the [`StartedBrain`] stops the brain.
    Started(StartedBrain, String),
    /// A launcher (the Start menu entry) started the brain at the URL and
    /// gave its token in `FREEFALL_OWNER_TOKEN`, with `FREEFALL_OWNER_BRAIN`
    /// set to that URL.
    FromLauncher(String),
}

impl OwnedBrain {
    /// The owner token the brain must prove.
    pub fn token(&self) -> &str {
        match self {
            OwnedBrain::Started(_, token) | OwnedBrain::FromLauncher(token) => token,
        }
    }
}

/// Never the token: a debug print can end up in a log or a report.
impl std::fmt::Debug for OwnedBrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OwnedBrain::Started(..) => "OwnedBrain::Started",
            OwnedBrain::FromLauncher(_) => "OwnedBrain::FromLauncher",
        })
    }
}

/// [`ensure_owned`]'s error when a Freefall brain someone else started
/// already answers at the app's address: its token is out of reach, so it
/// would refuse the app. Either Freefall is already running (its brain has
/// no window: the app started it hidden, so the user acts on Freefall's
/// status window), or the Start menu's "Freefall brain" window is open. A
/// second `freefall-app` usually never gets here: it finds the first one
/// and shows its status window instead.
pub const ANOTHER_BRAIN: &str = "Another Freefall brain is already running. If Freefall is already open, use its \
     status window (Stop, Resume, Quit), or click Quit there to close it. If the \"Freefall brain\" window from the \
     Start menu is open, close it. Then start Freefall again.";

/// Windows process creation flag: the console program started gets no
/// console window. A GUI app has no console for the brain to share, so
/// without it Windows opens one ([`ensure_owned_with_flags`]).
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The bundled brain's Python for the app at `exe`, for a `--check` report
/// ([`bundled_python`]): None outside an install.
pub fn bundled_brain_python(exe: &Path) -> Option<PathBuf> {
    bundled_python(exe)
}

/// The persistent app's brain, which it must own: only the owner can grant
/// Drive, and the MCP servers drive the one app connected to the brain they
/// find. The one-shot client keeps [`ensure`].
///
/// - A launcher's brain (`FREEFALL_OWNER_TOKEN`, with `FREEFALL_OWNER_BRAIN`
///   equal to `url`) is proved with its token while something listens at
///   `url`.
/// - Otherwise a Freefall brain already answering at `url` (probed as
///   [`ensure`] probes) is someone else's: [`ANOTHER_BRAIN`].
/// - Another program on the port is an error naming the port. The brain
///   never moves to another one: the MCP servers look for it on that port
///   only (`~/.freefall/control-8765.json` for the default).
/// - Otherwise the bundled brain starts on that port with a fresh owner
///   token, as [`ensure`] starts it (`--only-named-hosted`,
///   `FREEFALL_EXIT_WITH_APP=1`), and is waited for up to `wait`.
pub fn ensure_owned(url: &str, exe: &Path, wait: Duration) -> Result<OwnedBrain, String> {
    ensure_owned_with_flags(url, exe, wait, 0)
}

/// [`ensure_owned`] with Windows process creation flags for a brain it
/// starts (0: none; ignored on other systems). A GUI app passes
/// [`CREATE_NO_WINDOW`], so no console window opens; the brain's output
/// stays piped and read, as without flags.
pub fn ensure_owned_with_flags(
    url: &str,
    exe: &Path,
    wait: Duration,
    creation_flags: u32,
) -> Result<OwnedBrain, String> {
    let probe = |a| owner::listener(a, PROBE_WAIT);
    own_with(url, exe, wait, creation_flags, owner::from_env(url), &probe)
}

/// [`ensure_owned_with_flags`] with the launcher's token for `url` (None: no
/// launcher) and the probe of what listens at the brain's address.
fn own_with(
    url: &str,
    exe: &Path,
    wait: Duration,
    creation_flags: u32,
    launcher: Option<String>,
    probe: &dyn Fn(SocketAddr) -> Listener,
) -> Result<OwnedBrain, String> {
    let addr = freefall_client_core::transport::loopback_addr(url)?;
    if let Some(token) = launcher
        && listening(addr)
    {
        return Ok(OwnedBrain::FromLauncher(token));
    }
    match probe(addr) {
        Listener::Freefall => Err(ANOTHER_BRAIN.into()),
        Listener::Other => Err(port_held(addr.port())),
        Listener::Nothing => {
            let python = bundled_python(exe).ok_or_else(|| not_installed(exe))?;
            start_owned(&python, addr, wait, creation_flags)
        }
    }
}

/// Start the brain at `python` on `addr` with a fresh owner token, as
/// [`ensure`] does, and wait up to `wait` for it to listen.
fn start_owned(python: &Path, addr: SocketAddr, wait: Duration, creation_flags: u32) -> Result<OwnedBrain, String> {
    let token = owner::random_hex()?;
    let mut cmd = command(python, addr, &token);
    with_creation_flags(&mut cmd, creation_flags);
    Ok(OwnedBrain::Started(StartedBrain::start(cmd, addr, wait)?, token))
}

#[cfg(windows)]
fn with_creation_flags(cmd: &mut Command, flags: u32) {
    use std::os::windows::process::CommandExt;
    if flags != 0 {
        cmd.creation_flags(flags);
    }
}

#[cfg(not(windows))]
fn with_creation_flags(_: &mut Command, _: u32) {}

/// Another program (not a Freefall brain) holds the app's port.
fn port_held(port: u16) -> String {
    let which = if cfg!(windows) {
        format!("netstat -ano | findstr :{port}")
    } else {
        format!("ss -ltnp | grep :{port}")
    };
    format!(
        "Port {port} is used by another program (not a Freefall brain). Freefall's brain stays on port {port}, \
         where the MCP servers look for it. Close the program using port {port} (see which one with: {which}), \
         then start Freefall again."
    )
}

/// No bundled brain next to the app at `exe` (a cargo build, a copied binary).
fn not_installed(exe: &Path) -> String {
    match exe.parent().and_then(Path::parent) {
        Some(root) => format!(
            "Freefall's brain is not installed next to this app (no {}). Reinstall Freefall.",
            root.join("brain").join("python").join("python.exe").display()
        ),
        None => "Freefall's brain is not installed next to this app. Reinstall Freefall.".into(),
    }
}

/// The hint added to "cannot reach the brain" when this client did not
/// start one (no bundled brain next to it, or a brain that stopped).
pub const START_HINT: &str = "Start the brain first: run freefall-brain.cmd in another terminal and leave it open, \
     or start Freefall from the Start menu. If you pass --brain with another port, give the brain the same port \
     (freefall-brain.cmd --port N).";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::TcpListener;

    fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    #[test]
    fn the_bundled_python_is_one_folder_above_bin() {
        let root = std::env::temp_dir().join(format!("freefall-brain-layout-{}", std::process::id()));
        let python = root.join("brain").join("python");
        std::fs::create_dir_all(&python).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin").join("freefall-windows.exe");
        assert_eq!(bundled_python(&exe), None, "no python.exe yet");
        std::fs::write(python.join("python.exe"), b"").unwrap();
        assert_eq!(bundled_python(&exe), Some(python.join("python.exe")));
        assert_eq!(bundled_python(Path::new("freefall-windows.exe")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_command_is_freefall_brain_cmd_on_the_clients_port() {
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let cmd = command(Path::new("python.exe"), addr, &"a".repeat(64));
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8799",
                "--only-named-hosted"
            ]
        );
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("FREEFALL_EXIT_WITH_APP".as_ref(), Some("1".as_ref()))));
        let token = "a".repeat(64);
        assert!(envs.contains(&("FREEFALL_OWNER_TOKEN".as_ref(), Some(token.as_ref()))));
    }

    #[test]
    fn nothing_starts_outside_an_install_or_when_a_brain_listens() {
        let exe = Path::new("freefall-windows.exe");
        let addr = free_addr();
        assert!(
            ensure(&format!("ws://{addr}/v1/session"), exe, START_WAIT)
                .unwrap()
                .started
                .is_none()
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let ensured = ensure(&url, exe, START_WAIT).unwrap();
        assert!(ensured.started.is_none() && ensured.owner_token.is_none());
        assert_eq!(ensured.url, url);
        assert!(ensure("ws://example.com:8765/v1/session", exe, START_WAIT).is_err());
    }

    #[test]
    fn a_launcher_token_is_used_only_while_its_brain_listens() {
        let exe = Path::new("freefall-windows.exe");
        let token = Some("a".repeat(64));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let ensured = ensure_with(&url, exe, START_WAIT, token.clone()).unwrap();
        assert_eq!(ensured.owner_token, token, "the launcher's brain proves its token");
        // The launcher's brain has gone: the token is not offered to whatever
        // comes next; the run goes on as if no launcher were involved (here
        // outside an install, so nothing starts and nothing is verified).
        // (Port 1: nothing listens there, and no other test can take it.)
        let gone = "ws://127.0.0.1:1/v1/session";
        let ensured = ensure_with(gone, exe, START_WAIT, token).unwrap();
        assert!(ensured.started.is_none() && ensured.owner_token.is_none());
    }

    #[test]
    fn a_missing_brain_program_says_so() {
        let err = StartedBrain::start(Command::new("freefall-no-such-python"), free_addr(), START_WAIT)
            .err()
            .unwrap();
        assert!(
            err.starts_with("cannot start the bundled brain (freefall-no-such-python):"),
            "{err}"
        );
    }

    /// A probe that answers `what` and records the addresses it was asked about.
    fn probe_says(what: Listener, asked: &RefCell<Vec<SocketAddr>>) -> impl Fn(SocketAddr) -> Listener {
        move |a| {
            asked.borrow_mut().push(a);
            what
        }
    }

    #[test]
    fn the_app_proves_a_launchers_brain_only_while_it_listens() {
        let exe = Path::new("freefall-app.exe");
        let token = "a".repeat(64);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let asked = RefCell::new(Vec::new());
        let probe = probe_says(Listener::Freefall, &asked);
        let owned = own_with(&url, exe, START_WAIT, 0, Some(token.clone()), &probe).unwrap();
        assert!(matches!(&owned, OwnedBrain::FromLauncher(_)), "{owned:?}");
        assert_eq!(owned.token(), token);
        assert!(asked.borrow().is_empty(), "the launcher's brain is not probed");
        // Its brain has gone: the token is not offered to whatever comes
        // next. Nothing listens, and outside an install there is no brain
        // to start. (Port 1: nothing listens there.)
        let gone = "ws://127.0.0.1:1/v1/session";
        let probe = probe_says(Listener::Nothing, &asked);
        let err = own_with(gone, exe, START_WAIT, 0, Some(token), &probe).unwrap_err();
        assert!(
            err.starts_with("Freefall's brain is not installed next to this app"),
            "{err}"
        );
        assert_eq!(asked.borrow().len(), 1, "probed once");
    }

    #[test]
    fn another_freefall_brain_is_never_shared() {
        let addr = free_addr();
        let url = format!("ws://{addr}/v1/session");
        let asked = RefCell::new(Vec::new());
        let probe = probe_says(Listener::Freefall, &asked);
        let err = own_with(&url, Path::new("freefall-app.exe"), START_WAIT, 0, None, &probe).unwrap_err();
        assert_eq!(err, ANOTHER_BRAIN);
        // Both ways it can happen, each with what the user can do (BR-2):
        // Freefall already open (its brain has no window of its own), or
        // the Start menu's brain window.
        assert!(err.starts_with("Another Freefall brain is already running."), "{err}");
        assert!(err.contains("use its status window (Stop, Resume, Quit)"), "{err}");
        assert!(err.contains("click Quit there"), "{err}");
        assert!(
            err.contains("\"Freefall brain\" window from the Start menu is open, close it"),
            "{err}"
        );
        assert!(!err.contains("taskbar"), "the app's brain has no window there: {err}");
        assert_eq!(*asked.borrow(), [addr], "probed once, at the asked address");
    }

    #[test]
    fn another_program_on_the_port_is_named_and_the_brain_never_moves() {
        let addr = free_addr();
        let url = format!("ws://{addr}/v1/session");
        let asked = RefCell::new(Vec::new());
        let probe = probe_says(Listener::Other, &asked);
        let err = own_with(&url, Path::new("freefall-app.exe"), START_WAIT, 0, None, &probe).unwrap_err();
        let port = addr.port();
        let first = format!("Port {port} is used by another program (not a Freefall brain).");
        assert!(err.starts_with(&first), "{err}");
        assert!(err.contains(&format!(":{port})")), "says how to find it: {err}");
        assert_eq!(*asked.borrow(), [addr], "no other port is tried");
    }

    #[test]
    fn the_real_probe_names_the_port_another_program_holds() {
        use std::io::Write;
        // A program that answers HTTP but is no WebSocket brain.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = other.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = other.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
        });
        let url = format!("ws://{addr}/v1/session");
        let err = ensure_owned(&url, Path::new("freefall-app.exe"), START_WAIT).unwrap_err();
        t.join().unwrap();
        let first = format!("Port {} is used by another program", addr.port());
        assert!(err.starts_with(&first), "{err}");
    }

    #[test]
    fn a_free_port_without_a_bundled_brain_starts_nothing() {
        let addr = free_addr();
        let url = format!("ws://{addr}/v1/session");
        let exe = Path::new("freefall-app.exe");
        let err = ensure_owned_with_flags(&url, exe, START_WAIT, CREATE_NO_WINDOW).unwrap_err();
        assert_eq!(
            err,
            "Freefall's brain is not installed next to this app. Reinstall Freefall."
        );
        assert!(!listening(addr), "nothing was started");
        assert!(ensure_owned("http://127.0.0.1:1/v1/session", exe, START_WAIT).is_err());
    }

    #[test]
    fn in_an_install_a_free_port_gets_the_bundled_brain() {
        // The MSI's layout with an empty file for the brain's Python: it
        // cannot start, and the error names the bundled Python, so the app
        // went for it.
        let root = std::env::temp_dir().join(format!("freefall-owned-layout-{}", std::process::id()));
        let python = root.join("brain").join("python");
        std::fs::create_dir_all(&python).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin").join("freefall-app.exe");
        let python_exe = python.join("python.exe");
        assert_eq!(bundled_brain_python(&exe), None, "no python.exe yet");
        let nothing = |_: SocketAddr| Listener::Nothing;
        let url = format!("ws://{}/v1/session", free_addr());
        let err = own_with(&url, &exe, START_WAIT, CREATE_NO_WINDOW, None, &nothing).unwrap_err();
        let missing = format!("(no {})", python_exe.display());
        assert!(err.contains(&missing), "{err}");
        std::fs::write(&python_exe, b"").unwrap();
        assert_eq!(bundled_brain_python(&exe), Some(python_exe.clone()));
        let err = own_with(&url, &exe, START_WAIT, CREATE_NO_WINDOW, None, &nothing).unwrap_err();
        std::fs::remove_dir_all(&root).unwrap();
        let bundled = format!("cannot start the bundled brain ({}):", python_exe.display());
        assert!(err.starts_with(&bundled), "{err}");
    }

    #[test]
    fn an_owned_brain_never_prints_its_token() {
        let owned = OwnedBrain::FromLauncher("a".repeat(64));
        assert_eq!(owned.token(), "a".repeat(64));
        assert_eq!(format!("{owned:?}"), "OwnedBrain::FromLauncher");
    }

    #[cfg(windows)]
    #[test]
    fn a_started_brain_comes_with_a_fresh_token_and_stops_on_drop() {
        // cmd.exe stands in for the brain's Python: it ignores the brain's
        // arguments and reads its stdin pipe, which stays open while the
        // brain runs. The test holds the port, as the brain would once it
        // listens. CREATE_NO_WINDOW: no console window opens.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (cmd_exe, wait) = (Path::new("cmd.exe"), Duration::from_secs(20));
        let owned = start_owned(cmd_exe, addr, wait, CREATE_NO_WINDOW).unwrap();
        let (mut brain, token) = match owned {
            OwnedBrain::Started(brain, token) => (brain, token),
            other => panic!("{other:?}"),
        };
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|c| c.is_ascii_hexdigit()));
        assert!(brain.exited().is_none(), "still running");
        let pid = brain.child.id();
        let started = crate::win::probe::start_time(pid);
        assert!(started.is_some(), "the stand-in brain runs");
        drop(brain);
        assert_ne!(crate::win::probe::start_time(pid), started, "stopped with the app");
        // Two starts, two tokens.
        let again = start_owned(cmd_exe, addr, wait, CREATE_NO_WINDOW).unwrap();
        assert_ne!(again.token(), token);
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_exits_at_once_reports_its_own_output() {
        let cmd = sh("echo 'brain python: test'; echo 'ModuleNotFoundError: No module named freefall' >&2; exit 3");
        let addr = free_addr();
        let err = StartedBrain::start(cmd, addr, START_WAIT).err().unwrap();
        assert!(
            err.starts_with(&format!("the brain exited (exit code 3) before it listened on {addr}.")),
            "{err}"
        );
        assert!(
            err.contains("\nbrain: ModuleNotFoundError: No module named freefall"),
            "{err}"
        );
        assert!(err.contains("\nbrain: brain python: test"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_brain_that_never_listens_is_stopped() {
        let start = Instant::now();
        let err = StartedBrain::start(sh("exec sleep 30"), free_addr(), Duration::from_millis(500))
            .err()
            .unwrap();
        assert!(err.contains("did not listen"), "{err}");
        assert!(err.ends_with("It printed nothing."), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10), "stopped, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn a_listening_brain_is_used_and_stopped_on_drop() {
        // A stand-in brain that prints a note and then listens until killed.
        let addr = free_addr();
        let script = format!(
            "echo 'note: model x needs KEY, which is not set'; \
             exec python3 -c 'import socket, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); time.sleep(60)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        assert_eq!(brain.notes(), ["note: model x needs KEY, which is not set"]);
        assert!(brain.exited().is_none(), "still running");
        drop(brain);
        assert!(!listening(addr), "the brain stopped with the run");
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_dies_during_the_run_says_why() {
        let addr = free_addr();
        let script = format!(
            "exec python3 -c 'import socket, sys, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); \
             time.sleep(1); print(\"error: boom\", file=sys.stderr); sys.exit(4)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let why = loop {
            if let Some(why) = brain.exited() {
                break why;
            }
            assert!(Instant::now() < deadline, "the stand-in brain should exit");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(
            why,
            "the brain exited (exit code 4) during the run. Its output:\nbrain: error: boom"
        );
    }
}
