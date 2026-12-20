use std::fmt::Write;
use std::io::IsTerminal;
use std::panic::Location;
use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use yansi::Paint;

use super::record::{NodeRecord, Origin, Record};
use super::CommandTree;

/// A column of the table printed by a [`Profiler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableColumn {
    /// Average time per frame.
    Time,
    /// Share of the time taken by all commands.
    Percent,
    /// Standard deviation of the time per frame.
    Deviation,
    /// Shortest and longest time in a frame.
    Range,
    /// How many times it ran per frame and how many frames it ran in, if either is unusual.
    RunCount,
    /// A bar for the average time, which grows to the left. The longest bar is `width` wide.
    Bar {
        width: usize,
        /// Leaves out the bars of sections, which are the sum of the bars within them.
        commands_only: bool,
    },
}

/// Maps values to colors, to make large values stand out.
#[derive(Debug, Clone, Copy)]
pub struct ColorScale {
    pub gradient: colorous::Gradient,
    /// The values at the start and end of the gradient. Smaller values are not colored, and larger
    /// ones get the last color.
    pub values: (f64, f64),
    /// The part of the gradient to use, where `(0.0, 1.0)` is all of it. This can leave out colors
    /// which are hard to read in a terminal, or reverse the gradient.
    pub gradient_range: (f64, f64),
}
impl ColorScale {
    /// The color for `value`, or `None` if it is too small to be colored.
    pub fn color(&self, value: f64) -> Option<colorous::Color> {
        let (start, end) = self.values;
        // Also leaves out NaN.
        if !(value >= start) {
            return None;
        }
        let t = if end > start {
            ((value - start) / (end - start)).min(1.0)
        } else {
            1.0
        };
        let (from, to) = self.gradient_range;
        Some(self.gradient.eval_continuous(from + (to - from) * t))
    }
}

#[derive(Debug, Clone)]
pub struct ProfilePrintSettings {
    /// Which columns to show after the name, in order.
    pub columns: Vec<TableColumn>,
    /// How many levels of sections to show. `None` shows everything.
    pub depth: Option<usize>,
    /// Leaves out commands without a name.
    pub hide_unnamed: bool,
    /// Adds an `other` row to each section with the total of what `hide_unnamed` left out.
    pub show_other: bool,
    /// Shows where each command was pushed even if it has a name.
    pub force_auto_names: bool,
    /// Whether to use colors. By default, this is on if stdout is a terminal and `NO_COLOR` is not
    /// set.
    pub color: bool,
    /// Colors the [`Percent`](TableColumn::Percent) column by the share of the time taken by all
    /// commands, from 0 to 1.
    pub percent_colors: ColorScale,
    /// Colors the [`Deviation`](TableColumn::Deviation) column by the deviation divided by the
    /// average time. Rows which did not run in every frame are not colored, as the frames without
    /// them always make their deviation large.
    pub deviation_colors: ColorScale,
    /// Amount each row is indented.
    pub indent: usize,
}
impl Default for ProfilePrintSettings {
    fn default() -> Self {
        Self {
            columns: vec![
                TableColumn::Bar {
                    width: 8,
                    commands_only: true,
                },
                TableColumn::Percent,
                TableColumn::Time,
                TableColumn::Deviation,
                TableColumn::RunCount,
            ],
            depth: None,
            hide_unnamed: true,
            show_other: true,
            force_auto_names: false,
            color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            // The start of the gradient is too pale for a light background, and the end too dark
            // for a dark one.
            percent_colors: ColorScale {
                gradient: colorous::YELLOW_ORANGE_RED,
                values: (0.05, 0.4),
                gradient_range: (0.35, 0.8),
            },
            deviation_colors: ColorScale {
                gradient: colorous::YELLOW_ORANGE_RED,
                values: (0.1, 0.5),
                gradient_range: (0.35, 0.8),
            },
            indent: 2,
        }
    }
}

/// What identifies a node within its parent across frames.
///
/// This leaves out the description of a command, as dispatch sizes can change between frames.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Section(String),
    Command(String),
    Unnamed(&'static Location<'static>, u32),
}
impl Key {
    fn new(node: &NodeRecord) -> Self {
        match (&node.name, &node.origin) {
            (Some(name), None) => Key::Section(name.clone()),
            (Some(name), Some(_)) => Key::Command(name.clone()),
            (None, Some(origin)) => Key::Unnamed(origin.location, origin.index),
            (None, None) => unreachable!("only the root of a frame has no name or origin"),
        }
    }
}

/// Times in milliseconds over all frames.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    avg: f64,
    deviation: f64,
    min: f64,
    max: f64,
}

#[derive(Debug, Clone, Default)]
struct ProfileNode {
    children: IndexMap<Key, usize>,
    /// The most recent origin, if this is a command.
    origin: Option<Origin>,
    /// Total time within each frame that this node was part of.
    samples: Vec<f64>,
    calls: usize,
    /// Time and calls in the frame being recorded.
    current: (f64, usize),
}
impl ProfileNode {
    /// Frames without this node count as zero, so that the averages of a section's children add up
    /// to the section.
    fn stats(&self, frames: usize) -> Stats {
        let n = frames as f64;
        let absent = frames - self.samples.len();
        let avg = self.samples.iter().sum::<f64>() / n;
        let variance = (self.samples.iter().map(|t| (t - avg).powi(2)).sum::<f64>()
            + absent as f64 * avg.powi(2))
            / n;
        let zero = (absent > 0).then_some(0.0);
        let samples = || self.samples.iter().copied().chain(zero);
        Stats {
            avg,
            deviation: variance.sqrt(),
            min: samples().fold(f64::INFINITY, f64::min),
            max: samples().fold(0.0, f64::max),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Profiler {
    /// The first node is the root.
    nodes: Vec<ProfileNode>,
    frames: usize,
    host_time: Duration,
    has_timings: bool,
}
impl Default for Profiler {
    fn default() -> Self {
        Self {
            nodes: vec![ProfileNode::default()],
            frames: 0,
            host_time: Duration::ZERO,
            has_timings: false,
        }
    }
}

impl Profiler {
    pub fn new() -> Self {
        Self::default()
    }
    /// Total time taken by the recorded commands in milliseconds. Zero if they were not timed.
    pub fn time(&self) -> f64 {
        self.nodes[0].samples.iter().sum()
    }
    pub fn frames(&self) -> usize {
        self.frames
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Adds the frames of an executed tree.
    ///
    /// # Panics
    /// Panics if the tree has commands which were not executed.
    #[track_caller]
    pub fn record(&mut self, commands: CommandTree) {
        assert!(
            commands.pending.is_empty(),
            "cannot record a `CommandTree` with {} commands that were not executed",
            commands.pending.len()
        );
        self.record_frames(&commands.record, commands.host_time());
    }

    fn record_frames(&mut self, record: &Record, host_time: Duration) {
        let mut recorded = false;
        for (root, nodes) in record.frames() {
            self.record_frame(root.0, nodes);
            recorded = true;
        }
        if recorded {
            self.host_time += host_time;
        }
    }

    /// `offset` is the id of the first node.
    fn record_frame(&mut self, offset: usize, nodes: &[NodeRecord]) {
        // Maps the nodes of the frame to nodes of the profiler.
        let mut ids: Vec<usize> = Vec::with_capacity(nodes.len());
        for node in nodes {
            let id = match node.parent {
                None => 0,
                Some(parent) => self.child(ids[parent.0 - offset], Key::new(node)),
            };
            ids.push(id);
            self.nodes[id].current.1 += 1;
            if let Some(origin) = &node.origin {
                self.nodes[id].origin = Some(origin.clone());
            }
            if let Some(time) = node.time {
                self.has_timings = true;
                let mut ancestor = Some(ids.len() - 1);
                while let Some(i) = ancestor {
                    self.nodes[ids[i]].current.0 += time as f64;
                    ancestor = nodes[i].parent.map(|x| x.0 - offset);
                }
            }
        }
        for id in ids {
            let node = &mut self.nodes[id];
            let (time, calls) = std::mem::take(&mut node.current);
            // Already handled if the same key was in the frame more than once.
            if calls > 0 {
                node.samples.push(time);
                node.calls += calls;
            }
        }
        self.frames += 1;
    }

    fn child(&mut self, parent: usize, key: Key) -> usize {
        let next = self.nodes.len();
        let id = *self.nodes[parent].children.entry(key).or_insert(next);
        if id == next {
            self.nodes.push(ProfileNode::default());
        }
        id
    }

    pub fn report(&self, settings: &ProfilePrintSettings) -> String {
        if self.frames == 0 {
            return "Frame: no frames recorded".to_string();
        }
        let host = self.host_time.as_secs_f64() * 1000.0 / self.frames as f64;
        let mut report = format!("Frame: {host:.3}ms host");
        let total = self.nodes[0].stats(self.frames).avg;
        if self.has_timings {
            write!(report, ", {total:.3}ms commands").unwrap();
        }
        write!(report, " ({} frames)", self.frames).unwrap();
        if !self.has_timings {
            return report;
        }

        let mut rows = vec![];
        self.rows(0, 1, settings, &mut rows);
        let has_bar = |row: &Row, commands_only: bool| !(commands_only && row.section);
        // The time of the longest bar of each column.
        let longest: Vec<f64> = settings
            .columns
            .iter()
            .map(|&column| match column {
                TableColumn::Bar { commands_only, .. } => rows
                    .iter()
                    .filter(|row| has_bar(row, commands_only))
                    .fold(0.0, |max, row| row.avg.max(max)),
                _ => 0.0,
            })
            .collect();
        let bar = |row: &Row, i: usize| match settings.columns[i] {
            TableColumn::Bar {
                width,
                commands_only,
            } if has_bar(row, commands_only) && longest[i] > 0.0 => {
                Some(Bar::new(row.avg / longest[i], width))
            }
            _ => None,
        };
        let table: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                let cells = settings.columns.iter().enumerate().map(|(i, &column)| {
                    bar(row, i).map_or_else(|| self.cell(row, column, total), |bar| bar.plain())
                });
                std::iter::once(row.label.clone()).chain(cells).collect()
            })
            .collect();
        let widths: Vec<usize> = (0..=settings.columns.len())
            .map(|i| {
                let cells = table.iter().map(|row| row[i].chars().count());
                cells.max().unwrap_or(0)
            })
            .collect();
        for (row, cells) in rows.iter().zip(table) {
            let mut line = String::new();
            for (i, (cell, &width)) in cells.iter().zip(&widths).enumerate() {
                let column = i.checked_sub(1).map(|i| settings.columns[i]);
                if let Some(bar) = i.checked_sub(1).and_then(|i| bar(row, i)) {
                    if settings.color {
                        let color = settings.percent_colors.color(row.avg / total);
                        write!(line, "{}  ", bar.colored(color)).unwrap();
                    } else {
                        write!(line, "{cell}  ").unwrap();
                    }
                    continue;
                }
                // Names and run counts are text, the rest are numbers.
                let cell = match column {
                    None | Some(TableColumn::RunCount) => format!("{cell:<width$}"),
                    Some(_) => format!("{cell:>width$}"),
                };
                // The cell is padded first, as the width would otherwise include the colors.
                let color = match column {
                    _ if !settings.color => None,
                    Some(TableColumn::Percent) if total > 0.0 => {
                        settings.percent_colors.color(row.avg / total)
                    }
                    Some(TableColumn::Deviation) => row
                        .details
                        .as_ref()
                        .filter(|details| details.present == self.frames)
                        .and_then(|details| {
                            let relative = details.stats.deviation / details.stats.avg;
                            settings.deviation_colors.color(relative)
                        }),
                    _ => None,
                };
                if let Some(color) = color {
                    write!(line, "{}  ", cell.rgb(color.r, color.g, color.b)).unwrap();
                } else if settings.color && column.is_none() && row.unnamed {
                    write!(line, "{}  ", cell.dim()).unwrap();
                } else {
                    write!(line, "{cell}  ").unwrap();
                }
            }
            write!(report, "\n{}", line.trim_end()).unwrap();
        }
        report
    }

    fn cell(&self, row: &Row, column: TableColumn, total: f64) -> String {
        match (column, &row.details) {
            (TableColumn::Time, _) => format!("{:.3}ms", row.avg),
            (TableColumn::Percent, _) if total > 0.0 => format!("{:.0}%", row.avg / total * 100.0),
            (TableColumn::Percent, _) => "0%".to_string(),
            // The row has no bar.
            (TableColumn::Bar { .. }, _) => String::new(),
            (_, None) => String::new(),
            (TableColumn::Deviation, Some(details)) => format!("±{:.3}", details.stats.deviation),
            (TableColumn::Range, Some(details)) => {
                format!("{:.3} ~ {:.3}", details.stats.min, details.stats.max)
            }
            (TableColumn::RunCount, Some(details)) => {
                let mut cell = String::new();
                if details.calls != details.present {
                    let calls = details.calls as f64 / details.present as f64;
                    write!(cell, "{} calls/frame", (calls * 10.0).round() / 10.0).unwrap();
                }
                if details.present != self.frames {
                    let separator = if cell.is_empty() { "" } else { ", " };
                    write!(
                        cell,
                        "{separator}{}/{} frames",
                        details.present, self.frames
                    )
                    .unwrap();
                }
                cell
            }
        }
    }

    fn rows(&self, id: usize, level: usize, settings: &ProfilePrintSettings, rows: &mut Vec<Row>) {
        if settings.depth.is_some_and(|depth| level > depth) {
            return;
        }
        let indent = " ".repeat(settings.indent * level);
        let mut other = None;
        for (key, &child) in &self.nodes[id].children {
            let node = &self.nodes[child];
            let stats = node.stats(self.frames);
            let origin = node.origin.as_ref().map(auto_name).unwrap_or_default();
            let label = match key {
                Key::Unnamed(..) if settings.hide_unnamed => {
                    *other.get_or_insert(0.0) += stats.avg;
                    continue;
                }
                Key::Unnamed(..) => origin,
                Key::Command(name) if settings.force_auto_names => format!("{name}: {origin}"),
                Key::Section(name) | Key::Command(name) => name.clone(),
            };
            rows.push(Row {
                label: format!("{indent}{label}"),
                unnamed: matches!(key, Key::Unnamed(..)),
                section: matches!(key, Key::Section(_)),
                avg: stats.avg,
                details: Some(RowDetails {
                    stats,
                    calls: node.calls,
                    present: node.samples.len(),
                }),
            });
            self.rows(child, level + 1, settings, rows);
        }
        if let (Some(avg), true) = (other, settings.show_other) {
            rows.push(Row {
                label: format!("{indent}other"),
                unnamed: true,
                section: false,
                avg,
                details: None,
            });
        }
    }

    /// Prints the host time per frame, and the time of each section and command if they were
    /// timed.
    pub fn print_with_settings(&self, settings: &ProfilePrintSettings) {
        println!("\n{}", self.report(settings));
    }
    pub fn print(&self) {
        self.print_with_settings(&ProfilePrintSettings::default());
    }
}

struct Row {
    label: String,
    /// Whether this is for commands without a name, which are dimmed.
    unnamed: bool,
    section: bool,
    avg: f64,
    /// `None` for the `other` row, which only has a total.
    details: Option<RowDetails>,
}

/// A bar which is aligned to the right.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bar {
    width: usize,
    /// Length in eighths of a character.
    eighths: usize,
}
impl Bar {
    /// `fraction` is the length of the bar relative to `width`.
    fn new(fraction: f64, width: usize) -> Self {
        let eighths = (fraction * (width * 8) as f64).round() as usize;
        Self {
            width,
            // Anything which took time gets a visible bar.
            eighths: eighths.clamp((fraction > 0.0) as usize, width * 8),
        }
    }
    /// The padding, and the characters which are filled completely.
    fn parts(&self) -> (String, String) {
        let full = self.eighths / 8;
        let partial = (self.eighths % 8 != 0) as usize;
        (" ".repeat(self.width - full - partial), "█".repeat(full))
    }
    /// Without colors, the end of the bar can only be an eighth or half of a character, as these
    /// are the only blocks which are filled from the right.
    fn plain(&self) -> String {
        let (padding, full) = self.parts();
        let end = match self.eighths % 8 {
            0 => "",
            1..=2 => "▕",
            3..=5 => "▐",
            _ => "█",
        };
        format!("{padding}{end}{full}")
    }
    /// The end of the bar is a block filled from the left with its colors swapped, which fills
    /// the rest of the character from the right. This works with any background color.
    fn colored(&self, color: Option<colorous::Color>) -> String {
        let style = match color {
            Some(color) => yansi::Style::new().rgb(color.r, color.g, color.b),
            None => yansi::Style::new(),
        };
        let (padding, full) = self.parts();
        let mut bar = padding;
        let end = self.eighths % 8;
        if end != 0 {
            let block = ['▉', '▊', '▋', '▌', '▍', '▎', '▏'][end - 1];
            write!(bar, "{}", block.paint(style.invert())).unwrap();
        }
        if !full.is_empty() {
            write!(bar, "{}", full.paint(style)).unwrap();
        }
        bar
    }
}

struct RowDetails {
    stats: Stats,
    calls: usize,
    /// How many frames it was in.
    present: usize,
}

/// For example, `foo.rs:123[3] dispatch [128, 1, 1]`.
fn auto_name(origin: &Origin) -> String {
    let file = origin.location.file();
    let file = Path::new(file)
        .file_name()
        .map_or(file.into(), |x| x.to_string_lossy());
    let mut name = format!("{file}:{}[{}]", origin.location.line(), origin.index);
    if !origin.description.is_empty() {
        write!(name, " {}", origin.description).unwrap();
    }
    name
}

#[cfg(test)]
mod tests {
    use super::super::record::NodeId;
    use super::*;

    #[track_caller]
    fn origin(index: u32, description: &str) -> Origin {
        Origin {
            location: Location::caller(),
            index,
            description: description.to_string(),
        }
    }
    #[track_caller]
    fn command(record: &mut Record, parent: NodeId, name: &str, time: f32) {
        let id = record.add_command(parent, Some(name.to_string()), origin(0, ""));
        record.set_time(id, time);
    }
    fn profile(record: &Record) -> Profiler {
        let mut profiler = Profiler::new();
        profiler.record_frames(record, Duration::from_millis(8));
        profiler
    }
    fn get<'a>(profiler: &'a Profiler, path: &[Key]) -> &'a ProfileNode {
        let id = path
            .iter()
            .fold(0, |id, key| profiler.nodes[id].children[key]);
        &profiler.nodes[id]
    }
    /// Settings which do not depend on the defaults or on whether this is run in a terminal.
    fn plain() -> ProfilePrintSettings {
        ProfilePrintSettings {
            columns: vec![
                TableColumn::Percent,
                TableColumn::Time,
                TableColumn::Deviation,
                TableColumn::RunCount,
            ],
            color: false,
            hide_unnamed: false,
            ..Default::default()
        }
    }
    fn section(name: &str) -> Key {
        Key::Section(name.to_string())
    }
    fn named(name: &str) -> Key {
        Key::Command(name.to_string())
    }

    #[test]
    fn nested_and_repeated_sections_are_summed() {
        let mut record = Record::new();
        let root = record.root();
        let outer = record.add_section(root, "Outer");
        for _ in 0..2 {
            let inner = record.add_section(outer, "Inner");
            command(&mut record, inner, "A", 1.0);
            command(&mut record, inner, "B", 2.0);
        }
        command(&mut record, outer, "C", 4.0);
        // A command and section can share a name.
        command(&mut record, root, "Outer", 8.0);

        let profiler = profile(&record);
        assert_eq!(profiler.frames(), 1);
        assert_eq!(profiler.time(), 18.0);
        assert_eq!(get(&profiler, &[section("Outer")]).samples, [10.0]);
        assert_eq!(get(&profiler, &[named("Outer")]).samples, [8.0]);
        let inner = get(&profiler, &[section("Outer"), section("Inner")]);
        assert_eq!((inner.samples.as_slice(), inner.calls), (&[6.0][..], 2));
        let a = get(&profiler, &[section("Outer"), section("Inner"), named("A")]);
        assert_eq!((a.samples.as_slice(), a.calls), (&[2.0][..], 2));
        assert!(profiler.report(&plain()).contains("  2 calls/frame"));
    }

    #[test]
    fn missing_frames_count_as_zero() {
        let mut record = Record::new();
        for i in 0..4 {
            let root = record.root();
            let s = record.add_section(root, "S");
            command(&mut record, s, "Always", 1.0);
            if i == 2 {
                command(&mut record, s, "Once", 4.0);
            }
            record.finish_frame();
        }
        let profiler = profile(&record);
        // The empty frame at the end is ignored.
        assert_eq!(profiler.frames(), 4);
        let s = get(&profiler, &[section("S")]).stats(4);
        let always = get(&profiler, &[section("S"), named("Always")]).stats(4);
        let once = get(&profiler, &[section("S"), named("Once")]).stats(4);
        assert_eq!((once.avg, once.min, once.max), (1.0, 0.0, 4.0));
        assert_eq!(once.deviation, 3f64.sqrt());
        assert_eq!(s.avg, always.avg + once.avg);
        let report = profiler.report(&plain());
        assert!(report.contains("  1/4 frames"), "{report}");
        assert!(report.starts_with("Frame: 2.000ms host, 2.000ms commands (4 frames)"));
    }

    #[test]
    fn unnamed_commands_match_by_location() {
        let mut record = Record::new();
        for i in 1..=3 {
            let root = record.root();
            for index in 0..2 {
                let origin = origin(index, &format!("dispatch [{i}, 1, 1]"));
                let id = record.add_command(root, None, origin);
                record.set_time(id, 1.0);
            }
            record.finish_frame();
        }
        let profiler = profile(&record);
        assert_eq!(profiler.nodes[0].children.len(), 2);
        let report = profiler.report(&plain());
        assert!(report.contains("[1] dispatch [3, 1, 1]"), "{report}");
        assert!(!report.contains("dispatch [1, 1, 1]"), "{report}");

        let settings = ProfilePrintSettings {
            hide_unnamed: true,
            ..plain()
        };
        let report = profiler.report(&settings);
        assert!(!report.contains("dispatch"), "{report}");
        assert!(report.ends_with("\n  other  100%  2.000ms"), "{report}");
    }

    #[test]
    fn settings_and_multiple_records() {
        let mut profiler = Profiler::new();
        for _ in 0..2 {
            let mut record = Record::new();
            let root = record.root();
            let s = record.add_section(root, "S");
            command(&mut record, s, "Leaf", 1.0);
            profiler.record_frames(&record, Duration::from_millis(3));
        }
        assert_eq!(profiler.frames(), 2);
        let shallow = profiler.report(&ProfilePrintSettings {
            depth: Some(1),
            ..plain()
        });
        assert!(shallow.contains("  S") && !shallow.contains("Leaf"));
        let auto = profiler.report(&ProfilePrintSettings {
            force_auto_names: true,
            ..plain()
        });
        assert!(auto.contains("Leaf: profile.rs:"), "{auto}");
    }

    #[test]
    fn columns_are_configurable_and_aligned() {
        let mut record = Record::new();
        for i in 0..2 {
            let root = record.root();
            command(&mut record, root, "A", 1.0 + 2.0 * i as f32);
            if i == 0 {
                command(&mut record, root, "Long Name", 12.0);
                command(&mut record, root, "Long Name", 12.0);
            }
            record.finish_frame();
        }
        let profiler = profile(&record);
        let report = |columns: &[TableColumn]| {
            profiler.report(&ProfilePrintSettings {
                columns: columns.to_vec(),
                ..plain()
            })
        };
        assert_eq!(
            report(&[
                TableColumn::RunCount,
                TableColumn::Range,
                TableColumn::Time,
                TableColumn::Deviation,
                TableColumn::Percent,
            ]),
            "Frame: 4.000ms host, 14.000ms commands (2 frames)
  A                                      1.000 ~ 3.000   2.000ms   ±1.000  14%
  Long Name  2 calls/frame, 1/2 frames  0.000 ~ 24.000  12.000ms  ±12.000  86%"
        );
        assert_eq!(
            report(&[]),
            "Frame: 4.000ms host, 14.000ms commands (2 frames)\n  A\n  Long Name"
        );
        // Nothing is left at the end of a line when the last column is empty.
        assert!(report(&[TableColumn::RunCount]).contains("  A\n"));
    }

    #[test]
    fn color_scale() {
        let scale = ColorScale {
            gradient: colorous::GREYS,
            values: (1.0, 3.0),
            gradient_range: (1.0, 0.0),
        };
        let rgb = |value| scale.color(value).map(|c| (c.r, c.g, c.b));
        let grey = |t| Some(colorous::GREYS.eval_continuous(t).as_tuple());
        assert_eq!(rgb(0.99), None);
        assert_eq!(rgb(f64::NAN), None);
        assert_eq!(rgb(1.0), grey(1.0));
        assert_eq!(rgb(2.0), grey(0.5));
        assert_eq!(rgb(100.0), grey(0.0));
    }

    #[test]
    fn large_values_are_colored() {
        let mut record = Record::new();
        for i in 0..2 {
            let root = record.root();
            command(&mut record, root, "Steady", 9.0);
            command(&mut record, root, "Noisy", 0.2 * i as f32);
            if i == 0 {
                command(&mut record, root, "Once", 0.2);
            }
            let id = record.add_command(root, None, origin(0, ""));
            record.set_time(id, 0.1);
            record.finish_frame();
        }
        let report = profile(&record).report(&ProfilePrintSettings {
            color: true,
            ..plain()
        });
        let lines: Vec<&str> = report.lines().collect();
        let escapes = |line: &str| line.matches("\x1b[38;2;").count();
        // Only the percent, as it is most of the frame but does not vary.
        assert_eq!(escapes(lines[1]), 1, "{report}");
        assert!(lines[1].contains("m97%\x1b[0m"), "{report}");
        // Only the deviation.
        assert_eq!(escapes(lines[2]), 1, "{report}");
        assert!(lines[2].contains("ms  \x1b[38;2;"), "{report}");
        // Its deviation is high, but only because it is missing from a frame.
        assert_eq!(escapes(lines[3]), 0, "{report}");
        // Unnamed commands are dimmed.
        assert!(lines[4].starts_with("\x1b[2m  profile.rs:"), "{report}");
        // The columns line up as they do without colors.
        let plain = profile(&record).report(&plain());
        let strip = |text: &str| {
            let mut out = String::new();
            let mut rest = text;
            while let Some(start) = rest.find('\x1b') {
                out.push_str(&rest[..start]);
                rest = &rest[start + rest[start..].find('m').unwrap() + 1..];
            }
            out + rest
        };
        assert_eq!(strip(&report), plain);
    }

    #[test]
    fn bars() {
        let bar = |eighths| Bar { width: 3, eighths };
        assert_eq!(Bar::new(0.0, 3), bar(0));
        assert_eq!(Bar::new(0.001, 3), bar(1));
        assert_eq!(Bar::new(0.5, 3), bar(12));
        assert_eq!(Bar::new(1.0, 3), bar(24));
        let plain = [(0, "   "), (1, "  ▕"), (4, "  ▐"), (7, "  █"), (8, "  █")];
        for (eighths, text) in plain.into_iter().chain([(13, " ▐█"), (24, "███")]) {
            assert_eq!(bar(eighths).plain(), text);
        }
        // Three eighths from the right are five eighths from the left with the colors swapped.
        assert_eq!(bar(11).colored(None), " \x1b[7m▋\x1b[0m█");
        let red = colorous::Color { r: 255, g: 0, b: 0 };
        assert_eq!(
            bar(9).colored(Some(red)),
            " \x1b[7;38;2;255;0;0m▉\x1b[0m\x1b[38;2;255;0;0m█\x1b[0m"
        );
        assert_eq!(bar(16).colored(None), " ██");
    }

    #[test]
    fn bar_column() {
        let mut record = Record::new();
        let root = record.root();
        let s = record.add_section(root, "S");
        command(&mut record, s, "A", 3.0);
        command(&mut record, s, "B", 1.0);
        command(&mut record, root, "C", 2.0);
        let profiler = profile(&record);
        let report = |commands_only, color| {
            profiler.report(&ProfilePrintSettings {
                columns: vec![
                    TableColumn::Bar {
                        width: 4,
                        commands_only,
                    },
                    TableColumn::Percent,
                ],
                color,
                ..plain()
            })
        };
        let header = "Frame: 8.000ms host, 6.000ms commands (1 frames)";
        assert_eq!(
            report(false, false),
            format!(
                "{header}\n  S    ████  67%\n    A   ███  50%\n    B     █  17%\n  C      ██  33%"
            )
        );
        // The longest bar is now the longest command.
        assert_eq!(
            report(true, false),
            format!(
                "{header}\n  S          67%\n    A  ████  50%\n    B    ▐█  17%\n  C     ▐██  33%"
            )
        );
        let colored = report(true, true);
        assert!(colored.contains("\x1b[7;38;2;"), "{colored}");
    }

    #[test]
    fn untimed_frames_only_have_host_time() {
        let mut record = Record::new();
        let root = record.root();
        record.add_command(root, None, origin(0, ""));
        assert_eq!(
            profile(&record).report(&plain()),
            "Frame: 8.000ms host (1 frames)"
        );
        assert_eq!(profile(&Record::new()).frames(), 0);
    }
}
