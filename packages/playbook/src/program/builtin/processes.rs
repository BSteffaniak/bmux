//! `processes`: a process viewer in the style of htop.
//!
//! Data: `count` made-up processes (24), `cores` (4), `memory` in MB (16384),
//! `interval` between refreshes in ms (1000), `cpu.N` to hold core N at a
//! percentage, and `process.PID` = `USER CPU% MEM% COMMAND` to add a process or
//! change one; an empty value ends it.

use super::{clip, scroll_to};
use crate::drive::keys::Key;
use crate::program::canvas::{Canvas, Style};
use crate::program::input::{Event, MouseButton, MouseKind};
use crate::program::model::{Cx, Modes, View};

const DEFAULT_COUNT: u64 = 24;
const DEFAULT_CORES: u64 = 4;
const DEFAULT_MEMORY_MB: u64 = 16_384;
const DEFAULT_INTERVAL_MS: u64 = 1000;
/// The made-up machine was started this long before the program.
const UPTIME_MS: u64 = 266_520_000;

const COMMANDS: [&str; 12] = [
    "/usr/lib/systemd/systemd --user",
    "/usr/bin/pipewire",
    "sshd: ada [priv]",
    "nginx: worker process",
    "postgres: writer",
    "/usr/sbin/cron -f",
    "node server.js --port 8080",
    "python3 -m http.server",
    "rust-analyzer",
    "cargo build --release",
    "tail -f /var/log/syslog",
    "vim notes.txt",
];
const USERS: [&str; 4] = ["root", "ada", "grace", "www-data"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: u64,
    user: String,
    /// Tenths of a percent.
    cpu: u64,
    mem: u64,
    /// CPU time in hundredths of a second.
    time: u64,
    command: String,
    /// Given by the playbook, so it stays as it is.
    fixed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Sort {
    #[default]
    Cpu,
    Mem,
    Time,
    Pid,
}

#[derive(Debug, Default)]
pub struct Processes {
    processes: Vec<Process>,
    /// Busy tenths of a percent of every core.
    cores: Vec<u64>,
    sort: Sort,
    selected: usize,
    top: usize,
    filter: String,
    filtering: bool,
}

/// Rows above the list, its heading included, for this many cores.
const fn header_rows(cores: usize) -> usize {
    // Two cores share a row; below them memory, tasks and a blank row.
    cores.div_ceil(2) + 4
}

impl Processes {
    fn shown(&self) -> Vec<&Process> {
        let mut shown = self
            .processes
            .iter()
            .filter(|process| process.command.contains(&self.filter))
            .collect::<Vec<_>>();
        // Ties go by pid, so that the order never depends on what was before.
        shown.sort_by_key(|process| {
            let key = match self.sort {
                Sort::Cpu => process.cpu,
                Sort::Mem => process.mem,
                Sort::Time => process.time,
                Sort::Pid => 0,
            };
            (std::cmp::Reverse(key), process.pid)
        });
        shown
    }

    fn list_height(&self, cx: &Cx) -> usize {
        cx.rows.saturating_sub(header_rows(self.cores.len()) + 1)
    }

    fn select(&mut self, index: usize, cx: &Cx) {
        self.selected = index.min(self.shown().len().saturating_sub(1));
        self.top = scroll_to(self.top, self.selected, self.list_height(cx));
    }

    fn end_selected(&mut self, cx: &Cx) {
        if let Some(pid) = self.shown().get(self.selected).map(|process| process.pid) {
            self.processes.retain(|process| process.pid != pid);
        }
        self.select(self.selected, cx);
    }

    fn read_core_loads(&mut self, cx: &mut Cx) {
        let count = usize::try_from(cx.number("cores", DEFAULT_CORES).clamp(1, 64)).unwrap_or(1);
        self.cores.resize(count, 0);
        for (index, core) in self.cores.iter_mut().enumerate() {
            let random = cx.rng.below(700);
            *core = cx
                .text(&format!("cpu.{index}"))
                .and_then(tenths)
                .unwrap_or(random)
                .min(1000);
        }
    }

    fn read_process(&mut self, key: &str, cx: &Cx) {
        let Some(pid) = key
            .strip_prefix("process.")
            .and_then(|pid| pid.parse::<u64>().ok())
        else {
            return;
        };
        let time = self
            .processes
            .iter()
            .find(|process| process.pid == pid)
            .map_or(0, |process| process.time);
        self.processes.retain(|process| process.pid != pid);
        let Some(value) = cx.text(key) else {
            return;
        };
        let mut words = value.splitn(4, ' ');
        let mut word = || words.next().unwrap_or_default().to_owned();
        let (user, cpu, mem, command) = (word(), word(), word(), word());
        self.processes.push(Process {
            pid,
            user,
            cpu: tenths(&cpu).unwrap_or(0),
            mem: tenths(&mem).unwrap_or(0),
            time,
            command,
            fixed: true,
        });
    }

    fn filter_key(&mut self, key: Key, cx: &Cx) {
        match key {
            Key::Char(c) => self.filter.push(c),
            Key::Space => self.filter.push(' '),
            Key::Backspace => {
                self.filter.pop();
            }
            Key::Enter => self.filtering = false,
            Key::Escape => {
                self.filtering = false;
                self.filter.clear();
            }
            _ => {}
        }
        self.select(0, cx);
    }

    fn draw_header(&self, cx: &Cx, canvas: &mut Canvas) {
        let half = canvas.cols() / 2;
        for (index, busy) in self.cores.iter().enumerate() {
            let col = if index % 2 == 0 { 0 } else { half };
            let value = format!("{}.{}%", busy / 10, busy % 10);
            meter(
                canvas,
                (index / 2, col),
                half,
                &format!("{index:>3}"),
                *busy,
                &value,
            );
        }
        let row = self.cores.len().div_ceil(2);
        let total = cx.number("memory", DEFAULT_MEMORY_MB).max(1);
        let used = self
            .processes
            .iter()
            .map(|process| process.mem)
            .sum::<u64>()
            .min(1000);
        let value = format!("{}M/{total}M", total * used / 1000);
        meter(canvas, (row, 0), half, "Mem", used, &value);

        let running = self.processes.iter().filter(|p| p.cpu > 0).count();
        let up = (cx.now - cx.started + UPTIME_MS) / 1000;
        let tasks = format!("Tasks: {}, {running} running", self.processes.len());
        canvas.put(row, half + 1, &tasks, Style::PLAIN.fg(6));
        let uptime = format!(
            "Uptime: {} days, {:02}:{:02}:{:02}",
            up / 86_400,
            up % 86_400 / 3600,
            up % 3600 / 60,
            up % 60
        );
        canvas.put(row + 1, half + 1, &uptime, Style::PLAIN.fg(6));
    }
}

/// A bar such as `Mem[|||||     40%]`.
fn meter(
    canvas: &mut Canvas,
    (row, col): (usize, usize),
    width: usize,
    label: &str,
    filled: u64,
    value: &str,
) {
    let inner = width.saturating_sub(label.len() + 3);
    let start = canvas.put(row, col, label, Style::PLAIN.fg(6));
    let start = canvas.put(row, start, "[", Style::PLAIN.bold());
    let bars = usize::try_from(filled).unwrap_or(0) * inner / 1000;
    let color = if filled >= 800 { 1 } else { 2 };
    canvas.put(row, start, &"|".repeat(bars), Style::PLAIN.fg(color));
    if value.len() <= inner {
        canvas.put_right(row, start + inner, value, Style::PLAIN.fg(8));
    }
    canvas.put(row, start + inner, "]", Style::PLAIN.bold());
}

/// `12.5` as 125.
fn tenths(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once('.').unwrap_or((text, "0"));
    let part = part.chars().next()?.to_digit(10)?;
    Some(whole.parse::<u64>().ok()? * 10 + u64::from(part))
}

impl View for Processes {
    fn modes(&self) -> Modes {
        Modes {
            mouse: true,
            paste: false,
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        let mut pid = 1;
        for _ in 0..cx.number("count", DEFAULT_COUNT).min(100_000) {
            let user = (*cx.rng.pick(&USERS)).to_owned();
            let command = (*cx.rng.pick(&COMMANDS)).to_owned();
            let idle = cx.rng.below(3) > 0;
            self.processes.push(Process {
                pid,
                user,
                cpu: if idle { 0 } else { cx.rng.below(400) },
                mem: cx.rng.below(40),
                time: cx.rng.below(100_000),
                command,
                fixed: false,
            });
            pid += 1 + cx.rng.below(90);
        }
        let given = cx
            .data
            .keys()
            .filter(|key| key.starts_with("process."))
            .cloned()
            .collect::<Vec<_>>();
        for key in given {
            self.read_process(&key, cx);
        }
        self.read_core_loads(cx);
        cx.wake = Some(cx.now + cx.number("interval", DEFAULT_INTERVAL_MS).max(1));
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        let page = self.list_height(cx).max(1);
        match event {
            Event::Key(press) if self.filtering && !press.mods.ctrl => {
                self.filter_key(press.key, cx);
            }
            Event::Key(press) => match press.key {
                Key::Char('c') if press.mods.ctrl => cx.exit(0),
                Key::Char('q') | Key::F(10) => cx.exit(0),
                Key::Up | Key::Char('k') => self.select(self.selected.saturating_sub(1), cx),
                Key::Down | Key::Char('j') => self.select(self.selected + 1, cx),
                Key::PageUp => self.select(self.selected.saturating_sub(page), cx),
                Key::PageDown => self.select(self.selected + page, cx),
                Key::Home => self.select(0, cx),
                Key::End => self.select(usize::MAX, cx),
                Key::Char('P') => self.sort = Sort::Cpu,
                Key::Char('M') => self.sort = Sort::Mem,
                Key::Char('T') => self.sort = Sort::Time,
                Key::Char('N') => self.sort = Sort::Pid,
                Key::Char('/') | Key::F(4) => self.filtering = true,
                Key::F(9) => self.end_selected(cx),
                _ => {}
            },
            Event::Mouse(mouse) => match mouse.kind {
                MouseKind::WheelUp => self.select(self.selected.saturating_sub(3), cx),
                MouseKind::WheelDown => self.select(self.selected + 3, cx),
                MouseKind::Down(MouseButton::Left) => {
                    let list = header_rows(self.cores.len());
                    let row = mouse.row.checked_sub(list).filter(|row| *row < page);
                    if let Some(row) = row {
                        self.select(self.top + row, cx);
                    }
                }
                _ => {}
            },
            Event::Paste(_) => {}
        }
    }

    fn tick(&mut self, cx: &mut Cx) {
        let interval = cx.number("interval", DEFAULT_INTERVAL_MS).max(1);
        for process in &mut self.processes {
            if !process.fixed && process.cpu > 0 {
                // Between half and one and a half times as busy as before.
                process.cpu = (process.cpu / 2 + cx.rng.below(process.cpu + 2)).clamp(1, 1000);
            }
            // Tenths of a percent of a millisecond are 1/10000 hundredths.
            process.time += process.cpu * interval / 10_000;
        }
        self.read_core_loads(cx);
        cx.wake = Some(cx.now + interval);
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        for key in changed {
            self.read_process(key, cx);
            if let Some(index) = key
                .strip_prefix("cpu.")
                .and_then(|index| index.parse::<usize>().ok())
                && let Some(core) = self.cores.get_mut(index)
                && let Some(busy) = cx.text(key).and_then(tenths)
            {
                *core = busy.min(1000);
            }
        }
        self.select(self.selected, cx);
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas) {
        self.select(self.selected, cx);
        self.draw_header(cx, canvas);
        let list = header_rows(self.cores.len());
        let heading = Style::PLAIN.fg(0).bg(2);
        let marked = |sort: Sort| {
            if self.sort == sort {
                Style::PLAIN.fg(0).bg(6)
            } else {
                heading
            }
        };
        canvas.paint_row(list - 1, heading);
        for (col, text, style) in [
            (0, "    PID", marked(Sort::Pid)),
            (8, "USER", heading),
            (18, " CPU%", marked(Sort::Cpu)),
            (24, " MEM%", marked(Sort::Mem)),
            (30, "    TIME+", marked(Sort::Time)),
            (40, "Command", heading),
        ] {
            canvas.put(list - 1, col, text, style);
        }
        let shown = self.shown();
        for (index, process) in shown
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.list_height(cx))
        {
            let row = list + index - self.top;
            let style = if index == self.selected {
                Style::PLAIN.fg(0).bg(6)
            } else {
                Style::PLAIN
            };
            canvas.paint_row(row, style);
            let line = format!(
                "{:>7} {:<9} {:>3}.{} {:>3}.{} {:>3}:{:02}.{:02} {}",
                process.pid,
                clip(&process.user, 9),
                process.cpu / 10,
                process.cpu % 10,
                process.mem / 10,
                process.mem % 10,
                process.time / 6000,
                process.time % 6000 / 100,
                process.time % 100,
                process.command,
            );
            canvas.put(row, 0, &line, style);
        }
        let bottom = canvas.rows().saturating_sub(1);
        if self.filtering {
            let end = canvas.put(bottom, 0, "Filter: ", Style::PLAIN.bold());
            let end = canvas.put(bottom, end, &self.filter, Style::PLAIN);
            canvas.cursor = Some((bottom, end.min(canvas.cols().saturating_sub(1))));
            return;
        }
        let mut col = 0;
        for (key, label) in [
            ("/", "Filter"),
            ("P", "Cpu   "),
            ("M", "Mem   "),
            ("T", "Time  "),
            ("N", "Pid   "),
            ("F9", "Kill  "),
            ("q", "Quit  "),
        ] {
            col = canvas.put(bottom, col, key, Style::PLAIN);
            col = canvas.put(bottom, col, label, Style::PLAIN.fg(0).bg(6));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;

    const DATA: [(&str, &str); 6] = [
        ("count", "0"),
        ("cores", "2"),
        ("cpu.0", "50"),
        ("cpu.1", "90.5"),
        ("process.7", "ada 12.5 3.0 vim notes"),
        ("process.42", "root 80 1 cargo build"),
    ];

    #[test]
    fn it_shows_exactly_the_processes_it_was_given() {
        let bench = Bench::new("processes", (72, 9), &DATA);
        assert_eq!(
            bench.text(),
            [
                "  0[|||||||||||||||          50.0%]   1[|||||||||||||||||||||||||90.5%]",
                "Mem[|                  655M/16384M]  Tasks: 2, 2 running",
                "                                     Uptime: 3 days, 02:02:00",
                "",
                "    PID USER       CPU%  MEM%     TIME+ Command",
                "     42 root       80.0   1.0   0:00.00 cargo build",
                "      7 ada        12.5   3.0   0:00.00 vim notes",
                "",
                "/FilterPCpu   MMem   TTime  NPid   F9Kill  qQuit",
            ]
            .join("\n")
        );
    }

    #[test]
    fn sorting_filtering_killing_and_time() {
        let mut bench = Bench::new("processes", (72, 9), &DATA);
        let order = |bench: &Bench| {
            bench
                .text()
                .lines()
                .skip(5)
                .filter_map(|line| line.split_whitespace().next()?.parse::<u64>().ok())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&bench), [42, 7]);
        assert_eq!(order(bench.keys("M")), [7, 42]);
        assert_eq!(order(bench.keys("/ v i m enter")), [7]);
        assert_eq!(order(bench.keys("/ esc N")), [7, 42]);
        // One second at 80% of a core.
        bench.advance(1000);
        assert!(bench.text().contains("0:00.80 cargo"), "{}", bench.text());
        bench.data(&[("process.9", "grace 1 1 new one"), ("process.7", "")]);
        assert_eq!(order(&bench), [9, 42]);
        // The second row of the list, by mouse.
        bench.send("\x1b[<0;3;7M").keys("F9");
        assert_eq!(order(&bench), [9]);
    }
}
