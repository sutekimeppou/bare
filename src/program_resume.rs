use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use crate::session::SessionInfo;

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
const MAX_REPORT_BYTES: usize = 2048;

pub struct ProgramResume {
    token: String,
    executable: Option<PathBuf>,
}

impl ProgramResume {
    pub fn detect() -> Option<Self> {
        let token = std::env::var(TOKEN_ENV).ok()?;
        if !(22..=64).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            token,
            executable: std::env::current_exe().ok(),
        })
    }

    pub fn report(&self, output: &mut impl Write, info: &SessionInfo, home: &Path) {
        self.send(output, self.command(info, home));
    }

    pub fn clear(&self, output: &mut impl Write) {
        self.send(output, None);
    }

    fn command(&self, info: &SessionInfo, home: &Path) -> Option<String> {
        let executable = self
            .executable
            .as_deref()
            .filter(|path| path.is_absolute())?;
        if !info.cwd.is_absolute() {
            return None;
        }
        let id = info.id.to_string();
        let argv = [
            executable.to_str()?,
            "--resume",
            &id,
            "--home",
            home.to_str()?,
        ]
        .into_iter()
        .map(encode)
        .collect::<Option<Vec<_>>>()?
        .join(",");
        let cwd = encode(info.cwd.to_str()?)?;
        Some(format!("argv={argv}:cwd={cwd}"))
    }

    fn send(&self, output: &mut impl Write, command: Option<String>) {
        let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return;
        };
        let time = elapsed.as_secs();
        if time == 0 {
            return;
        }
        let pid = std::process::id();
        let report = command.map(|command| self.sequence(pid, time, &command));
        let report = report
            .filter(|report| report.len() <= MAX_REPORT_BYTES)
            .unwrap_or_else(|| self.sequence(pid, time, "clear=1"));

        // Resume is optional; a failed report should not interrupt the chat.
        let _ = output
            .write_all(report.as_bytes())
            .and_then(|()| output.flush());
    }

    fn sequence(&self, pid: u32, time: u64, fields: &str) -> String {
        let body = format!("pid={pid}:time={time}:{fields}");
        let mut hash = Sha256::new();
        hash.update(body.as_bytes());
        hash.update(b":");
        hash.update(self.token.as_bytes());
        let mac = hash.finalize();
        format!("\x1b]7577;{body}:mac={mac:x}\x1b\\")
    }
}

fn encode(text: &str) -> Option<String> {
    (!text.chars().any(char::is_control)).then(|| STANDARD.encode(text))
}
