use std::collections::HashMap;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::wait::{Id, WaitPidFlag, waitid};

type Notify = Box<dyn FnOnce(ExitStatus) + Send>;

pub struct Reaper(Mode);

enum Mode {
    Pid1(Mutex<HashMap<i32, Notify>>),
    #[cfg(test)]
    Direct,
}

#[cfg(test)]
const KILLED: i32 = libc::SIGKILL;

impl Reaper {
    pub fn pid1() -> Arc<Self> {
        let reaper = Arc::new(Self(Mode::Pid1(Mutex::default())));
        let reaping = Arc::clone(&reaper);
        std::thread::spawn(move || reaping.reap_forever());
        reaper
    }

    #[cfg(test)]
    pub fn direct() -> Arc<Self> {
        Arc::new(Self(Mode::Direct))
    }

    pub fn spawn(
        &self,
        mut cmd: Command,
        notify: impl FnOnce(ExitStatus) + Send + 'static,
    ) -> io::Result<u32> {
        match &self.0 {
            Mode::Pid1(waiting) => {
                let mut waiting = lock(waiting);
                let child = cmd.spawn()?;
                let pid = child.id();
                waiting.insert(i32::try_from(pid).unwrap_or(-1), Box::new(notify));
                Ok(pid)
            }
            #[cfg(test)]
            Mode::Direct => {
                let mut child = cmd.spawn()?;
                let pid = child.id();
                std::thread::spawn(move || {
                    let status = child
                        .wait()
                        .unwrap_or_else(|_| ExitStatus::from_raw(KILLED));
                    notify(status);
                });
                Ok(pid)
            }
        }
    }

    fn reap_forever(&self) {
        #[cfg_attr(not(test), expect(irrefutable_let_patterns))]
        let Mode::Pid1(waiting) = &self.0 else {
            return;
        };
        loop {
            let pid = match waitid(Id::All, WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
                Ok(status) => match status.pid() {
                    Some(pid) => pid.as_raw(),
                    None => continue,
                },
                Err(Errno::EINTR) => continue,
                Err(Errno::ECHILD) => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(error) => {
                    eprintln!("spawn-guest: waitid failed: {error}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let mut waiting = lock(waiting);
            let mut raw = 0;
            // SAFETY: `raw` is a valid place for the status.
            let reaped = unsafe { libc::waitpid(pid, &raw mut raw, libc::WNOHANG) };
            if reaped == pid
                && let Some(notify) = waiting.remove(&pid)
            {
                drop(waiting);
                notify(ExitStatus::from_raw(raw));
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
