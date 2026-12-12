//! Signal Bench results for completed attempts and inspected local sessions.

use crate::results::{ResultView, Results};
use crate::ui::{Tokens, heading, mono, tokens};
use egui::{
    Align, Align2, FontId, Frame, Label, Margin, Painter, Pos2, Rect, RichText, Sense, Stroke, Ui,
    pos2, vec2,
};
use serde_json::Value;
use std::path::PathBuf;

const MISSING: &str = "—";
const TABLE_ROW_HEIGHT: f32 = 25.0;

pub(crate) enum ResultsAction {
    None,
    Back,
    Refresh,
    Load(PathBuf),
    Export(PathBuf),
}

pub(crate) fn home(ui: &mut Ui, results: &Results) -> ResultsAction {
    let mut action = ResultsAction::None;
    if results.recent.is_empty() {
        ui.label("No saved results.");
    }
    for session in results.recent.iter().take(4) {
        ui.horizontal_wrapped(|ui| {
            let response =
                ui.add_enabled(!results.busy(), egui::Button::new(&session.scenario_label));
            if response.on_hover_text(&session.id).clicked() {
                action = ResultsAction::Load(session.directory.clone());
            }
            ui.label(mono(count(session.score), 14.0));
            if let Some(time) = &session.started_at {
                ui.weak(time);
            }
        });
    }
    action
}

pub(crate) fn show(ui: &mut Ui, results: &mut Results) -> ResultsAction {
    let theme = tokens();
    if ui.button("‹ Back to Home").clicked() {
        return ResultsAction::Back;
    }
    ui.add_space(theme.space[2]);
    if let Some(result) = &results.current {
        result_header(ui, result, theme);
        if let Some(analysis) = result
            .analysis
            .as_ref()
            .filter(|analysis| analysis["summary"].is_object())
        {
            if result.scenario == "flick.static" {
                flick_results(ui, analysis, theme);
            } else if result.scenario.starts_with("tracking.") {
                tracking_results(ui, analysis, theme);
            }
        }
        if let Some(error) = &result.analysis_error {
            ui.label(RichText::new(error).color(theme.warning));
        }
    } else {
        ui.label(heading("Results", 46.0));
        ui.weak("Select a saved recording to view its replay and analysis.");
    }
    ui.add_space(theme.space[4]);
    session_files(ui, results, theme)
}

fn result_header(ui: &mut Ui, result: &ResultView, theme: &Tokens) {
    let attempt = result.attempt.as_ref();
    let summary = result
        .analysis
        .as_ref()
        .map(|analysis| &analysis["summary"]);
    let tracking = result.scenario.starts_with("tracking.");
    let headline = |ui: &mut Ui| {
        ui.label(heading(format!("{} results", result.scenario_label), 46.0));
        let replay = if result.directory.is_none() {
            ""
        } else if result.verified {
            " · Replay verified"
        } else {
            " · Replay unverified"
        };
        ui.weak(format!("{}{replay} · {}", result.source, result.completion));
        ui.horizontal(|ui| {
            ui.label(mono(count(attempt.and_then(|take| take.score)), 55.0).color(theme.ice));
            ui.weak("Score · points");
        });
    };
    let elapsed = attempt.and_then(|take| take.elapsed_s);
    let readings = if tracking {
        [
            (
                "Time on target",
                ratio(
                    summary
                        .and_then(|s| s["time_on_target"].as_f64())
                        .or_else(|| attempt.and_then(|a| a.time_on_target)),
                ),
            ),
            ("Elapsed", measurement(elapsed, 1.0, 3, " s")),
            (
                "RMS error",
                measurement(
                    summary.and_then(|s| s["rms_error_rad"].as_f64()),
                    1e3,
                    3,
                    " mrad",
                ),
            ),
            (
                "Tracking lag",
                measurement(summary.and_then(|s| s["lag_ns"].as_f64()), 1e-6, 0, " ms"),
            ),
        ]
    } else {
        [
            (
                "Accuracy",
                ratio(
                    attempt
                        .and_then(|a| a.accuracy)
                        .or_else(|| summary.and_then(|s| s["accuracy"].as_f64())),
                ),
            ),
            (
                "Hits / shots",
                attempt.map_or_else(
                    || MISSING.to_owned(),
                    |a| format!("{} / {}", count(Some(a.hits)), count(Some(a.shots))),
                ),
            ),
            ("Elapsed", measurement(elapsed, 1.0, 3, " s")),
            (
                "Mean error",
                measurement(
                    summary
                        .and_then(|s| s["mean_angular_error_rad"].as_f64())
                        .or_else(|| attempt.and_then(|a| a.mean_error_rad)),
                    1e3,
                    3,
                    " mrad",
                ),
            ),
        ]
    };
    if ui.available_width() >= 930.0 {
        ui.columns(2, |cols| {
            headline(&mut cols[0]);
            cols[1].add_space(28.0);
            key_readings(&mut cols[1], &readings);
        });
    } else {
        headline(ui);
        key_readings(ui, &readings);
    }
    ui.add_space(theme.space[4]);
}

fn key_readings(ui: &mut Ui, readings: &[(&str, String); 4]) {
    let columns = if ui.available_width() >= 420.0 { 4 } else { 2 };
    ui.separator();
    for row in readings.chunks(columns) {
        ui.columns(columns, |areas| {
            for (area, (label, value)) in areas.iter_mut().zip(row) {
                area.weak(*label);
                area.label(mono(value.clone(), 17.0));
            }
        });
    }
    ui.separator();
}

fn session_files(ui: &mut Ui, results: &Results, theme: &Tokens) -> ResultsAction {
    let mut action = ResultsAction::None;
    panel(ui, theme, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(heading("Session files", 24.0));
            if let Some(directory) = results
                .current
                .as_ref()
                .and_then(|result| result.directory.as_ref())
                && ui
                    .add_enabled(!results.busy(), egui::Button::new("Export session"))
                    .clicked()
            {
                action = ResultsAction::Export(directory.clone());
            }
            if ui
                .add_enabled(!results.busy(), egui::Button::new("Refresh recordings"))
                .clicked()
            {
                action = ResultsAction::Refresh;
            }
        });
        if let Some(result) = &results.current {
            ui.weak(&result.source);
            if let Some(id) = &result.id {
                ui.add(Label::new(mono(id.clone(), 13.0)).selectable(true));
            }
        }
        if results.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Working with local recordings…");
            });
        }
        if let Some((notice, error)) = &results.notice {
            ui.label(RichText::new(notice).color(if *error { theme.error } else { theme.soft }));
        }
        if !results.recent.is_empty() {
            ui.add_space(theme.space[1]);
            ui.strong("Local recordings");
        }
        for session in &results.recent {
            ui.horizontal_wrapped(|ui| {
                let selected = results
                    .current
                    .as_ref()
                    .and_then(|result| result.id.as_deref())
                    == Some(session.id.as_str());
                if ui
                    .add_enabled(
                        !results.busy(),
                        egui::Button::selectable(selected, &session.scenario_label),
                    )
                    .clicked()
                {
                    action = ResultsAction::Load(session.directory.clone());
                }
                ui.label(mono(session.id.clone(), 12.0).color(theme.muted));
            });
        }
    });
    action
}

fn flick_results(ui: &mut Ui, analysis: &Value, theme: &Tokens) {
    let summary = &analysis["summary"];
    let sectors = summary["directional_bias"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let shots = analysis["shots"].as_array().map_or(&[][..], Vec::as_slice);
    let fitts = &summary["fitts_throughput"];
    let total = summary["shots"].as_u64().unwrap_or(shots.len() as u64);
    ui.label(heading("Static-flick analysis", 25.0));
    if summary["shots_with_trajectory"]
        .as_u64()
        .is_some_and(|count| count > 0)
    {
        ui.weak("Trajectory timing uses the simulation clock.");
    }
    let bias = |ui: &mut Ui| {
        panel(ui, theme, |ui| {
            ui.label(heading("Directional bias", 20.0));
            bias_plot(ui, sectors, theme);
        })
    };
    let endpoint = |ui: &mut Ui| {
        panel(ui, theme, |ui| {
            ui.label(heading("Endpoint error", 20.0));
            endpoint_plot(ui, shots, total, theme);
        })
    };
    let throughput = |ui: &mut Ui| {
        panel(ui, theme, |ui| {
            ui.label(heading("Fitts throughput", 20.0));
            fitts_plot(ui, fitts, shots, theme);
        })
    };
    if ui.available_width() >= 840.0 {
        ui.columns(3, |cols| {
            bias(&mut cols[0]);
            endpoint(&mut cols[1]);
            throughput(&mut cols[2]);
        });
    } else {
        bias(ui);
        endpoint(ui);
        throughput(ui);
    }
    ui.add_space(theme.space[3]);
    flick_measurements(ui, summary);
    ui.add_space(theme.space[3]);
    bias_table(ui, sectors, theme);
    ui.add_space(theme.space[3]);
    shot_table(ui, shots, total, theme);
}

fn tracking_results(ui: &mut Ui, analysis: &Value, theme: &Tokens) {
    let summary = &analysis["summary"];
    ui.label(heading("Tracking analysis", 25.0));
    let lag = |ui: &mut Ui| {
        panel(ui, theme, |ui| {
            ui.label(heading("Tracking lag", 20.0));
            lag_plot(ui, summary, theme);
            ui.weak("Positive lag means the aim follows the target on the simulation clock.");
        })
    };
    let readings = |ui: &mut Ui| {
        panel(ui, theme, |ui| {
            ui.label(heading("Tracking measurements", 20.0));
            measurement_list(
                ui,
                "tracking-readings",
                [
                    ("Tracking samples", count(summary["samples"].as_u64())),
                    (
                        "Samples on target",
                        count(summary["on_target_samples"].as_u64()),
                    ),
                    ("RMS aim error", degrees(summary, "rms_error_rad")),
                    ("Time on target", ratio(summary["time_on_target"].as_f64())),
                    (
                        "Tracking lag",
                        measurement(summary["lag_ns"].as_f64(), 1e-6, 0, " ms"),
                    ),
                    (
                        "Lag correlation",
                        measurement(summary["lag_correlation"].as_f64(), 1.0, 3, ""),
                    ),
                    (
                        "Lag sample interval",
                        milliseconds(summary, "lag_sample_interval_ns", 1),
                    ),
                ],
            );
        })
    };
    if ui.available_width() >= 580.0 {
        ui.columns(2, |cols| {
            lag(&mut cols[0]);
            readings(&mut cols[1]);
        });
    } else {
        lag(ui);
        readings(ui);
    }
}

fn panel(ui: &mut Ui, theme: &Tokens, contents: impl FnOnce(&mut Ui)) {
    let width = ui.available_width();
    Frame::new()
        .fill(theme.base)
        .stroke(Stroke::new(1.0, theme.line))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width((width - 26.0).max(0.0));
            contents(ui);
        });
}

fn flick_measurements(ui: &mut Ui, summary: &Value) {
    ui.label(heading("Flick measurements", 20.0));
    let stats = [
        (
            "Hits / shots",
            format!(
                "{} / {}",
                count(summary["hits"].as_u64()),
                count(summary["shots"].as_u64())
            ),
        ),
        ("Accuracy", ratio(summary["accuracy"].as_f64())),
        (
            "Mean angle to target",
            degrees(summary, "mean_angular_error_rad"),
        ),
        (
            "Mean along-axis error",
            degrees(summary, "mean_endpoint_along_rad"),
        ),
        (
            "Mean across-axis error",
            degrees(summary, "mean_endpoint_across_rad"),
        ),
        (
            "Shot paths measured",
            format!(
                "{} / {}",
                count(summary["shots_with_trajectory"].as_u64()),
                count(summary["shots"].as_u64())
            ),
        ),
        (
            "Mean spawn to onset",
            milliseconds(summary, "mean_spawn_to_onset_ns", 1),
        ),
        (
            "Mean onset to shot",
            milliseconds(summary, "mean_movement_time_ns", 1),
        ),
        (
            "Mean peak overshoot",
            degrees(summary, "mean_peak_overshoot_rad"),
        ),
        (
            "Mean corrective bursts",
            measurement(summary["mean_corrective_bursts"].as_f64(), 1.0, 1, ""),
        ),
    ];
    if ui.available_width() >= 570.0 {
        ui.columns(2, |cols| {
            measurement_list(
                &mut cols[0],
                "flick-readings-left",
                stats[..5].iter().cloned(),
            );
            measurement_list(
                &mut cols[1],
                "flick-readings-right",
                stats[5..].iter().cloned(),
            );
        });
    } else {
        measurement_list(ui, "flick-readings", stats);
    }
}

fn measurement_list(
    ui: &mut Ui,
    id: &str,
    stats: impl IntoIterator<Item = (&'static str, String)>,
) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing(vec2(12.0, 4.0))
        .show(ui, |ui| {
            for (label, value) in stats {
                ui.weak(label);
                ui.label(mono(value, 13.0));
                ui.end_row();
            }
        });
}

fn count(value: Option<u64>) -> String {
    value.map_or_else(
        || MISSING.to_owned(),
        |value| {
            let digits = value.to_string();
            let first = (digits.len() - 1) % 3 + 1;
            let mut grouped = digits[..first].to_owned();
            for offset in (first..digits.len()).step_by(3) {
                grouped.push(',');
                grouped.push_str(&digits[offset..offset + 3]);
            }
            grouped
        },
    )
}

fn measurement(value: Option<f64>, scale: f64, precision: usize, suffix: &str) -> String {
    value.filter(|value| value.is_finite()).map_or_else(
        || MISSING.to_owned(),
        |value| format!("{:.*}{suffix}", precision, value * scale),
    )
}

fn ratio(value: Option<f64>) -> String {
    measurement(value, 100.0, 1, "%")
}

fn degrees(value: &Value, field: &str) -> String {
    measurement(value[field].as_f64(), 180.0 / std::f64::consts::PI, 3, "°")
}

fn milliseconds(value: &Value, field: &str, precision: usize) -> String {
    measurement(value[field].as_f64(), 1e-6, precision, " ms")
}

fn on_plot(ui: &mut Ui, height: f32) -> (Rect, Painter) {
    let (response, painter) =
        ui.allocate_painter(vec2(ui.available_width(), height), Sense::hover());
    (response.rect, painter)
}

fn paint_label(
    painter: &Painter,
    where_: Pos2,
    align: Align2,
    text: impl ToString,
    theme: &Tokens,
) {
    painter.text(where_, align, text, FontId::monospace(11.0), theme.soft);
}

fn generous_limit(value: f64) -> f64 {
    if value <= 0.0 {
        return 1.0;
    }
    let step = 10_f64.powf(value.log10().floor());
    (value / step).ceil() * step
}

fn tick(value: f64) -> String {
    if value != 0.0 && value.abs() < 0.001 {
        return format!("{value:.1e}");
    }
    let precision = if value.abs() >= 1.0 { 2 } else { 3 };
    format!("{value:.precision$}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn bias_plot(ui: &mut Ui, sectors: &[Value], theme: &Tokens) {
    let means = sectors.iter().flat_map(|sector| {
        [
            sector["mean_along_rad"].as_f64(),
            sector["mean_across_rad"].as_f64(),
        ]
    });
    let intervals = sectors.iter().flat_map(|sector| {
        ["along_ci95_rad", "across_ci95_rad"]
            .into_iter()
            .flat_map(|side| [sector[side][0].as_f64(), sector[side][1].as_f64()])
    });
    let Some(maximum) = means
        .chain(intervals)
        .flatten()
        .map(|value| value.abs() * 1e3)
        .reduce(f64::max)
    else {
        ui.weak("No measurable directional endpoints.");
        return;
    };
    let domain = generous_limit(maximum);
    let (rect, painter) = on_plot(ui, 163.0);
    let radius = (rect.width() * 0.19).min(60.0);
    for (column, axis, name) in [
        (0.25, "along", "Along path"),
        (0.75, "across", "Across path"),
    ] {
        let center = pos2(rect.left() + rect.width() * column, rect.center().y + 3.0);
        paint_label(
            &painter,
            pos2(center.x, rect.top()),
            Align2::CENTER_TOP,
            name,
            theme,
        );
        polar(&painter, center, radius, sectors, axis, domain, theme);
    }
    ui.weak(format!(
        "Signed error (mrad) · inner −{} · outer +{}",
        tick(domain),
        tick(domain)
    ));
    ui.weak("Dashed ring · zero. Capped line · 95% CI. Open marker · one shot.");
}

fn polar(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    sectors: &[Value],
    axis: &str,
    domain: f64,
    theme: &Tokens,
) {
    let grid = Stroke::new(0.75, theme.chart_grid);
    let zero = Stroke::new(1.0, theme.chart_zero);
    let accent = Stroke::new(1.25, theme.ice);
    let mean = format!("mean_{axis}_rad");
    let interval = format!("{axis}_ci95_rad");
    let zero_radius = radius * 0.625;
    let to_radius = |value: f64| zero_radius + radius * 0.375 * (value * 1e3 / domain) as f32;
    for scale in [0.25, 0.4375, 0.8125, 1.0] {
        painter.circle_stroke(center, radius * scale, grid);
    }
    for step in 0..28 {
        let theta = std::f32::consts::TAU * step as f32 / 28.0;
        let tail = theta + std::f32::consts::TAU * 0.55 / 28.0;
        painter.line_segment(
            [
                center + egui::Vec2::angled(theta) * zero_radius,
                center + egui::Vec2::angled(tail) * zero_radius,
            ],
            zero,
        );
    }
    for (index, direction) in ["E", "NE", "N", "NW", "W", "SW", "S", "SE"]
        .into_iter()
        .enumerate()
    {
        let ray = egui::Vec2::angled(-std::f32::consts::FRAC_PI_4 * index as f32);
        painter.line_segment([center, center + ray * radius], grid);
        paint_label(
            painter,
            center + ray * (radius + 12.0),
            Align2::CENTER_CENTER,
            direction,
            theme,
        );
        let Some(sector) = sectors.get(index) else {
            continue;
        };
        let Some(value) = sector[mean.as_str()].as_f64() else {
            continue;
        };
        let bounds = &sector[interval.as_str()];
        let mark = center + ray * to_radius(value);
        if let (Some(lower), Some(upper)) = (bounds[0].as_f64(), bounds[1].as_f64()) {
            let a = center + ray * to_radius(lower);
            let b = center + ray * to_radius(upper);
            let cap = ray.rot90() * 3.0;
            painter.line_segment([a, b], accent);
            painter.line_segment([a - cap, a + cap], accent);
            painter.line_segment([b - cap, b + cap], accent);
            painter.circle_filled(mark, 2.8, theme.ice);
        } else {
            painter.circle_stroke(mark, 2.7, accent);
        }
    }
}

fn endpoint_plot(ui: &mut Ui, shots: &[Value], total: u64, theme: &Tokens) {
    let points = shots.iter().filter_map(|shot| {
        Some((
            shot["yaw_error_rad"].as_f64()? * 1e3,
            shot["pitch_error_rad"].as_f64()? * 1e3,
            shot["hit"].as_bool()?,
        ))
    });
    let Some(maximum) = points
        .clone()
        .map(|(x, y, _)| x.abs().max(y.abs()))
        .reduce(f64::max)
    else {
        ui.weak("No shots with a measurable target endpoint.");
        return;
    };
    let domain = generous_limit(maximum);
    let (rect, painter) = on_plot(ui, 190.0);
    let area = Rect::from_min_max(rect.min + vec2(48.0, 9.0), rect.max - vec2(21.0, 35.0));
    let to_point = |x: f64, y: f64| {
        pos2(
            area.center().x + (x / domain) as f32 * area.width() / 2.0,
            area.center().y - (y / domain) as f32 * area.height() / 2.0,
        )
    };
    for frac in [-1.0, -0.5, 0.0, 0.5, 1.0] {
        let at = to_point(domain * frac, domain * frac);
        let stroke = Stroke::new(
            0.9,
            if frac == 0.0 {
                theme.chart_zero
            } else {
                theme.chart_grid
            },
        );
        painter.line_segment([pos2(at.x, area.top()), pos2(at.x, area.bottom())], stroke);
        painter.line_segment([pos2(area.left(), at.y), pos2(area.right(), at.y)], stroke);
        let label = tick(domain * frac);
        paint_label(
            &painter,
            pos2(at.x, area.bottom() + 4.0),
            Align2::CENTER_TOP,
            &label,
            theme,
        );
        paint_label(
            &painter,
            pos2(area.left() - 5.0, at.y),
            Align2::RIGHT_CENTER,
            &label,
            theme,
        );
    }
    paint_label(
        &painter,
        pos2(area.center().x, rect.bottom()),
        Align2::CENTER_BOTTOM,
        "Yaw error (mrad)",
        theme,
    );
    let mut drawn = 0;
    for (x, y, hit) in points {
        let point = to_point(x, y);
        if hit {
            painter.circle_filled(point, 2.6, theme.ice);
        } else {
            painter.circle_stroke(point, 2.6, Stroke::new(1.0, theme.soft));
        }
        drawn += 1;
    }
    ui.weak(format!(
        "Pitch error (mrad) · {drawn} measured endpoints from {} of {total} shots.",
        shots.len()
    ));
    ui.weak("Filled marker · hit. Open marker · miss.");
}

fn fitts_plot(ui: &mut Ui, fitts: &Value, shots: &[Value], theme: &Tokens) {
    ui.label(
        mono(
            measurement(fitts["bits_per_second"].as_f64(), 1.0, 2, " bits/s"),
            23.0,
        )
        .color(theme.ice),
    );
    measurement_list(
        ui,
        "fitts-readings",
        [
            (
                "Effective index",
                measurement(fitts["effective_index_bits"].as_f64(), 1.0, 2, " bits"),
            ),
            (
                "Mean movement",
                milliseconds(fitts, "mean_movement_time_ns", 3),
            ),
            (
                "Effective amplitude",
                measurement(fitts["effective_amplitude_rad"].as_f64(), 1e3, 3, " mrad"),
            ),
            (
                "Effective width",
                measurement(fitts["effective_width_rad"].as_f64(), 1e3, 3, " mrad"),
            ),
        ],
    );
    let times = shots.iter().filter_map(|shot| {
        shot["target_amplitude_rad"].as_f64()?;
        shot["endpoint_along_rad"].as_f64()?;
        shot["trajectory"]["movement_time_ns"]
            .as_f64()
            .filter(|time| *time > 0.0)
            .map(|time| time * 1e-6)
    });
    let Some(peak) = times.clone().reduce(f64::max) else {
        ui.weak("No eligible replayed movement times.");
        return;
    };
    let mean = fitts["mean_movement_time_ns"].as_f64().map(|ns| ns * 1e-6);
    let limit = generous_limit(peak.max(mean.unwrap_or(peak)));
    let (rect, painter) = on_plot(ui, 91.0);
    let area = Rect::from_min_max(rect.min + vec2(38.0, 7.0), rect.max - vec2(6.0, 14.0));
    let y = |value: f64| area.bottom() - area.height() * (value / limit) as f32;
    for step in 0..=3 {
        let level = limit * f64::from(step) / 3.0;
        let at = y(level);
        painter.line_segment(
            [pos2(area.left(), at), pos2(area.right(), at)],
            Stroke::new(0.8, theme.chart_grid),
        );
        paint_label(
            &painter,
            pos2(area.left() - 5.0, at),
            Align2::RIGHT_CENTER,
            tick(level),
            theme,
        );
    }
    if let Some(mean) = mean {
        let at = y(mean);
        painter.line_segment(
            [pos2(area.left(), at), pos2(area.right(), at)],
            Stroke::new(1.0, theme.chart_zero),
        );
    }
    let visible = times.clone().count();
    for (index, time) in times.enumerate() {
        let fraction = (index as f32 + 0.5) / visible as f32;
        painter.circle_filled(
            pos2(area.left() + area.width() * fraction, y(time)),
            1.8,
            theme.ice,
        );
    }
    paint_label(
        &painter,
        pos2(area.center().x, rect.bottom()),
        Align2::CENTER_BOTTOM,
        "Movement time (ms)",
        theme,
    );
    ui.weak(format!(
        "{visible} of {} eligible shots · horizontal line shows full-session mean.",
        count(fitts["samples"].as_u64())
    ));
}

fn lag_plot(ui: &mut Ui, summary: &Value, theme: &Tokens) {
    let Some(lag_ns) = summary["lag_ns"].as_f64() else {
        ui.weak("No lag estimate from the available tracking samples.");
        return;
    };
    let lag = lag_ns * 1e-6;
    let (rect, painter) = on_plot(ui, 118.0);
    let area = rect.shrink2(vec2(39.0, 0.0));
    let y = rect.top() + 49.0;
    let x = |value: f64| area.center().x + area.width() * 0.5 * (value / 500.0) as f32;
    painter.line_segment(
        [pos2(x(-500.0), y), pos2(x(500.0), y)],
        Stroke::new(1.0, theme.chart_grid),
    );
    for value in [-500, -250, 0, 250, 500] {
        let xx = x(f64::from(value));
        let color = if value == 0 {
            theme.chart_zero
        } else {
            theme.chart_grid
        };
        painter.line_segment(
            [pos2(xx, y - 5.0), pos2(xx, y + 5.0)],
            Stroke::new(1.0, color),
        );
        paint_label(
            &painter,
            pos2(xx, y + 11.0),
            Align2::CENTER_TOP,
            if value > 0 {
                format!("+{value}")
            } else {
                value.to_string()
            },
            theme,
        );
    }
    let mark = x(lag);
    painter.line_segment(
        [pos2(mark, y - 17.0), pos2(mark, y)],
        Stroke::new(1.0, theme.ice),
    );
    painter.circle_filled(pos2(mark, y), 3.5, theme.ice);
    paint_label(
        &painter,
        pos2(mark, y - 23.0),
        Align2::CENTER_BOTTOM,
        format!("{lag:+.0} ms"),
        theme,
    );
    paint_label(
        &painter,
        pos2(area.left(), rect.top() + 88.0),
        Align2::LEFT_CENTER,
        "Aim leads",
        theme,
    );
    paint_label(
        &painter,
        pos2(area.right(), rect.top() + 88.0),
        Align2::RIGHT_CENTER,
        "Aim follows",
        theme,
    );
    paint_label(
        &painter,
        pos2(area.center().x, rect.bottom()),
        Align2::CENTER_BOTTOM,
        "Lag on simulation clock (ms)",
        theme,
    );
}

fn table_row<const N: usize>(
    ui: &mut Ui,
    widths: [f32; N],
    cells: [String; N],
    header: bool,
    theme: &Tokens,
) {
    let row = ui.horizontal(|ui| {
        for (index, (width, cell)) in widths.into_iter().zip(cells).enumerate() {
            let align = if index == 0 {
                Align::LEFT
            } else {
                Align::RIGHT
            };
            let value = if header {
                RichText::new(cell).color(theme.soft).strong()
            } else {
                mono(cell, 12.0)
            };
            ui.add_sized(
                [width, TABLE_ROW_HEIGHT],
                Label::new(value).halign(align).extend(),
            );
        }
    });
    let rect = row.response.rect;
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, theme.faint),
    );
}

fn bias_table(ui: &mut Ui, sectors: &[Value], theme: &Tokens) {
    ui.label(heading("Bias by direction", 20.0));
    ui.weak("Positive means beyond the target along the flick and counterclockwise across it.");
    egui::ScrollArea::horizontal()
        .id_salt("native-bias-table")
        .show(ui, |ui| {
            let widths = [98.0, 55.0, 82.0, 161.0, 82.0, 161.0];
            table_row(
                ui,
                widths,
                [
                    "Direction",
                    "Shots",
                    "Along",
                    "Along 95% CI",
                    "Across",
                    "Across 95% CI",
                ]
                .map(str::to_owned),
                true,
                theme,
            );
            for sector in sectors {
                let ci = |axis: &str| {
                    let bounds = &sector[axis];
                    if bounds[0].is_number() && bounds[1].is_number() {
                        let lo =
                            measurement(bounds[0].as_f64(), 180.0 / std::f64::consts::PI, 3, "°");
                        let hi =
                            measurement(bounds[1].as_f64(), 180.0 / std::f64::consts::PI, 3, "°");
                        format!("{lo} to {hi}")
                    } else {
                        MISSING.to_owned()
                    }
                };
                table_row(
                    ui,
                    widths,
                    [
                        direction(sector, "direction"),
                        count(sector["samples"].as_u64()),
                        degrees(sector, "mean_along_rad"),
                        ci("along_ci95_rad"),
                        degrees(sector, "mean_across_rad"),
                        ci("across_ci95_rad"),
                    ],
                    false,
                    theme,
                );
            }
        });
}

fn shot_table(ui: &mut Ui, shots: &[Value], total: u64, theme: &Tokens) {
    ui.label(heading("Shot data", 20.0));
    if shots.len() as u64 == total {
        ui.weak(format!("{total} shots"));
    } else {
        ui.weak(format!(
            "First {} of {total} shots. Summary statistics use the full recording.",
            shots.len()
        ));
    }
    let table = |ui: &mut Ui| {
        let widths = [38.0, 96.0, 88.0, 88.0, 87.0, 88.0, 102.0, 46.0];
        table_row(
            ui,
            widths,
            [
                "Shot",
                "Direction",
                "Along (mrad)",
                "Across (mrad)",
                "Yaw (mrad)",
                "Pitch (mrad)",
                "Movement (ms)",
                "Result",
            ]
            .map(str::to_owned),
            true,
            theme,
        );
        let draw_row = |ui: &mut Ui, index: usize| {
            let shot = &shots[index];
            let rad = |field: &str| measurement(shot[field].as_f64(), 1e3, 3, "");
            let outcome = shot["hit"]
                .as_bool()
                .map_or(MISSING, |hit| if hit { "Hit" } else { "Miss" });
            table_row(
                ui,
                widths,
                [
                    count(Some(index as u64 + 1)),
                    direction(shot, "target_direction"),
                    rad("endpoint_along_rad"),
                    rad("endpoint_across_rad"),
                    rad("yaw_error_rad"),
                    rad("pitch_error_rad"),
                    measurement(shot["trajectory"]["movement_time_ns"].as_f64(), 1e-6, 3, ""),
                    outcome.to_owned(),
                ],
                false,
                theme,
            );
        };
        if shots.len() > 64 {
            egui::ScrollArea::vertical()
                .id_salt("native-shot-rows")
                .max_height(500.0)
                .show_rows(ui, TABLE_ROW_HEIGHT, shots.len(), |ui, rows| {
                    for index in rows {
                        draw_row(ui, index);
                    }
                });
        } else {
            for index in 0..shots.len() {
                draw_row(ui, index);
            }
        }
    };
    egui::ScrollArea::horizontal()
        .id_salt("native-shot-table")
        .show(ui, table);
}

fn direction(value: &Value, field: &str) -> String {
    value[field]
        .as_str()
        .map_or_else(|| MISSING.to_owned(), |label| label.replace('_', " "))
}
