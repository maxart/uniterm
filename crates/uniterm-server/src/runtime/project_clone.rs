//! Clone into an exclusively created directory on the serving host.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const CLONE_STALL_LIMIT: Duration = Duration::from_secs(30 * 60);
const CLONE_TIME_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);

struct Destination {
    path: PathBuf,
    directory: File,
    dev: u64,
    ino: u64,
}

impl Destination {
    fn reserve(root: &str) -> Result<Self, String> {
        let path = Path::new(root);
        let leaf = path
            .file_name()
            .ok_or("Choose a new folder inside an existing directory")?;
        let parent = path
            .parent()
            .and_then(Path::to_str)
            .ok_or("Choose a full destination path")?;
        let path = PathBuf::from(super::project_directory::validate(parent)?).join(leaf);
        std::fs::create_dir(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "Destination already exists. Choose a new folder, or open the existing checkout."
                    .to_string()
            } else {
                format!("Could not create the destination folder: {e}")
            }
        })?;
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("Could not open the destination folder: {e}"))?;
        let meta = directory.metadata().map_err(|e| e.to_string())?;
        Ok(Self {
            path,
            directory,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn still_owned(&self) -> bool {
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.is_dir() && m.dev() == self.dev && m.ino() == self.ino)
    }

    fn finish(self, result: Result<(), String>) -> Result<String, String> {
        if !self.still_owned() {
            return Err("The destination folder changed while Git was cloning it".into());
        }
        match result {
            Ok(()) => self
                .path
                .into_os_string()
                .into_string()
                .map_err(|_| "The cloned path is not UTF-8".into()),
            Err(error) => {
                // Git cleans up its own failed checkout. Remove only our empty
                // reservation: another process may have put data here meanwhile.
                if std::fs::remove_dir(&self.path).is_err() {
                    Err(format!(
                        "{error}. The folder was kept at {}",
                        self.path.display()
                    ))
                } else {
                    Err(error)
                }
            }
        }
    }
}

/// Terminate the Git child and its helpers if the active job is dropped.
struct CloneGroup(Option<u32>);
impl Drop for CloneGroup {
    fn drop(&mut self) {
        // SAFETY: only the process group created for this Git invocation is addressed.
        if let Some(pid) = self.0 {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

pub(super) async fn run(url: &str, root: String) -> Result<String, String> {
    uniterm_proto::validate_clone_url(url)?;
    let dest = tokio::task::spawn_blocking(move || Destination::reserve(&root))
        .await
        .map_err(|_| "Could not prepare the destination folder")??;
    let source = if let Some(path) = url.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(path).into_os_string())
    } else {
        Some(std::ffi::OsString::from(url))
    };
    let result = match source {
        Some(source) => clone_into(&source, &dest.directory).await,
        None => Err("The Workspace host has no home directory".into()),
    };
    tokio::task::spawn_blocking(move || dest.finish(result))
        .await
        .map_err(|_| "Could not finish opening the checkout")?
}

async fn clone_into(url: &std::ffi::OsStr, destination: &File) -> Result<(), String> {
    crate::pty::prepare_process_spawn();
    let mut command = tokio::process::Command::new("git");
    command
        .args([
            "-c",
            "protocol.ext.allow=never",
            "clone",
            "--progress",
            "--",
        ])
        .arg(url)
        .arg(".")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let dir_fd = destination.as_raw_fd();
    // SAFETY: fchdir and setsid are async-signal-safe. The caller holds the
    // directory open across spawn. Renaming it cannot redirect the checkout.
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(dir_fd) < 0 || libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|error| format!("Could not start Git on the Workspace host: {error}"))?;
    wait_for_git(child, CLONE_TIME_LIMIT, CLONE_STALL_LIMIT).await
}

// Git writes progress for network and local clone phases to stderr. Discard
// the bytes immediately: remote output can contain credentials. No worker or
// timer exists when there is no active clone.
async fn stalled(mut progress: Option<tokio::process::ChildStderr>, limit: Duration) {
    use tokio::io::AsyncReadExt;
    use tokio::time::{sleep_until, timeout_at, Instant};

    let mut deadline = Instant::now() + limit;
    if let Some(pipe) = progress.as_mut() {
        let mut buf = [0; 4096];
        while let Ok(Ok(n)) = timeout_at(deadline, pipe.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            deadline = Instant::now() + limit;
        }
    }
    sleep_until(deadline).await;
}

async fn wait_for_git(
    mut child: tokio::process::Child,
    limit: Duration,
    stall_limit: Duration,
) -> Result<(), String> {
    let mut group = CloneGroup(child.id());
    let progress = child.stderr.take();
    let result = tokio::select! {
        biased;
        status = child.wait() => Ok(status.map_err(|e| format!("Could not wait for Git: {e}"))?),
        _ = tokio::time::sleep(limit) => Err("Git clone timed out"),
        _ = stalled(progress, stall_limit) => Err("Git clone stopped reporting progress"),
    };
    let status = match result {
        Ok(status) => status,
        Err(reason) => {
            drop(group);
            let _ = child.kill().await;
            return Err(format!(
                "{reason}. Check the connection and authentication on the Workspace host"
            ));
        }
    };
    group.0 = None; // The process has been reaped and its PID may be reused.
    if status.success() {
        Ok(())
    } else {
        Err(format!("Git clone failed ({status}). Check the repository address and Git credentials on the Workspace host"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn supported_git_transports_accept_hosts_and_reject_options_helpers_and_credentials() {
        for url in [
            "https://github.com/o/r.git",
            "ssh://git@gitlab.com:2222/o/r.git",
            "git@code.example:o/r.git",
            "git://code.example/r",
            "/path with spaces/repo",
            "file:///tmp/repo",
        ] {
            assert!(uniterm_proto::validate_clone_url(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "--upload-pack=other",
            "ext::other",
            "foreign://untrusted/a",
            "https://user:token@host/repo",
            "https://host/team/repo.git?signature=example",
            "http://host/team/repo.git#fragment",
            "ssh://user:secret@host/repo",
            "https://host/\narg",
        ] {
            assert!(uniterm_proto::validate_clone_url(url).is_err());
        }
    }

    #[tokio::test]
    async fn stalled_git_releases_its_process_group_on_timeout() {
        use std::os::unix::process::CommandExt;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo ready; wait"])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        let mut pipe = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        pipe.read_line(&mut ready).await.unwrap();
        assert_eq!(ready, "ready\n");
        assert!(
            wait_for_git(child, Duration::from_millis(50), CLONE_STALL_LIMIT)
                .await
                .unwrap_err()
                .contains("timed out")
        );
        // The helper inherited stdout. EOF proves it no longer holds the pipe.
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), pipe.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        // SAFETY: signal zero only checks whether our former child exists.
        assert_eq!(unsafe { libc::kill(pid as _, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[tokio::test]
    async fn clone_progress_rearms_the_stall_deadline_and_silence_releases_it() {
        use std::os::unix::process::CommandExt;
        for (script, succeeds) in [
            ("for n in 1 2 3 4 5 6; do echo . >&2; sleep .1; done", true),
            ("exec sleep 60", false),
        ] {
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", script])
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command.as_std_mut().process_group(0);
            let result = wait_for_git(
                command.spawn().unwrap(),
                CLONE_TIME_LIMIT,
                Duration::from_millis(450),
            )
            .await;
            if succeeds {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(result.unwrap_err().contains("stopped reporting progress"));
            }
        }
    }

    #[tokio::test]
    async fn clone_claims_one_new_directory_and_preserves_existing_data() {
        let base = std::env::temp_dir().join(format!(
            "ut-clone-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&base).unwrap();
        let repo = base.join("source repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
                .status
                .success())
        };
        git(&["init", "--quiet"]);
        std::fs::write(repo.join("readme"), "from upstream").unwrap();
        git(&["add", "readme"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "initial",
        ]);
        // The last space belongs to the parent name. Both spellings can
        // coexist, so trimming a parsed component can clone into the wrong one.
        let parent = base.join("team ");
        let sibling = base.join("team");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let target = parent.join("new folder");
        let root = target.to_str().unwrap();
        let url = repo.to_str().unwrap();
        let (a, b) = tokio::join!(run(url, root.into()), run(url, root.into()));
        assert_ne!(a.is_ok(), b.is_ok(), "{a:?}, {b:?}");
        assert!(a
            .err()
            .or_else(|| b.err())
            .unwrap()
            .contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(target.join("readme")).unwrap(),
            "from upstream"
        );
        assert!(target.join(".git").is_dir());
        assert!(!sibling.join("new folder").exists());
        let marker = target.join("my work");
        std::fs::write(&marker, "keep").unwrap();
        assert!(run(url, root.into())
            .await
            .unwrap_err()
            .contains("already exists"));
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "keep");
        let missing = base.join("missing-source");
        let retry = base.join("failed-clone");
        assert!(
            run(missing.to_str().unwrap(), retry.to_str().unwrap().into())
                .await
                .is_err()
        );
        assert!(
            !retry.exists(),
            "failed checkout left its empty reservation behind"
        );
        let link = base.join("symbolic");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(run(url, link.to_str().unwrap().into())
            .await
            .unwrap_err()
            .contains("already exists"));
        let reserved = Destination::reserve(retry.to_str().unwrap()).unwrap();
        std::fs::write(retry.join("someone-elses-file"), "keep").unwrap();
        assert!(reserved
            .finish(Err("failure".into()))
            .unwrap_err()
            .contains("kept"));
        assert!(retry.join("someone-elses-file").exists());
        // If the user moves the reserved folder, Git must follow its open
        // directory descriptor and registration must refuse the replacement.
        let original = base.join("original");
        let reserved = Destination::reserve(original.to_str().unwrap()).unwrap();
        let renamed = base.join("renamed");
        std::fs::rename(&original, &renamed).unwrap();
        std::fs::create_dir(&original).unwrap();
        let result = clone_into(repo.as_os_str(), &reserved.directory).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(reserved.finish(result).unwrap_err().contains("changed"));
        assert!(renamed.join("readme").exists());
        assert_eq!(std::fs::read_dir(original).unwrap().count(), 0);
        std::fs::remove_dir_all(base).unwrap();
    }
}
