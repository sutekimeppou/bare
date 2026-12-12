use std::io::{self, Write};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Working(Option<&'static str>),
    Done(Option<String>),
    Error,
    Clear,
}

impl Status {
    pub fn done(response: &str) -> Self {
        let text = super::markdown::preview(response)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let preview = text.graphemes(true).take(200).collect::<String>();
        Self::Done((!preview.is_empty()).then_some(preview))
    }

    pub fn is_working(&self) -> bool {
        matches!(self, Self::Working(_))
    }

    pub fn notify(&self, out: &mut impl Write) -> io::Result<()> {
        // OSC 777 carries plain text, so strip terminal controls before writing it.
        let preview;
        let message = match self {
            Self::Done(Some(text)) => {
                preview = text.replace(char::is_control, "");
                if preview.trim().is_empty() {
                    "Task completed"
                } else {
                    preview.trim()
                }
            }
            Self::Done(None) => "Task completed",
            Self::Error => "Task failed",
            _ => return Ok(()),
        };
        // Leave the title to Rex, which already identifies the source tab.
        write!(out, "\x1b]777;notify;;{message}\x1b\\")?;
        out.flush()
    }

    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        let (state, message) = match self {
            Self::Idle => ("idle", None),
            Self::Working(message) => ("working", *message),
            Self::Done(message) => ("done", message.as_deref()),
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
