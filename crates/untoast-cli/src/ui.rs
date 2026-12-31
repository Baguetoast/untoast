//! Everything that is printed.

use std::fmt::Display;
use std::io::{IsTerminal, Write, stderr};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anstream::println;
use anstyle::{AnsiColor, Style};

pub const GOOD: Style = AnsiColor::Green.on_default();
pub const WARN: Style = AnsiColor::Yellow.on_default();
pub const BAD: Style = AnsiColor::Red.on_default();
pub const DIM: Style = Style::new().dimmed();
pub const BOLD: Style = Style::new().bold();

pub fn paint(style: Style, text: impl Display) -> String {
    format!("{style}{text}{style:#}")
}

/// `1,234,567`
pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `1 chunk`, `1,200 chunks`
pub fn plural(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{} {one}s", count(n)) }
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 99.95 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `3 hours`: a rough length of time is all that matters.
pub fn duration(seconds: u64) -> String {
    let (n, unit) = match seconds {
        0..5400 => (seconds.div_ceil(60), "minute"),
        5400..129_600 => ((seconds + 1800) / 3600, "hour"),
        _ => ((seconds + 43_200) / 86_400, "day"),
    };
    plural(n as usize, unit)
}

/// A path, ready to be pasted in a terminal.
pub fn quote(path: &Path) -> String {
    quoted(&path.display().to_string(), cfg!(windows))
}

/// What was typed, this time to do it: with all its options, since without its
/// `--backup` a repair would save less than what was just announced.
pub fn for_real() -> String {
    let typed: Vec<_> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    applied(typed, cfg!(windows))
}

fn applied(mut typed: Vec<String>, windows: bool) -> String {
    if let Some(command) = typed.first_mut().filter(|command| *command == "check") {
        *command = "repair".into();
    }
    // Nothing is an option after a lone `--`.
    let end = typed.iter().position(|arg| arg == "--").unwrap_or(typed.len());
    typed.insert(end, "--apply".into());
    let typed: Vec<_> = typed.iter().map(|arg| quoted(arg, windows)).collect();
    format!("untoast {}", typed.join(" "))
}

/// No name may turn into a command, whatever a stranger called the folder.
fn quoted(text: &str, windows: bool) -> String {
    if !text.is_empty()
        && text.chars().all(|c| c.is_alphanumeric() || "/._-:".contains(c) || windows && c == '\\')
    {
        return text.to_owned();
    }
    // What still means something between double quotes, in one Windows shell or the
    // other. PowerShell also ends them at a curly quote.
    let live = |c: char| "$`%!\"\u{201c}\u{201d}\u{201e}".contains(c);
    match windows {
        _ if text.contains(char::is_control) => "<its folder>".into(),
        true if text.contains(live) => "<its folder>".into(),
        true => format!("\"{text}\""),
        false => format!("'{}'", text.replace('\'', r"'\''")),
    }
}

/// The first names of a list that may be very long.
pub fn some(names: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut text = names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > SHOWN {
        text += &format!(" and {} more", count(names.len() - SHOWN));
    }
    text
}

/// The name of a world comes from its level.dat: it may hold anything, even codes
/// that a terminal would obey.
pub fn title(name: Option<&str>, version: Option<&str>) -> String {
    let clean = |text: &str| text.chars().filter(|c| !c.is_control()).take(120).collect::<String>();
    let mut title = paint(BOLD, clean(name.unwrap_or("Unnamed world")));
    if let Some(version) = version {
        title += &format!("  Minecraft {}", clean(version));
    }
    title
}

pub fn links(links: &[String]) {
    for link in links {
        println!("{}", paint(WARN, format!("{link} is a link: it was left out. Give its folder instead.")));
    }
}

/// A counter on stderr, only when somebody is watching.
pub struct Progress {
    label: &'static str,
    total: usize,
    done: AtomicUsize,
    last: Option<Mutex<Instant>>,
}

impl Progress {
    pub fn new(label: &'static str, total: usize, quiet: bool) -> Self {
        let last = (!quiet && stderr().is_terminal()).then(|| Mutex::new(Instant::now()));
        Self { label, total, done: AtomicUsize::new(0), last }
    }

    pub fn tick(&self) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(Ok(mut last)) = self.last.as_ref().map(Mutex::try_lock) else {
            return;
        };
        if last.elapsed() > Duration::from_millis(100) {
            *last = Instant::now();
            let _ = write!(stderr(), "\r\x1b[2K{} {done}/{}", self.label, self.total);
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.last.is_some() {
            let _ = write!(stderr(), "\r\x1b[2K");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_to_go_on_keeps_every_option() {
        let next = |typed: &str| applied(typed.split(' ').map(str::to_owned).collect(), false);
        assert_eq!(next("check world"), "untoast repair world --apply");
        assert_eq!(next("repair world --backup old"), "untoast repair world --backup old --apply");
        assert_eq!(
            next("slim --keep=-5,0,5,9 -- -world"),
            "untoast slim '--keep=-5,0,5,9' --apply -- -world"
        );
        assert_eq!(applied(vec!["check".into(), "it's".into()], false), r"untoast repair 'it'\''s' --apply");
        assert_eq!(quoted("", false), "''");
    }

    #[test]
    fn a_world_name_cannot_drive_the_terminal() {
        let title = title(Some("\x1b]0;pwned\x07My\nworld"), Some("26.1\x1b[2J"));
        assert!(title.contains("]0;pwnedMyworld") && !title.contains('\n') && !title.contains('\x07'));
        assert!(!title.contains("\x1b[2J"));
    }

    #[test]
    fn numbers_are_readable() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(plural(1, "chunk"), "1 chunk");
        assert_eq!(plural(0, "chunk"), "0 chunks");
        assert_eq!(quoted("/srv/world", false), "/srv/world");
        assert_eq!(quoted("/srv/it's $(me)", false), r"'/srv/it'\''s $(me)'");
        assert_eq!(quoted(r"C:\saves\New World", true), r#""C:\saves\New World""#);
        for name in ["$(calc)", "%PATH%", "a\u{201d};calc", "a`nb", "a\nb"] {
            assert_eq!(quoted(name, true), "<its folder>", "{name:?}");
        }
        assert_eq!(duration(20), "1 minute");
        assert_eq!(duration(3 * 3600 + 100), "3 hours");
        assert_eq!(duration(400 * 86_400), "400 days");
        assert_eq!(size(0), "0 B");
        assert_eq!(size(2048), "2.0 KB");
        assert_eq!(size(1023 * 1024), "1.0 MB");
        assert_eq!(size(150 << 20), "150 MB");
        assert_eq!(size(5 << 30), "5.0 GB");
    }
}
