use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, setsid};
use tokio::process::Command;

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";

pub struct ProcessGroup(pub u32);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = killpg(Pid::from_raw(self.0.cast_signed()), Signal::SIGKILL);
    }
}

pub fn detach(command: &mut Command) {
    // SAFETY: setsid is async-signal-safe, and converting Errno does not allocate.
    unsafe {
        command.pre_exec(|| setsid().map(|_| ()).map_err(std::io::Error::from));
    }
}

pub fn remove_secrets(command: &mut Command, hidden: Option<&str>) {
    command
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_ACCESS_TOKEN")
        .env_remove(TOKEN_ENV);
    if let Some(key) = hidden {
        command.env_remove(key);
    }
}
