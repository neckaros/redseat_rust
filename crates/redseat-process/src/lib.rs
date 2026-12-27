//! Process trees: a tool and every process it starts, stopped together.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::{io::AsyncReadExt, process::Command};

/// The process tree of a run. gallery-dl's and yt-dlp's builds are one-file executables
/// whose bootloader starts the tool as a child process (and yt-dlp starts ffmpeg):
/// killing the bootloader alone would leave the tool running (still reading the site,
/// holding its files, and on Windows the executable). So every stop (a time limit, a
/// rate limit, the run dropped) kills the whole tree: on unix the run's process group,
/// on Windows its job object.
pub struct ProcessTree {
    #[cfg(unix)]
    group: Option<i32>,
    /// The job's handle, as an integer (a handle is not `Send`).
    #[cfg(windows)]
    job: Option<isize>,
}

impl ProcessTree {
    /// Spawns the command with its tree tracked: its own process group on unix, a job
    /// object on Windows (no console window either).
    pub fn spawn(command: &mut Command) -> std::io::Result<(tokio::process::Child, Self)> {
        #[cfg(unix)]
        {
            command.process_group(0);
            let child = command.spawn()?;
            // The group's id is the child's: it can't be reused while the child isn't
            // reaped.
            let group = child.id().and_then(|id| i32::try_from(id).ok());
            Ok((child, Self { group }))
        }
        #[cfg(windows)]
        {
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            let child = command.spawn()?;
            let job = child
                .raw_handle()
                .and_then(|process| windows_job(process as _));
            Ok((child, Self { job }))
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok((command.spawn()?, Self {}))
        }
    }

    /// Kills every process of the tree (the bootloader too).
    pub fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            // SAFETY: kill(2) on a process group id; no memory is involved.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            use windows_sys::Win32::{
                Foundation::CloseHandle, System::JobObjects::TerminateJobObject,
            };
            // SAFETY: `job` is a job handle this tree owns, closed only here.
            unsafe {
                TerminateJobObject(job as _, 1);
                CloseHandle(job as _);
            }
        }
    }

    /// The run ended by itself and was reaped: nothing is left to kill (on unix its
    /// group id may now be reused). On Windows, closing the job kills any leftover.
    pub fn finished(&mut self) {
        #[cfg(unix)]
        {
            self.group = None;
        }
        #[cfg(windows)]
        self.kill();
    }
}

/// The first line `program` prints when asked its version with `arg`. An error when it
/// doesn't start, fails, prints nothing or has not answered within `limit` (stopped, and
/// ended when this returns: its file can be deleted).
pub async fn version_line(program: &Path, arg: &str, limit: Duration) -> std::io::Result<String> {
    let mut command = Command::new(program);
    command
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, mut tree) = ProcessTree::spawn(&mut command)?;
    let mut printed = Vec::new();
    let answer = tokio::time::timeout(limit, async {
        if let Some(mut stdout) = child.stdout.take() {
            stdout.read_to_end(&mut printed).await?;
        }
        child.wait().await
    })
    .await
    .unwrap_or_else(|_| Err(std::io::Error::other("no answer when asked its version")));
    let status = match answer {
        Ok(status) => status,
        Err(error) => {
            tree.kill();
            let _ = child.kill().await;
            return Err(error);
        }
    };
    tree.finished();
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "failed when asked its version: {status}"
        )));
    }
    String::from_utf8_lossy(&printed)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| std::io::Error::other("no version"))
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A job object killing its processes when closed, with `process` in it (its children
/// join it as they start). `None` when Windows refused: the bootloader is still killed.
#[cfg(windows)]
fn windows_job(process: windows_sys::Win32::Foundation::HANDLE) -> Option<isize> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
    };
    // SAFETY: plain Win32 calls on a job created here and the child's process handle,
    // valid while the child is alive; the job is closed on failure.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0;
        if !configured || AssignProcessToJobObject(job, process) == 0 {
            CloseHandle(job);
            return None;
        }
        Some(job as isize)
    }
}
