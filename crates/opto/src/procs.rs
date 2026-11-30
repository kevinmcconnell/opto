use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use opto_core::{Meta, ProcMemory, ProcUsage};

use crate::axis;

const CSS: &str = "
.proc-toggle {
    background-color: color-mix(in srgb, currentColor 8%, transparent);
    border-radius: 7px;
    padding: 2px;
}
.proc-toggle button {
    background: transparent;
    border: none;
    box-shadow: none;
    border-radius: 5px;
    min-height: 22px;
    min-width: 0;
    padding: 2px 9px;
    font-size: 0.85em;
    font-weight: 600;
    opacity: 0.65;
    transition: background-color 150ms ease, opacity 150ms ease;
}
.proc-toggle button:hover {
    opacity: 0.9;
}
.proc-toggle button:checked {
    background-color: var(--card-bg-color);
    color: var(--window-fg-color);
    opacity: 1;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.14);
}
";

pub fn load_style() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Cpu,
    Memory,
}

pub struct ProcPanel {
    pub root: gtk::Box,
    list: gtk::ListBox,
    placeholder: gtk::Label,
    sort: Rc<Cell<SortBy>>,
}

impl ProcPanel {
    pub fn new(on_change: impl Fn(SortBy) + 'static) -> Self {
        let on_change = Rc::new(on_change);
        let sort = Rc::new(Cell::new(SortBy::Cpu));

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_hexpand(false);
        let title = gtk::Label::new(Some("Top Processes"));
        title.add_css_class("heading");
        title.set_xalign(0.0);
        title.set_hexpand(true);

        let toggle = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        toggle.add_css_class("proc-toggle");
        toggle.set_valign(gtk::Align::Center);

        let cpu = gtk::ToggleButton::with_label("CPU");
        cpu.set_active(true);
        cpu.set_tooltip_text(Some("Sort by CPU time"));
        let memory = gtk::ToggleButton::with_label("Memory");
        memory.set_group(Some(&cpu));
        memory.set_tooltip_text(Some("Sort by peak resident memory"));

        for (button, mode) in [(&cpu, SortBy::Cpu), (&memory, SortBy::Memory)] {
            let (sort, on_change) = (sort.clone(), on_change.clone());
            button.connect_toggled(move |b| {
                if b.is_active() {
                    sort.set(mode);
                    on_change(mode);
                }
            });
            toggle.append(button);
        }

        header.append(&title);
        header.append(&toggle);

        let list = gtk::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk::SelectionMode::None);
        let placeholder = gtk::Label::new(Some("No process activity in this range"));
        placeholder.add_css_class("dim-label");
        placeholder.set_margin_top(18);
        placeholder.set_margin_bottom(18);
        list.set_placeholder(Some(&placeholder));

        root.append(&header);
        root.append(&list);
        ProcPanel {
            root,
            list,
            placeholder,
            sort,
        }
    }

    pub fn sort(&self) -> SortBy {
        self.sort.get()
    }

    pub fn set_cpu(&self, procs: &[ProcUsage], meta: &Meta, range_secs: i64) {
        self.placeholder
            .set_text("No process activity in this range");
        self.list.remove_all();
        let top = procs.first().map_or(1, |p| p.ticks.max(1)) as f64;
        let capacity = (meta.ncpus.max(1) * range_secs.max(1)) as f64;
        for p in procs {
            let cpu_secs = p.ticks as f64 / meta.clk_tck.max(1) as f64;
            self.list.append(&row(
                &p.name,
                &axis::duration(cpu_secs),
                None,
                Some(&format_percent(cpu_secs / capacity * 100.0)),
                Some("Share of total CPU capacity over the range"),
                p.ticks as f64 / top,
            ));
        }
    }

    pub fn set_memory(&self, procs: &[ProcMemory], mem_total: Option<f64>) {
        self.placeholder
            .set_text("No process memory data in this range");
        self.list.remove_all();
        let top = procs.first().map_or(1, |p| p.rss_bytes.max(1)) as f64;
        let total = mem_total.filter(|&t| t > 0.0);
        for p in procs {
            let bytes = p.rss_bytes as f64;
            let pct = total.map(|t| format_percent(bytes / t * 100.0));
            self.list.append(&row(
                &p.name,
                &axis::human_bytes(bytes),
                Some("Peak summed RSS across overlapping minutes"),
                pct.as_deref(),
                Some("Summed RSS relative to total memory"),
                bytes / top,
            ));
        }
    }
}

fn row(
    name: &str,
    value: &str,
    value_tooltip: Option<&str>,
    percent: Option<&str>,
    percent_tooltip: Option<&str>,
    fraction: f64,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 6);
    row.set_margin_top(8);
    row.set_margin_bottom(10);
    row.set_margin_start(12);
    row.set_margin_end(12);

    let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name_label = gtk::Label::new(Some(name));
    name_label.set_xalign(0.0);
    name_label.set_hexpand(true);
    name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name_label.set_tooltip_text(Some(name));
    let value_label = gtk::Label::new(Some(value));
    value_label.add_css_class("numeric");
    value_label.set_tooltip_text(value_tooltip);
    line.append(&name_label);
    line.append(&value_label);

    if let Some(percent) = percent {
        let pct = gtk::Label::new(Some(percent));
        pct.add_css_class("numeric");
        pct.add_css_class("dim-label");
        pct.set_width_chars(6);
        pct.set_xalign(1.0);
        pct.set_tooltip_text(percent_tooltip);
        line.append(&pct);
    }

    let bar = gtk::ProgressBar::new();
    bar.set_fraction(fraction.clamp(0.0, 1.0));
    row.append(&line);
    row.append(&bar);
    row
}

fn format_percent(p: f64) -> String {
    if p >= 10.0 {
        format!("{p:.0}%")
    } else if p >= 0.1 {
        format!("{p:.1}%")
    } else {
        format!("{p:.2}%")
    }
}
