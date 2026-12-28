use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, Command};
use tokio_util::sync::CancellationToken;

const STDERR_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ProcessLimits {
    pub(crate) timeout: Duration,
    pub(crate) memory_bytes: u64,
    pub(crate) file_bytes: u64,
}

#[derive(Debug)]
pub(crate) enum ProcessFailure {
    NotStarted(std::io::Error),
    Cancelled,
    TimedOut { stderr: String },
    Exited { status: ExitStatus, stderr: String },
}

#[cfg(target_os = "linux")]
fn end_with_the_server(server_process_id: u32) -> std::io::Result<()> {
    // linux sends the signal when the thread that forked ends, and tokio's workers live as long as the runtime
    // safety: a bare syscall, in the forked child
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // no signal comes for a parent that ended before prctl
    if std::os::unix::process::parent_id() != server_process_id {
        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
    }
    Ok(())
}

#[cfg(unix)]
fn set_limits(limits: &ProcessLimits) -> std::io::Result<()> {
    let apply = |resource, bytes: u64| -> std::io::Result<()> {
        let limit = libc::rlimit {
            rlim_cur: bytes as libc::rlim_t,
            rlim_max: bytes as libc::rlim_t,
        };
        // safety: a bare syscall on a stack value, in the forked child
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // RLIMIT_AS also counts the program file and the addresses that malloc reserves, which differ by build and processor type
    #[cfg(target_os = "linux")]
    apply(libc::RLIMIT_DATA, limits.memory_bytes)?;
    #[cfg(not(target_os = "linux"))]
    let _ = limits.memory_bytes;
    // RLIMIT_FSIZE caps each file, not their sum
    apply(libc::RLIMIT_FSIZE, limits.file_bytes)?;
    // a process aborted at its memory limit writes a core file as large as the limit
    apply(libc::RLIMIT_CORE, 0)
}

async fn stderr_tail(mut stderr: ChildStderr) -> String {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(read) = stderr.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 2 * STDERR_TAIL_BYTES {
            buffer.drain(..buffer.len() - STDERR_TAIL_BYTES);
        }
    }
    if buffer.len() > STDERR_TAIL_BYTES {
        buffer.drain(..buffer.len() - STDERR_TAIL_BYTES);
    }
    String::from_utf8_lossy(&buffer).trim().to_string()
}

pub(crate) async fn run_limited(
    mut command: Command,
    limits: ProcessLimits,
    cancellation: &CancellationToken,
) -> Result<(), ProcessFailure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "linux")]
    let server_process_id = std::process::id();
    #[cfg(unix)]
    // safety: the hook does nothing but syscalls on stack values,
    // which is all a forked child may do before exec
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            end_with_the_server(server_process_id)?;
            set_limits(&limits)
        });
    }
    #[cfg(not(unix))]
    let _ = (limits.memory_bytes, limits.file_bytes);
    let mut child = command.spawn().map_err(ProcessFailure::NotStarted)?;
    let stderr = child.stderr.take().expect("the command pipes its stderr");
    let collect = tokio::spawn(stderr_tail(stderr));

    // the kill goes before the stderr read is awaited: a live child holds the
    // write end of the pipe open, so reading to end would wait for it
    let waited = tokio::select! {
        waited = tokio::time::timeout(limits.timeout, child.wait()) => Some(waited),
        () = cancellation.cancelled() => None,
    };
    if !matches!(waited, Some(Ok(_))) {
        let _ = child.kill().await;
    }
    let stderr = collect.await.unwrap_or_default();
    match waited {
        None => Err(ProcessFailure::Cancelled),
        Some(Err(_)) => Err(ProcessFailure::TimedOut { stderr }),
        Some(Ok(Err(error))) => Err(ProcessFailure::NotStarted(error)),
        Some(Ok(Ok(status))) if status.success() => Ok(()),
        Some(Ok(Ok(status))) => Err(ProcessFailure::Exited { status, stderr }),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    async fn failure(script: &str, limits: ProcessLimits) -> ProcessFailure {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        run_limited(command, limits, &CancellationToken::new())
            .await
            .unwrap_err()
    }

    #[test]
    fn a_process_whose_server_is_gone_does_not_start() {
        let started_for = |server_process_id: u32| {
            let mut command = std::process::Command::new("true");
            // safety: the hook does nothing but syscalls
            unsafe {
                command.pre_exec(move || end_with_the_server(server_process_id));
            }
            command.status()
        };
        assert!(started_for(std::process::id()).unwrap().success());
        let refused = started_for(std::process::id() + 1).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::ESRCH));
    }

    #[tokio::test]
    async fn a_process_stops_at_its_memory_and_file_size_limits() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("zeros");
        let limits = ProcessLimits {
            timeout: Duration::from_secs(60),
            memory_bytes: 64 << 20,
            file_bytes: 1 << 20,
        };
        // tail keeps an input without line breaks in memory
        let too_much_memory = "head -c 200000000 /dev/zero | tail -n 1 > /dev/null";
        assert!(matches!(
            failure(too_much_memory, limits).await,
            ProcessFailure::Exited { .. }
        ));
        let write = format!("exec head -c 9000000 /dev/zero > {}", file.display());
        assert!(matches!(
            failure(&write, limits).await,
            ProcessFailure::Exited { .. }
        ));
        assert_eq!(file.metadata().unwrap().len(), 1 << 20);
    }
}
