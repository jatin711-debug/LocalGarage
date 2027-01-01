use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, Paragraph, Row, Table, Tabs, Wrap,
};
use ratatui::Frame;

use crate::app::{ActiveTab, App, Modal, NodeMetrics};

const COLOR_ACCENT: Color = Color::Rgb(56, 189, 248); // Sky 400
const COLOR_SUCCESS: Color = Color::Rgb(74, 222, 128); // Green 400
const COLOR_WARN: Color = Color::Rgb(251, 191, 36); // Amber 400
const COLOR_MUTED: Color = Color::Rgb(148, 163, 184); // Slate 400
const COLOR_BORDER: Color = Color::Rgb(71, 85, 105); // Slate 600
const COLOR_SELECT: Color = Color::Rgb(30, 41, 59); // Slate 800

pub fn render(f: &mut Frame, app: &App) {
    let size = f.area();

    if size.width < 90 || size.height < 24 {
        let message = Paragraph::new(vec![
            Line::from(Span::styled(
                "LocalGarage TUI needs a larger terminal",
                Style::default()
                    .fg(COLOR_ACCENT)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(format!(
                "Current: {}×{}   Minimum: 90×24",
                size.width, size.height
            )),
            Line::from("Resize the terminal; the process remains connected safely."),
        ])
        .alignment(Alignment::Center)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_WARN)),
        );
        f.render_widget(message, size);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top Navigation Bar & Cockpit
            Constraint::Min(12),   // Main Viewport
            Constraint::Length(2), // Bottom Command Deck / Status line
        ])
        .split(size);

    render_header(f, app, chunks[0]);

    match app.active_tab {
        ActiveTab::Explorer => render_explorer(f, app, chunks[1]),
        ActiveTab::Tools => render_tools_grid(f, app, chunks[1]),
        ActiveTab::Metrics => render_metrics(f, app, chunks[1]),
        ActiveTab::Launcher => render_launcher(f, app, chunks[1]),
        ActiveTab::Reference => render_reference(f, app, chunks[1]),
    }

    render_footer(f, app, chunks[2]);
    render_modal(f, app, size);
}

fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let header_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(14), // Logo
            Constraint::Min(48),    // Navigation Tabs
            Constraint::Length(34), // Compact Status Badge
        ])
        .split(area);

    // 1. Logo
    let logo = Paragraph::new(Line::from(vec![
        Span::styled(
            " Local",
            Style::default()
                .fg(COLOR_ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Garage ",
            Style::default().fg(COLOR_WARN).add_modifier(Modifier::BOLD),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER)),
    );
    f.render_widget(logo, header_chunks[0]);

    // 2. Navigation Tabs
    let tab_titles = vec![
        " 📁 Explorer ",
        " 🛠️ Operations ",
        " 📊 Telemetry ",
        " 🚀 Launcher ",
        " 📖 Reference ",
    ];
    let selected_tab = app.active_tab as usize;
    let tabs = Tabs::new(tab_titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER)),
        )
        .select(selected_tab)
        .style(Style::default().fg(COLOR_MUTED))
        .highlight_style(
            Style::default()
                .fg(COLOR_ACCENT)
                .bg(COLOR_SELECT)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, header_chunks[1]);

    // 3. Compact Node Telemetry Badge
    let (connection_label, connection_color) = app.connection_label();
    let (role_label, role_color) = if let Some(h) = &app.health {
        if h.role == "primary" {
            ("PRI", COLOR_SUCCESS)
        } else {
            ("REP", COLOR_WARN)
        }
    } else {
        ("NODE-?", COLOR_MUTED)
    };

    let lsn_str = app
        .health
        .as_ref()
        .map(|h| format!("#{}", h.next_lsn))
        .unwrap_or_else(|| "#-".into());

    let disk_used = app
        .sys_stats
        .disk_total
        .saturating_sub(app.sys_stats.disk_free);
    let disk_pct = if app.sys_stats.disk_total > 0 {
        ((disk_used as f64 / app.sys_stats.disk_total as f64) * 100.0) as u16
    } else {
        0
    };

    let ram_mb = app.sys_stats.process_memory / (1024 * 1024);
    let ram_str = if ram_mb > 0 {
        format!("{ram_mb}MB")
    } else {
        format_bytes(app.sys_stats.process_memory)
    };

    let status_indicator = if app.is_loading {
        Span::styled("~", Style::default().fg(COLOR_WARN))
    } else if app.health.is_some() {
        Span::styled("*", Style::default().fg(connection_color))
    } else {
        Span::styled("●", Style::default().fg(Color::Red))
    };

    let badge_line = Line::from(vec![
        Span::styled(
            format!(" {connection_label} "),
            Style::default()
                .fg(connection_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" [{role_label}] "),
            Style::default().fg(role_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{lsn_str} "), Style::default().fg(Color::White)),
        Span::styled(
            format!("| host disk {disk_pct}% "),
            Style::default().fg(if disk_pct > 80 {
                Color::Red
            } else {
                COLOR_ACCENT
            }),
        ),
        Span::styled(
            format!("| tui rss {ram_str} "),
            Style::default().fg(COLOR_WARN),
        ),
        status_indicator,
        Span::raw(" "),
    ]);

    let badge = Paragraph::new(badge_line)
        .alignment(Alignment::Right)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER)),
        );
    f.render_widget(badge, header_chunks[2]);
}

fn render_explorer(f: &mut Frame, app: &App, area: Rect) {
    let main_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);

    // Left Pane: Object Browser with Filter bar
    let left_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            if app.search_filter.is_empty() {
                Constraint::Length(0)
            } else {
                Constraint::Length(3)
            },
            Constraint::Min(5),
        ])
        .split(main_chunks[0]);

    if !app.search_filter.is_empty() {
        let filter_box = Paragraph::new(Line::from(vec![
            Span::styled(" Search: ", Style::default().fg(COLOR_ACCENT)),
            Span::styled(
                &app.search_filter,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" [Esc to clear]", Style::default().fg(COLOR_MUTED)),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_ACCENT)),
        );
        f.render_widget(filter_box, left_chunks[0]);
    }

    let visible = app.visible_object_indices();
    let viewport_rows = left_chunks[1].height.saturating_sub(2) as usize;
    let scroll_offset = if viewport_rows == 0 || visible.len() <= viewport_rows {
        0
    } else if app.selected_index >= viewport_rows {
        app.selected_index
            .saturating_sub(viewport_rows.saturating_sub(1))
            .min(visible.len().saturating_sub(viewport_rows))
    } else {
        0
    };
    let end = if viewport_rows == 0 {
        visible.len()
    } else {
        (scroll_offset + viewport_rows).min(visible.len())
    };

    let items: Vec<ListItem> = if visible.is_empty() {
        vec![ListItem::new("  (No stored objects found)")]
    } else {
        visible[scroll_offset..end]
            .iter()
            .enumerate()
            .map(|(offset, object_index)| {
                let idx = scroll_offset + offset;
                let obj = &app.objects[*object_index];
                let is_selected = idx == app.selected_index;
                let size_str = obj
                    .meta
                    .as_ref()
                    .map(|m| format_bytes(m.size))
                    .unwrap_or_else(|| "-".into());

                let ver_str = obj
                    .meta
                    .as_ref()
                    .map(|m| format!("v{}", m.version))
                    .unwrap_or_default();

                let line = Line::from(vec![
                    Span::styled(
                        if is_selected { "▶ " } else { "  " },
                        Style::default().fg(COLOR_ACCENT),
                    ),
                    Span::styled("📄 ", Style::default().fg(COLOR_WARN)),
                    Span::styled(
                        &obj.name,
                        if is_selected {
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(COLOR_MUTED)
                        },
                    ),
                    Span::styled(
                        format!("  [{size_str}] "),
                        Style::default().fg(COLOR_ACCENT),
                    ),
                    Span::styled(ver_str, Style::default().fg(COLOR_MUTED)),
                ]);
                let item = ListItem::new(line);
                if is_selected {
                    item.style(Style::default().bg(COLOR_SELECT))
                } else {
                    item
                }
            })
            .collect()
    };

    let count_text = format!(
        " Objects ({}/{}{}) ",
        visible.len(),
        app.objects.len(),
        if app.objects_truncated {
            "+ capped"
        } else {
            ""
        }
    );
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(count_text),
        )
        .highlight_style(Style::default().bg(COLOR_SELECT));
    f.render_widget(list, left_chunks[1]);

    // Right Pane: Inspector & Payload Preview
    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(6)])
        .split(main_chunks[1]);

    if let Some(obj) = app.selected_object() {
        let meta_lines = if let Some(m) = &obj.meta {
            vec![
                Line::from(vec![
                    Span::styled("Object Key:     ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(
                        &obj.name,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Payload Size:   ", Style::default().fg(COLOR_ACCENT)),
                    Span::raw(format!("{} ({} bytes)", format_bytes(m.size), m.size)),
                ]),
                Line::from(vec![
                    Span::styled("Version:        ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(format!("v{}", m.version), Style::default().fg(COLOR_WARN)),
                    Span::styled("   LSN: ", Style::default().fg(COLOR_ACCENT)),
                    Span::raw(format!("#{}", m.lsn)),
                    Span::styled("   Deduplicated: ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(
                        if m.deduplicated {
                            "Yes (Shared Chunks)"
                        } else {
                            "No"
                        },
                        Style::default().fg(if m.deduplicated {
                            COLOR_SUCCESS
                        } else {
                            COLOR_MUTED
                        }),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("BLAKE3 Hash:    ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(&m.content_hash, Style::default().fg(COLOR_SUCCESS)),
                    Span::styled("  [Press C to Copy]", Style::default().fg(COLOR_MUTED)),
                ]),
                Line::from(vec![
                    Span::styled("Object ID:      ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(&m.object_id, Style::default().fg(COLOR_MUTED)),
                ]),
            ]
        } else {
            vec![Line::from(format!("Key: {}", obj.name))]
        };

        let details = Paragraph::new(meta_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(" 🔍 Object Metadata Inspector "),
        );
        f.render_widget(details, right_chunks[0]);

        // Preview Box
        let preview_text = app
            .preview_content
            .as_deref()
            .unwrap_or("(Press [P] or [Enter] to stream payload preview)");
        let preview = Paragraph::new(preview_text)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_BORDER))
                    .title(" 📄 Content Stream Preview "),
            );
        f.render_widget(preview, right_chunks[1]);
    } else {
        let empty = Paragraph::new("Select an object from the left browser to inspect metadata.")
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_BORDER))
                    .title(" 🔍 Object Inspector "),
            );
        f.render_widget(empty, right_chunks[0]);
    }
}

fn render_tools_grid(f: &mut Frame, app: &App, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let top_cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(34),
            Constraint::Percentage(33),
        ])
        .split(rows[0]);

    let bottom_cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(34),
            Constraint::Percentage(33),
        ])
        .split(rows[1]);

    let tool_defs = [
        (
            0,
            " [P] Packfile Consolidator ",
            "📦",
            "Consolidate loose <256KB blobs into append-only .pack files to eliminate inode exhaustion.",
            "Ready",
            COLOR_ACCENT,
        ),
        (
            1,
            " [S] BLAKE3 Integrity Scrub ",
            "🛡️",
            "Cryptographically verify every chunk payload on disk against its 32-byte BLAKE3 hash.",
            "Idle",
            COLOR_SUCCESS,
        ),
        (
            2,
            " [G] Garbage Collector ",
            "🧹",
            "Reclaim unreferenced tombstoned chunk payloads past their retention grace period.",
            "Active",
            COLOR_WARN,
        ),
        (
            3,
            " [C] Journal Compactor ",
            "🗜️",
            "Copy live records forward into fresh segments and reclaim completed old journal files.",
            "Ready",
            COLOR_MUTED,
        ),
        (
            4,
            " [T] Token Authority ",
            "🔑",
            "Mint cryptographically hashed bearer tokens with auto-copy directly to system clipboard.",
            "Online",
            Color::Rgb(192, 132, 252),
        ),
        (
            5,
            " [D] Magic Drop Link ",
            "📱",
            "Generate expiring web links for friends to drop photos/videos directly from mobile camera roll.",
            "Ready",
            Color::Rgb(251, 191, 36),
        ),
    ];

    for (i, title, icon, desc, status, color) in tool_defs {
        let is_focused = app.selected_tool_index == i;
        let card_area = if i < 3 {
            top_cards[i]
        } else {
            bottom_cards[i - 3]
        };

        let card_lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled(format!("  {icon} "), Style::default().fg(color)),
                Span::styled(
                    title,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                format!("  {desc}"),
                Style::default().fg(COLOR_MUTED),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Status: ", Style::default().fg(COLOR_MUTED)),
                Span::styled(
                    status,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled("  [Press Key to Run]", Style::default().fg(COLOR_MUTED)),
            ]),
        ];

        let border_style = if is_focused {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(COLOR_BORDER)
        };

        let card = Paragraph::new(card_lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(if is_focused {
                    BorderType::Thick
                } else {
                    BorderType::Rounded
                })
                .border_style(border_style),
        );
        f.render_widget(card, card_area);
    }
}

fn render_metrics(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(10), // Hardware Capacity & Memory Gauges
            Constraint::Length(8),  // Diagnostic State Table
            Constraint::Min(5),     // Operation Breakdown Cards
        ])
        .split(area);

    // 1. Hardware Capacity & Memory Gauges (3-way column split)
    let gauge_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(34),
            Constraint::Percentage(33),
            Constraint::Percentage(33),
        ])
        .split(chunks[0]);

    // A. Storage Disk Gauge
    let disk_used = app
        .sys_stats
        .disk_total
        .saturating_sub(app.sys_stats.disk_free);
    let disk_pct = if app.sys_stats.disk_total > 0 {
        ((disk_used as f64 / app.sys_stats.disk_total as f64) * 100.0) as u16
    } else {
        0
    };
    let disk_color = if disk_pct > 85 {
        Color::Red
    } else if disk_pct > 65 {
        COLOR_WARN
    } else {
        COLOR_SUCCESS
    };

    let disk_gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(" TUI host disk (not node capacity) "),
        )
        .gauge_style(Style::default().fg(disk_color).bg(COLOR_SELECT))
        .percent(disk_pct.min(100))
        .label(format!(
            "{} / {} ({}% Used - {} Free)",
            format_bytes(disk_used),
            format_bytes(app.sys_stats.disk_total),
            disk_pct,
            format_bytes(app.sys_stats.disk_free)
        ));
    f.render_widget(disk_gauge, gauge_cols[0]);

    // B. RAM Memory Gauge
    let ram_used = app.sys_stats.used_memory;
    let ram_total = app.sys_stats.total_memory;
    let ram_pct = if ram_total > 0 {
        ((ram_used as f64 / ram_total as f64) * 100.0) as u16
    } else {
        0
    };
    let proc_ram_str = format_bytes(app.sys_stats.process_memory);

    let ram_gauge_title = format!(" TUI host RAM / CPU ({:.0}% CPU) ", app.sys_stats.cpu_usage);
    let ram_gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(ram_gauge_title),
        )
        .gauge_style(Style::default().fg(COLOR_ACCENT).bg(COLOR_SELECT))
        .percent(ram_pct.min(100))
        .label(format!(
            "{} TUI RSS / {} Host ({}%)",
            proc_ram_str,
            format_bytes(ram_total),
            ram_pct
        ));
    f.render_widget(ram_gauge, gauge_cols[1]);

    // C. Deduplication Savings Gauge
    let logical_bytes = app.total_stored_bytes();
    let saved_bytes = app.dedup_savings_bytes();
    let dedup_pct = if logical_bytes > 0 {
        ((saved_bytes as f64 / logical_bytes as f64) * 100.0) as u16
    } else {
        0
    };

    let dedup_gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(" 🗜️ Deduplication Savings "),
        )
        .gauge_style(Style::default().fg(COLOR_WARN).bg(COLOR_SELECT))
        .percent(dedup_pct.min(100))
        .label(format!(
            "{} Saved / {} Logical ({}%)",
            format_bytes(saved_bytes),
            format_bytes(logical_bytes),
            dedup_pct
        ));
    f.render_widget(dedup_gauge, gauge_cols[2]);

    // 2. Diagnostic & Cluster State Table
    let h = app.health.as_ref();
    let node_id_str = h.map(|x| x.node_id.as_str()).unwrap_or("-");
    let metric = |show: fn(&NodeMetrics) -> String| {
        app.metrics
            .as_ref()
            .map(show)
            .unwrap_or_else(|| "-".to_string())
    };
    let active_uploads_str = metric(|m| m.active_sessions.to_string());
    let role_str = h.map(|x| x.role.as_str()).unwrap_or("-");
    let requests_str = metric(|m| m.requests_total.to_string());
    let next_lsn_str = h
        .map(|x| format!("#{}", x.next_lsn))
        .unwrap_or_else(|| "-".into());
    let bytes_in_str = metric(|m| format_bytes(m.bytes_in_total));
    let uptime_str = h
        .map(|x| format_uptime(x.uptime_seconds))
        .unwrap_or_else(|| "-".into());
    let bytes_out_str = metric(|m| format_bytes(m.bytes_out_total));
    let latency_str = app
        .last_refresh_latency
        .map(|latency| format!("{} ms", latency.as_millis()))
        .unwrap_or_else(|| "-".to_string());
    let durability_str = h.map(|x| x.durability.as_str()).unwrap_or("Standard");
    let diagnostic_status = app
        .diagnostics
        .as_ref()
        .map(|diagnostic| diagnostic.status.as_str())
        .unwrap_or("pending");
    let diagnostic_payloads = app
        .diagnostics
        .as_ref()
        .map(|diagnostic| {
            let payloads = match diagnostic.last_scrub_unix_ms {
                Some(_) => format!(
                    "{} corrupt / {} stray",
                    diagnostic.corrupt_payloads, diagnostic.stray_payloads
                ),
                None => "not scrubbed yet".to_string(),
            };
            format!(
                "{payloads} / {latency_str} / recovery {}",
                diagnostic.recovery_state
            )
        })
        .unwrap_or_else(|| "pending".to_string());
    let connection_str = app.connection_label().0;

    let rows = vec![
        Row::new(vec![
            "Node ID:",
            node_id_str,
            "Active Uploads:",
            &active_uploads_str,
        ]),
        Row::new(vec![
            "Cluster Role:",
            role_str,
            "Total Requests:",
            &requests_str,
        ]),
        Row::new(vec![
            "Next LSN:",
            &next_lsn_str,
            "Total Inbound:",
            &bytes_in_str,
        ]),
        Row::new(vec![
            "Uptime:",
            &uptime_str,
            "Total Outbound:",
            &bytes_out_str,
        ]),
        Row::new(vec![
            "Durability:",
            durability_str,
            "Diagnostics:",
            diagnostic_status,
        ]),
        Row::new(vec![
            "Connection:",
            connection_str,
            "Payload state:",
            &diagnostic_payloads,
        ]),
    ];

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Percentage(35),
            Constraint::Length(18),
            Constraint::Percentage(35),
        ],
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" 📋 Node Diagnostic & Durability State "),
    );
    f.render_widget(table, chunks[1]);

    // 3. Breakdown Operation Cards
    let op_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(34),
            Constraint::Percentage(33),
        ])
        .split(chunks[2]);

    let puts_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            metric(|m| m.puts_total.to_string()),
            Style::default()
                .fg(COLOR_SUCCESS)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("Total PUT Ingestions"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" Ingestions (PUT) "),
    );
    f.render_widget(puts_box, op_chunks[0]);

    let gets_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            metric(|m| m.gets_total.to_string()),
            Style::default()
                .fg(COLOR_ACCENT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("Total Stream Reads & Range Gets"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" Deliveries (GET) "),
    );
    f.render_widget(gets_box, op_chunks[1]);

    let deletes_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            metric(|m| m.deletes_total.to_string()),
            Style::default().fg(COLOR_WARN).add_modifier(Modifier::BOLD),
        )),
        Line::from("Tombstoned Versions"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" Deletions "),
    );
    f.render_widget(deletes_box, op_chunks[2]);
}

fn render_launcher(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(14), Constraint::Min(4)])
        .split(area);

    let form = &app.launcher;
    let field_style = |idx: usize| {
        if form.active_field == idx {
            Style::default()
                .fg(COLOR_ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        }
    };

    let toggle_badge = |val: bool| {
        if val {
            Span::styled(
                " [ ON ] ",
                Style::default()
                    .fg(COLOR_SUCCESS)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(" [ OFF ] ", Style::default().fg(COLOR_MUTED))
        }
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(
                if form.active_field == 0 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("Data Directory:         ", field_style(0)),
            Span::styled(&form.data_dir, Style::default().fg(COLOR_WARN)),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 1 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("Port:                   ", field_style(1)),
            Span::styled(&form.port, Style::default().fg(COLOR_WARN)),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 2 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("🔐 At-Rest Encryption:  ", field_style(2)),
            toggle_badge(form.encryption),
            Span::styled(
                if form.encryption {
                    format!(" (ChaCha20-Poly1305: \"{}\")", form.passphrase)
                } else {
                    " (Plaintext storage)".to_string()
                },
                Style::default().fg(COLOR_MUTED),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 3 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("TLS / HTTPS Serving:    ", field_style(3)),
            toggle_badge(form.tls),
            Span::styled(
                if form.tls {
                    " (Auto self-signed cert)"
                } else {
                    " (Plain HTTP)"
                },
                Style::default().fg(COLOR_MUTED),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 4 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("Allow Anonymous:        ", field_style(4)),
            toggle_badge(form.allow_anonymous),
            Span::styled(
                if form.allow_anonymous {
                    " (No tokens required)"
                } else {
                    " (Require bearer tokens)"
                },
                Style::default().fg(COLOR_MUTED),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 5 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("Zero-Config Remote:     ", field_style(5)),
            toggle_badge(form.auto_remote),
            Span::styled(
                if form.auto_remote {
                    " (UPnP port mapping + STUN WAN)"
                } else {
                    " (LAN only)"
                },
                Style::default().fg(COLOR_MUTED),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 6 { "▶ " } else { "  " },
                Style::default().fg(COLOR_ACCENT),
            ),
            Span::styled("Sync Follower URL:      ", field_style(6)),
            Span::styled(
                if form.sync_follower.is_empty() {
                    "(Single node)"
                } else {
                    &form.sync_follower
                },
                Style::default().fg(COLOR_WARN),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            " [↑/↓] Select Option   [Space/Enter] Toggle   [C] Copy CLI Command ",
            Style::default().fg(COLOR_MUTED),
        )),
    ];

    let form_widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" 🚀 Interactive Server Configuration "),
    );
    f.render_widget(form_widget, chunks[0]);

    let cmd = app.format_generated_cli();
    let cmd_box = Paragraph::new(vec![
        Line::from(Span::styled(
            "Equivalent CLI Command:",
            Style::default().fg(COLOR_SUCCESS),
        )),
        Line::from(""),
        Line::from(Span::styled(
            cmd,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(COLOR_BORDER))
            .title(" Generated Shell Command "),
    );
    f.render_widget(cmd_box, chunks[1]);
}

fn render_footer(f: &mut Frame, app: &App, area: Rect) {
    let (msg, is_error) = if let Some((m, err, _)) = &app.status_message {
        (m.as_str(), *err)
    } else {
        (
            " [1-5/Tab] Views  [j/k] Select  [/] Search  [R] Refresh  [?] Help  [Q] Quit",
            false,
        )
    };

    let style = if is_error {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(COLOR_MUTED)
    };

    let line = Line::from(vec![Span::styled(format!("  {msg} "), style)]);
    let footer = Paragraph::new(line);
    f.render_widget(footer, area);
}

fn render_modal(f: &mut Frame, app: &App, area: Rect) {
    match &app.modal {
        Modal::None => {}
        Modal::Upload {
            file_path,
            object_name,
            focus_path,
        } => {
            let popup = centered_rect(60, 40, area);
            f.render_widget(Clear, popup);

            let path_style = if *focus_path {
                Style::default()
                    .fg(COLOR_ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let name_style = if !*focus_path {
                Style::default()
                    .fg(COLOR_ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };

            let text = vec![
                Line::from(Span::styled("Local File Path:", path_style)),
                Line::from(Span::styled(
                    format!("  {file_path}"),
                    Style::default().fg(COLOR_WARN),
                )),
                Line::from(""),
                Line::from(Span::styled("Destination Object Key:", name_style)),
                Line::from(Span::styled(
                    format!("  {object_name}"),
                    Style::default().fg(COLOR_WARN),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " [Tab] Switch Input   [Enter] Upload   [Esc] Cancel ",
                    Style::default().fg(COLOR_MUTED),
                )),
            ];

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_ACCENT))
                    .title(" 📤 Upload Object to Node "),
            );
            f.render_widget(block, popup);
        }
        Modal::DeleteConfirm { object_name } => {
            let popup = centered_rect(50, 25, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from("Are you sure you want to delete this object?"),
                Line::from(""),
                Line::from(Span::styled(
                    object_name,
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " [Enter] Confirm Delete   [Esc] Cancel ",
                    Style::default().fg(COLOR_MUTED),
                )),
            ];

            let block = Paragraph::new(text).alignment(Alignment::Center).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Red))
                    .title(" ⚠️ Confirm Object Tombstone "),
            );
            f.render_widget(block, popup);
        }
        Modal::MintToken {
            label,
            minted_token,
        } => {
            let popup = centered_rect(65, 38, area);
            f.render_widget(Clear, popup);

            let mut text = vec![
                Line::from("Token Label / Purpose:"),
                Line::from(Span::styled(
                    format!("  {label}"),
                    Style::default().fg(COLOR_WARN),
                )),
                Line::from(""),
            ];

            if let Some(t) = minted_token {
                text.push(Line::from(Span::styled(
                    "Token command (copied to clipboard):",
                    Style::default()
                        .fg(COLOR_SUCCESS)
                        .add_modifier(Modifier::BOLD),
                )));
                text.push(Line::from(""));
                text.push(Line::from(Span::styled(
                    format!("  {t}"),
                    Style::default().fg(COLOR_WARN).add_modifier(Modifier::BOLD),
                )));
                text.push(Line::from(""));
                text.push(Line::from(Span::styled(
                    " [C] Re-copy   [Esc/Enter] Done & Close ",
                    Style::default().fg(COLOR_ACCENT),
                )));
            } else {
                text.push(Line::from(Span::styled(
                    " [Enter] Prepare a real mint command   [Esc] Cancel ",
                    Style::default().fg(COLOR_MUTED),
                )));
            }

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_SUCCESS))
                    .title(" 🔑 Mint Bearer Token "),
            );
            f.render_widget(block, popup);
        }
        Modal::Guide {
            title,
            body,
            copy_text,
        } => {
            let popup = centered_rect(72, 42, area);
            f.render_widget(Clear, popup);
            let copy_hint = if copy_text.is_some() {
                "[C / Enter] Copy command   [Esc] Close"
            } else {
                "[Esc] Close"
            };
            let text = vec![
                Line::from(Span::styled(
                    title,
                    Style::default()
                        .fg(COLOR_ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(body.as_str()),
                Line::from(""),
                Line::from(Span::styled(copy_hint, Style::default().fg(COLOR_MUTED))),
            ];
            let block = Paragraph::new(text).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_ACCENT))
                    .title(" Operator guidance "),
            );
            f.render_widget(block, popup);
        }
        Modal::NativeMount {
            endpoint,
            drive,
            command,
        } => {
            let popup = centered_rect(72, 45, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from(vec![
                    Span::styled("Remote Endpoint:  ", Style::default().fg(COLOR_MUTED)),
                    Span::styled(endpoint, Style::default().fg(COLOR_ACCENT).add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled("Native Drive:     ", Style::default().fg(COLOR_MUTED)),
                    Span::styled(format!("{drive}\\ (Windows Explorer Direct Access)"), Style::default().fg(COLOR_SUCCESS).add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled("Loopback VFS:     ", Style::default().fg(COLOR_MUTED)),
                    Span::styled("RFC 4918 WebDAV with HTTP 206 Streaming Byte Ranges", Style::default().fg(COLOR_WARN)),
                ]),
                Line::from(""),
                Line::from(Span::styled("Equivalent Shell Mount Command:", Style::default().fg(COLOR_MUTED))),
                Line::from(Span::styled(
                    format!("  {command}"),
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from("This allows browsing, streaming videos, and drag-and-drop operations directly in File Explorer."),
                Line::from(""),
                Line::from(Span::styled(
                    " [C / Enter] Copy Command to Clipboard   [Esc] Close ",
                    Style::default().fg(COLOR_ACCENT),
                )),
            ];

            let block = Paragraph::new(text).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Rgb(56, 189, 248)))
                    .title(" 💽 Native OS Mount (Drive Z:) "),
            );
            f.render_widget(block, popup);
        }
        Modal::MagicDrop {
            label,
            prefix,
            drop_url,
        } => {
            let popup = centered_rect(70, 52, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from(Span::styled(
                    "✨ Ephemeral Magic Drop Web Link Created!",
                    Style::default()
                        .fg(Color::Rgb(251, 191, 36))
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Album / Label:   ", Style::default().fg(COLOR_MUTED)),
                    Span::styled(label, Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled("Target Vault:    ", Style::default().fg(COLOR_MUTED)),
                    Span::styled(format!("{prefix} (In-Vault Destination)"), Style::default().fg(COLOR_SUCCESS)),
                ]),
                Line::from(vec![
                    Span::styled("Access Policy:   ", Style::default().fg(COLOR_MUTED)),
                    Span::styled("24-Hour Expiration • Zero-App Mobile Browser Support", Style::default().fg(COLOR_WARN)),
                ]),
                Line::from(""),
                Line::from(Span::styled("Shareable Web Link (Send via SMS, WhatsApp, Email):", Style::default().fg(COLOR_MUTED))),
                Line::from(Span::styled(
                    format!("  {drop_url}"),
                    Style::default().fg(COLOR_ACCENT).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from("Recipients can open this link on iPhone / Android and pick photos straight from their camera roll!"),
                Line::from(""),
                Line::from(Span::styled(
                    " [C / Enter] Copy Link to Clipboard   [Esc] Close ",
                    Style::default().fg(COLOR_ACCENT),
                )),
            ];

            let block = Paragraph::new(text).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Rgb(251, 191, 36)))
                    .title(" 📱 Magic Drop Web Link "),
            );
            f.render_widget(block, popup);
        }
        Modal::Search { query } => {
            let popup = centered_rect(55, 20, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from("Filter Objects by Prefix / Substring:"),
                Line::from(""),
                Line::from(Span::styled(
                    format!("  {query}_"),
                    Style::default().fg(COLOR_WARN).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " [Enter] Apply Filter   [Esc] Clear & Exit ",
                    Style::default().fg(COLOR_MUTED),
                )),
            ];

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_ACCENT))
                    .title(" 🔍 Search / Filter Objects "),
            );
            f.render_widget(block, popup);
        }
        Modal::Help => {
            let popup = centered_rect(65, 55, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from(Span::styled(
                    "Navigation & Global Shortcuts:",
                    Style::default()
                        .fg(COLOR_ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from("  [1 - 5] or [Tab]   Switch Navigation Views"),
                Line::from("  [↑ / ↓ / j / k]    Navigate lists / cards"),
                Line::from("  [/]                Search / filter objects"),
                Line::from("  [R]                Refresh telemetry and object list"),
                Line::from("  Admin tools        Use the authenticated daemon endpoints"),
                Line::from("  TLS                Certificate validation is on by default; use --insecure only for dev"),
                Line::from("  [Q] or [Ctrl+C]    Exit application"),
                Line::from(""),
                Line::from(Span::styled(
                    "Explorer & Object Actions:",
                    Style::default()
                        .fg(COLOR_ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from("  [U]                Upload local file to node"),
                Line::from("  [D]                Download selected object to current directory"),
                Line::from("  [P] or [Enter]     Stream & inspect payload preview"),
                Line::from("  [C]                Copy BLAKE3 hash / Key to clipboard"),
                Line::from("  [X] or [Delete]    Tombstone / delete selected object"),
                Line::from(""),
                Line::from(Span::styled(
                    " [Esc] Close Help ",
                    Style::default().fg(COLOR_MUTED),
                )),
            ];

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_ACCENT))
                    .title(" ❓ LocalGarage Cockpit Help "),
            );
            f.render_widget(block, popup);
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn format_uptime(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if hours > 0 {
        format!("{hours}h {mins}m {s}s")
    } else if mins > 0 {
        format!("{mins}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn render_reference(f: &mut Frame, app: &App, area: Rect) {
    let main_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(24), Constraint::Percentage(76)])
        .split(area);

    let doc_items: Vec<ListItem> = crate::app::CLI_DOCS
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let is_selected = idx == app.selected_doc_index;
            let line = Line::from(vec![
                Span::styled(
                    if is_selected { "▶ " } else { "  " },
                    Style::default().fg(COLOR_ACCENT),
                ),
                Span::styled(
                    format!("lg {}", item.name),
                    if is_selected {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(COLOR_MUTED)
                    },
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(doc_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(" 📖 CLI Commands "),
        )
        .highlight_style(Style::default().bg(COLOR_SELECT));
    f.render_widget(list, main_chunks[0]);

    if let Some(doc) = crate::app::CLI_DOCS.get(app.selected_doc_index) {
        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(6), // Syntax, Summary & Description
                Constraint::Min(6),    // Flags Table
                Constraint::Length(8), // Examples Box
            ])
            .split(main_chunks[1]);

        // 1. Syntax box
        let syn_lines = vec![
            Line::from(vec![
                Span::styled("Synopsis:    ", Style::default().fg(COLOR_ACCENT)),
                Span::styled(
                    doc.syntax,
                    Style::default()
                        .fg(COLOR_SUCCESS)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("Purpose:     ", Style::default().fg(COLOR_ACCENT)),
                Span::styled(doc.summary, Style::default().fg(COLOR_WARN)),
            ]),
            Line::from(vec![
                Span::styled("Description: ", Style::default().fg(COLOR_ACCENT)),
                Span::styled(doc.description, Style::default().fg(Color::White)),
            ]),
        ];
        let syn_widget = Paragraph::new(syn_lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(format!(" Command Details: lg {} ", doc.name)),
        );
        f.render_widget(syn_widget, right_chunks[0]);

        // 2. Flags & Options Table
        let flag_rows: Vec<Row> = doc
            .flags
            .iter()
            .map(|(flag, desc)| {
                Row::new(vec![
                    Span::styled(
                        *flag,
                        Style::default().fg(COLOR_WARN).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(*desc, Style::default().fg(COLOR_MUTED)),
                ])
            })
            .collect();

        let flags_table = Table::new(flag_rows, [Constraint::Length(30), Constraint::Min(20)])
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(COLOR_BORDER))
                    .title(" Options & Flags "),
            );
        f.render_widget(flags_table, right_chunks[1]);

        // 3. Examples Box
        let mut ex_lines = vec![
            Line::from(Span::styled(
                "Copy-Paste Examples:",
                Style::default().fg(COLOR_ACCENT),
            )),
            Line::from(""),
        ];
        for ex in doc.examples {
            ex_lines.push(Line::from(vec![
                Span::styled("  $ ", Style::default().fg(COLOR_MUTED)),
                Span::styled(
                    *ex,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        ex_lines.push(Line::from(""));
        ex_lines.push(Line::from(Span::styled(
            " [C] Copy Highlighted Example to Clipboard   [↑/↓] Switch Command ",
            Style::default().fg(COLOR_MUTED),
        )));

        let ex_widget = Paragraph::new(ex_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(COLOR_BORDER))
                .title(" Real-World Usage Examples "),
        );
        f.render_widget(ex_widget, right_chunks[2]);
    }
}
