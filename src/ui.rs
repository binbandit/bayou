use std::env;
use std::io::{self, IsTerminal};
use std::path::Path;

/// Lightweight ANSI palette that respects `NO_COLOR`, `CLICOLOR_FORCE`, `TERM=dumb`, and TTY state.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    color: bool,
}

impl Palette {
    pub fn stdout() -> Self {
        Self {
            color: color_enabled(io::stdout().is_terminal()),
        }
    }

    pub fn stderr() -> Self {
        Self {
            color: color_enabled(io::stderr().is_terminal()),
        }
    }

    #[cfg(test)]
    pub fn plain() -> Self {
        Self { color: false }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }

    pub fn bold_green(&self, s: &str) -> String {
        self.paint("1;32", s)
    }

    pub fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }

    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }

    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }

    pub fn bold_red(&self, s: &str) -> String {
        self.paint("1;31", s)
    }

    pub fn ok(&self) -> String {
        self.green("✓")
    }

    pub fn dot(&self) -> String {
        self.dim("·")
    }

    pub fn warn(&self) -> String {
        self.yellow("!")
    }

    pub fn err(&self) -> String {
        self.bold_red("✗")
    }

    pub fn branch(&self) -> String {
        self.dim("└─")
    }

    pub fn sep(&self) -> String {
        self.dim(" · ")
    }

    pub fn arrow(&self) -> String {
        self.dim(" → ")
    }

    /// Style `"repo/id"` with a muted repo prefix and bold workspace identifier.
    pub fn ws_key(&self, key: &str) -> String {
        match key.split_once('/') {
            Some((repo, id)) => format!("{}{}", self.dim(&format!("{repo}/")), self.bold(id)),
            None => self.bold(key),
        }
    }

    pub fn sha(&self, sha: &str) -> String {
        self.yellow(sha.get(..8).unwrap_or(sha))
    }

    pub fn path(&self, path: &Path) -> String {
        self.dim(&short_home(path))
    }

    /// Highlight backtick-quoted commands in cyan when color is enabled.
    pub fn hint(&self, text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len() + 16);
        let mut rest = text;
        while let Some((before, after)) = rest.split_once('`') {
            out.push_str(before);
            if let Some((code, tail)) = after.split_once('`') {
                out.push_str(&self.cyan(code));
                rest = tail;
            } else {
                out.push('`');
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }
}

fn color_enabled(is_tty: bool) -> bool {
    if env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    is_tty && env::var_os("TERM").is_none_or(|t| t != "dumb")
}

pub fn plural(count: usize, singular: &str, plural: &str) -> String {
    let word = if count == 1 { singular } else { plural };
    format!("{count} {word}")
}

/// Shorten a leading `$HOME` prefix to `~` for human-facing output.
pub fn short_home(path: &Path) -> String {
    if let Some(home) = crate::paths::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return if rel.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rel.display())
        };
    }
    path.display().to_string()
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Count visible characters in a string, skipping ANSI CSI escape sequences (`\x1b[...m`).
pub fn visible_len(s: &str) -> usize {
    let mut len = 0usize;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.as_str().starts_with('[') {
            chars.next();
            for seq in chars.by_ref() {
                if ('@'..='~').contains(&seq) {
                    break;
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Borderless, dynamically-sized, ANSI-aware terminal table.
pub struct Table {
    headers: Vec<(&'static str, Align)>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(headers: Vec<(&'static str, Align)>) -> Self {
        Self {
            headers,
            rows: Vec::new(),
        }
    }

    pub fn add_row(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    pub fn render(&self, ui: &Palette) -> String {
        let cols = self.headers.len();
        let mut widths: Vec<usize> = self.headers.iter().map(|(h, _)| visible_len(h)).collect();
        for row in &self.rows {
            for (i, cell) in row.iter().enumerate().take(cols) {
                widths[i] = widths[i].max(visible_len(cell));
            }
        }

        let mut out = String::new();
        let write_line = |out: &mut String, cells: &[String]| {
            for (i, cell) in cells.iter().enumerate().take(cols) {
                if i > 0 {
                    out.push_str("  ");
                }
                let is_last = i + 1 == cols;
                let pad = widths[i].saturating_sub(visible_len(cell));
                match self.headers[i].1 {
                    Align::Right => {
                        for _ in 0..pad {
                            out.push(' ');
                        }
                        out.push_str(cell);
                    }
                    Align::Left => {
                        out.push_str(cell);
                        if !is_last {
                            for _ in 0..pad {
                                out.push(' ');
                            }
                        }
                    }
                }
            }
            out.push('\n');
        };

        let header_cells: Vec<String> = self.headers.iter().map(|(h, _)| ui.dim(h)).collect();
        write_line(&mut out, &header_cells);
        for row in &self.rows {
            write_line(&mut out, row);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_len_ignores_ansi_and_table_aligns_columns() {
        let styled = Palette { color: true };
        let key = styled.ws_key("mono/feat-a");
        assert_eq!(visible_len(&key), "mono/feat-a".len());
        assert_eq!(plural(1, "workspace", "workspaces"), "1 workspace");
        assert_eq!(plural(2, "stash", "stashes"), "2 stashes");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(
            styled.hint("run `bayou push` now"),
            "run \x1b[36mbayou push\x1b[0m now"
        );
        assert_eq!(
            Palette::plain().hint("run `bayou push` now"),
            "run `bayou push` now"
        );

        let plain = Palette::plain();
        let mut t = Table::new(vec![("NAME", Align::Left), ("PORT", Align::Right)]);
        t.add_row(vec!["a".into(), ":3000".into()]);
        t.add_row(vec!["longer".into(), ":80".into()]);
        assert_eq!(
            t.render(&plain),
            "NAME     PORT\na       :3000\nlonger    :80\n"
        );
    }
}
