use std::io::{self, Write};

use base64::{Engine as _, engine::general_purpose::STANDARD};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Working(Option<&'static str>),
    Done,
    Error,
    Clear,
}

impl Status {
    pub fn is_working(self) -> bool {
        matches!(self, Self::Working(_))
    }

    pub fn write_to(self, out: &mut impl Write) -> io::Result<()> {
        let (state, message) = match self {
            Self::Idle => ("idle", None),
            Self::Working(message) => ("working", message),
            Self::Done => ("done", None),
            Self::Error => ("error", Some("Bare command failed")),
            Self::Clear => ("clear", None),
        };
        // Use a named record so clearing Bare's status leaves other programs' records alone.
        write!(out, "\x1b]7501;state={state}:id=bare:app=bare")?;
        if let Some(message) = message {
            write!(out, ":msg={}", STANDARD.encode(message))?;
        }
        out.write_all(b"\x1b\\")?;
        out.flush()
    }
}
