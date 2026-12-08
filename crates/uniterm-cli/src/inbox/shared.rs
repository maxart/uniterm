//! An explicit link joins one source Project to an authoritative remote board.
//! The bridge sends the verified invocation, link proof, and one operation over SSH.
use super::{exchange, Author, ControlCommand, ControlResult, Operation, ProjectId};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;
use uniterm_client::machines::{catalog_path, inbox_command, list_at, select, ssh_diagnostic};
use uniterm_core::inbox::PeerAuthor;

const READY: &[u8] = b"UNITERM-SHARED-INBOX/2\n";
const LIMIT: u64 = uniterm_proto::CONTROL_MAX_FRAME_BYTES as u64;
type Result<T> = std::result::Result<T, String>;

#[derive(Serialize, Deserialize)]
struct Link {
    server: u64,
    target: String,
    workspace: String,
    project: ProjectId,
    epoch: u64,
    source: String,
    local_epoch: u64,
    #[serde(default)]
    proof: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    workspace: String,
    project: ProjectId,
    action: Action,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Inspect,
    Register {
        source: String,
        origin_epoch: u64,
        origin_project: ProjectId,
        verifier: [u8; 32],
        epoch: u64,
    },
    Unregister {
        source: String,
        epoch: u64,
    },
    Inbox {
        author: Author,
        proof: String,
        epoch: u64,
        operation: Operation,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Board { epoch: u64, project: ProjectId },
    Inbox(Box<ControlResult>),
}

fn read_line(reader: &mut impl BufRead, limit: u64) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(limit + 1).read_until(b'\n', &mut line)?;
    if line.len() as u64 > limit || (!line.is_empty() && !line.ends_with(b"\n")) {
        return Err(io::Error::other("incomplete or oversized Inbox frame"));
    }
    Ok(line)
}

// A socket timeout alone restarts after each short read. Enforce the same
// absolute budget even if the peer trickles its marker or response.
fn timed_line(
    reader: &mut BufReader<UnixStream>,
    limit: usize,
    deadline: std::time::Instant,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        reader.get_ref().set_read_timeout(Some(left))?;
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return if line.is_empty() {
                Ok(line)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let newline = bytes.iter().position(|&b| b == b'\n');
        let n = newline.map_or(bytes.len(), |end| end + 1);
        if n > limit - line.len() {
            return Err(io::Error::other("oversized shared Inbox frame"));
        }
        line.extend_from_slice(&bytes[..n]);
        reader.consume(n);
        if newline.is_some() {
            return Ok(line);
        }
    }
}

fn write_line(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 >= LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Inbox frame exceeds the transport limit",
        ));
    }
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn socket_reader(path: &Path) -> Result<BufReader<UnixStream>> {
    let stream = UnixStream::connect(path.with_extension("control.sock"))
        .map_err(|e| format!("cannot connect to the running Workspace: {e}"))?;
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout).map_err(err)?;
    stream.set_write_timeout(timeout).map_err(err)?;
    Ok(BufReader::new(stream))
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// On Linux a terminated CLI must not leave its SSH child waiting on a watch.
/// Other Unix targets propagate EOF through the transport to the remote helper.
fn bind_parent(command: &mut std::process::Command) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let parent = std::process::id();
        // SAFETY: only prctl and getppid run between fork and exec. Checking
        // the parent after registration also covers death before prctl.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECANCELED));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = command;
}

fn timeout(operation: &Operation) -> Duration {
    let ms = match operation {
        Operation::Watch { timeout_ms, .. } => (*timeout_ms).min(300_000),
        _ => 0,
    };
    Duration::from_millis(ms + 10_000)
}

fn serve_request(request: Request, manage: bool) -> Result<Reply> {
    // The ordinary helper cannot create its own grants. Management is a
    // separate explicit SSH-account command and uses the owner socket.
    if matches!(request.action, Action::Inbox { .. }) == manage {
        return Err("Inbox helper mode does not permit this operation".into());
    }
    let mut watch_timeout = None;
    let path = crate::checked_socket_path(&request.workspace)?;
    let mut reader = socket_reader(&path)?;
    let command = match request.action {
        Action::Inspect => ControlCommand::Inbox {
            project: Some(request.project),
            identity: None,
            epoch: None,
            operation: Operation::Context,
        },
        Action::Register {
            source,
            origin_epoch,
            origin_project,
            verifier,
            epoch,
        } => ControlCommand::Inbox {
            project: Some(request.project),
            identity: None,
            epoch: Some(epoch),
            operation: Operation::RegisterPeer {
                source,
                origin_epoch,
                origin_project,
                verifier,
            },
        },
        Action::Unregister { source, epoch } => ControlCommand::Inbox {
            project: Some(request.project),
            identity: None,
            epoch: Some(epoch),
            operation: Operation::UnregisterPeer { source },
        },
        Action::Inbox {
            author,
            proof,
            epoch,
            operation,
        } => {
            if !operation.allowed_for_peer() {
                return Err("operation unavailable on a shared board".into());
            }
            if matches!(operation, Operation::Watch { .. }) {
                watch_timeout = Some(timeout(&operation));
            }
            reader
                .get_ref()
                .set_read_timeout(Some(timeout(&operation)))
                .map_err(err)?;
            ControlCommand::InboxPeer {
                project: request.project,
                author,
                proof,
                epoch: Some(epoch),
                operation,
            }
        }
    };
    let result =
        super::exchange_cancellable(&mut reader, &request.workspace, command, watch_timeout)?;
    match result {
        ControlResult::Inbox { epoch, project, .. } if manage => {
            Ok(Reply::Board { epoch, project })
        }
        ControlResult::Inbox { .. } => Ok(Reply::Inbox(Box::new(result))),
        _ => Err("unexpected Inbox response".into()),
    }
}

// Invoked under the saved SSH account. Only typed requests enter the owner socket.
fn serve(manage: bool) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    output
        .write_all(READY)
        .and_then(|()| output.flush())
        .map_err(err)?;
    loop {
        let line = read_line(&mut input, LIMIT).map_err(err)?;
        if line.is_empty() {
            return Ok(());
        }
        let reply = serde_json::from_slice(&line)
            .map_err(err)
            .and_then(|request| serve_request(request, manage));
        match write_line(&mut output, &reply) {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                // An oversized serialized reply has not written any bytes.
                write_line(&mut output, &Result::<Reply>::Err(error.to_string())).map_err(err)?;
            }
            written => written.map_err(err)?,
        }
    }
}

pub(crate) fn peer_helper(manage: bool) -> i32 {
    match serve(manage) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("uniterm inbox-peer: {error}");
            1
        }
    }
}

struct Transport {
    stream: BufReader<UnixStream>,
    child: Option<Child>,
    errors: UnixStream,
    diagnostic: Option<std::thread::JoinHandle<String>>,
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Transport {
    fn stop(&mut self) -> String {
        let Some(mut child) = self.child.take() else {
            return String::new();
        };
        let _ = self.stream.get_ref().shutdown(std::net::Shutdown::Both);
        // SAFETY: the unreaped child leads the dedicated group created below.
        // A configured SSH proxy must not retain the protocol or stderr pipes.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
        let _ = self.errors.shutdown(std::net::Shutdown::Read);
        self.diagnostic
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_default()
    }

    fn open(target: &str) -> Result<Self> {
        Self::open_mode(target, false)
    }

    fn open_admin(target: &str) -> Result<Self> {
        Self::open_mode(target, true)
    }

    fn open_mode(target: &str, manage: bool) -> Result<Self> {
        let (local, ssh) = UnixStream::pair().map_err(err)?;
        local
            .set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(err)?;
        local
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(err)?;
        let (errors, writer) = UnixStream::pair().map_err(err)?;
        let reader = errors.try_clone().map_err(err)?;
        let mut command = inbox_command(target, manage).map_err(err)?;
        bind_parent(&mut command);
        let child = command
            .stdin(OwnedFd::from(ssh.try_clone().map_err(err)?))
            .stdout(OwnedFd::from(ssh))
            .stderr(OwnedFd::from(writer))
            .process_group(0)
            .spawn()
            .map_err(err)?;
        let mut transport = Self {
            stream: BufReader::new(local),
            child: Some(child),
            errors,
            diagnostic: Some(std::thread::spawn(move || ssh_diagnostic(reader))),
        };
        if let Err(error) = transport.handshake() {
            let reason = transport.stop();
            return Err(if reason.is_empty() {
                error
            } else {
                format!("{error}: {reason}")
            });
        }
        Ok(transport)
    }

    fn handshake(&mut self) -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut remaining = 8192;
        while remaining >= READY.len() {
            let line = timed_line(&mut self.stream, remaining, deadline).map_err(err)?;
            if line == READY {
                return Ok(());
            }
            if line.starts_with(b"UNITERM-SHARED-INBOX/") {
                return Err("shared Inbox protocol mismatch; update the remote Uniterm".into());
            }
            if line.is_empty() {
                break;
            }
            remaining -= line.len();
        }
        Err("shared Inbox helper unavailable; check SSH authentication, host trust and the remote Uniterm version".into())
    }

    fn send(&mut self, request: Request) -> Result<Reply> {
        let deadline = match &request.action {
            Action::Inspect | Action::Register { .. } | Action::Unregister { .. } => {
                Duration::from_secs(15)
            }
            Action::Inbox { operation, .. } => timeout(operation) + Duration::from_secs(5),
        };
        write_line(self.stream.get_mut(), &request).map_err(err)?;
        let line = timed_line(
            &mut self.stream,
            LIMIT as usize,
            std::time::Instant::now() + deadline,
        )
        .map_err(err)?;
        serde_json::from_slice::<Result<Reply>>(&line).map_err(|_| {
            "invalid or closed shared Inbox response; retry posts with the same key".to_string()
        })?
    }
}

fn link_path(socket: &Path, project: ProjectId) -> PathBuf {
    socket.with_extension(format!("project-{}.inbox-link", project.0))
}

pub(super) fn linked(socket: &Path, project: ProjectId, epoch: u64) -> bool {
    load(&link_path(socket, project))
        .is_ok_and(|link| link.local_epoch == epoch && !link.proof.is_empty())
}

pub(super) fn configure(socket: &Path, args: &[String]) -> Result<()> {
    let usage = "use inbox link SERVER REMOTE_PROJECT --project LOCAL_PROJECT [--remote-workspace NAME] [--source LABEL], or inbox unlink|links --project LOCAL_PROJECT";
    let link = args[0] == "link";
    let mut options = args[1..].iter();
    let destination = if link {
        Some((
            options.next().ok_or(usage)?,
            ProjectId(super::number(options.next().ok_or(usage)?)?),
        ))
    } else {
        None
    };
    let mut project = None;
    let mut workspace = None;
    let mut label = "peer";
    let mut human = false;
    let mut local_only = false;
    while let Some(option) = options.next() {
        match option.as_str() {
            "--project" => project = Some(ProjectId(super::number(options.next().ok_or(usage)?)?)),
            "--remote-workspace" if link => workspace = Some(options.next().ok_or(usage)?.clone()),
            "--source" if link => label = options.next().ok_or(usage)?,
            "--local-only" if args[0] == "unlink" => local_only = true,
            "--human" => human = true,
            _ => return Err(usage.into()),
        }
    }
    if !human
        && (std::env::var_os("UNITERM_PANE_ID").is_some()
            || std::env::var_os("UNITERM_INBOX_IDENTITY").is_some())
    {
        return Err(
            "Project Inbox links are managed by the human; use --human explicitly inside a Pane"
                .into(),
        );
    }
    let project = project.ok_or(usage)?;
    let path = link_path(socket, project);
    // Serialize link/unlink across processes, including the remote grant
    // exchange, so a delayed unlink cannot remove a replacement link.
    let _lock = if args[0] != "links" {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(socket.with_extension("inbox-links.lock"))
            .map_err(err)?;
        file.try_lock()
            .map_err(|_| "another Inbox link change is in progress")?;
        Some(file)
    } else {
        None
    };
    if args[0] == "unlink" {
        let record = load(&path)?;
        if !local_only && !record.proof.is_empty() {
            record.check_server(&catalog_path().map_err(err)?)?;
            record.unregister(&mut Transport::open_admin(&record.target)?)
                .map_err(|e| format!("could not revoke the destination link: {e}. Use --local-only if the destination has gone away"))?;
        }
        fs::remove_file(&path).map_err(err)?;
        println!("Removed shared Inbox link for Project {}", project.0);
        return Ok(());
    }
    let Some((selector, remote_project)) = destination else {
        let link = load(&path)?;
        println!(
            "Server {} ({}) / {} / Project {} as {}",
            link.server, link.target, link.workspace, link.project.0, link.source
        );
        return Ok(());
    };
    if path.try_exists().map_err(err)? {
        return Err("Project is already linked; unlink it before changing destinations".into());
    }
    if label.is_empty()
        || label.len() > 30
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(
            "source label must use 1 to 30 ASCII letters, digits, dots, hyphens or underscores"
                .into(),
        );
    }
    let local_name = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("invalid Workspace socket")?;
    let ControlResult::Inbox {
        epoch: local_epoch, ..
    } = exchange(
        &mut socket_reader(socket)?,
        local_name,
        ControlCommand::Inbox {
            project: Some(project),
            identity: None,
            epoch: None,
            operation: Operation::Context,
        },
    )?
    else {
        return Err("unexpected local Project discovery".into());
    };
    let profiles = list_at(&catalog_path().map_err(err)?).map_err(err)?;
    let server = select(&profiles, selector).map_err(err)?;
    if !server.enabled {
        return Err("saved Server is disabled".into());
    }
    let workspace = workspace.unwrap_or_else(|| server.workspace.clone());
    uniterm_proto::validate_workspace_name(&workspace).map_err(err)?;
    let mut admin = Transport::open_admin(&server.target)?;
    let Reply::Board {
        epoch,
        project: observed,
    } = admin.send(Request {
        workspace: workspace.clone(),
        project: remote_project,
        action: Action::Inspect,
    })?
    else {
        return Err("unexpected remote Project discovery".into());
    };
    if observed != remote_project {
        return Err("remote Project mismatch".into());
    }
    // The public source id and the secret proof have independent random bytes.
    let mut nonce = [0u8; 48];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut nonce))
        .map_err(err)?;
    let id: String = nonce[..16].iter().map(|b| format!("{b:02x}")).collect();
    let proof: String = nonce[16..].iter().map(|b| format!("{b:02x}")).collect();
    let record = Link {
        server: server.id,
        target: server.target.clone(),
        workspace,
        project: observed,
        epoch,
        source: format!("{label}:{id}"),
        local_epoch,
        proof,
    };
    let tmp = path.with_extension(format!("inbox-link-{id}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(err)?;
    let result = (|| -> Result<()> {
        use sha2::{Digest, Sha256};
        write_line(&mut file, &record)
            .and_then(|()| file.sync_all())
            .map_err(err)?;
        let registered = admin.send(Request {
            workspace: record.workspace.clone(),
            project: record.project,
            action: Action::Register {
                source: record.source.clone(),
                origin_epoch: local_epoch,
                origin_project: project,
                verifier: Sha256::digest(record.proof.as_bytes()).into(),
                epoch,
            },
        }).map_err(|error| format!(
            "registration for source {} failed or was interrupted: {error}. Check this source on the destination with ut inbox sources", record.source
        ))?;
        if !matches!(registered, Reply::Board {epoch: e, project: p} if e == epoch && p == record.project)
        {
            return Err(format!(
                "unexpected registration response for destination source {}",
                record.source
            ));
        }
        if let Err(error) = fs::hard_link(&tmp, &path) {
            record.unregister(&mut admin).map_err(|rollback| {
                format!(
                    "could not save link ({error}) or revoke destination source {} ({rollback})",
                    record.source
                )
            })?;
            return Err(err(error));
        }
        Ok(())
    })();
    let _ = fs::remove_file(tmp);
    result?;
    println!(
        "Project {} shares Server {} / {} / Project {}. Use ut inbox discover --shared.",
        project.0, server.label, record.workspace, observed.0
    );
    Ok(())
}

fn load(path: &Path) -> Result<Link> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("cannot read Project Inbox link: {e}"))?;
    let metadata = file.metadata().map_err(err)?;
    if !metadata.is_file() || metadata.mode() & 0o077 != 0 || metadata.len() > 8192 {
        return Err("invalid Inbox link".into());
    }
    serde_json::from_reader(file.take(8193)).map_err(err)
}

impl Link {
    fn unregister(&self, transport: &mut Transport) -> Result<()> {
        let reply = transport.send(Request {
            workspace: self.workspace.clone(),
            project: self.project,
            action: Action::Unregister {
                source: self.source.clone(),
                epoch: self.epoch,
            },
        })?;
        if matches!(reply, Reply::Board {epoch, project} if epoch == self.epoch && project == self.project)
        {
            Ok(())
        } else {
            Err("unexpected destination source revocation response".into())
        }
    }
    fn check_server(&self, catalog: &Path) -> Result<()> {
        let profiles = list_at(catalog).map_err(err)?;
        if !profiles
            .iter()
            .any(|p| p.id == self.server && p.enabled && p.target == self.target)
        {
            return Err("linked Server was disabled, removed, or retargeted".into());
        }
        Ok(())
    }
}

// The catalog is append-only. Replacing the file or appending another event
// invalidates this request-local proof without replaying an unchanged log.
fn catalog_stamp(path: &Path) -> Result<(u64, u64, u64)> {
    let metadata = path.metadata().map_err(err)?;
    Ok((metadata.dev(), metadata.ino(), metadata.len()))
}

pub(super) struct Connection {
    catalog: PathBuf,
    stamp: (u64, u64, u64),
    transport: Transport,
    link: Link,
    author: Author,
    path: PathBuf,
    paused: bool,
}
impl Connection {
    pub(super) fn open(socket: &Path, origin: ControlResult) -> Result<Self> {
        let ControlResult::Inbox {
            epoch,
            project,
            author: Author::Agent { pane, invocation },
            page,
            ..
        } = origin
        else {
            return Err("shared Inbox requires a verified local agent".into());
        };
        let path = link_path(socket, project);
        let link = load(&path)?;
        if link.proof.is_empty() {
            return Err(
                "legacy Inbox link needs a new source grant; unlink and link the Project again"
                    .into(),
            );
        }
        if epoch != link.local_epoch {
            return Err(
                "local Workspace restarted; rediscover and re-link the shared Inbox".into(),
            );
        }
        let catalog = catalog_path().map_err(err)?;
        let stamp = catalog_stamp(&catalog)?;
        link.check_server(&catalog)?;
        let author = Author::Peer(Box::new(PeerAuthor {
            source: link.source.clone(),
            epoch,
            project,
            pane,
            invocation,
            board: link.project,
        }));
        let transport = Transport::open(&link.target)?;
        Ok(Self {
            catalog,
            stamp,
            transport,
            link,
            author,
            path,
            paused: page.paused,
        })
    }

    pub(super) fn check_origin(&mut self, origin: ControlResult) -> Result<()> {
        if let (
            Author::Peer(peer),
            ControlResult::Inbox {
                epoch,
                project,
                author: Author::Agent { pane, invocation },
                page,
                ..
            },
        ) = (&self.author, origin)
        {
            if (peer.epoch, peer.project, peer.pane, peer.invocation)
                == (epoch, project, pane, invocation)
                && load(&self.path)?.source == peer.source
            {
                let stamp = catalog_stamp(&self.catalog)?;
                if stamp != self.stamp {
                    self.link.check_server(&self.catalog)?;
                    self.stamp = stamp;
                }
                self.paused = page.paused;
                return Ok(());
            }
        }
        Err("origin invocation or shared Inbox link changed".into())
    }

    pub(super) fn request(
        &mut self,
        epoch: Option<u64>,
        operation: Operation,
    ) -> Result<ControlResult> {
        if !operation.allowed_for_peer() {
            return Err("operation unavailable on a shared board".into());
        }
        if self.paused
            && !matches!(
                operation,
                Operation::Discover
                    | Operation::Context
                    | Operation::Read { .. }
                    | Operation::List { .. }
                    | Operation::Watch { .. }
            )
        {
            return Err("the originating Project Inbox is paused".into());
        }
        if epoch.is_some_and(|e| e != self.link.epoch) {
            return Err("epoch_mismatch: expected the linked board's epoch".into());
        }
        let reply = self.transport.send(Request {
            workspace: self.link.workspace.clone(),
            project: self.link.project,
            action: Action::Inbox {
                author: self.author.clone(),
                proof: self.link.proof.clone(),
                epoch: self.link.epoch,
                operation,
            },
        })?;
        if let Reply::Inbox(result) = reply {
            if matches!(result.as_ref(), ControlResult::Inbox { epoch, project, author, .. }
                if *epoch == self.link.epoch && *project == self.link.project && *author == self.author)
            {
                return Ok(*result);
            }
        }
        Err("unexpected shared Inbox identity, Project or epoch".into())
    }
}
