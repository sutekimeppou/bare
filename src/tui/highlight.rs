use std::sync::LazyLock;

use ratatui::style::{Color, Style};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as ThemeColor, StyleModifier, Theme, ThemeItem};
use syntect::parsing::SyntaxSet;

use super::timeline::Run;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);

// The Rust Book uses Tomorrow Night for code in its dark themes.
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    let scopes = [
        ("keyword - keyword.operator, storage", (0xb2, 0x94, 0xbb)),
        ("entity.name.function", (0x8a, 0xbe, 0xb7)),
        ("source.python entity.name.function, entity.name.function.decorator", (0x81, 0xa2, 0xbe)),
        ("string", (0xb5, 0xbd, 0x68)),
        (
            "constant.numeric, constant.language, support.type, support.class, support.function, support.macro, entity.name.function.macro",
            (0xde, 0x93, 0x5f),
        ),
        ("comment", (0x96, 0x98, 0x96)),
    ]
    .into_iter()
    .map(|(selector, (r, g, b))| ThemeItem {
        scope: selector.parse().expect("valid syntax scope selector"),
        style: StyleModifier {
            foreground: Some(ThemeColor { r, g, b, a: 255 }),
            ..StyleModifier::default()
        },
    })
    .collect();

    Theme {
        scopes,
        ..Theme::default()
    }
});

pub(super) fn warm_python() {
    let mut highlighter = Highlighter::new(Some("python"), Style::default());
    // Syntect compiles grammar regexes on first use, not when it loads the syntax set.
    for line in ["from pathlib import Path", "print(Path.cwd(), 'hello', 1)"] {
        highlighter.line(line);
    }
}

pub struct Highlighter {
    state: Option<HighlightLines<'static>>,
    base: Style,
}

impl Highlighter {
    pub fn new(language: Option<&str>, base: Style) -> Self {
        let state = language
            .and_then(|token| SYNTAXES.find_syntax_by_token(token))
            .map(|syntax| HighlightLines::new(syntax, &THEME));

        Self { state, base }
    }

    pub fn line(&mut self, text: &str) -> Vec<Run> {
        let Some(state) = &mut self.state else {
            return vec![Run::new(text, self.base)];
        };

        // The bundled grammars expect a newline, but Timeline adds its own.
        let mut line = String::with_capacity(text.len() + 1);
        line.push_str(text);
        line.push('\n');

        match state.highlight_line(&line, &SYNTAXES) {
            Ok(regions) => regions
                .into_iter()
                .filter_map(|(style, region)| {
                    let region = region.strip_suffix('\n').unwrap_or(region);
                    (!region.is_empty()).then(|| {
                        let foreground = style.foreground;
                        let color = if foreground == ThemeColor::BLACK {
                            Color::Reset
                        } else {
                            Color::Rgb(foreground.r, foreground.g, foreground.b)
                        };
                        Run::new(region, self.base.fg(color))
                    })
                })
                .collect(),
            Err(_) => {
                self.state = None;
                vec![Run::new(text, self.base)]
            }
        }
    }
}
