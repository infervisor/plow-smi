//! Professional htop-like TUI rendering for GPU & system monitoring.
//!
//! Layout (Overview tab):
//! ┌─────────────────────────────────────────────────────────────────┐
//! │ Header: Plow-top │ hostname │ uptime │ load │ time             │
//! ├────────────────────────────────┬────────────────────────────────┤
//! │ CPU cores (htop-style bars)    │ Memory / Swap / Disk           │
//! ├────────────────────────────────┴────────────────────────────────┤
//! │ GPU cards overview (all GPUs with bars)                          │
//! ├─────────────────────────────────────────────────────────────────┤
//! │ Sparklines: CPU history │ Network I/O                           │
//! ├─────────────────────────────────────────────────────────────────┤
//! │ Footer: keybindings                                              │
//! └─────────────────────────────────────────────────────────────────┘

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, Paragraph, Sparkline, Tabs},
    Frame,
};

use crate::app::{App, OverviewFocus, ViewTab};

// ─── Color Palette ──────────────────────────────────────────────────────────

const CYAN: Color = Color::Cyan;
const GREEN: Color = Color::Green;
const YELLOW: Color = Color::Yellow;
const RED: Color = Color::Red;
const MAGENTA: Color = Color::Magenta;
const BLUE: Color = Color::Blue;
const WHITE: Color = Color::White;
const GRAY: Color = Color::Gray;
const DARK_GRAY: Color = Color::DarkGray;
const ORANGE: Color = Color::Rgb(255, 165, 0);

// ─── Helper Functions ───────────────────────────────────────────────────────

/// Format bytes to human-readable.
fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}G", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{}B", bytes)
    }
}

/// Format bytes with full suffix.
fn fmt_bytes_long(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// Format network rate.
fn fmt_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec >= 1_073_741_824 {
        format!("{:.1} GB/s", bytes_per_sec as f64 / 1_073_741_824.0)
    } else if bytes_per_sec >= 1_048_576 {
        format!("{:.1} MB/s", bytes_per_sec as f64 / 1_048_576.0)
    } else if bytes_per_sec >= 1024 {
        format!("{:.1} KB/s", bytes_per_sec as f64 / 1024.0)
    } else {
        format!("{} B/s", bytes_per_sec)
    }
}

/// Format uptime.
fn fmt_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours:02}:{mins:02}")
    } else {
        format!("{hours:02}:{mins:02}")
    }
}

/// Color based on percentage (htop-style gradient).
fn pct_color(pct: f64) -> Color {
    match pct as u32 {
        0..=25 => GREEN,
        26..=50 => CYAN,
        51..=75 => YELLOW,
        76..=90 => ORANGE,
        _ => RED,
    }
}

/// Temperature color.
/// Temperature text and colour; a grey `N/A` when the device reports none,
/// so a missing sensor is never drawn as a cool `0°C`.
fn temp_label(temp: Option<i64>) -> (String, Color) {
    match temp {
        Some(t) => (format!("{t}°C"), temp_color(t)),
        None => ("N/A".to_string(), DARK_GRAY),
    }
}

/// `1234MHz` (or `1234 MHz` with `sep`), `N/A` for an unreported clock.
fn mhz_label(mhz: Option<u32>, sep: &str) -> String {
    mhz.map_or_else(|| "N/A".to_string(), |m| format!("{m}{sep}MHz"))
}

/// A clock reading for the detail view: cyan value, or a grey `N/A`.
fn clock_span(mhz: Option<u32>) -> Span<'static> {
    let colour = if mhz.is_some() { CYAN } else { DARK_GRAY };
    Span::styled(mhz_label(mhz, " "), Style::default().fg(colour))
}

fn temp_color(temp: i64) -> Color {
    match temp {
        t if t <= 45 => GREEN,
        t if t <= 65 => YELLOW,
        t if t <= 80 => ORANGE,
        _ => RED,
    }
}

/// Build an htop-style bar string: [||||||||      ]
fn htop_bar(width: usize, percent: f64) -> (String, String) {
    let filled = ((percent / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width.saturating_sub(filled);
    let bar_filled: String = "│".repeat(filled);
    let bar_empty: String = " ".repeat(empty);
    (bar_filled, bar_empty)
}

// ─── Main Draw ──────────────────────────────────────────────────────────────

/// Main render entry point.
pub fn draw(frame: &mut Frame, app: &App) {
    let size = frame.area();

    // Main vertical layout
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Header bar
            Constraint::Length(1), // Tab bar
            Constraint::Min(10),   // Content
            Constraint::Length(1), // Footer
        ])
        .split(size);

    draw_header_bar(frame, app, chunks[0]);
    draw_tab_bar(frame, app, chunks[1]);

    match app.current_tab {
        ViewTab::Overview => draw_overview(frame, app, chunks[2]),
        ViewTab::GpuDetail => draw_gpu_detail(frame, app, chunks[2]),
        ViewTab::Processes => draw_processes(frame, app, chunks[2]),
    }

    draw_footer(frame, app, chunks[3]);

    // Help overlay
    if app.show_help {
        draw_help_overlay(frame, size);
    }
}

// ─── Header Bar ─────────────────────────────────────────────────────────────

fn draw_header_bar(frame: &mut Frame, app: &App, area: Rect) {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let clock = format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second());
    let sys = &app.system;
    // Fields in display order, with a priority: when the line is too narrow
    // the least important are dropped first (lower number = kept longer).
    let mut fields: Vec<(u8, Vec<Span>)> = vec![
        (
            0,
            vec![Span::styled(
                sys.hostname.clone(),
                Style::default().fg(GREEN).bold(),
            )],
        ),
        (
            4,
            vec![
                Span::styled("up ", Style::default().fg(DARK_GRAY)),
                Span::styled(fmt_uptime(sys.uptime_seconds), Style::default().fg(WHITE)),
            ],
        ),
        (
            2,
            vec![
                Span::styled("load ", Style::default().fg(DARK_GRAY)),
                Span::styled(
                    format!(
                        "{:.2} {:.2} {:.2}",
                        sys.load_avg_1m, sys.load_avg_5m, sys.load_avg_15m
                    ),
                    Style::default().fg(YELLOW),
                ),
            ],
        ),
        (
            5,
            vec![Span::styled(
                format!("{} procs", sys.process_count),
                Style::default().fg(WHITE),
            )],
        ),
        (
            1,
            vec![Span::styled(
                device_count_label(&app.gpus),
                Style::default().fg(MAGENTA).bold(),
            )],
        ),
    ];
    // The per-backend breakdown only adds information with several vendors.
    let vendors: std::collections::BTreeSet<&str> = app.gpus.iter().map(|g| g.vendor).collect();
    if vendors.len() > 1 || app.gpus.is_empty() {
        let summary = if app.backend_summary.is_empty() {
            "no backends".to_string()
        } else {
            app.backend_summary.clone()
        };
        fields.push((6, vec![Span::styled(summary, Style::default().fg(GREEN))]));
    }
    let versions = versions_label(&app.versions);
    if !versions.is_empty() {
        fields.push((
            3,
            vec![Span::styled(versions, Style::default().fg(DARK_GRAY))],
        ));
    }
    fields.push((0, vec![Span::styled(clock, Style::default().fg(CYAN))]));

    let brand = [
        Span::styled(" Plow", Style::default().fg(CYAN).bold()),
        Span::styled("-top ", Style::default().fg(BLUE).bold()),
    ];
    let sep = " │ ";
    let width = |fields: &[(u8, Vec<Span>)]| -> usize {
        let text: usize = fields
            .iter()
            .flat_map(|(_, spans)| spans.iter().map(|s| s.content.chars().count()))
            .sum();
        // "Plow-top " + "│ " before the first field, separators between.
        10 + 2 + text + sep.chars().count() * fields.len().saturating_sub(1) + 1
    };
    while width(&fields) > area.width as usize {
        let Some(drop) = fields
            .iter()
            .enumerate()
            .filter(|(_, (p, _))| *p > 0)
            .max_by_key(|(i, (p, _))| (*p, *i))
            .map(|(i, _)| i)
        else {
            break;
        };
        fields.remove(drop);
    }

    let mut spans: Vec<Span> = brand.to_vec();
    spans.push(Span::styled("│ ", Style::default().fg(DARK_GRAY)));
    for (i, (_, field)) in fields.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(sep, Style::default().fg(DARK_GRAY)));
        }
        spans.extend(field);
    }
    spans.push(Span::raw(" "));

    let para = Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Rgb(30, 30, 46)));
    frame.render_widget(para, area);
}

/// `2 GPU(s)`, `16 NPU(s)` or `2 GPU(s) · 4 TPU(s)`.
fn device_count_label(gpus: &[plows_exporter::collector::GpuSnapshot]) -> String {
    let counts: Vec<String> = ["GPU", "TPU", "NPU"]
        .into_iter()
        .filter_map(|kind| {
            let n = gpus
                .iter()
                .filter(|g| device_kind(g.vendor) == kind)
                .count();
            (n > 0).then(|| format!("{n} {kind}(s)"))
        })
        .collect();
    if counts.is_empty() {
        return "0 GPU(s)".into();
    }
    counts.join(" · ")
}

/// Driver or runtime versions by vendor: `NV 550.54 · libtpu 0.0.17`.
fn versions_label(versions: &[(&'static str, String)]) -> String {
    versions
        .iter()
        .map(|(vendor, v)| match *vendor {
            "nvidia" => format!("NV {v}"),
            "google" => format!("libtpu {v}"),
            other => format!("{other} {v}"),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

// ─── Tab Bar ────────────────────────────────────────────────────────────────

fn draw_tab_bar(frame: &mut Frame, app: &App, area: Rect) {
    let titles = vec![
        Line::from(" [1] Overview "),
        Line::from(" [2] Device Detail "),
        Line::from(" [3] Processes "),
    ];

    let selected = match app.current_tab {
        ViewTab::Overview => 0,
        ViewTab::GpuDetail => 1,
        ViewTab::Processes => 2,
    };

    let tabs = Tabs::new(titles)
        .select(selected)
        .style(Style::default().fg(GRAY).bg(Color::Rgb(40, 40, 55)))
        .highlight_style(Style::default().fg(CYAN).bold().bg(Color::Rgb(60, 60, 80)))
        .divider(symbols::DOT);

    frame.render_widget(tabs, area);
}

// ─── Overview Tab ───────────────────────────────────────────────────────────

fn draw_overview(frame: &mut Frame, app: &App, area: Rect) {
    let memory_width = memory_panel_width(area.width);
    let system_natural = cpu_section_height(app, area.width - memory_width)
        .max(memory_lines(app, memory_width.saturating_sub(2), 0).len() as u16 + 2);
    let full_heights: Vec<u16> = app.gpus.iter().map(gpu_full_height).collect();
    let plan = plan_overview(area.height, system_natural, &full_heights);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(plan.system),
            Constraint::Length(plan.devices),
            Constraint::Length(plan.history),
            Constraint::Length(plan.processes),
        ])
        .split(area);

    draw_system_section(frame, app, chunks[0]);
    draw_gpu_overview(frame, app, chunks[1]);
    if plan.history > 0 {
        draw_history_section(frame, app, chunks[2]);
    }
    if plan.processes > 0 {
        draw_process_table(frame, app, chunks[3], 0);
    }
}

/// Smallest useful CPU/memory row: borders, the CPU summary and a few lines.
const MIN_SYSTEM_HEIGHT: u16 = 6;
/// Smallest useful history row: borders and three rows of chart.
const MIN_HISTORY_HEIGHT: u16 = 5;
/// History charts stop growing here; taller ones only add empty sky.
const MAX_HISTORY_HEIGHT: u16 = 10;
/// Smallest useful process list: borders, header and three processes.
const MIN_PROCESS_HEIGHT: u16 = 6;

/// Rows given to each overview section, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverviewPlan {
    /// CPU and memory panels.
    system: u16,
    /// Accelerator panel, borders included.
    devices: u16,
    /// History sparklines; 0 when they do not fit.
    history: u16,
    /// Top processes (accelerator users first); 0 when they do not fit.
    processes: u16,
}

/// Split the overview's `height` so every row is used, in priority order:
///
/// 1. a minimal CPU/memory row,
/// 2. one line per accelerator (the list scrolls when even that does not fit),
/// 3. full rows for every accelerator,
/// 4. the CPU/memory row's natural height (beyond it the CPU grid scrolls),
/// 5. when every accelerator has its full row: history charts, up to
///    [`MAX_HISTORY_HEIGHT`], then a top-processes list with the rest;
///    otherwise the spare rows give some accelerators full rows
///    ([`device_rows`]).
///
/// No section is padded with empty rows except, at most, a single row no
/// section can use.
fn plan_overview(height: u16, system_natural: u16, full_heights: &[u16]) -> OverviewPlan {
    /// Give up to `want` of the rows `left`.
    fn take(left: &mut u16, want: u16) -> u16 {
        let got = want.min(*left);
        *left -= got;
        got
    }
    let mut left = height;
    let n = full_heights.len() as u16;
    // A panel with no devices still shows a one-line message.
    let compact = n.max(1) + 2;
    let full = if n == 0 {
        compact
    } else {
        full_heights.iter().sum::<u16>() + 2
    };

    let mut system = take(&mut left, MIN_SYSTEM_HEIGHT.min(system_natural));
    let mut devices = take(&mut left, compact);
    let all_full = full - devices <= left;
    if all_full {
        devices += take(&mut left, full - devices);
    }
    system += take(&mut left, system_natural.saturating_sub(system));

    let (mut history, mut processes) = (0, 0);
    if all_full {
        if left >= MIN_HISTORY_HEIGHT {
            history = take(&mut left, MAX_HISTORY_HEIGHT);
        }
        if left >= MIN_PROCESS_HEIGHT {
            processes = std::mem::take(&mut left);
        }
        // Too few rows for another panel: grow a chart, or the system row.
        if history > 0 || left >= 3 {
            history += std::mem::take(&mut left);
        }
    } else if devices == compact {
        // Some devices can have full rows; the rest stay one line each.
        let extra = devices_inner_rows(full_heights, left + compact - 2) - (compact - 2);
        devices += take(&mut left, extra);
    }
    system += left;
    OverviewPlan {
        system,
        devices,
        history,
        processes,
    }
}

/// Rows each device gets in a panel `inner` rows tall: full rows for all
/// when they fit, else one line each with full rows for as many as fit,
/// the `first` device (the selection) before the others. Empty when not even
/// one line each fits (the panel then scrolls).
fn device_rows(full_heights: &[u16], inner: u16, first: usize) -> Vec<u16> {
    let n = full_heights.len();
    if full_heights.iter().sum::<u16>() <= inner {
        return full_heights.to_vec();
    }
    if (inner as usize) < n {
        return Vec::new();
    }
    let mut rows = vec![1u16; n];
    let mut spare = inner - n as u16;
    let order =
        std::iter::once(first.min(n.saturating_sub(1))).chain((0..n).filter(|&i| i != first));
    for i in order.take(n) {
        let cost = full_heights[i] - 1;
        if cost <= spare {
            rows[i] = full_heights[i];
            spare -= cost;
        }
    }
    rows
}

/// Inner rows the device panel uses when given `inner`, by [`device_rows`]
/// (the selection is not known when planning; costs are what matter).
fn devices_inner_rows(full_heights: &[u16], inner: u16) -> u16 {
    let rows = device_rows(full_heights, inner, 0);
    if rows.is_empty() {
        inner
    } else {
        rows.iter().sum()
    }
}

/// Width of the memory panel: about a third of the screen, enough for its
/// bars and labels, never so much that the CPU grid starves. The CPU panel
/// takes the rest.
fn memory_panel_width(width: u16) -> u16 {
    const MIN: u16 = 34;
    const MAX: u16 = 60;
    if width < 2 * MIN {
        return width / 2;
    }
    (width / 3).clamp(MIN, MAX)
}

/// Height the CPU panel wants: borders, the summary line and its grid.
fn cpu_section_height(app: &App, panel_width: u16) -> u16 {
    let inner = panel_width.saturating_sub(2) as usize;
    let grid = cpu_grid(app.per_core_usage.len(), inner, app.cpu_expanded);
    grid.rows as u16 + 3
}

// ─── System Section (CPU bars + Memory/Swap/Disk) ───────────────────────────

fn draw_system_section(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(memory_panel_width(area.width)),
        ])
        .split(area);

    draw_cpu_bars(frame, app, chunks[0]);
    draw_memory_section(frame, app, chunks[1]);
}

/// How each core is drawn, from most to least detailed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuCell {
    /// `12[||||||      42.0%]`: htop's bar.
    Bar,
    /// `12 ▅▅▏  42`: a three-cell bar and the percentage.
    Mini,
    /// One colored block per core, its height the load; rows are labelled.
    Heat,
}

impl CpuCell {
    /// Columns one core needs.
    fn width(self) -> usize {
        match self {
            Self::Bar => 18,
            Self::Mini => 12,
            Self::Heat => 2,
        }
    }
}

/// Grid rows the compact view aims for; more cores switch to a denser cell.
const COMPACT_CPU_ROWS: usize = 8;

/// Per-core layout: `cols` cores per row, `rows` rows in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CpuGrid {
    cell: CpuCell,
    cols: usize,
    rows: usize,
}

/// Pick the most detailed cell whose grid fits in [`COMPACT_CPU_ROWS`] rows of
/// `width` columns, so the CPU panel stays a few lines tall at any core
/// count. Expanded keeps htop's two-column bars, which scroll.
fn cpu_grid(cores: usize, width: usize, expanded: bool) -> CpuGrid {
    let cores = cores.max(1);
    let grid = |cell: CpuCell| {
        let usable = match cell {
            // Heat rows start with the first core's number.
            CpuCell::Heat => width.saturating_sub(heat_label_width(cores) + 1),
            _ => width,
        };
        let cols = (usable / cell.width()).max(1);
        CpuGrid {
            cell,
            cols,
            rows: cores.div_ceil(cols),
        }
    };
    if expanded {
        let cols = 2.min((width / CpuCell::Bar.width()).max(1));
        return CpuGrid {
            cell: CpuCell::Bar,
            cols,
            rows: cores.div_ceil(cols),
        };
    }
    [CpuCell::Bar, CpuCell::Mini]
        .into_iter()
        .map(grid)
        .find(|g| g.rows <= COMPACT_CPU_ROWS)
        .unwrap_or_else(|| grid(CpuCell::Heat))
}

fn heat_label_width(cores: usize) -> usize {
    cores.saturating_sub(1).to_string().len().max(2)
}

/// Block whose height shows `percent`.
fn heat_glyph(percent: f64) -> char {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let i = ((percent.clamp(0.0, 100.0) / 100.0) * 7.0).round() as usize;
    LEVELS[i.min(7)]
}

/// `width` cells of eighth-blocks filled to `percent`.
fn fine_bar(width: usize, percent: f64) -> String {
    const PARTIAL: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = ((percent.clamp(0.0, 100.0) / 100.0) * (width * 8) as f64).round() as usize;
    (0..width)
        .map(|i| match eighths.saturating_sub(i * 8) {
            n if n >= 8 => '█',
            n => PARTIAL[n],
        })
        .collect()
}

/// Draw the CPU panel: a summary line, then every core in the densest grid
/// that stays readable (see [`cpu_grid`]).
fn draw_cpu_bars(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.overview_focus == OverviewFocus::Cpu;
    let block = panel_block(focused);
    let inner = block.inner(area);
    let usage = &app.per_core_usage;
    let cores = usage.len();
    let grid = cpu_grid(cores, inner.width as usize, app.cpu_expanded);

    let visible_rows = (inner.height as usize).saturating_sub(1).min(grid.rows);
    let max_scroll = grid.rows - visible_rows;
    app.cpu_scroll_max.set(max_scroll);
    let scroll = app.cpu_scroll.min(max_scroll);

    let mut title = vec![
        Span::styled(" CPU ", Style::default().fg(GREEN).bold()),
        Span::styled(
            if app.cpu_expanded {
                "(e: compact) "
            } else {
                "(e: expand) "
            },
            Style::default().fg(DARK_GRAY),
        ),
    ];
    if max_scroll > 0 && visible_rows > 0 {
        title.push(Span::styled(
            format!(
                "rows {}-{} of {} {} ",
                scroll + 1,
                scroll + visible_rows,
                grid.rows,
                if focused { "↑/↓" } else { "(c to scroll)" }
            ),
            Style::default().fg(GRAY),
        ));
    }
    frame.render_widget(block.title(Line::from(title)), area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(cpu_summary(usage, inner.width as usize)),
        rows[0],
    );

    // Row-major for the dense cells (cores read left to right); column-major
    // for bars, as htop lays them out.
    let label = heat_label_width(cores);
    let lines: Vec<Line> = (scroll..scroll + visible_rows)
        .map(|row| {
            let cores_in_row: Vec<usize> = (0..grid.cols)
                .map(|col| match grid.cell {
                    CpuCell::Bar => col * grid.rows + row,
                    _ => row * grid.cols + col,
                })
                .filter(|&i| i < cores)
                .collect();
            let mut spans = Vec::new();
            if grid.cell == CpuCell::Heat {
                if let Some(&first) = cores_in_row.first() {
                    spans.push(Span::styled(
                        format!("{first:>label$} "),
                        Style::default().fg(DARK_GRAY),
                    ));
                }
            }
            let col_width = (inner.width as usize / grid.cols).max(grid.cell.width());
            for i in cores_in_row {
                spans.extend(cpu_cell(grid.cell, i, usage[i] as f64, label, col_width));
            }
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), rows[1]);
}

/// `avg[||||||      ] 12.3%  44 cores  busiest #22 100%`
fn cpu_summary(usage: &[f32], width: usize) -> Line<'static> {
    let avg = if usage.is_empty() {
        0.0
    } else {
        usage.iter().map(|&u| u as f64).sum::<f64>() / usage.len() as f64
    };
    let busiest = usage
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, &u)| format!("  busiest #{i} {u:.0}%"))
        .unwrap_or_default();
    let tail = format!("  {} cores{busiest}", usage.len());
    let bar_width = width.saturating_sub(3 + 2 + 6 + tail.chars().count());
    let (filled, empty) = htop_bar(bar_width, avg);
    Line::from(vec![
        Span::styled("avg", Style::default().fg(GREEN).bold()),
        Span::styled("[", Style::default().fg(DARK_GRAY)),
        Span::styled(filled, Style::default().fg(pct_color(avg))),
        Span::styled(empty, Style::default().fg(DARK_GRAY)),
        Span::styled(format!("{avg:>5.1}%"), Style::default().fg(pct_color(avg))),
        Span::styled("]", Style::default().fg(DARK_GRAY)),
        Span::styled(tail, Style::default().fg(GRAY)),
    ])
}

/// One core, `col_width` columns wide.
fn cpu_cell(
    cell: CpuCell,
    core: usize,
    usage: f64,
    label: usize,
    col_width: usize,
) -> Vec<Span<'static>> {
    let color = pct_color(usage);
    match cell {
        CpuCell::Bar => {
            // label + "[" + bar + "100.0%" + "]" + gap
            let (filled, empty) = htop_bar(col_width.saturating_sub(label + 9), usage);
            vec![
                Span::styled(format!("{core:>label$}"), Style::default().fg(DARK_GRAY)),
                Span::styled("[", Style::default().fg(DARK_GRAY)),
                Span::styled(filled, Style::default().fg(color)),
                Span::styled(empty, Style::default().fg(DARK_GRAY)),
                Span::styled(format!("{usage:>5.1}%"), Style::default().fg(color)),
                Span::styled("] ", Style::default().fg(DARK_GRAY)),
            ]
        }
        CpuCell::Mini => {
            let pad = col_width.saturating_sub(label + 10);
            vec![
                Span::styled(format!("{core:>label$} "), Style::default().fg(DARK_GRAY)),
                Span::styled(fine_bar(3, usage), Style::default().fg(color)),
                Span::styled(
                    format!("{:>4}{:pad$}", usage.round() as u32, ""),
                    Style::default().fg(color),
                ),
                Span::raw(" "),
            ]
        }
        CpuCell::Heat => vec![Span::styled(
            format!("{} ", heat_glyph(usage)),
            Style::default().fg(color),
        )],
    }
}

/// Bordered panel; the one ↑/↓ controls gets a highlighted border.
fn panel_block(focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { CYAN } else { DARK_GRAY }))
}

/// Draw memory, swap, network, disk and temperature, one line each.
fn draw_memory_section(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DARK_GRAY))
        .title(Span::styled(" Memory ", Style::default().fg(BLUE).bold()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height > 0 {
        let lines = memory_lines(app, inner.width, inner.height as usize);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

/// The memory panel's lines for a panel `width` columns wide inside. Lines
/// beyond the essentials (more disks) fill up to `room` when the panel is
/// taller than its content; `room` 0 gives just the essentials.
fn memory_lines(app: &App, width: u16, room: usize) -> Vec<Line<'static>> {
    let sys = &app.system;
    let width = width as usize;
    let pct = |used: u64, total: u64| {
        if total > 0 {
            used as f64 / total as f64 * 100.0
        } else {
            0.0
        }
    };
    let mut lines = vec![
        labeled_bar(
            "RAM",
            GREEN,
            pct(sys.memory_used_bytes, sys.memory_total_bytes),
            format!(
                "{}/{}",
                fmt_bytes(sys.memory_used_bytes),
                fmt_bytes(sys.memory_total_bytes)
            ),
            width,
        ),
        labeled_bar(
            "SWP",
            YELLOW,
            pct(sys.swap_used_bytes, sys.swap_total_bytes),
            format!(
                "{}/{}",
                fmt_bytes(sys.swap_used_bytes),
                fmt_bytes(sys.swap_total_bytes)
            ),
            width,
        ),
        Line::from(vec![
            Span::styled("NET", Style::default().fg(MAGENTA).bold()),
            Span::styled(" ▼ ", Style::default().fg(GREEN)),
            Span::styled(fmt_rate(app.net_rx_rate), Style::default().fg(GREEN)),
            Span::styled(" ▲ ", Style::default().fg(RED)),
            Span::styled(fmt_rate(app.net_tx_rate), Style::default().fg(RED)),
        ]),
    ];
    let disk_line = |disk: &plows_exporter::collector::system::DiskInfo| {
        let used = disk.total_bytes.saturating_sub(disk.available_bytes);
        labeled_bar(
            "DSK",
            CYAN,
            pct(used, disk.total_bytes),
            format!(
                "{}/{} {}",
                fmt_bytes(used),
                fmt_bytes(disk.total_bytes),
                disk.mount_point
            ),
            width,
        )
    };
    lines.extend(sys.disks.first().map(disk_line));
    let temp = sys.temperatures.first();
    let essentials = lines.len() + usize::from(temp.is_some());
    let spare = room.saturating_sub(essentials);
    lines.extend(sys.disks.iter().skip(1).take(spare).map(disk_line));
    if let Some(temp) = temp {
        lines.push(Line::from(vec![
            Span::styled("TMP", Style::default().fg(RED).bold()),
            Span::styled(
                truncate_str(
                    &format!(" {}: {:.0}°C", temp.label, temp.current_celsius),
                    width.saturating_sub(3),
                ),
                Style::default().fg(temp_color(temp.current_celsius as i64)),
            ),
        ]));
    }
    lines
}

/// `RAM[||||||        7.4G/172.0G]`: the bar takes what the text leaves.
fn labeled_bar(
    label: &'static str,
    color: Color,
    pct: f64,
    text: String,
    width: usize,
) -> Line<'static> {
    // Keep at least a short bar; the text gives way (long mount points).
    let text = truncate_str(&text, width.saturating_sub(label.len() + 2 + 4));
    let bar = width.saturating_sub(label.len() + 2 + text.chars().count());
    let (filled, empty) = htop_bar(bar, pct);
    Line::from(vec![
        Span::styled(label, Style::default().fg(color).bold()),
        Span::styled("[", Style::default().fg(DARK_GRAY)),
        Span::styled(filled, Style::default().fg(pct_color(pct))),
        Span::styled(empty, Style::default().fg(DARK_GRAY)),
        Span::styled(text, Style::default().fg(WHITE)),
        Span::styled("]", Style::default().fg(DARK_GRAY)),
    ])
}

// ─── GPU Overview (all GPUs at once) ────────────────────────────────────────

fn draw_gpu_overview(frame: &mut Frame, app: &App, area: Rect) {
    let title = Span::styled(
        format!(" {} ", device_count_label(&app.gpus)),
        Style::default().fg(MAGENTA).bold(),
    );
    let block = panel_block(app.overview_focus == OverviewFocus::Gpu);

    let inner = block.inner(area);

    if app.gpus.is_empty() {
        frame.render_widget(block.title(title), area);
        let msg = Paragraph::new(Line::from(vec![
            Span::styled("  ⚠ ", Style::default().fg(YELLOW)),
            Span::styled(
                "No GPU, TPU or Neuron device detected. Check drivers.",
                Style::default().fg(GRAY),
            ),
        ]));
        frame.render_widget(msg, inner);
        return;
    }

    let full_heights: Vec<u16> = app.gpus.iter().map(gpu_full_height).collect();
    let rows = device_rows(&full_heights, inner.height, app.selected_gpu);
    if !rows.is_empty() {
        frame.render_widget(block.title(title), area);
        let mut y = inner.y;
        for (i, gpu) in app.gpus.iter().enumerate() {
            let row_area = Rect {
                y,
                height: rows[i],
                ..inner
            };
            if rows[i] == 1 {
                draw_gpu_compact_row(frame, app, gpu, i, row_area);
            } else {
                draw_gpu_row(frame, app, gpu, i, row_area);
            }
            y += rows[i];
        }
        return;
    }

    // Not enough room: one line per GPU, scrolled to keep the selection visible.
    let visible = (inner.height as usize).max(1);
    let start = (app.selected_gpu + 1).saturating_sub(visible);
    let end = (start + visible).min(app.gpus.len());

    let mut title = vec![title];
    if end - start < app.gpus.len() {
        title.push(Span::styled(
            format!("{}-{} of {} ", start, end - 1, app.gpus.len()),
            Style::default().fg(GRAY),
        ));
    }
    frame.render_widget(block.title(Line::from(title)), area);

    for (row, i) in (start..end).enumerate() {
        let row_area = Rect {
            y: inner.y + row as u16,
            height: 1,
            ..inner
        };
        if row_area.y >= inner.bottom() {
            break;
        }
        draw_gpu_compact_row(frame, app, &app.gpus[i], i, row_area);
    }
}

/// Rows a GPU needs in the full overview layout.
fn gpu_full_height(gpu: &plows_exporter::collector::GpuSnapshot) -> u16 {
    if gpu.vendor == "apple" {
        6
    } else {
        3
    }
}

fn vendor_color(vendor: &str) -> Color {
    match vendor {
        "nvidia" => GREEN,
        "amd" => RED,
        "intel" => BLUE,
        "apple" => MAGENTA,
        "google" => YELLOW,
        "aws" => ORANGE,
        _ => GRAY,
    }
}

/// What a device is called: TPUs and Neuron devices are not GPUs.
fn device_kind(vendor: &str) -> &'static str {
    match vendor {
        "google" => "TPU",
        "aws" => "NPU",
        _ => "GPU",
    }
}

/// Device memory label: TPUs and Neuron devices carry HBM.
fn memory_kind(vendor: &str) -> &'static str {
    match vendor {
        "google" | "aws" => "HBM",
        _ => "MEM",
    }
}

/// `hbm` for devices that carry HBM ([`memory_kind`]), else `other`.
fn hbm_or(vendor: &str, hbm: &'static str, other: &'static str) -> &'static str {
    if memory_kind(vendor) == "HBM" {
        hbm
    } else {
        other
    }
}

/// Power as a percentage of the board's maximum, for devices that publish no
/// watts (Neuron).
fn power_percent_label(gpu: &plows_exporter::collector::GpuSnapshot) -> Option<String> {
    gpu.power_percent.map(|p| format!("{p:.0}%"))
}

/// Utilization for a bar (0 when unknown) and its label (`N/A` when unknown,
/// never a fabricated 0%).
fn util_value(gpu: &plows_exporter::collector::GpuSnapshot) -> (f64, String) {
    match gpu.gpu_utilization_percent {
        Some(v) => {
            let v = v.max(0) as f64;
            (v, format!("{v:>5.1}%"))
        }
        None => (0.0, format!("{:>6}", "N/A")),
    }
}

/// Memory fill for a bar and its `used/total` label. A known total with
/// unknown use reads `N/A/32.0G`.
fn memory_value(gpu: &plows_exporter::collector::GpuSnapshot) -> (f64, String) {
    match (gpu.memory_used_bytes, gpu.memory_total_bytes) {
        (Some(used), Some(total)) if total > 0 => (
            (used as f64 / total as f64) * 100.0,
            format!("{}/{}", fmt_bytes(used), fmt_bytes(total)),
        ),
        (None, Some(total)) if total > 0 => (0.0, format!("N/A/{}", fmt_bytes(total))),
        _ => (0.0, "N/A".to_string()),
    }
}

/// Status after the name: the backend's notice, or that values are live. TPU
/// rows always show it, as TPUs publish no temperature, power, fan or clocks;
/// other devices show it when there is a notice.
fn status_span(gpu: &plows_exporter::collector::GpuSnapshot, width: usize) -> Span<'static> {
    match &gpu.notice {
        Some(notice) => Span::styled(
            truncate_str(&format!("⚠ {notice}"), width),
            Style::default().fg(YELLOW),
        ),
        None => Span::styled(
            truncate_str("live (libtpu)", width),
            Style::default().fg(GREEN),
        ),
    }
}

/// A device's one-word telemetry state and its colour: green when live,
/// gray when idle, yellow when values are missing for another reason.
fn state_word(gpu: &plows_exporter::collector::GpuSnapshot) -> (&'static str, Color) {
    match gpu.state {
        Some("live") => ("live", GREEN),
        Some(w @ ("idle" | "unused")) => (w, GRAY),
        Some(w) => (w, YELLOW),
        None if gpu.notice.is_some() => ("⚠", YELLOW),
        None => ("live", GREEN),
    }
}

/// Draw a single-line GPU row: index, vendor, util bar, memory bar, temp, power.
fn draw_gpu_compact_row(
    frame: &mut Frame,
    app: &App,
    gpu: &plows_exporter::collector::GpuSnapshot,
    idx: usize,
    area: Rect,
) {
    let selected = idx == app.selected_gpu;
    let kind = device_kind(gpu.vendor);
    let prefix = format!("{}{kind} {idx:<2} ", if selected { "▶" } else { " " });
    let vendor_tag = format!("[{}] ", gpu.vendor.to_uppercase());

    let (util, util_text) = util_value(gpu);
    let (mem_pct, mem_text) = memory_value(gpu);

    let (temp_value, temp_fg) = temp_label(gpu.temperature_celsius);
    let power_label = gpu
        .power_usage_mw
        .map(|mw| format!("{}W", mw / 1000))
        .or_else(|| power_percent_label(gpu))
        .unwrap_or_else(|| "N/A".to_string());
    // TPUs publish no temperature or power: one state column instead.
    let tail: Vec<Span> = if kind == "TPU" {
        let (word, color) = state_word(gpu);
        vec![Span::styled(
            format!(" {word:>6}"),
            Style::default().fg(color),
        )]
    } else {
        let mut tail = vec![
            Span::styled(format!(" {temp_value:>5}"), Style::default().fg(temp_fg)),
            Span::styled(format!(" {power_label:>5}"), Style::default().fg(YELLOW)),
        ];
        // Say in a word why a value is missing; the full row has the reason.
        if gpu.notice.is_some() {
            let (word, color) = state_word(gpu);
            tail.push(Span::styled(
                format!(" {word:>7}"),
                Style::default().fg(color),
            ));
        }
        tail
    };
    let tail_width: usize = tail.iter().map(|s| s.content.chars().count()).sum();

    // Split what's left between the two bars: `XXX[bar text] ` and `XXX[bar text]`.
    let fixed = prefix.chars().count() + vendor_tag.len() + tail_width;
    let half = (area.width as usize).saturating_sub(fixed) / 2;
    let util_bar = half.saturating_sub(6 + util_text.len());
    let mem_bar = half.saturating_sub(5 + mem_text.len());
    let (util_filled, util_empty) = htop_bar(util_bar, util);
    let (mem_filled, mem_empty) = htop_bar(mem_bar, mem_pct);

    let line = Line::from(
        vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(if selected { CYAN } else { WHITE })
                    .bold(),
            ),
            Span::styled(vendor_tag, Style::default().fg(vendor_color(gpu.vendor))),
            Span::styled(kind, Style::default().fg(GREEN)),
            Span::styled("[", Style::default().fg(DARK_GRAY)),
            Span::styled(util_filled, Style::default().fg(pct_color(util))),
            Span::styled(util_empty, Style::default().fg(DARK_GRAY)),
            Span::styled(util_text, Style::default().fg(pct_color(util))),
            Span::styled("] ", Style::default().fg(DARK_GRAY)),
            Span::styled(memory_kind(gpu.vendor), Style::default().fg(BLUE)),
            Span::styled("[", Style::default().fg(DARK_GRAY)),
            Span::styled(mem_filled, Style::default().fg(pct_color(mem_pct))),
            Span::styled(mem_empty, Style::default().fg(DARK_GRAY)),
            Span::styled(mem_text, Style::default().fg(WHITE)),
            Span::styled("]", Style::default().fg(DARK_GRAY)),
        ]
        .into_iter()
        .chain(tail)
        .collect::<Vec<_>>(),
    );
    frame.render_widget(Paragraph::new(line), area);
}

/// Draw a single GPU row in overview (3 lines: name, util bar, mem bar).
fn draw_gpu_row(
    frame: &mut Frame,
    app: &App,
    gpu: &plows_exporter::collector::GpuSnapshot,
    idx: usize,
    area: Rect,
) {
    if gpu.vendor == "apple" {
        draw_apple_row(frame, gpu, area);
        return;
    }
    if area.height < 3 || area.width < 20 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Name + stats
            Constraint::Length(1), // GPU util bar
            Constraint::Length(1), // MEM bar
        ])
        .split(area);

    let (temp_text, temp_fg) = temp_label(gpu.temperature_celsius);
    // SoC and integrated GPUs report a draw but no limit: show the draw alone.
    let power_text = match (gpu.power_usage_mw, gpu.power_limit_mw) {
        (Some(usage), Some(limit)) => format!("{}/{}W", usage / 1000, limit / 1000),
        (Some(usage), None) => format!("{}W", usage / 1000),
        (None, Some(limit)) => format!("N/A/{}W", limit / 1000),
        (None, None) => {
            power_percent_label(gpu).map_or_else(|| "Pwr:N/A".to_string(), |p| format!("Pwr:{p}"))
        }
    };
    let fan = gpu.fan_speed;
    let selected_marker = if idx == app.selected_gpu { "▶" } else { " " };
    let vendor_tag = format!("[{}]", gpu.vendor.to_uppercase());
    let kind = device_kind(gpu.vendor);

    // Row 1: name + key stats
    let mut name_spans = vec![
        Span::styled(
            format!("{selected_marker}{kind} {idx}"),
            Style::default()
                .fg(if idx == app.selected_gpu { CYAN } else { WHITE })
                .bold(),
        ),
        Span::styled(" ", Style::default()),
        Span::styled(vendor_tag, Style::default().fg(vendor_color(gpu.vendor))),
        Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
    ];
    let name_line = if kind == "TPU" {
        let used: usize = name_spans.iter().map(|s| s.content.chars().count()).sum();
        let room = (area.width as usize).saturating_sub(used);
        // The status matters more than the model name: keep the name short
        // enough to leave the status at least half the line.
        let brand = truncate_str(&gpu.brand, room.saturating_sub(3).min(room / 2).max(8));
        let status_room = room.saturating_sub(brand.chars().count() + 3);
        name_spans.push(Span::styled(brand, Style::default().fg(WHITE)));
        name_spans.push(Span::styled(" │ ", Style::default().fg(DARK_GRAY)));
        name_spans.push(status_span(gpu, status_room));
        Line::from(name_spans)
    } else {
        name_spans.extend([
            Span::styled(truncate_str(&gpu.brand, 24), Style::default().fg(WHITE)),
            Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
            Span::styled(temp_text, Style::default().fg(temp_fg)),
            Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
            Span::styled(power_text, Style::default().fg(YELLOW)),
            Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
        ]);
        if gpu.notice.is_some() {
            // Why a value is missing matters more than the fan and clocks.
            let used: usize = name_spans.iter().map(|s| s.content.chars().count()).sum();
            let room = (area.width as usize).saturating_sub(used);
            name_spans.push(status_span(gpu, room));
            frame.render_widget(Paragraph::new(Line::from(name_spans)), rows[0]);
            draw_gpu_bars(frame, gpu, rows[1], rows[2]);
            return;
        }
        name_spans.extend([
            match fan {
                Some(f) if gpu.vendor == "amd" => {
                    Span::styled(format!("Fan:{f}rpm"), Style::default().fg(CYAN))
                }
                Some(f) => Span::styled(format!("Fan:{f}%"), Style::default().fg(CYAN)),
                None => Span::styled("Fan:N/A", Style::default().fg(DARK_GRAY)),
            },
            Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
            Span::styled(
                format!(
                    "{}/{}",
                    mhz_label(gpu.clock_core_mhz, ""),
                    mhz_label(gpu.clock_memory_mhz, "")
                ),
                Style::default().fg(DARK_GRAY),
            ),
        ]);
        Line::from(name_spans)
    };
    frame.render_widget(Paragraph::new(name_line), rows[0]);
    draw_gpu_bars(frame, gpu, rows[1], rows[2]);
}

/// The utilization and memory bars of a full overview row.
fn draw_gpu_bars(
    frame: &mut Frame,
    gpu: &plows_exporter::collector::GpuSnapshot,
    util_area: Rect,
    mem_area: Rect,
) {
    let kind = device_kind(gpu.vendor);
    let (gpu_util, util_text) = util_value(gpu);
    // ` XXX[` + bar + text + `]`, as the memory bar below.
    let bar_width = (util_area.width as usize).saturating_sub(6 + util_text.len());
    let (filled, empty) = htop_bar(bar_width, gpu_util);
    let util_line = Line::from(vec![
        Span::styled(format!(" {kind}"), Style::default().fg(GREEN)),
        Span::styled("[", Style::default().fg(DARK_GRAY)),
        Span::styled(filled, Style::default().fg(pct_color(gpu_util))),
        Span::styled(empty, Style::default().fg(DARK_GRAY)),
        Span::styled(util_text, Style::default().fg(pct_color(gpu_util))),
        Span::styled("]", Style::default().fg(DARK_GRAY)),
    ]);
    frame.render_widget(Paragraph::new(util_line), util_area);

    let (mem_pct, mem_text) = memory_value(gpu);
    let mem_bar_width = (mem_area.width as usize).saturating_sub(6 + mem_text.len());
    let (filled, empty) = htop_bar(mem_bar_width, mem_pct);
    let mem_line = Line::from(vec![
        Span::styled(
            format!(" {}", memory_kind(gpu.vendor)),
            Style::default().fg(BLUE),
        ),
        Span::styled("[", Style::default().fg(DARK_GRAY)),
        Span::styled(filled, Style::default().fg(pct_color(mem_pct))),
        Span::styled(empty, Style::default().fg(DARK_GRAY)),
        Span::styled(mem_text, Style::default().fg(WHITE)),
        Span::styled("]", Style::default().fg(DARK_GRAY)),
    ]);
    frame.render_widget(Paragraph::new(mem_line), mem_area);
}

// ─── History Sparklines Section ─────────────────────────────────────────────

fn draw_history_section(frame: &mut Frame, app: &App, area: Rect) {
    let has_device = app.selected_gpu < app.gpu_util_history.len();
    let constraints: &[Constraint] = if has_device {
        &[
            Constraint::Percentage(33),
            Constraint::Percentage(34),
            Constraint::Percentage(33),
        ]
    } else {
        &[Constraint::Percentage(50), Constraint::Percentage(50)]
    };
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);
    let net_area = chunks[chunks.len() - 1];

    // CPU history sparkline
    {
        let data: Vec<u64> = app.cpu_history.iter().map(|v| *v as u64).collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(
                        format!(" CPU {:.1}% ", app.system.cpu_usage_percent),
                        Style::default().fg(GREEN),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(GREEN));
        frame.render_widget(sparkline, chunks[0]);
    }

    // GPU util history (selected GPU)
    if app.selected_gpu < app.gpu_util_history.len() {
        let data: Vec<u64> = app.gpu_util_history[app.selected_gpu]
            .iter()
            .map(|v| *v as u64)
            .collect();
        let selected = app.gpus.get(app.selected_gpu);
        let kind = selected.map_or("GPU", |g| device_kind(g.vendor));
        let value = selected
            .and_then(|g| g.gpu_utilization_percent)
            .map_or_else(|| "N/A".to_string(), |u| format!("{u}%"));
        let what = if kind == "TPU" { "duty" } else { "util" };
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(
                        format!(" {kind}{} {what} {value} ", app.selected_gpu),
                        Style::default().fg(MAGENTA),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(MAGENTA));
        frame.render_widget(sparkline, chunks[1]);
    }

    // Network sparkline
    {
        let data: Vec<u64> = app.net_rx_history.iter().map(|v| *v as u64).collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(
                        format!(
                            " Net ▼{} ▲{} ",
                            fmt_rate(app.net_rx_rate),
                            fmt_rate(app.net_tx_rate)
                        ),
                        Style::default().fg(CYAN),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .style(Style::default().fg(CYAN));
        frame.render_widget(sparkline, net_area);
    }
}

/// The range of tabs, by their `widths`, that fits in `room` columns and
/// contains `selected`: as many as fit, centred on the selection.
fn tab_window(widths: &[usize], room: usize, selected: usize) -> (usize, usize) {
    let n = widths.len();
    if n == 0 {
        return (0, 0);
    }
    let selected = selected.min(n - 1);
    let (mut start, mut end) = (selected, selected + 1);
    let mut used = widths[selected];
    loop {
        let grew_right = end < n && used + widths[end] <= room;
        if grew_right {
            used += widths[end];
            end += 1;
        }
        let grew_left = start > 0 && used + widths[start - 1] <= room;
        if grew_left {
            start -= 1;
            used += widths[start];
        }
        if !grew_right && !grew_left {
            return (start, end);
        }
    }
}

// ─── Device Detail Tab ──────────────────────────────────────────────────────

fn apple_engine_line(name: &str, engine: &plows_gpu::EngineMetrics, width: usize) -> Line<'static> {
    let value = |v: Option<f32>, unit: &str| {
        v.map(|v| format!("{v:.1}{unit}"))
            .unwrap_or_else(|| "N/A".into())
    };
    let (filled, empty) = htop_bar(
        width.saturating_sub(58),
        engine.utilization.unwrap_or(0.0) as f64,
    );
    Line::from(vec![
        Span::styled(format!(" {name:>3} ["), Style::default().fg(CYAN)),
        Span::styled(filled, Style::default().fg(GREEN)),
        Span::raw(empty),
        Span::raw(format!(
            "] {:>6}  {:>7}  {:>9}  {}",
            value(engine.utilization, "%"),
            value(engine.power_watts, "W"),
            engine
                .clock_mhz
                .map(|f| format!("{f}MHz"))
                .unwrap_or_else(|| "N/A".into()),
            value(engine.temperature_celsius, "°C")
        )),
    ])
}

fn draw_apple_row(frame: &mut Frame, gpu: &plows_exporter::collector::GpuSnapshot, area: Rect) {
    let soc = gpu.soc.clone().unwrap_or_default();
    let engine = plows_gpu::EngineMetrics {
        utilization: gpu.gpu_utilization_percent.map(|v| v as f32),
        power_watts: gpu.power_usage_mw.map(|v| v as f32 / 1000.0),
        clock_mhz: gpu.clock_core_mhz,
        temperature_celsius: gpu.temperature_celsius.map(|v| v as f32),
        ..Default::default()
    };
    let memory = |v: Option<u64>| v.map(fmt_bytes_long).unwrap_or_else(|| "N/A".into());
    let power = |v: Option<f32>| {
        v.map(|v| format!("{v:.2}W"))
            .unwrap_or_else(|| "N/A".into())
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!(" {} [APPLE] · CPU / GPU / Neural Engine", gpu.brand),
                Style::default().fg(MAGENTA).bold(),
            )),
            apple_engine_line("CPU", &soc.cpu, area.width as usize),
            apple_engine_line("GPU", &engine, area.width as usize),
            apple_engine_line("ANE", &soc.npu, area.width as usize),
            Line::from(format!(
                " Unified RAM: {} / {} (shared, not VRAM)",
                memory(soc.memory_used_bytes),
                memory(soc.memory_total_bytes)
            )),
            Line::from(format!(
                " Compute: {} · System: {} · unavailable counters = N/A",
                power(soc.compute_power_watts),
                power(soc.system_power_watts)
            )),
        ]),
        area,
    );
}

fn draw_gpu_detail(frame: &mut Frame, app: &App, area: Rect) {
    if app.gpus.is_empty() {
        let msg = Paragraph::new("No GPU, TPU or Neuron device detected")
            .style(Style::default().fg(RED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Device Detail "),
            );
        frame.render_widget(msg, area);
        return;
    }

    let gpu = &app.gpus[app.selected_gpu];

    if gpu.vendor == "apple" {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(6)])
            .split(area);
        draw_gpu_selector(frame, app, chunks[0]);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Apple Silicon · shared SoC · read-only ");
        let inner = block.inner(chunks[1]);
        frame.render_widget(block, chunks[1]);
        draw_apple_row(frame, gpu, inner);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // GPU selector tabs
            Constraint::Length(5), // Key metrics
            Constraint::Length(3), // Gauges
            Constraint::Length(3), // Gauges
            Constraint::Min(5),    // Sparklines
        ])
        .split(area);

    // GPU selector
    draw_gpu_selector(frame, app, chunks[0]);

    // Key metrics panel
    draw_gpu_metrics(frame, gpu, chunks[1]);

    // Utilization gauge (duty cycle for TPUs)
    let tpu = device_kind(gpu.vendor) == "TPU";
    let gpu_util = gpu.gpu_utilization_percent.map(|v| v.max(0) as u16);
    let gpu_gauge = Gauge::default()
        .block(
            Block::default()
                .title(Span::styled(
                    if tpu {
                        " TPU Duty Cycle ".to_string()
                    } else {
                        format!(" {} Utilization ", device_kind(gpu.vendor))
                    },
                    Style::default().fg(GREEN),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(DARK_GRAY)),
        )
        .gauge_style(
            Style::default()
                .fg(pct_color(gpu_util.unwrap_or(0) as f64))
                .add_modifier(Modifier::BOLD),
        )
        .percent(gpu_util.unwrap_or(0).min(100))
        .label(gpu_util.map_or_else(|| "N/A".to_string(), |u| format!("{u}%")));
    frame.render_widget(gpu_gauge, chunks[2]);

    // Memory gauge
    let (mem_pct, mem_label) = match (gpu.memory_used_bytes, gpu.memory_total_bytes) {
        (Some(used), Some(total)) if total > 0 => {
            let pct = ((used as f64 / total as f64) * 100.0) as u16;
            (
                pct,
                format!(
                    "{} / {} ({:.0}%)",
                    fmt_bytes_long(used),
                    fmt_bytes_long(total),
                    pct
                ),
            )
        }
        (None, Some(total)) if total > 0 => (0, format!("N/A / {}", fmt_bytes_long(total))),
        _ => (0, "N/A".to_string()),
    };
    let mem_gauge = Gauge::default()
        .block(
            Block::default()
                .title(Span::styled(
                    hbm_or(gpu.vendor, " HBM ", " VRAM "),
                    Style::default().fg(BLUE),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(DARK_GRAY)),
        )
        .gauge_style(
            Style::default()
                .fg(pct_color(mem_pct as f64))
                .add_modifier(Modifier::BOLD),
        )
        .percent(mem_pct.min(100))
        .label(mem_label);
    frame.render_widget(mem_gauge, chunks[3]);

    // Detail sparklines (4 charts)
    draw_detail_sparklines(frame, app, chunks[4]);
}

fn draw_gpu_selector(frame: &mut Frame, app: &App, area: Rect) {
    let titles: Vec<String> = app
        .gpus
        .iter()
        .enumerate()
        .map(|(i, g)| {
            if device_kind(g.vendor) == "TPU" {
                return format!(" TPU{i} {} ", state_word(g).0);
            }
            let (temp, _) = temp_label(g.temperature_celsius);
            format!(" {}{i} [{}] {temp} ", device_kind(g.vendor), g.vendor)
        })
        .collect();
    // Tabs do not scroll: show the window of titles that fits around the
    // selection, and say how many are hidden on each side.
    let widths: Vec<usize> = titles.iter().map(|t| t.chars().count() + 1).collect();
    // Borders, and room for both hidden-count markers ("‹12" + divider).
    let room = (area.width as usize).saturating_sub(2 + 2 * 4);
    let (start, end) = tab_window(&widths, room, app.selected_gpu);
    let mut shown: Vec<Line> = titles[start..end]
        .iter()
        .map(|t| Line::from(t.clone()))
        .collect();
    if start > 0 {
        shown.insert(0, Line::from(format!("‹{start}")));
    }
    if end < titles.len() {
        shown.push(Line::from(format!("{}›", titles.len() - end)));
    }
    let selected = app.selected_gpu - start + usize::from(start > 0);

    let tabs = Tabs::new(shown)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(DARK_GRAY))
                .title(Span::styled(
                    " Select device [←/→] ",
                    Style::default().fg(CYAN),
                )),
        )
        .select(selected)
        .style(Style::default().fg(GRAY))
        .highlight_style(Style::default().fg(CYAN).bold())
        // Titles carry their own spaces; no extra padding keeps each tab
        // exactly its title plus the divider, as `tab_window` counts it.
        .padding("", "")
        .divider(symbols::DOT);

    frame.render_widget(tabs, area);
}

fn draw_gpu_metrics(frame: &mut Frame, gpu: &plows_exporter::collector::GpuSnapshot, area: Rect) {
    let (temp_text, temp_fg) = temp_label(gpu.temperature_celsius);
    let watts = |mw: u64| mw as f64 / 1000.0;
    let power_text = match (gpu.power_usage_mw, gpu.power_limit_mw) {
        (Some(usage), Some(limit)) => format!("{:.0}/{:.0} W", watts(usage), watts(limit)),
        (Some(usage), None) => format!("{:.0} W", watts(usage)),
        (None, Some(limit)) => format!("N/A/{:.0} W", watts(limit)),
        (None, None) => power_percent_label(gpu)
            .map_or_else(|| "N/A".to_string(), |p| format!("{p} of maximum")),
    };
    let fan = gpu.fan_speed;
    let name = Line::from(vec![
        Span::styled(" Name: ", Style::default().fg(DARK_GRAY)),
        Span::styled(&gpu.brand, Style::default().fg(WHITE).bold()),
        Span::styled("    UUID: ", Style::default().fg(DARK_GRAY)),
        Span::styled(truncate_str(&gpu.uuid, 36), Style::default().fg(DARK_GRAY)),
    ]);
    let kind = device_kind(gpu.vendor);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DARK_GRAY))
        .title(Span::styled(
            format!(" {kind} {} [{}] ", gpu.index, gpu.vendor),
            Style::default().fg(MAGENTA).bold(),
        ));

    if kind == "TPU" {
        let lines = vec![
            name,
            Line::from(vec![
                Span::styled(" Status: ", Style::default().fg(DARK_GRAY)),
                status_span(gpu, usize::MAX),
            ]),
            Line::from(Span::styled(
                " Temperature, power, fan and clocks are not published for TPUs",
                Style::default().fg(DARK_GRAY),
            )),
        ];
        // The status is the point of this panel: wrap it rather than cut it.
        let para = Paragraph::new(lines)
            .block(block)
            .wrap(ratatui::widgets::Wrap { trim: false });
        frame.render_widget(para, area);
        return;
    }

    let lines = vec![
        name,
        Line::from(vec![
            Span::styled(" Temp: ", Style::default().fg(DARK_GRAY)),
            Span::styled(temp_text, Style::default().fg(temp_fg).bold()),
            Span::styled("    Power: ", Style::default().fg(DARK_GRAY)),
            Span::styled(power_text, Style::default().fg(YELLOW).bold()),
            Span::styled("    Fan: ", Style::default().fg(DARK_GRAY)),
            match fan {
                Some(f) => Span::styled(format!("{f}%"), Style::default().fg(CYAN).bold()),
                None => Span::styled("N/A", Style::default().fg(DARK_GRAY)),
            },
        ]),
        // The panel has three lines: a reason for a missing value takes the
        // place of the clocks.
        if gpu.notice.is_some() {
            Line::from(vec![
                Span::styled(" Status: ", Style::default().fg(DARK_GRAY)),
                status_span(gpu, (area.width as usize).saturating_sub(11)),
            ])
        } else {
            Line::from(vec![
                Span::styled(" Clocks: ", Style::default().fg(DARK_GRAY)),
                clock_span(gpu.clock_core_mhz),
                Span::styled(" core  ", Style::default().fg(DARK_GRAY)),
                clock_span(gpu.clock_memory_mhz),
                Span::styled(" mem", Style::default().fg(DARK_GRAY)),
            ])
        },
    ];

    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, area);
}

fn draw_detail_sparklines(frame: &mut Frame, app: &App, area: Rect) {
    let idx = app.selected_gpu;
    // TPUs publish no temperature or power: their two charts would stay empty.
    let vendor = app.gpus.get(idx).map_or("", |g| g.vendor);
    let tpu = device_kind(vendor) == "TPU";
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(if tpu {
            vec![Constraint::Percentage(50), Constraint::Percentage(50)]
        } else {
            vec![Constraint::Percentage(25); 4]
        })
        .split(area);

    // GPU Util
    if idx < app.gpu_util_history.len() {
        let data: Vec<u64> = app.gpu_util_history[idx]
            .iter()
            .map(|v| *v as u64)
            .collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(
                        if tpu { " Duty% " } else { " Util% " },
                        Style::default().fg(GREEN),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(GREEN));
        frame.render_widget(sparkline, chunks[0]);
    }

    // VRAM Util
    if idx < app.mem_util_history.len() {
        let data: Vec<u64> = app.mem_util_history[idx]
            .iter()
            .map(|v| *v as u64)
            .collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(
                        hbm_or(vendor, " HBM% ", " VRAM% "),
                        Style::default().fg(BLUE),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(BLUE));
        frame.render_widget(sparkline, chunks[1]);
    }

    // Temperature
    if !tpu && idx < app.gpu_temp_history.len() {
        let data: Vec<u64> = app.gpu_temp_history[idx]
            .iter()
            .map(|v| *v as u64)
            .collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(" Temp°C ", Style::default().fg(RED)))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(RED));
        frame.render_widget(sparkline, chunks[2]);
    }

    // Power
    if !tpu && idx < app.gpu_power_history.len() {
        let data: Vec<u64> = app.gpu_power_history[idx]
            .iter()
            .map(|v| *v as u64)
            .collect();
        let sparkline = Sparkline::default()
            .block(
                Block::default()
                    .title(Span::styled(" Power% ", Style::default().fg(YELLOW)))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(DARK_GRAY)),
            )
            .data(&data)
            .max(100)
            .style(Style::default().fg(YELLOW));
        frame.render_widget(sparkline, chunks[3]);
    }
}

// ─── Processes Tab ──────────────────────────────────────────────────────────

fn draw_processes(frame: &mut Frame, app: &App, area: Rect) {
    draw_process_table(frame, app, area, app.scroll_offset as usize);
}

/// Process list scrolled by `scroll` rows: the Processes tab's own scroll,
/// or 0 for the overview's panel, which keeps accelerator users on top.
fn draw_process_table(frame: &mut Frame, app: &App, area: Rect, scroll: usize) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DARK_GRAY))
        .title(Span::styled(
            format!(" Processes ({}) ", app.processes.len()),
            Style::default().fg(GREEN).bold(),
        ));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height < 2 {
        return;
    }

    let dev_lists: Vec<String> = app
        .processes
        .iter()
        .map(|p| {
            if p.devices.is_empty() {
                "—".to_string()
            } else {
                id_ranges(&p.devices)
            }
        })
        .collect();
    let dev_w = dev_lists
        .iter()
        .map(|d| d.chars().count() + 1)
        .max()
        .unwrap_or(4)
        .clamp(4, 16);
    // PID, DEV, TYPE, CPU%, MEM, DEV MEM; the command takes the rest.
    let command_w = (inner.width as usize)
        .saturating_sub(7 + dev_w + 5 + 7 + 8 + 9)
        .max(8);

    // Header line
    let header = Line::from(vec![
        Span::styled(format!("{:<7}", "PID"), Style::default().fg(CYAN).bold()),
        Span::styled(
            format!("{:<dev_w$}", "DEV"),
            Style::default().fg(MAGENTA).bold(),
        ),
        Span::styled(format!("{:<5}", "TYPE"), Style::default().fg(YELLOW).bold()),
        Span::styled(format!("{:<7}", "CPU%"), Style::default().fg(GREEN).bold()),
        Span::styled(format!("{:<8}", "MEM"), Style::default().fg(BLUE).bold()),
        Span::styled(
            format!("{:<9}", "DEV MEM"),
            Style::default().fg(MAGENTA).bold(),
        ),
        Span::styled("COMMAND", Style::default().fg(WHITE).bold()),
    ]);

    let available_rows = (inner.height as usize).saturating_sub(1); // -1 for header
    let max_scroll = app.processes.len().saturating_sub(available_rows);
    let effective_scroll = scroll.min(max_scroll);

    let mut lines: Vec<Line> = vec![header];

    for (proc, devs) in app
        .processes
        .iter()
        .zip(&dev_lists)
        .skip(effective_scroll)
        .take(available_rows)
    {
        let on_device = !proc.devices.is_empty();
        let gpu_str = format!("{:<dev_w$}", truncate_str(devs, dev_w - 1));
        let gpu_mem_str = if proc.gpu_mem_bytes > 0 {
            fmt_bytes(proc.gpu_mem_bytes)
        } else {
            "—".to_string()
        };

        let type_color = match proc.proc_type.as_str() {
            "C" => GREEN,
            "G" => BLUE,
            "C+G" => MAGENTA,
            _ => GRAY,
        };

        let cpu_color = pct_color(proc.cpu_percent as f64);

        let line = Line::from(vec![
            Span::styled(format!("{:<7}", proc.pid), Style::default().fg(WHITE)),
            Span::styled(
                gpu_str,
                Style::default().fg(if on_device { MAGENTA } else { DARK_GRAY }),
            ),
            Span::styled(
                format!("{:<5}", proc.proc_type),
                Style::default().fg(type_color),
            ),
            Span::styled(
                format!("{:<7.1}", proc.cpu_percent),
                Style::default().fg(cpu_color),
            ),
            Span::styled(
                format!("{:<8}", fmt_bytes(proc.mem_bytes)),
                Style::default().fg(BLUE),
            ),
            Span::styled(format!("{:<9}", gpu_mem_str), Style::default().fg(MAGENTA)),
            Span::styled(
                truncate_str(&proc.name, command_w),
                Style::default().fg(if on_device { WHITE } else { GRAY }),
            ),
        ]);
        lines.push(line);
    }

    let para = Paragraph::new(lines);
    frame.render_widget(para, inner);
}

// ─── Footer ─────────────────────────────────────────────────────────────────

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let key = |k: &'static str, color: Color, what: &'static str| {
        [
            Span::styled(k, Style::default().fg(color).bold()),
            Span::styled(format!(" {what}"), Style::default().fg(GRAY)),
            Span::styled(" │ ", Style::default().fg(DARK_GRAY)),
        ]
    };
    let mut keys = vec![Span::raw(" ")];
    keys.extend(key("q", RED, "Quit"));
    keys.extend(key("1-3/Tab", CYAN, "View"));
    keys.extend(key("←/→", GREEN, "Device"));
    if app.current_tab == ViewTab::Overview {
        keys.extend(key("c/g", BLUE, "Focus"));
        keys.extend(key("e", BLUE, "CPU cores"));
    }
    keys.extend(key("?", MAGENTA, "Help"));
    keys.pop(); // trailing separator

    let version = format!("Plow SMI v{} ", env!("CARGO_PKG_VERSION"));
    let keys_width: usize = keys.iter().map(|s| s.content.chars().count()).sum();
    // The key hints win; the version shows only where there is room.
    let version_width = if keys_width + version.chars().count() + 2 <= area.width as usize {
        version.chars().count() as u16
    } else {
        0
    };
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(version_width)])
        .split(area);
    let bg = Style::default().bg(Color::Rgb(30, 30, 46));
    frame.render_widget(Paragraph::new(Line::from(keys)).style(bg), cols[0]);
    frame.render_widget(
        Paragraph::new(Span::styled(version, Style::default().fg(DARK_GRAY))).style(bg),
        cols[1],
    );
}

// ─── Help Overlay ───────────────────────────────────────────────────────────

fn draw_help_overlay(frame: &mut Frame, area: Rect) {
    let popup_width = 50u16.min(area.width.saturating_sub(4));
    let popup_height = 18u16.min(area.height.saturating_sub(4));
    let popup_area = centered_rect(popup_width, popup_height, area);

    frame.render_widget(Clear, popup_area);

    let help_text = vec![
        Line::from(""),
        Line::from(vec![Span::styled(
            "  Keybindings",
            Style::default().fg(CYAN).bold(),
        )]),
        Line::from(""),
        Line::from(vec![
            Span::styled("  q / Esc     ", Style::default().fg(RED).bold()),
            Span::styled("Quit application", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  Tab / 1-3   ", Style::default().fg(CYAN).bold()),
            Span::styled(
                "Overview / Device detail / Processes",
                Style::default().fg(WHITE),
            ),
        ]),
        Line::from(vec![
            Span::styled("  ← / → / h/l ", Style::default().fg(GREEN).bold()),
            Span::styled("Select GPU / TPU", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  r           ", Style::default().fg(YELLOW).bold()),
            Span::styled("Force refresh", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  ?           ", Style::default().fg(MAGENTA).bold()),
            Span::styled("Toggle this help", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  ↑ / ↓ / j/k ", Style::default().fg(BLUE).bold()),
            Span::styled("Scroll focused panel", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  c / g       ", Style::default().fg(BLUE).bold()),
            Span::styled("Focus CPU / device panel", Style::default().fg(WHITE)),
        ]),
        Line::from(vec![
            Span::styled("  e           ", Style::default().fg(BLUE).bold()),
            Span::styled("Expand / compact CPU cores", Style::default().fg(WHITE)),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  Press any key to close",
            Style::default().fg(DARK_GRAY),
        )]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CYAN))
        .title(Span::styled(" Help ", Style::default().fg(CYAN).bold()))
        .style(Style::default().bg(Color::Rgb(30, 30, 46)));

    let para = Paragraph::new(help_text).block(block);
    frame.render_widget(para, popup_area);
}

// ─── Utilities ──────────────────────────────────────────────────────────────

/// Create a centered rectangle.
/// `[0, 1, 2, 5]` → `0-2,5`.
fn id_ranges(ids: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < ids.len() {
        let start = ids[i];
        while i + 1 < ids.len() && ids[i + 1] == ids[i] + 1 {
            i += 1;
        }
        out.push(if ids[i] == start {
            start.to_string()
        } else {
            format!("{start}-{}", ids[i])
        });
        i += 1;
    }
    out.join(",")
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

/// Truncate a string to max len with ellipsis.
fn truncate_str(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_owned()
    } else if max_len == 0 {
        String::new()
    } else {
        s.chars()
            .take(max_len - 1)
            .chain(std::iter::once('…'))
            .collect()
    }
}

#[cfg(test)]
mod unicode_tests {
    #[test]
    fn truncate_unicode_without_splitting_utf8() {
        assert_eq!(super::truncate_str("日本語プロセス", 3), "日本…");
        assert_eq!(super::truncate_str("éclair", 0), "");
        assert_eq!(super::truncate_str("éclair", 1), "…");
    }
}

#[cfg(test)]
mod apple_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    #[test]
    fn apple_rows_show_unavailable_counters_and_shared_memory() {
        let gpu = plows_exporter::collector::GpuSnapshot::new(
            0,
            "apple",
            "test".into(),
            "Apple test".into(),
            "soc".into(),
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 8)).unwrap();
        terminal
            .draw(|frame| draw_apple_row(frame, &gpu, frame.area()))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("ANE") && text.contains("N/A"));
        assert!(text.contains("shared, not VRAM"));
    }

    fn render_gpu_metrics(gpu: &plows_exporter::collector::GpuSnapshot) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
        terminal
            .draw(|frame| draw_gpu_metrics(frame, gpu, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        buffer.content.iter().map(|c| c.symbol()).collect()
    }

    fn gb10() -> plows_exporter::collector::GpuSnapshot {
        plows_exporter::collector::GpuSnapshot::new(
            0,
            "nvidia",
            "host".into(),
            "NVIDIA GB10".into(),
            "uuid-gb10".into(),
        )
    }

    #[test]
    fn gpu_metrics_shows_draw_alone_when_no_power_limit_is_reported() {
        let mut gpu = gb10();
        gpu.power_usage_mw = Some(4_200);
        gpu.clock_core_mhz = Some(208);
        let text = render_gpu_metrics(&gpu);
        assert!(text.contains("Power: 4 W "), "{text}");
        assert!(
            !text.contains("4/0 W") && !text.contains("W / N/A"),
            "{text}"
        );
        // Unified-memory SoCs report no memory clock.
        assert!(text.contains("208 MHz core  N/A mem"), "{text}");
    }

    #[test]
    fn gpu_metrics_marks_missing_power_and_keeps_reported_limits() {
        let text = render_gpu_metrics(&gb10());
        assert!(text.contains("Power: N/A "), "{text}");
        // Unreported temperature and clocks are N/A, never a fabricated zero.
        assert!(text.contains("Temp: N/A "), "{text}");
        assert!(text.contains("Clocks: N/A core  N/A mem"), "{text}");
        assert!(!text.contains("0°C") && !text.contains("0 MHz"), "{text}");

        let mut gpu = gb10();
        gpu.power_usage_mw = Some(90_000);
        gpu.power_limit_mw = Some(140_000);
        gpu.clock_memory_mhz = Some(7_000);
        let text = render_gpu_metrics(&gpu);
        assert!(text.contains("Power: 90/140 W"), "{text}");
        assert!(text.contains("7000 MHz mem"), "{text}");
    }
}

#[cfg(test)]
mod tpu_tests {
    use super::*;
    use plows_exporter::collector::GpuSnapshot;
    use ratatui::{backend::TestBackend, Terminal};

    fn tpu(notice: Option<&str>) -> GpuSnapshot {
        let mut g = GpuSnapshot::new(
            0,
            "google",
            "host".into(),
            "Google TPU v6e (Trillium)".into(),
            "TPU-0000:00:04.0".into(),
        );
        g.memory_total_bytes = Some(32 << 30);
        g.notice = notice.map(str::to_string);
        g
    }

    fn render(gpu: &GpuSnapshot) -> String {
        let mut terminal = Terminal::new(TestBackend::new(110, 5)).unwrap();
        terminal
            .draw(|frame| draw_gpu_metrics(frame, gpu, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn idle_tpu_explains_missing_values_instead_of_showing_zero() {
        let idle = tpu(Some("idle: no workload holds this TPU"));
        let text = render(&idle);
        assert!(text.contains("TPU 0 [google]"), "{text}");
        assert!(
            text.contains("⚠ idle: no workload holds this TPU"),
            "{text}"
        );
        assert!(text.contains("not published for TPUs"), "{text}");
        assert!(!text.contains("Temp:") && !text.contains("Fan:"), "{text}");

        assert_eq!(util_value(&idle).1.trim(), "N/A");
        assert_eq!(memory_value(&idle).1, "N/A/32.0G");
    }

    #[test]
    fn live_tpu_shows_duty_cycle_and_hbm() {
        let mut live = tpu(None);
        live.gpu_utilization_percent = Some(99);
        live.memory_used_bytes = Some(8 << 30);
        assert!(render(&live).contains("live (libtpu)"));
        assert_eq!(util_value(&live), (99.0, " 99.0%".into()));
        assert_eq!(memory_value(&live), (25.0, "8.0G/32.0G".into()));
    }

    #[test]
    fn header_counts_tpus_and_names_versions() {
        let gpu = GpuSnapshot::new(0, "nvidia", "h".into(), "x".into(), "u".into());
        assert_eq!(device_count_label(&[tpu(None), tpu(None)]), "2 TPU(s)");
        assert_eq!(device_count_label(std::slice::from_ref(&gpu)), "1 GPU(s)");
        assert_eq!(device_count_label(&[gpu, tpu(None)]), "1 GPU(s) · 1 TPU(s)");
        assert_eq!(
            versions_label(&[("nvidia", "550.54".into()), ("google", "0.0.17".into())]),
            "NV 550.54 · libtpu 0.0.17"
        );
    }
}

#[cfg(test)]
mod neuron_tests {
    use super::*;
    use plows_exporter::collector::GpuSnapshot;
    use ratatui::{backend::TestBackend, Terminal};

    fn neuron(state: &'static str, notice: Option<&str>) -> GpuSnapshot {
        let mut g = GpuSnapshot::new(
            0,
            "aws",
            "host".into(),
            "AWS Trainium2".into(),
            "NEURON-SN0".into(),
        );
        g.memory_total_bytes = Some(96 << 30);
        g.memory_used_bytes = Some(24 << 30);
        g.temperature_celsius = Some(44);
        g.power_percent = Some(35.25);
        g.state = Some(state);
        g.notice = notice.map(str::to_string);
        g
    }

    fn render(gpu: &GpuSnapshot) -> String {
        let mut terminal = Terminal::new(TestBackend::new(110, 5)).unwrap();
        terminal
            .draw(|frame| draw_gpu_metrics(frame, gpu, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn power_is_shown_as_a_share_of_the_maximum() {
        let text = render(&neuron("live", None));
        assert!(text.contains("NPU 0 [aws]"), "{text}");
        assert!(text.contains("Power: 35% of maximum"), "{text}");
        assert!(text.contains("Clocks:") && !text.contains("Status:"));
        assert_eq!(memory_kind("aws"), "HBM");
    }

    #[test]
    fn a_missing_utilization_is_explained() {
        let old = neuron("no util", Some("Neuron driver 2.25.4.0 is too old"));
        let text = render(&old);
        assert!(
            text.contains("⚠ Neuron driver 2.25.4.0 is too old"),
            "{text}"
        );
        assert_eq!(util_value(&old).1.trim(), "N/A");
        assert_eq!(state_word(&old), ("no util", YELLOW));
    }

    #[test]
    fn devices_are_counted_by_kind() {
        let gpu = GpuSnapshot::new(0, "nvidia", "h".into(), "x".into(), "u".into());
        let n = neuron("live", None);
        assert_eq!(device_count_label(&[n.clone(), n.clone()]), "2 NPU(s)");
        assert_eq!(device_count_label(&[gpu, n]), "1 GPU(s) · 1 NPU(s)");
        assert_eq!(device_count_label(&[]), "0 GPU(s)");
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn cpu_grid_stays_compact_at_any_core_count() {
        // Few cores: htop bars, several per row.
        let g = cpu_grid(8, 94, false);
        assert_eq!((g.cell, g.cols, g.rows), (CpuCell::Bar, 5, 2));
        // 44 cores, 160-column terminal: labelled mini bars in seven rows.
        let g = cpu_grid(44, 94, false);
        assert_eq!((g.cell, g.cols, g.rows), (CpuCell::Mini, 7, 7));
        // A narrow terminal falls back to the heat map.
        assert_eq!(cpu_grid(44, 58, false).cell, CpuCell::Heat);
        // 256 cores: one block per core, still a handful of rows.
        let g = cpu_grid(256, 94, false);
        assert_eq!(g.cell, CpuCell::Heat);
        assert!(g.rows <= COMPACT_CPU_ROWS, "{g:?}");
        // Expanded: classic two-column bars that scroll.
        let g = cpu_grid(44, 94, true);
        assert_eq!((g.cell, g.cols, g.rows), (CpuCell::Bar, 2, 22));
        // Degenerate widths never divide by zero.
        assert_eq!(cpu_grid(4, 0, false).cols, 1);
    }

    #[test]
    fn dense_cells_scale_with_load() {
        assert_eq!(fine_bar(3, 0.0), "   ");
        assert_eq!(fine_bar(3, 50.0), "█▌ ");
        assert_eq!(fine_bar(3, 100.0), "███");
        assert_eq!(heat_glyph(0.0), '▁');
        assert_eq!(heat_glyph(100.0), '█');
        assert_eq!(heat_glyph(150.0), '█');
    }

    /// Inner rows the device panel would leave blank.
    fn blank_device_rows(p: &OverviewPlan, full: &[u16]) -> u16 {
        let inner = p.devices - 2;
        let rows = device_rows(full, inner, 0);
        if rows.is_empty() {
            0 // scrolling: every row shows a device
        } else {
            inner - rows.iter().sum::<u16>().max(u16::from(full.is_empty()))
        }
    }

    #[test]
    fn every_row_is_used_and_charts_wait_for_full_device_rows() {
        for height in 8u16..=70 {
            for natural in [8u16, 11, 30] {
                for n in [0usize, 1, 2, 4, 8, 16] {
                    let full = vec![3u16; n];
                    let p = plan_overview(height, natural, &full);
                    let ctx = format!("h={height} natural={natural} n={n} {p:?}");
                    assert_eq!(
                        p.system + p.devices + p.history + p.processes,
                        height,
                        "{ctx}"
                    );
                    assert!(
                        p.system >= MIN_SYSTEM_HEIGHT.min(natural).min(height),
                        "{ctx}"
                    );
                    if p.history + p.processes > 0 {
                        assert_eq!(p.devices, 3 * n as u16 + 2 + u16::from(n == 0), "{ctx}");
                    }
                    if p.processes > 0 {
                        assert!(p.history >= MAX_HISTORY_HEIGHT, "{ctx}");
                    }
                    assert_eq!(blank_device_rows(&p, &full), 0, "{ctx}");
                    // Rows nobody can use go to the system row: at most one.
                    let spare = p.system.saturating_sub(natural.max(MIN_SYSTEM_HEIGHT));
                    assert!(spare <= 2, "{ctx}");
                }
            }
        }
    }

    #[test]
    fn eight_tpus_on_short_terminals_keep_cpu_and_use_full_rows_where_they_fit() {
        let full = [3u16; 8];
        // 28-row terminal: 25 content rows. CPU at its natural 11; the
        // spare rows give two TPUs full rows instead of padding.
        let p = plan_overview(25, 11, &full);
        assert_eq!(
            (p.system, p.devices, p.history, p.processes),
            (11, 14, 0, 0)
        );
        // The selection first, then from the top.
        assert_eq!(device_rows(&full, 12, 5), [3, 1, 1, 1, 1, 3, 1, 1]);
        // One row short of full rows for all: no charts, all spare to devices.
        let p = plan_overview(31, 11, &full);
        assert_eq!((p.history, p.processes), (0, 0), "{p:?}");
        assert_eq!(p.system + p.devices, 31);
        // Tiny terminals keep the CPU/memory minimum; devices scroll.
        let p = plan_overview(12, 11, &[3; 8]);
        assert_eq!((p.system, p.devices), (MIN_SYSTEM_HEIGHT, 6));
        let p = plan_overview(15, 11, &[3; 16]);
        assert_eq!((p.system, p.devices), (MIN_SYSTEM_HEIGHT, 9));
    }

    #[test]
    fn one_tpu_on_a_160x45_screen_gives_spare_rows_to_charts_and_processes() {
        // 42 content rows; CPU/memory need 11, one TPU needs 3 + borders.
        let p = plan_overview(42, 11, &[3]);
        assert_eq!(
            p,
            OverviewPlan {
                system: 11,
                devices: 5,
                history: 10,
                processes: 16,
            }
        );
        // Not enough for a useful process list: the charts keep the rows.
        let p = plan_overview(30, 11, &[3]);
        assert_eq!((p.history, p.processes), (14, 0));
    }

    #[test]
    fn selector_window_follows_the_selection() {
        let widths = [10usize; 8];
        assert_eq!(tab_window(&widths, 45, 0), (0, 4));
        assert_eq!(tab_window(&widths, 45, 7), (4, 8));
        assert_eq!(tab_window(&widths, 45, 4), (3, 7));
        assert_eq!(tab_window(&widths, 200, 3), (0, 8));
        assert_eq!(tab_window(&[], 50, 0), (0, 0));
    }

    #[test]
    fn device_lists_collapse_into_ranges() {
        assert_eq!(id_ranges(&[0, 1, 2, 3, 4, 5, 6, 7]), "0-7");
        assert_eq!(id_ranges(&[0, 2, 3]), "0,2-3");
    }

    #[test]
    fn memory_panel_width_is_clamped() {
        assert_eq!(memory_panel_width(160), 53);
        assert_eq!(memory_panel_width(240), 60);
        assert_eq!(memory_panel_width(100), 34);
        assert_eq!(memory_panel_width(60), 30);
    }
}
