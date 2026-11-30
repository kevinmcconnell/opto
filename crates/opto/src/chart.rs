use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{cairo, gdk, glib, pango};

use crate::axis::{self, Format};
use crate::palette::{self, ColorRole, with_alpha};
use omarchy_theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Fill,
    Line,
    Dashed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub t: i64,
    pub value: Option<f64>,
    pub peak: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Series {
    pub label: String,
    pub points: Vec<Point>,
    pub style: Style,
    pub color: ColorRole,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum YRange {
    Fixed(f64),
    Auto,
}

#[derive(Debug, Clone, Copy, Default)]
struct Plot {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

struct Data {
    from: i64,
    to: i64,
    bucket: i64,
    series: Vec<Series>,
    breaks: Rc<[i64]>,
    y_range: YRange,
    format: Format,
    plot: Plot,
    legend: Vec<Rect>,
    focus: Option<usize>,
    pointer: Option<(f64, f64)>,
    drag: Option<(f64, f64)>,
    on_zoom: Option<Rc<dyn Fn(i64, i64)>>,
    palette: Option<Palette>,
    axis_group: Option<(AxisGroup, usize)>,
}

impl Data {
    fn x_of(&self, t: f64) -> f64 {
        let span = (self.to - self.from).max(1) as f64;
        self.plot.left + (t - self.from as f64) / span * self.plot.width
    }

    fn t_of(&self, x: f64) -> i64 {
        let span = (self.to - self.from).max(1) as f64;
        let frac = ((x - self.plot.left) / self.plot.width.max(1.0)).clamp(0.0, 1.0);
        self.from + (frac * span) as i64
    }

    fn in_plot(&self, x: f64) -> bool {
        x >= self.plot.left && x <= self.plot.left + self.plot.width
    }

    fn emphasis(&self, series: usize) -> f64 {
        match self.focus {
            Some(f) if f != series => DIM_ALPHA,
            _ => 1.0,
        }
    }

    fn draw_order(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.series.len())
            .filter(|&i| Some(i) != self.focus)
            .chain(self.focus)
    }
}

/// Charts that share one width for their y-axis labels, so a time falls at the same x in each.
#[derive(Clone, Default)]
pub struct AxisGroup(Rc<RefCell<Vec<AxisMember>>>);

struct AxisMember {
    area: glib::WeakRef<gtk::DrawingArea>,
    label_w: f64,
}

impl AxisGroup {
    fn join(&self, area: &gtk::DrawingArea) -> usize {
        let mut members = self.0.borrow_mut();
        members.push(AxisMember {
            area: area.downgrade(),
            label_w: 0.0,
        });
        members.len() - 1
    }

    /// Records one member's label width; the others redraw if it changed.
    fn record(&self, index: usize, label_w: f64) {
        let mut members = self.0.borrow_mut();
        if members[index].label_w == label_w {
            return;
        }
        members[index].label_w = label_w;
        let others: Vec<_> = members
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, m)| m.area.clone())
            .collect();
        glib::idle_add_local_once(move || {
            for area in others.iter().filter_map(|a| a.upgrade()) {
                area.queue_draw();
            }
        });
    }

    /// The widest label width among the charts on screen.
    fn widest(&self) -> f64 {
        self.0
            .borrow()
            .iter()
            .filter(|m| m.area.upgrade().is_some_and(|a| a.is_mapped()))
            .map(|m| m.label_w)
            .fold(0.0, f64::max)
    }
}

#[derive(Clone)]
pub struct TimeSeriesChart {
    area: gtk::DrawingArea,
    data: Rc<RefCell<Data>>,
}

const FILL_TOP_ALPHA: f64 = 0.35;
const FILL_BOTTOM_ALPHA: f64 = 0.05;
const LABEL_ALPHA: f64 = 0.55;
const GRID_ALPHA: f64 = 0.12;
const DIM_ALPHA: f64 = 0.25;
const LEGEND_GAP: f64 = 14.0;

impl TimeSeriesChart {
    pub fn new(format: Format, y_range: YRange) -> Self {
        let area = gtk::DrawingArea::builder()
            .content_height(150)
            .hexpand(true)
            .has_tooltip(true)
            .build();
        let data = Rc::new(RefCell::new(Data {
            from: 0,
            to: 1,
            bucket: 5,
            series: Vec::new(),
            breaks: Rc::new([]),
            y_range,
            format,
            plot: Plot::default(),
            legend: Vec::new(),
            focus: None,
            pointer: None,
            drag: None,
            on_zoom: None,
            palette: None,
            axis_group: None,
        }));
        let chart = TimeSeriesChart { area, data };
        chart.setup();
        chart
    }

    pub fn widget(&self) -> &gtk::DrawingArea {
        &self.area
    }

    /// `breaks` holds bucket times that start after a collection gap; lines never join across them.
    pub fn set_data(
        &self,
        from: i64,
        to: i64,
        bucket: i64,
        series: Vec<Series>,
        breaks: Rc<[i64]>,
    ) {
        {
            let mut d = self.data.borrow_mut();
            d.breaks = breaks;
            d.from = from;
            d.to = to.max(from + 1);
            d.bucket = bucket.max(1);
            d.series = series;
            if let Some((group, index)) = &d.axis_group {
                let layout = label_layout(&self.area);
                group.record(*index, y_axis(&d, &layout).2);
            }
        }
        self.area.queue_draw();
    }

    pub fn join_axis_group(&self, group: &AxisGroup) {
        let index = group.join(&self.area);
        self.data.borrow_mut().axis_group = Some((group.clone(), index));
    }

    pub fn connect_zoom(&self, f: impl Fn(i64, i64) + 'static) {
        self.data.borrow_mut().on_zoom = Some(Rc::new(f));
    }

    pub fn queue_draw(&self) {
        self.area.queue_draw();
    }

    pub fn set_palette(&self, palette: Option<Palette>) {
        self.data.borrow_mut().palette = palette;
        self.area.queue_draw();
    }

    fn setup(&self) {
        let data = self.data.clone();
        self.area.set_draw_func(move |area, cr, w, h| {
            draw(area, cr, w as f64, h as f64, &mut data.borrow_mut());
        });

        let motion = gtk::EventControllerMotion::new();
        let (data, area) = (self.data.clone(), self.area.clone());
        motion.connect_motion(move |_, x, y| {
            data.borrow_mut().pointer = Some((x, y));
            area.queue_draw();
        });
        let (data, area) = (self.data.clone(), self.area.clone());
        motion.connect_leave(move |_| {
            data.borrow_mut().pointer = None;
            area.queue_draw();
        });
        self.area.add_controller(motion);

        let data = self.data.clone();
        let table = RefCell::new(None::<TooltipTable>);
        self.area
            .connect_query_tooltip(move |_, x, y, keyboard, tooltip| {
                if keyboard {
                    return false;
                }
                let d = data.borrow();
                if d.series.is_empty() || !d.in_plot(x as f64) || (y as f64) < d.plot.top {
                    return false;
                }
                let mut table = table.borrow_mut();
                let table = table.get_or_insert_with(TooltipTable::new);
                table.update(&d, d.t_of(x as f64));
                tooltip.set_custom(Some(&table.grid));
                true
            });

        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        let (data, area) = (self.data.clone(), self.area.clone());
        drag.connect_drag_begin(move |_, x, _| {
            let mut d = data.borrow_mut();
            if d.in_plot(x) {
                d.drag = Some((x, x));
                area.queue_draw();
            }
        });
        let (data, area) = (self.data.clone(), self.area.clone());
        drag.connect_drag_update(move |_, dx, _| {
            let mut d = data.borrow_mut();
            if let Some((x0, _)) = d.drag {
                let max = d.plot.left + d.plot.width;
                d.drag = Some((x0, (x0 + dx).clamp(d.plot.left, max)));
                area.queue_draw();
            }
        });
        let (data, area) = (self.data.clone(), self.area.clone());
        drag.connect_drag_end(move |_, _, _| {
            let zoom = {
                let mut d = data.borrow_mut();
                let Some((x0, x1)) = d.drag.take() else {
                    return;
                };
                area.queue_draw();
                let (a, b) = (x0.min(x1), x0.max(x1));
                if b - a < 8.0 {
                    return;
                }
                let (from, to) = (d.t_of(a), d.t_of(b));
                d.on_zoom.clone().map(|f| (f, from, to))
            };
            if let Some((f, from, to)) = zoom {
                f(from, to);
            }
        });
        self.area.add_controller(drag);
    }
}

fn set_color(cr: &cairo::Context, c: &gdk::RGBA) {
    cr.set_source_rgba(
        c.red() as f64,
        c.green() as f64,
        c.blue() as f64,
        c.alpha() as f64,
    );
}

fn label_layout(area: &gtk::DrawingArea) -> pango::Layout {
    let layout = area.create_pango_layout(None);
    let mut font = area.pango_context().font_description().unwrap_or_default();
    let small = (font.size() as f64 * 0.85) as i32;
    if font.is_size_absolute() {
        font.set_absolute_size(small as f64);
    } else {
        font.set_size(small);
    }
    layout.set_font_description(Some(&font));
    layout
}

/// The top of the y axis, its ticks, and the width of their widest label.
fn y_axis(d: &Data, layout: &pango::Layout) -> (f64, Vec<f64>, f64) {
    let data_max = d
        .series
        .iter()
        .flat_map(|s| s.points.iter().filter_map(|p| p.value))
        .fold(0.0f64, f64::max);
    let (top_value, ticks) = match d.y_range {
        YRange::Fixed(max) => (max, axis::fixed_ticks(max)),
        YRange::Auto => axis::y_ticks(data_max, d.format),
    };
    let label_w = ticks
        .iter()
        .map(|&v| {
            layout.set_text(&d.format.format(v));
            layout.pixel_size().0 as f64
        })
        .fold(0.0, f64::max);
    (top_value, ticks, label_w)
}

fn draw(area: &gtk::DrawingArea, cr: &cairo::Context, width: f64, height: f64, d: &mut Data) {
    let fg = area.color();
    let hc = adw::StyleManager::default().is_high_contrast();
    let line_width = if hc { 2.5 } else { 1.75 };

    let layout = label_layout(area);
    layout.set_text("0");
    let text_h = layout.pixel_size().1 as f64;

    d.legend = if d.series.len() > 1 {
        legend_entries(&layout, d, width, text_h)
    } else {
        Vec::new()
    };
    d.focus = d.pointer.and_then(|(x, y)| legend_hit(&d.legend, x, y));
    let legend_h = d.legend.last().map_or(0.0, |last| last.y + last.h + 2.0);
    draw_legend(cr, &layout, d, fg, text_h);

    let (top_value, ticks, label_w) = y_axis(d, &layout);
    let labels: Vec<String> = ticks.iter().map(|&v| d.format.format(v)).collect();
    let label_w = match &d.axis_group {
        Some((group, index)) => {
            group.record(*index, label_w);
            group.widest().max(label_w)
        }
        None => label_w,
    };

    d.plot = Plot {
        left: (label_w + 10.0).round(),
        top: legend_h + (text_h / 2.0).ceil(),
        width: (width - label_w - 10.0 - 8.0).max(1.0),
        height: (height - legend_h - text_h * 1.5 - 8.0).max(1.0),
    };
    let p = d.plot;
    let bottom = p.top + p.height;
    let y_of = |v: f64| bottom - (v / top_value).clamp(0.0, 1.05) * p.height;

    cr.set_line_width(1.0);
    for (v, label) in ticks.iter().zip(&labels) {
        let y = y_of(*v).round() + 0.5;
        set_color(cr, &with_alpha(fg, GRID_ALPHA));
        cr.move_to(p.left, y);
        cr.line_to(p.left + p.width, y);
        let _ = cr.stroke();

        layout.set_text(label);
        let (lw, lh) = layout.pixel_size();
        set_color(cr, &with_alpha(fg, LABEL_ALPHA));
        cr.move_to(p.left - 6.0 - lw as f64, y - lh as f64 / 2.0);
        pangocairo::functions::show_layout(cr, &layout);
    }

    draw_time_axis(cr, &layout, d, fg, bottom);

    cr.save().ok();
    cr.rectangle(p.left, p.top - 2.0, p.width, p.height + 2.0);
    cr.clip();
    for i in d.draw_order() {
        let s = &d.series[i];
        let color = palette::resolve(s.color, d.palette.as_ref(), fg);
        draw_series(
            cr,
            d,
            s,
            with_alpha(color, d.emphasis(i)),
            line_width,
            &y_of,
            bottom,
        );
    }
    cr.restore().ok();

    if let Some((x, _)) = d.pointer.filter(|&(x, y)| d.in_plot(x) && y >= p.top) {
        let x = x.round() + 0.5;
        set_color(cr, &with_alpha(fg, 0.35));
        cr.set_line_width(1.0);
        cr.move_to(x, p.top);
        cr.line_to(x, bottom);
        let _ = cr.stroke();
    }

    if let Some((x0, x1)) = d.drag {
        let accent = palette::resolve(ColorRole::Accent, d.palette.as_ref(), fg);
        set_color(cr, &with_alpha(accent, 0.2));
        cr.rectangle(x0.min(x1), p.top, (x1 - x0).abs(), p.height);
        let _ = cr.fill();
    }
}

fn swatch_size(text_h: f64) -> f64 {
    (text_h * 0.6).round()
}

fn legend_entries(layout: &pango::Layout, d: &Data, width: f64, text_h: f64) -> Vec<Rect> {
    let swatch = swatch_size(text_h);
    let row_h = text_h + 4.0;
    let (mut x, mut y) = (4.0, 0.0);
    d.series
        .iter()
        .map(|s| {
            layout.set_text(&s.label);
            let w = swatch + 5.0 + layout.pixel_size().0 as f64;
            if x > 4.0 && x + w + LEGEND_GAP > width {
                x = 4.0;
                y += row_h;
            }
            let entry = Rect { x, y, w, h: row_h };
            x += w + LEGEND_GAP;
            entry
        })
        .collect()
}

fn legend_hit(legend: &[Rect], x: f64, y: f64) -> Option<usize> {
    let half = LEGEND_GAP / 2.0;
    legend.iter().position(|r| {
        let hit = Rect {
            x: r.x - half,
            w: r.w + LEGEND_GAP,
            ..*r
        };
        hit.contains(x, y)
    })
}

fn draw_legend(cr: &cairo::Context, layout: &pango::Layout, d: &Data, fg: gdk::RGBA, text_h: f64) {
    let swatch = swatch_size(text_h);
    for (i, (s, entry)) in d.series.iter().zip(&d.legend).enumerate() {
        let emphasis = d.emphasis(i);
        let color = palette::resolve(s.color, d.palette.as_ref(), fg);
        set_color(cr, &with_alpha(color, emphasis));
        rounded_rect(
            cr,
            entry.x,
            entry.y + (text_h - swatch) / 2.0,
            swatch,
            swatch,
            2.0,
        );
        let _ = cr.fill();
        layout.set_text(&s.label);
        set_color(cr, &with_alpha(fg, 0.75 * emphasis));
        cr.move_to(entry.x + swatch + 5.0, entry.y);
        pangocairo::functions::show_layout(cr, layout);
    }
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

fn local_offset() -> i64 {
    glib::DateTime::now_local()
        .map(|t| t.utc_offset().as_seconds())
        .unwrap_or(0)
}

fn format_local(t: i64, fmt: &str) -> String {
    glib::DateTime::from_unix_local(t)
        .ok()
        .and_then(|dt| dt.format(fmt).ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn draw_time_axis(
    cr: &cairo::Context,
    layout: &pango::Layout,
    d: &Data,
    fg: gdk::RGBA,
    bottom: f64,
) {
    let p = d.plot;
    let span = d.to - d.from;
    let step = axis::time_step(span, (p.width / 90.0) as i64);
    let offset = local_offset();
    set_color(cr, &with_alpha(fg, LABEL_ALPHA));
    let mut last_right = f64::NEG_INFINITY;
    for t in axis::time_ticks(d.from, d.to, step, offset) {
        let midnight = (t + offset).rem_euclid(86400) == 0;
        let label = if step >= 86400 || (midnight && span > 86400) {
            format_local(t, "%a %-e")
        } else {
            format_local(t, "%H:%M")
        };
        layout.set_text(&label);
        let lw = layout.pixel_size().0 as f64;
        let x = (d.x_of(t as f64) - lw / 2.0).clamp(0.0, p.left + p.width - lw);
        if x < last_right + 8.0 {
            continue;
        }
        cr.move_to(x, bottom + 4.0);
        pangocairo::functions::show_layout(cr, layout);
        last_right = x + lw;
    }
}

fn segments(d: &Data, s: &Series, y_of: &impl Fn(f64) -> f64) -> Vec<Vec<(f64, f64)>> {
    let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut current: Vec<(f64, f64)> = Vec::new();
    let mut prev_t: Option<i64> = None;
    let half = d.bucket as f64 / 2.0;
    for &Point { t, value, .. } in &s.points {
        let gap =
            prev_t.is_some_and(|pt| t - pt > 3 * d.bucket || d.breaks.binary_search(&t).is_ok());
        if (value.is_none() || gap) && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        if let Some(v) = value {
            current.push((d.x_of(t as f64 + half), y_of(v)));
        }
        prev_t = Some(t);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn draw_series(
    cr: &cairo::Context,
    d: &Data,
    s: &Series,
    color: gdk::RGBA,
    line_width: f64,
    y_of: &impl Fn(f64) -> f64,
    bottom: f64,
) {
    cr.set_line_join(cairo::LineJoin::Round);
    cr.set_line_cap(cairo::LineCap::Round);
    for seg in segments(d, s, y_of) {
        let path = |cr: &cairo::Context| {
            if seg.len() == 1 {
                cr.move_to(seg[0].0 - 1.0, seg[0].1);
                cr.line_to(seg[0].0 + 1.0, seg[0].1);
            } else {
                cr.move_to(seg[0].0, seg[0].1);
                for &(x, y) in &seg[1..] {
                    cr.line_to(x, y);
                }
            }
        };

        if s.style == Style::Fill {
            path(cr);
            let (first, last) = (seg[0].0, seg[seg.len() - 1].0);
            cr.line_to(if seg.len() == 1 { first + 1.0 } else { last }, bottom);
            cr.line_to(if seg.len() == 1 { first - 1.0 } else { first }, bottom);
            cr.close_path();
            let gradient = cairo::LinearGradient::new(0.0, d.plot.top, 0.0, bottom);
            let (r, g, b) = (
                color.red() as f64,
                color.green() as f64,
                color.blue() as f64,
            );
            let a = color.alpha() as f64;
            gradient.add_color_stop_rgba(0.0, r, g, b, FILL_TOP_ALPHA * a);
            gradient.add_color_stop_rgba(1.0, r, g, b, FILL_BOTTOM_ALPHA * a);
            let _ = cr.set_source(&gradient);
            let _ = cr.fill();
        }

        path(cr);
        set_color(cr, &color);
        match s.style {
            Style::Dashed => {
                cr.set_line_width(1.0);
                cr.set_dash(&[4.0, 4.0], 0.0);
            }
            Style::Line => cr.set_line_width(line_width * 0.75),
            Style::Fill => cr.set_line_width(line_width),
        }
        let _ = cr.stroke();
        cr.set_dash(&[], 0.0);
    }
}

fn point_at(s: &Series, t: i64, bucket: i64) -> Option<Point> {
    let i = s.points.partition_point(|p| p.t <= t);
    let p = *s.points.get(i.checked_sub(1)?)?;
    (t - p.t < bucket).then_some(p)
}

/// The value and peak columns of a series' tooltip row; the peak column is
/// empty when there is no value or no peak.
fn value_cells(p: Option<Point>, format: Format) -> (String, String) {
    let Some(value) = p.and_then(|p| p.value) else {
        return ("–".to_string(), String::new());
    };
    let peak = p
        .and_then(|p| p.peak)
        .map_or(String::new(), |v| format!("max {}", format.format(v)));
    (format.format(value), peak)
}

fn tooltip_title(d: &Data, t: i64) -> String {
    let fmt = if d.to - d.from > 86400 {
        "%a %-e %b, %H:%M:%S"
    } else {
        "%H:%M:%S"
    };
    format_local(t, fmt)
}

/// The tooltip's table, kept from one query to the next so that only the
/// text changes as the pointer moves.
struct TooltipTable {
    grid: gtk::Grid,
    title: gtk::Label,
    rows: Vec<[gtk::Label; 3]>,
}

impl TooltipTable {
    fn new() -> Self {
        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(2)
            .build();
        let title = gtk::Label::builder().xalign(0.0).build();
        title.set_attributes(Some(&tabular(true)));
        grid.attach(&title, 0, 0, 3, 1);
        TooltipTable {
            grid,
            title,
            rows: Vec::new(),
        }
    }

    fn update(&mut self, d: &Data, t: i64) {
        let t = t.div_euclid(d.bucket) * d.bucket;
        self.title.set_text(&tooltip_title(d, t));
        while self.rows.len() > d.series.len() {
            for label in self.rows.pop().unwrap() {
                self.grid.remove(&label);
            }
        }
        while self.rows.len() < d.series.len() {
            let row = self.rows.len() as i32 + 1;
            let cells = [0.0, 1.0, 1.0].map(|xalign| {
                let label = gtk::Label::builder().xalign(xalign).build();
                label.set_attributes(Some(&tabular(false)));
                label
            });
            for (column, label) in cells.iter().enumerate() {
                self.grid.attach(label, column as i32, row, 1, 1);
            }
            self.rows.push(cells);
        }
        for (s, [label, value, peak]) in d.series.iter().zip(&self.rows) {
            let (value_text, peak_text) = value_cells(point_at(s, t, d.bucket), d.format);
            label.set_text(&s.label);
            value.set_text(&value_text);
            peak.set_text(&peak_text);
        }
    }
}

fn tabular(bold: bool) -> pango::AttrList {
    let attrs = pango::AttrList::new();
    attrs.insert(pango::AttrFontFeatures::new("tnum"));
    if bold {
        attrs.insert(pango::AttrInt::new_weight(pango::Weight::Bold));
    }
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(bucket: i64, breaks: &[i64]) -> Data {
        Data {
            from: 0,
            to: 1000,
            bucket,
            series: Vec::new(),
            breaks: breaks.into(),
            y_range: YRange::Auto,
            format: Format::Percent,
            plot: Plot {
                left: 0.0,
                top: 0.0,
                width: 1000.0,
                height: 100.0,
            },
            legend: Vec::new(),
            focus: None,
            pointer: None,
            drag: None,
            on_zoom: None,
            palette: None,
            axis_group: None,
        }
    }

    fn lengths(d: &Data, points: Vec<(i64, Option<f64>)>) -> Vec<usize> {
        let s = Series {
            label: String::new(),
            points: points
                .into_iter()
                .map(|(t, value)| Point {
                    t,
                    value,
                    peak: None,
                })
                .collect(),
            style: Style::Line,
            color: ColorRole::Accent,
        };
        segments(d, &s, &|v| v).iter().map(Vec::len).collect()
    }

    #[test]
    fn lines_break_at_nulls_wide_gaps_and_marked_buckets() {
        let pts = |ts: &[i64]| ts.iter().map(|&t| (t, Some(1.0))).collect::<Vec<_>>();
        assert_eq!(lengths(&data(10, &[]), pts(&[0, 10, 20, 30])), vec![4]);
        assert_eq!(lengths(&data(10, &[]), pts(&[0, 10, 50, 60])), vec![2, 2]);
        assert_eq!(lengths(&data(10, &[20]), pts(&[0, 10, 20, 30])), vec![2, 2]);
        assert_eq!(
            lengths(
                &data(10, &[]),
                vec![(0, Some(1.0)), (10, None), (20, Some(1.0))]
            ),
            vec![1, 1]
        );
    }

    #[test]
    fn focused_series_draws_last_and_others_dim() {
        let mut d = data(10, &[]);
        d.series = (0..3)
            .map(|_| Series {
                label: String::new(),
                points: Vec::new(),
                style: Style::Line,
                color: ColorRole::Accent,
            })
            .collect();
        assert_eq!(d.draw_order().collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(d.emphasis(0), 1.0);

        d.focus = Some(1);
        assert_eq!(d.draw_order().collect::<Vec<_>>(), vec![0, 2, 1]);
        assert_eq!(d.emphasis(1), 1.0);
        assert_eq!(d.emphasis(0), DIM_ALPHA);
    }

    #[test]
    fn legend_gap_goes_to_the_nearest_entry() {
        let row = |x, w| Rect {
            x,
            y: 0.0,
            w,
            h: 10.0,
        };
        let legend = [row(4.0, 40.0), row(58.0, 30.0)];
        assert_eq!(legend_hit(&legend, 20.0, 5.0), Some(0));
        assert_eq!(legend_hit(&legend, 50.0, 5.0), Some(0));
        assert_eq!(legend_hit(&legend, 52.0, 5.0), Some(1));
        assert_eq!(legend_hit(&legend, 70.0, 5.0), Some(1));
        assert_eq!(legend_hit(&legend, 96.0, 5.0), None);
        assert_eq!(legend_hit(&legend, 20.0, 12.0), None);
    }

    #[test]
    fn tooltip_cells_always_name_the_peak() {
        let cells = |value, peak| value_cells(Some(Point { t: 0, value, peak }), Format::Percent);
        let owned = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(cells(Some(4.0), Some(84.0)), owned("4%", "max 84%"));
        assert_eq!(cells(Some(40.0), Some(40.2)), owned("40%", "max 40%"));
        assert_eq!(cells(Some(4.0), None), owned("4%", ""));
        assert_eq!(cells(None, Some(84.0)), owned("–", ""));
        assert_eq!(value_cells(None, Format::Percent), owned("–", ""));
    }
}
