//! Signal Bench navigation and the cached in-arena overlay.

use crate::session::Settings;
use egui::{
    Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Layout, Margin, Painter, Pos2,
    Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2,
};
use kf_core::Radians;
use kf_core::sensitivity::cm_per_360;
use kf_sim::flick::DEFAULT_RAD_PER_COUNT;
use kf_sim::training::Family;
use kf_sim::{FlickConfig, Scenario};
use std::sync::OnceLock;
use wgpu::PresentMode;

pub(crate) struct Tokens {
    pub(crate) black: Color32,
    pub(crate) base: Color32,
    pub(crate) plate: Color32,
    pub(crate) line: Color32,
    pub(crate) faint: Color32,
    pub(crate) text: Color32,
    pub(crate) soft: Color32,
    pub(crate) muted: Color32,
    pub(crate) ice: Color32,
    pub(crate) warning: Color32,
    pub(crate) error: Color32,
    pub(crate) chart_grid: Color32,
    pub(crate) chart_zero: Color32,
    pub(crate) space: [f32; 6],
}

pub(crate) fn tokens() -> &'static Tokens {
    static TOKENS: OnceLock<Tokens> = OnceLock::new();
    TOKENS.get_or_init(|| {
        let source: serde_json::Value =
            serde_json::from_str(include_str!("../../../ui/signal-bench.json"))
                .expect("Signal Bench design tokens are valid JSON");
        let color = |name| {
            let hex = source["colors"][name]
                .as_str()
                .expect("Signal Bench color token exists");
            let [_, r, g, b] = u32::from_str_radix(hex.trim_start_matches('#'), 16)
                .expect("Signal Bench colors are RGB hex")
                .to_be_bytes();
            Color32::from_rgb(r, g, b)
        };
        Tokens {
            black: color("black"),
            base: color("base"),
            plate: color("plate"),
            line: color("line"),
            faint: color("faint"),
            text: color("text"),
            soft: color("soft"),
            muted: color("muted"),
            ice: color("ice"),
            warning: color("warning"),
            error: color("error"),
            chart_grid: color("chart-grid"),
            chart_zero: color("chart-zero"),
            space: serde_json::from_value(source["spacing"].clone())
                .expect("Signal Bench spacing has six values"),
        }
    })
}

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("Barlow Bold".into()))
}

pub(crate) fn heading(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(bold(size)).color(tokens().text)
}

pub(crate) fn mono(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::monospace(size))
}

pub(crate) fn style(ctx: &egui::Context) {
    let t = tokens();
    let mut fonts = egui::FontDefinitions::default();
    let faces: [(&str, &[u8]); 4] = [
        (
            "Barlow Medium",
            include_bytes!("../../../ui/fonts/barlow-medium.ttf"),
        ),
        (
            "Barlow Semibold",
            include_bytes!("../../../ui/fonts/barlow-semibold.ttf"),
        ),
        (
            "Barlow Bold",
            include_bytes!("../../../ui/fonts/barlow-bold.ttf"),
        ),
        ("PT Mono", include_bytes!("../../../ui/fonts/pt-mono.ttf")),
    ];
    for (name, data) in faces {
        fonts
            .font_data
            .insert(name.into(), egui::FontData::from_static(data).into());
    }
    let proportional = fonts.families[&FontFamily::Proportional].clone();
    for (family, face) in [
        (FontFamily::Proportional, "Barlow Medium"),
        (FontFamily::Name("Barlow Bold".into()), "Barlow Bold"),
        (
            FontFamily::Name("Barlow Semibold".into()),
            "Barlow Semibold",
        ),
    ] {
        let mut fallback = proportional.clone();
        fallback.insert(0, face.into());
        fonts.families.insert(family, fallback);
    }
    fonts
        .families
        .get_mut(&FontFamily::Monospace)
        .expect("default monospace family")
        .insert(0, "PT Mono".into());
    ctx.set_fonts(fonts);

    let mut style = egui::Style::default();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = t.base;
    visuals.window_fill = t.base;
    visuals.extreme_bg_color = t.black;
    visuals.faint_bg_color = t.plate;
    visuals.override_text_color = Some(t.text);
    visuals.warn_fg_color = t.warning;
    visuals.error_fg_color = t.error;
    visuals.selection.bg_fill = t.faint;
    visuals.selection.stroke.color = t.ice;
    visuals.widgets.noninteractive.bg_stroke.color = t.faint;
    visuals.widgets.noninteractive.fg_stroke.color = t.soft;
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = CornerRadius::same(3);
        widget.bg_fill = t.plate;
        widget.weak_bg_fill = t.plate;
        widget.bg_stroke.color = t.line;
        widget.fg_stroke.color = t.text;
    }
    visuals.widgets.hovered.bg_fill = t.faint;
    visuals.widgets.hovered.weak_bg_fill = t.faint;
    visuals.widgets.hovered.bg_stroke.color = t.ice;
    visuals.widgets.active.bg_stroke.color = t.ice;
    visuals.widgets.open.bg_stroke.color = t.ice;
    style.visuals = visuals;
    style.spacing.item_spacing = vec2(t.space[1], t.space[1]);
    style.spacing.interact_size.y = 31.0;
    style.spacing.button_padding = vec2(t.space[2], t.space[0]);
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(16.0));
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::new(15.0, FontFamily::Name("Barlow Semibold".into())),
    );
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Screen {
    #[default]
    Home,
    Scenarios,
    Results,
    Settings,
    System,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SettingsPage {
    #[default]
    Mouse,
    Video,
    Crosshair,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemSection {
    Graphics,
    Input,
    Recording,
    Storage,
    Scripted,
}

#[derive(Default)]
pub(crate) struct AppUi {
    screen: Screen,
    settings_page: SettingsPage,
    system_section: Option<SystemSection>,
    arena_preview: bool,
    cpi: String,
}

impl AppUi {
    pub(crate) fn open_results(&mut self) {
        self.screen = Screen::Results;
    }

    pub(crate) fn open_home(&mut self) {
        self.screen = Screen::Home;
        self.arena_preview = false;
    }

    fn show_system(&mut self, section: SystemSection) {
        self.screen = Screen::System;
        self.system_section = Some(section);
    }
}

pub(crate) enum ResultsPlacement {
    Home,
    Screen,
}

pub(crate) struct Hud<'a> {
    pub(crate) status: &'a str,
    pub(crate) captured: bool,
    pub(crate) practicing: bool,
    pub(crate) allow_practice: bool,
    pub(crate) preview_only: bool,
    pub(crate) hits: u64,
    pub(crate) shots: u64,
    pub(crate) time_on_target: Option<f64>,
    pub(crate) elapsed_s: Option<f64>,
    pub(crate) fixed_scenario: bool,
    pub(crate) fixed_settings: bool,
    pub(crate) cpu_ms: Option<f64>,
    pub(crate) interval_ms: Option<f64>,
    pub(crate) present_modes: &'a [PresentMode],
    pub(crate) mode: PresentMode,
    pub(crate) effective_mode: PresentMode,
    pub(crate) fullscreen: Option<bool>,
    pub(crate) settings: &'a mut Settings,
    pub(crate) capture_help: Option<&'a str>,
    pub(crate) notice: Option<&'a (String, bool)>,
    pub(crate) display_hz: Option<f64>,
    pub(crate) backend: &'a str,
    pub(crate) surface_size: [u32; 2],
    pub(crate) scale_factor: f64,
    pub(crate) desired_frame_latency: u32,
    pub(crate) input_source: &'a str,
    pub(crate) recording_state: &'a str,
    pub(crate) storage_state: &'a str,
    pub(crate) accent_crosshair: bool,
}

pub(crate) struct HudAction {
    pub(crate) start: bool,
    pub(crate) practice: bool,
    pub(crate) toggle_fullscreen: bool,
    pub(crate) mode: PresentMode,
    pub(crate) run_scripted: bool,
    pub(crate) accent_crosshair: bool,
}

pub(crate) fn hud(
    ui: &mut Ui,
    mut hud: Hud<'_>,
    state: &mut AppUi,
    mut draw_results: impl FnMut(&mut Ui, ResultsPlacement),
) -> HudAction {
    let mut action = HudAction {
        start: false,
        practice: false,
        toggle_fullscreen: false,
        mode: hud.mode,
        run_scripted: false,
        accent_crosshair: hud.accent_crosshair,
    };
    if hud.captured || hud.preview_only || state.arena_preview {
        game(ui, &hud, state.arena_preview);
        if state.arena_preview {
            let back = egui::Area::new(egui::Id::unique("arena-preview-back"))
                .anchor(Align2::RIGHT_TOP, vec2(-22.0, 18.0))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    ui.add(egui::Button::new("Back to Settings").shortcut_text("Esc"))
                })
                .inner;
            if back.clicked()
                || ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                state.arena_preview = false;
                ui.ctx().request_repaint();
            }
        }
        return action;
    }

    navigation(ui, state);
    edge_status(ui, &hud, state);
    let t = tokens();
    let n = if ui.available_width() >= 880.0 {
        44
    } else {
        22
    };
    egui::CentralPanel::default()
        .frame(Frame::new().fill(t.base))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(state.screen)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.vertical_centered_justified(|ui| {
                        ui.set_max_width(ui.available_width().min(1360.0));
                        Frame::new()
                            .inner_margin(Margin::symmetric(n, 28))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_min_width(ui.available_width());
                                    if let Some((notice, error)) = hud.notice {
                                        ui.label(RichText::new(notice).color(if *error {
                                            t.error
                                        } else {
                                            t.ice
                                        }));
                                        ui.add_space(t.space[2]);
                                    }
                                    match state.screen {
                                        Screen::Home => {
                                            home(ui, &hud, state, &mut action, &mut draw_results)
                                        }
                                        Screen::Scenarios => scenarios(ui, &mut hud),
                                        Screen::Results => {
                                            draw_results(ui, ResultsPlacement::Screen)
                                        }
                                        Screen::Settings => {
                                            settings(ui, &mut hud, state, &mut action)
                                        }
                                        Screen::System => system(ui, &hud, state, &mut action),
                                    }
                                });
                            });
                    });
                });
        });
    action
}

fn navigation(ui: &mut Ui, state: &mut AppUi) {
    let t = tokens();
    let width = ui.available_width();
    let wide = width >= 820.0;
    egui::Panel::top("signal-navigation")
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(t.black)
                .inner_margin(Margin::symmetric(if wide { 32 } else { 18 }, 8)),
        )
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let size = if wide { 24.0 } else { 19.0 };
                ui.add_space(12.0);
                let response = flat_button(ui, heading("KineForge", size), vec2(0.0, 37.0), None);
                let x = response.rect.left() - 11.0;
                let y = response.rect.center().y;
                let outline = Rect::from_center_size(pos2(x, y), vec2(15.0, 15.0));
                ui.painter()
                    .rect_stroke(outline, 2, Stroke::new(1.0, t.line), StrokeKind::Inside);
                ui.painter().add(Shape::line(
                    vec![
                        pos2(x + 2.0, y - 4.0),
                        pos2(x - 2.0, y),
                        pos2(x + 2.0, y + 4.0),
                    ],
                    Stroke::new(1.0, t.ice),
                ));
                if response.clicked() {
                    state.open_home();
                }
                let tab_width = if wide { 94.0 } else { 0.0 };
                if wide {
                    let tabs_start = ui.max_rect().center().x
                        - (5.0 * tab_width + 4.0 * ui.spacing().item_spacing.x) / 2.0;
                    ui.add_space((tabs_start - ui.cursor().min.x).max(0.0));
                }
                for (screen, label) in [
                    (Screen::Home, "Home"),
                    (Screen::Scenarios, "Scenarios"),
                    (Screen::Results, "Results"),
                    (Screen::Settings, "Settings"),
                    (Screen::System, "System"),
                ] {
                    if tab(ui, label, state.screen == screen, tab_width).clicked() {
                        state.screen = screen;
                        state.system_section = None;
                    }
                }
                if wide {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(mono("LOCAL TRAINING", 11.0).color(t.muted));
                    });
                }
            });
            ui.painter().hline(
                ui.clip_rect().x_range(),
                ui.min_rect().bottom() + 6.0,
                Stroke::new(1.0, t.faint),
            );
        });
}

fn edge_status(ui: &mut Ui, hud: &Hud<'_>, state: &mut AppUi) {
    let t = tokens();
    let width = ui.available_width();
    egui::Panel::bottom("signal-status")
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(t.black)
                .inner_margin(Margin::symmetric(if width >= 820.0 { 32 } else { 18 }, 4)),
        )
        .show(ui, |ui| {
            ui.painter().hline(
                ui.clip_rect().x_range(),
                ui.min_rect().top() - 3.0,
                Stroke::new(1.0, t.line),
            );
            let graphics = format!("{} · {}", hud.backend, mode_label(hud.effective_mode));
            ui.horizontal_wrapped(|ui| {
                for (section, label, value) in [
                    (SystemSection::Recording, "Recording", hud.recording_state),
                    (SystemSection::Input, "Input", hud.input_source),
                    (SystemSection::Graphics, "Graphics", graphics.as_str()),
                    (SystemSection::Storage, "Storage", hud.storage_state),
                ] {
                    let width =
                        (label.chars().count() + value.chars().count() + 3) as f32 * 6.6 + 18.0;
                    let response = flat_button(
                        ui,
                        mono(format!("{label}  {value}"), 11.0).color(t.soft),
                        vec2(width, 25.0),
                        None,
                    );
                    ui.painter().vline(
                        response.rect.right() + 3.0,
                        response.rect.y_range().shrink(4.0),
                        Stroke::new(1.0, t.faint),
                    );
                    if response.clicked() {
                        state.show_system(section);
                    }
                }
            });
        });
}

fn flat_button(
    ui: &mut Ui,
    text: RichText,
    min_size: egui::Vec2,
    selected: Option<bool>,
) -> Response {
    let t = tokens();
    let background = ui.painter().add(Shape::Noop);
    let button = egui::Button::new(text).frame(false).min_size(min_size);
    let response = ui.add(match selected {
        Some(state) => button.selected(state),
        None => button,
    });
    let fill = if response.is_pointer_button_down_on() {
        t.faint
    } else if selected == Some(true) || response.hovered() || response.has_focus() {
        t.plate
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .set(background, Shape::rect_filled(response.rect, 3, fill));
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            3,
            Stroke::new(1.0, t.ice),
            StrokeKind::Inside,
        );
    }
    response
}

fn tab(ui: &mut Ui, name: &str, selected: bool, width: f32) -> Response {
    let t = tokens();
    let color = if selected { t.ice } else { t.soft };
    let response = flat_button(
        ui,
        RichText::new(name).color(color).size(16.0),
        vec2(width, 37.0),
        Some(selected),
    );
    if selected {
        ui.painter().hline(
            response.rect.x_range().shrink(3.0),
            response.rect.bottom(),
            Stroke::new(2.0, t.ice),
        );
    }
    response
}

fn link(ui: &mut Ui, text: &str) -> Response {
    flat_button(
        ui,
        RichText::new(text).color(tokens().ice).size(15.0),
        vec2(0.0, 0.0),
        None,
    )
}

fn panel() -> Frame {
    let t = tokens();
    Frame::new()
        .fill(t.plate)
        .stroke(Stroke::new(1.0, t.faint))
        .corner_radius(3)
        .inner_margin(16)
}

fn primary(text: &str, size: f32) -> egui::Button<'_> {
    let t = tokens();
    egui::Button::new(heading(text, size).color(t.black))
        .fill(t.ice)
        .stroke(Stroke::new(1.0, t.ice))
        .corner_radius(3)
}

fn home(
    ui: &mut Ui,
    hud: &Hud<'_>,
    state: &mut AppUi,
    action: &mut HudAction,
    draw_results: &mut impl FnMut(&mut Ui, ResultsPlacement),
) {
    let t = tokens();
    let wide = ui.available_width() >= 735.0;
    let scenario = hud.settings.scenario;
    let play = |ui: &mut Ui, state: &mut AppUi, action: &mut HudAction| {
        ui.add_space(if wide { 24.0 } else { 0.0 });
        ui.label(mono("SELECTED SCENARIO", 11.0).color(t.muted));
        ui.label(heading(scenario.label(), if wide { 62.0 } else { 48.0 }));
        ui.label(
            RichText::new(description(scenario))
                .size(19.0)
                .color(t.soft),
        );
        ui.add_space(t.space[3]);
        ui.horizontal_wrapped(|ui| {
            action.practice = ui
                .add_enabled(
                    hud.allow_practice,
                    primary("Play", 22.0).min_size(vec2(166.0, 54.0)),
                )
                .clicked();
            if !hud.fixed_scenario && link(ui, "Change scenario").clicked() {
                state.screen = Screen::Scenarios;
            }
        });
        if hud.allow_practice {
            ui.label(mono("MOUSE PRACTICE · UNRECORDED", 11.0).color(t.muted));
        } else {
            ui.label("Mouse practice is unavailable for this launch.");
        }
        ui.add_space(t.space[0]);
        if link(ui, "Start a recorded or scripted trial").clicked() {
            state.show_system(SystemSection::Recording);
        }
    };
    if wide {
        ui.columns(2, |cols| {
            play(&mut cols[0], state, action);
            home_diagram(&mut cols[1], scenario);
        });
    } else {
        play(ui, state, action);
        ui.add_space(t.space[3]);
        home_diagram(ui, scenario);
    }
    ui.add_space(t.space[5]);
    ui.separator();
    ui.add_space(t.space[3]);
    let mut saved = |ui: &mut Ui, state: &mut AppUi| {
        section_row(ui, "Saved results", "Open results", || state.open_results());
        draw_results(ui, ResultsPlacement::Home);
    };
    let system = |ui: &mut Ui, state: &mut AppUi| {
        section_row(ui, "System", "Open diagnostics", || {
            state.screen = Screen::System
        });
        ui.columns(2, |cols| {
            instrument(&mut cols[0], "Display refresh", hz(hud.display_hz));
            instrument(&mut cols[1], "Frame interval", ms(hud.interval_ms));
        });
        ui.columns(2, |cols| {
            instrument(&mut cols[0], "Input source", hud.input_source);
            instrument(&mut cols[1], "Recording", hud.recording_state);
        });
    };
    if wide {
        ui.columns(2, |cols| {
            saved(&mut cols[0], state);
            system(&mut cols[1], state);
        });
    } else {
        saved(ui, state);
        ui.add_space(t.space[3]);
        system(ui, state);
    }
}

fn section_row(ui: &mut Ui, title: &str, label: &str, action: impl FnOnce()) {
    ui.horizontal_wrapped(|ui| {
        ui.label(heading(title, 24.0));
        if link(ui, label).clicked() {
            action();
        }
    });
}

fn instrument(ui: &mut Ui, name: &str, value: impl Into<String>) {
    let t = tokens();
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(mono(name.to_uppercase(), 10.0).color(t.muted));
        ui.label(mono(value, 16.0).color(t.ice));
    });
}

fn home_diagram(ui: &mut Ui, scenario: Scenario) {
    let t = tokens();
    panel()
        .fill(t.black)
        .stroke(Stroke::new(1.0, t.line))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(heading(
                    if scenario.tracks() {
                        "Target motion"
                    } else {
                        "Target acquisition"
                    },
                    20.0,
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(mono("PRESET DIAGRAM", 10.0).color(t.muted))
                });
            });
            let (space, painter) =
                ui.allocate_painter(vec2(ui.available_width(), 238.0), Sense::hover());
            diagram(&painter, space.rect, scenario);
            ui.label(mono(diagram_caption(scenario), 11.0).color(t.muted));
        });
}

fn scenarios(ui: &mut Ui, hud: &mut Hud<'_>) {
    let t = tokens();
    page_title(ui, "Scenarios");
    if hud.fixed_scenario {
        ui.label(
            RichText::new(format!(
                "{} is fixed for this launch.",
                hud.settings.scenario.label()
            ))
            .color(t.soft),
        );
    }
    let mut presets = [Scenario::StaticFlick(FlickConfig::default()); 8];
    for (preset, family) in presets[1..].iter_mut().zip(Family::ALL) {
        *preset = family.preset();
    }
    if hud.fixed_scenario
        && let Some(preset) = presets
            .iter_mut()
            .find(|preset| preset.id() == hud.settings.scenario.id())
    {
        *preset = hud.settings.scenario;
    }
    let width = ui.available_width();
    let columns = if width >= 1150.0 {
        4
    } else if width >= 870.0 {
        3
    } else {
        2
    };
    for row in presets.chunks(columns) {
        ui.columns(columns, |cols| {
            for (&scenario, col) in row.iter().zip(cols) {
                let selected = scenario.id() == hud.settings.scenario.id();
                let frame =
                    panel().stroke(Stroke::new(1.0, if selected { t.ice } else { t.faint }));
                frame.show(col, |ui| {
                    ui.set_min_width(ui.available_width());
                    let (space, painter) =
                        ui.allocate_painter(vec2(ui.available_width(), 96.0), Sense::hover());
                    diagram(&painter, space.rect, scenario);
                    let button = egui::Button::new(heading(scenario.label(), 20.0))
                        .selected(selected)
                        .frame(false);
                    if ui.add_enabled(!hud.fixed_scenario, button).clicked() {
                        hud.settings.scenario = scenario;
                    }
                    ui.label(
                        RichText::new(description(scenario))
                            .color(t.soft)
                            .size(14.0),
                    );
                    ui.label(mono(scenario_facts(scenario), 11.0).color(t.muted));
                });
            }
        });
        ui.add_space(t.space[1]);
    }
}

fn description(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::StaticFlick(_) => "Acquire stationary targets across balanced directions.",
        Scenario::Training(Family::DynamicFlick, _) => "Intercept moving targets.",
        Scenario::Training(Family::CentreOut, _) => "Alternate home and peripheral targets.",
        Scenario::Training(Family::Switching, _) => "Choose between simultaneous targets.",
        Scenario::Training(Family::Reflex, _) => "React to targets that expire.",
        Scenario::Training(Family::Precision, _) => "Land accurate shots on small targets.",
        Scenario::Training(Family::SmoothTracking, _) => "Follow a continuously moving target.",
        Scenario::Training(Family::ReactiveTracking, _) => {
            "Correct as the target changes direction."
        }
    }
}

fn diagram_caption(scenario: Scenario) -> String {
    let c = scenario.flick_config();
    match scenario {
        Scenario::StaticFlick(_) => format!(
            "Stationary target · {} directions · {} m depth",
            c.directions, c.distance_m
        ),
        Scenario::Training(Family::DynamicFlick, config) => format!(
            "Moving target · {:.2}°/s speed scale · {} m depth",
            config.motion_rad.to_degrees(),
            c.distance_m
        ),
        Scenario::Training(Family::CentreOut, _) => format!(
            "Home and periphery · {} directions · {} m depth",
            c.directions, c.distance_m
        ),
        Scenario::Training(Family::Switching, _) => format!(
            "{} concurrent stationary targets · {} m depth",
            c.concurrent, c.distance_m
        ),
        Scenario::Training(Family::Reflex, _) => format!(
            "Stationary target · {} ms lifetime · {} m depth",
            c.lifetime_ms, c.distance_m
        ),
        Scenario::Training(Family::Precision, _) => {
            format!("Small stationary target · {} m depth", c.distance_m)
        }
        Scenario::Training(Family::SmoothTracking, config) => format!(
            "Continuous path · {:.2}° drive amplitude · {} s limit",
            config.motion_rad.to_degrees(),
            f64::from(c.time_limit_ms) / 1000.0
        ),
        Scenario::Training(Family::ReactiveTracking, _) => format!(
            "Segmented path · 330 ms per segment · {} s limit",
            f64::from(c.time_limit_ms) / 1000.0
        ),
    }
}

fn scenario_facts(scenario: Scenario) -> String {
    let c = scenario.flick_config();
    let angle = |min: f64, max: f64| {
        if (min - max).abs() <= f64::EPSILON {
            format!("{:.2}°", min.to_degrees())
        } else {
            format!("{:.2}–{:.2}°", min.to_degrees(), max.to_degrees())
        }
    };
    let diameter = angle(2.0 * c.radius_min_rad, 2.0 * c.radius_max_rad);
    let offset = angle(c.offset_min_rad, c.offset_max_rad);
    let times = if c.lifetime_ms > 0 {
        format!("\nLifetime  {} ms", c.lifetime_ms)
    } else {
        String::new()
    };
    let limit = if c.time_limit_ms > 0 {
        format!("\nTrial limit  {} s", f64::from(c.time_limit_ms) / 1000.0)
    } else {
        String::new()
    };
    let details = match scenario {
        Scenario::StaticFlick(_) => String::new(),
        Scenario::Training(family, config) => {
            let motion = match family {
                Family::DynamicFlick => {
                    format!("\nSpeed scale  {:.2}°/s", config.motion_rad.to_degrees())
                }
                Family::SmoothTracking | Family::ReactiveTracking => {
                    format!("\nDrive amplitude  {:.2}°", config.motion_rad.to_degrees())
                }
                _ => String::new(),
            };
            if config.spacing_ms > 0 {
                format!("\nRespawn gap  {} ms{motion}", config.spacing_ms)
            } else {
                motion
            }
        }
    };
    format!(
        "Angular diameter  {diameter}\nDistance  {} m\nConcurrent  {}\nCentre offset  {offset}{times}{limit}{details}",
        c.distance_m, c.concurrent
    )
}

fn diagram(painter: &Painter, rect: Rect, scenario: Scenario) {
    let t = tokens();
    let size = rect.width().min(rect.height() * 2.2);
    let chart = Rect::from_center_size(rect.center(), vec2(size, size / 2.2));
    let p = |x: f32, y: f32| chart.left_top() + vec2(chart.width() * x, chart.height() * y);
    let grid = Stroke::new(1.0, t.faint);
    let guide = Stroke::new(1.0, t.line);
    let signal = Stroke::new(1.7, t.ice);
    for step in 0..=10 {
        let x = step as f32 / 10.0;
        painter.line_segment([p(x, 0.06), p(x, 0.94)], grid);
    }
    for step in 1..=8 {
        let y = step as f32 / 9.0;
        painter.line_segment([p(0.0, y), p(1.0, y)], grid);
    }
    let center = p(0.50, 0.50);
    let measure = |a: Pos2, b: Pos2| {
        let length = a.distance(b);
        let direction = (b - a).normalized();
        if length > 0.0 {
            for step in (0..length as usize).step_by(7) {
                let start = step as f32;
                painter.line_segment(
                    [
                        a + start * direction,
                        a + (start + 3.0).min(length) * direction,
                    ],
                    guide,
                );
            }
        }
    };
    let r = chart.height() * 0.073;
    let target = |at, scale: f32| {
        painter.circle_stroke(at, r * scale, signal);
        painter.circle_filled(at, (r * scale * 0.28).max(1.5), t.ice);
    };
    let cross = |at: Pos2, radius: f32| {
        painter.line_segment([at - vec2(radius, 0.0), at + vec2(radius, 0.0)], guide);
        painter.line_segment([at - vec2(0.0, radius), at + vec2(0.0, radius)], guide);
    };
    let radial = |count: usize| {
        let outer = chart.height() * 0.40;
        painter.circle_stroke(center, outer, guide);
        painter.circle_stroke(center, outer * 0.54, guide);
        for step in 0..count {
            let angle = (step as f32 / count as f32) * std::f32::consts::TAU;
            let direction = vec2(angle.cos(), -angle.sin());
            let end = center + direction * outer;
            measure(center, end);
            painter.circle_filled(end, 2.0, t.line);
        }
        cross(center, r * 0.70);
    };
    match scenario {
        Scenario::StaticFlick(c) => {
            radial(c.directions.min(32) as usize);
            let next = center + vec2(0.245, -0.245) * chart.height();
            target(next, 0.86);
            let end = p(0.89, 0.76);
            painter.line_segment([next + vec2(r, 0.0), p(0.71, 0.255)], signal);
            painter.line_segment([p(0.71, 0.255), end], guide);
            painter.circle_stroke(end, r * 0.55, guide);
        }
        Scenario::Training(Family::CentreOut, c) => {
            radial(c.targets.directions.min(32) as usize);
            target(center, 0.72);
            let next = center + vec2(0.275, -0.275) * chart.height();
            target(next, 0.90);
            painter.arrow(
                center + (next - center) * 0.26,
                (next - center) * 0.41,
                guide,
            );
        }
        Scenario::Training(Family::DynamicFlick, _) => {
            let a = p(0.17, 0.72);
            let b = p(0.69, 0.30);
            for amount in [0.20, 0.43, 0.66] {
                painter.circle_stroke(a.lerp(b, amount), r, guide);
            }
            painter.arrow(a, (b - a) * 1.16, signal);
            target(b, 1.06);
        }
        Scenario::Training(Family::Switching, _) => {
            cross(center, r);
            let targets = [p(0.23, 0.26), p(0.73, 0.30), p(0.22, 0.75), p(0.79, 0.76)];
            for at in targets {
                measure(center, at);
                target(at, 0.80);
            }
        }
        Scenario::Training(Family::Reflex, _) => {
            let a = p(0.17, 0.76);
            let b = p(0.82, 0.76);
            painter.line_segment([a, b], guide);
            for amount in [0.0, 0.33, 0.66, 1.0] {
                cross(a.lerp(b, amount), 3.0);
            }
            let at = p(0.44, 0.41);
            painter.line_segment([at + vec2(0.0, r), p(0.44, 0.76)], signal);
            target(at, 1.0);
            measure(p(0.46, 0.76), b);
        }
        Scenario::Training(Family::Precision, _) => {
            let at = p(0.62, 0.36);
            measure(p(0.23, 0.70), at);
            cross(at, r * 2.2);
            painter.circle_stroke(at, r * 2.0, guide);
            painter.circle_stroke(at, r * 1.22, guide);
            target(at, 0.50);
        }
        Scenario::Training(Family::SmoothTracking, _) => {
            let path: Vec<_> = (0..=64)
                .map(|step| {
                    let x = step as f32 / 64.0;
                    p(
                        0.09 + 0.82 * x,
                        0.48 + 0.29 * (x * std::f32::consts::TAU * 1.36 - 0.8).sin(),
                    )
                })
                .collect();
            target(path[44], 0.95);
            painter.add(Shape::line(path, signal));
        }
        Scenario::Training(Family::ReactiveTracking, _) => {
            let path = vec![
                p(0.10, 0.71),
                p(0.27, 0.40),
                p(0.42, 0.65),
                p(0.56, 0.21),
                p(0.72, 0.43),
                p(0.89, 0.30),
            ];
            for &at in &path[1..4] {
                painter.circle_stroke(at, r * 0.40, guide);
            }
            target(path[4], 0.90);
            painter.add(Shape::line(path, signal));
        }
    }
}

fn page_title(ui: &mut Ui, title: &str) {
    ui.label(heading(title, 47.0));
    ui.add_space(tokens().space[2]);
}

fn settings(ui: &mut Ui, hud: &mut Hud<'_>, state: &mut AppUi, action: &mut HudAction) {
    let t = tokens();
    page_title(ui, "Settings");
    ui.horizontal_wrapped(|ui| {
        for (page, label) in [
            (SettingsPage::Mouse, "Mouse"),
            (SettingsPage::Video, "Video"),
            (SettingsPage::Crosshair, "Crosshair"),
        ] {
            if tab(ui, label, page == state.settings_page, 72.0).clicked() {
                state.settings_page = page;
            }
        }
    });
    ui.add_space(t.space[2]);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        match state.settings_page {
            SettingsPage::Mouse => mouse_settings(ui, hud, state),
            SettingsPage::Video => video_settings(ui, hud, state, action),
            SettingsPage::Crosshair => crosshair_settings(ui, action),
        }
    });
}

fn mouse_settings(ui: &mut Ui, hud: &mut Hud<'_>, state: &mut AppUi) {
    let t = tokens();
    ui.label(heading("Sensitivity calculator", 27.0));
    ui.label(RichText::new("Enter your mouse’s declared CPI to estimate travel. CPI here affects only the calculator.").color(t.soft));
    ui.add_space(t.space[1]);
    egui::Grid::new("mouse-settings")
        .num_columns(2)
        .spacing(vec2(24.0, 8.0))
        .show(ui, |ui| {
            ui.label("Sensitivity");
            ui.add_enabled(
                !hud.fixed_settings,
                egui::DragValue::new(&mut hud.settings.sensitivity)
                    .range(0.1..=5.0)
                    .speed(0.01)
                    .fixed_decimals(2)
                    .suffix("×"),
            );
            ui.end_row();
            ui.label("Rotation per count");
            ui.label(
                mono(format!("{:.5}°", DEFAULT_RAD_PER_COUNT.to_degrees()), 14.0).color(t.soft),
            );
            ui.end_row();
            ui.label("Declared CPI");
            ui.add(
                egui::TextEdit::singleline(&mut state.cpi)
                    .desired_width(116.0)
                    .hint_text("Unknown")
                    .char_limit(16),
            );
            ui.end_row();
            ui.label("Estimated travel");
            let cpi = state
                .cpi
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite() && *value > 0.0);
            let travel = cpi
                .map(|value| {
                    cm_per_360(
                        Radians(DEFAULT_RAD_PER_COUNT),
                        hud.settings.sensitivity,
                        value,
                    )
                })
                .filter(|value| value.is_finite());
            ui.label(
                mono(
                    travel
                        .map_or_else(|| "— cm/360°".into(), |value| format!("{value:.2} cm/360°")),
                    17.0,
                )
                .color(t.ice),
            );
            ui.end_row();
        });
    if !state.cpi.trim().is_empty()
        && state
            .cpi
            .trim()
            .parse::<f64>()
            .ok()
            .is_none_or(|value| !value.is_finite() || value <= 0.0)
    {
        ui.label(RichText::new("Enter a positive CPI value.").color(t.warning));
    }
    if hud.fixed_settings {
        ui.label(RichText::new("Sensitivity is fixed for this experiment.").color(t.muted));
    }
}

fn video_settings(ui: &mut Ui, hud: &mut Hud<'_>, state: &mut AppUi, action: &mut HudAction) {
    let t = tokens();
    ui.label(heading("Video", 27.0));
    egui::Grid::new("video-settings")
        .num_columns(2)
        .spacing(vec2(24.0, 8.0))
        .show(ui, |ui| {
            ui.label("Vertical FOV");
            ui.add_enabled(
                !hud.fixed_settings,
                egui::DragValue::new(&mut hud.settings.vertical_fov_deg)
                    .range(25.0..=115.0)
                    .speed(0.5)
                    .max_decimals(1)
                    .suffix("°"),
            );
            ui.end_row();
            ui.label("Present mode");
            egui::ComboBox::from_id_salt("present-mode")
                .selected_text(mode_label(action.mode))
                .show_ui(ui, |ui| {
                    for mode in [
                        PresentMode::Fifo,
                        PresentMode::AutoNoVsync,
                        PresentMode::Mailbox,
                    ] {
                        if mode != PresentMode::Mailbox || hud.present_modes.contains(&mode) {
                            ui.selectable_value(&mut action.mode, mode, mode_label(mode));
                        }
                    }
                });
            ui.end_row();
            ui.label("Window");
            if let Some(fullscreen) = hud.fullscreen {
                let label = if fullscreen {
                    "Exit fullscreen"
                } else {
                    "Enter fullscreen"
                };
                action.toggle_fullscreen = ui
                    .add(egui::Button::new(label).shortcut_text("F11"))
                    .clicked();
            }
            ui.end_row();
        });
    if hud.fixed_settings {
        ui.label(RichText::new("Vertical FOV is fixed for this experiment.").color(t.muted));
    }
    ui.add_space(t.space[1]);
    if ui.button("Preview arena").clicked() {
        state.arena_preview = true;
        ui.ctx().request_repaint();
    }
}

fn crosshair_settings(ui: &mut Ui, action: &mut HudAction) {
    let t = tokens();
    ui.label(heading("Crosshair", 27.0));
    let (space, paint) =
        ui.allocate_painter(vec2(ui.available_width().min(442.0), 145.0), Sense::hover());
    paint.rect_filled(space.rect, 3, t.black);
    paint.rect_stroke(space.rect, 3, Stroke::new(1.0, t.line), StrokeKind::Inside);
    let center = space.rect.center();
    let color = if action.accent_crosshair {
        t.ice
    } else {
        t.text
    };
    for direction in [
        vec2(-1.0, 0.0),
        vec2(1.0, 0.0),
        vec2(0.0, -1.0),
        vec2(0.0, 1.0),
    ] {
        paint.line_segment(
            [center + direction * 3.0, center + direction * 10.0],
            Stroke::new(1.0, color),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Crosshair colour");
        egui::ComboBox::from_id_salt("crosshair-colour")
            .selected_text(if action.accent_crosshair {
                "Ice blue"
            } else {
                "White"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut action.accent_crosshair, false, "White");
                ui.selectable_value(&mut action.accent_crosshair, true, "Ice blue");
            });
    });
    ui.label(RichText::new("Colour changes only the display.").color(t.muted));
}

fn system(ui: &mut Ui, hud: &Hud<'_>, state: &mut AppUi, action: &mut HudAction) {
    page_title(ui, "System");
    if ui.available_width() >= 770.0 {
        ui.columns(2, |cols| {
            system_graphics(&mut cols[0], hud, state);
            system_input(&mut cols[0], hud, state);
            system_tools(&mut cols[1], hud, state, action);
        });
    } else {
        system_graphics(ui, hud, state);
        system_input(ui, hud, state);
        system_tools(ui, hud, state, action);
    }
}

fn system_graphics(ui: &mut Ui, hud: &Hud<'_>, state: &mut AppUi) {
    let t = tokens();
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section_title(ui, state, SystemSection::Graphics, "Graphics");
        ui.columns(3, |cols| {
            instrument(&mut cols[0], "Display Hz", hz(hud.display_hz));
            instrument(&mut cols[1], "Frame interval", ms(hud.interval_ms));
            instrument(&mut cols[2], "CPU frame", ms(hud.cpu_ms));
        });
        ui.add_space(t.space[1]);
        let [width, height] = hud.surface_size;
        let budget = hud.display_hz.filter(|hz| *hz > 0.0).map(|hz| 1000.0 / hz);
        let note = match (hud.interval_ms, budget) {
            (Some(interval), Some(budget)) => {
                let state = if interval <= budget { "Within" } else { "Over" };
                RichText::new(format!(
                    "{state} one refresh period ({budget:.2} ms) on the latest frame."
                ))
                .color(if interval <= budget {
                    t.soft
                } else {
                    t.warning
                })
            }
            _ => RichText::new("Frame budget is unavailable until cadence and refresh are known.")
                .color(t.muted),
        };
        ui.label(note);
        egui::Grid::new("graphics-capabilities")
            .num_columns(2)
            .spacing(vec2(24.0, 5.0))
            .show(ui, |ui| {
                capability(ui, "Backend", hud.backend);
                capability(ui, "Requested present mode", mode_label(hud.mode));
                capability(
                    ui,
                    "Configured present mode",
                    mode_label(hud.effective_mode),
                );
                capability(
                    ui,
                    "Desired frame latency",
                    hud.desired_frame_latency.to_string(),
                );
                capability(ui, "Surface size", format!("{width} × {height} px"));
                capability(ui, "Display scale", format!("{:.2}×", hud.scale_factor));
            });
    });
}

fn system_input(ui: &mut Ui, hud: &Hud<'_>, state: &mut AppUi) {
    let t = tokens();
    ui.add_space(t.space[1]);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section_title(ui, state, SystemSection::Input, "Input");
        ui.label(mono(hud.input_source, 15.0).color(t.ice));
        ui.label(
            RichText::new(
                hud.capture_help
                    .unwrap_or("The configured X11 source is available for recording."),
            )
            .color(t.soft),
        );
    });
}

fn system_tools(ui: &mut Ui, hud: &Hud<'_>, state: &mut AppUi, action: &mut HudAction) {
    let t = tokens();
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section_title(ui, state, SystemSection::Recording, "Recording");
        ui.label(mono(hud.recording_state, 15.0).color(t.ice));
        if let Some(reason) = hud.capture_help {
            ui.label(RichText::new(reason).color(t.muted));
        } else {
            action.start = ui
                .add(primary("Start recording", 17.0).min_size(vec2(158.0, 36.0)))
                .clicked();
        }
        if link(ui, "Use scripted input").clicked() {
            state.show_system(SystemSection::Scripted);
        }
    });
    ui.add_space(t.space[1]);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section_title(ui, state, SystemSection::Storage, "Storage");
        ui.horizontal_wrapped(|ui| {
            ui.label(mono(hud.storage_state, 15.0).color(t.ice));
            if link(ui, "Open results").clicked() {
                state.open_results();
            }
        });
    });
    ui.add_space(t.space[1]);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section_title(ui, state, SystemSection::Scripted, "Scripted trial");
        ui.label(
            RichText::new(format!(
                "Run {} using device-free scripted input.",
                hud.settings.scenario.label()
            ))
            .color(t.soft),
        );
        action.run_scripted = ui
            .add_enabled(
                hud.allow_practice && hud.storage_state != "Working",
                primary("Run scripted trial", 17.0).min_size(vec2(158.0, 36.0)),
            )
            .clicked();
    });
}

fn section_title(ui: &mut Ui, state: &mut AppUi, id: SystemSection, label: &str) {
    let heading =
        ui.add(egui::Label::new(heading(label, 25.0)).sense(Sense::focusable_noninteractive()));
    if state.system_section == Some(id) {
        heading.scroll_to_me(Some(Align::TOP));
        heading.request_focus();
        state.system_section = None;
    }
}

fn capability(ui: &mut Ui, label: &str, value: impl Into<String>) {
    ui.label(RichText::new(label).color(tokens().soft));
    ui.label(mono(value, 13.0));
    ui.end_row();
}

fn mode_label(mode: PresentMode) -> &'static str {
    match mode {
        PresentMode::AutoVsync => "Auto VSync",
        PresentMode::AutoNoVsync => "Auto no VSync",
        PresentMode::Fifo => "FIFO · VSync",
        PresentMode::FifoRelaxed => "FIFO relaxed",
        PresentMode::Immediate => "Immediate",
        PresentMode::Mailbox => "Mailbox",
    }
}

fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |ms| format!("{ms:.2} ms"))
}

fn hz(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |hz| format!("{hz:.2} Hz"))
}

fn game(ui: &Ui, hud: &Hud<'_>, arena_preview: bool) {
    let t = tokens();
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("arena-hud"),
    ));
    let viewport = ui.ctx().content_rect();
    let wide = viewport.width() >= 770.0;
    let margin = 22.0;
    let left = viewport.left() + margin;
    let right = viewport.right() - margin;
    let top = viewport.top();
    let top_height = if wide || arena_preview { 64.0 } else { 96.0 };
    let chrome = Rect::from_min_size(viewport.min, vec2(viewport.width(), top_height));
    painter.rect_filled(chrome, 0, t.base);
    painter.hline(chrome.x_range(), chrome.bottom(), Stroke::new(1.0, t.faint));
    painter.text(
        pos2(left, top + 13.0),
        Align2::LEFT_TOP,
        hud.settings.scenario.label(),
        bold(23.0),
        t.text,
    );
    painter.text(
        pos2(left, top + 40.0),
        Align2::LEFT_TOP,
        if arena_preview {
            "Arena preview"
        } else {
            hud.status
        },
        FontId::proportional(14.0),
        t.muted,
    );

    let value = FontId::monospace(17.0);
    let label = FontId::proportional(12.0);
    let counter = |x, y, name, reading: &str| {
        painter.text(
            pos2(x, y),
            Align2::CENTER_TOP,
            reading,
            value.clone(),
            t.text,
        );
        painter.text(
            pos2(x, y + 22.0),
            Align2::CENTER_TOP,
            name,
            label.clone(),
            t.muted,
        );
    };
    if !arena_preview {
        let elapsed = hud.elapsed_s.map_or_else(
            || "—".into(),
            |seconds| {
                let milliseconds = (seconds * 1000.0).round() as u64;
                format!(
                    "{:02}:{:02}.{:03}",
                    milliseconds / 60_000,
                    milliseconds / 1000 % 60,
                    milliseconds % 1000
                )
            },
        );
        let tracking = hud.settings.scenario.tracks();
        let accuracy = if tracking {
            hud.time_on_target
        } else {
            (hud.shots > 0).then(|| hud.hits as f64 / hud.shots as f64)
        }
        .map_or_else(|| "—".into(), |ratio| format!("{:.1}%", ratio * 100.0));
        let hits = hud
            .elapsed_s
            .map_or_else(|| "—".into(), |_| format!("{} / {}", hud.hits, hud.shots));
        let elapsed_x = if wide {
            viewport.center().x
        } else {
            right - 67.0
        };
        painter.text(
            pos2(elapsed_x, top + 12.0),
            Align2::CENTER_TOP,
            elapsed,
            FontId::monospace(25.0),
            t.text,
        );
        painter.text(
            pos2(elapsed_x, top + 43.0),
            Align2::CENTER_TOP,
            "Elapsed",
            label.clone(),
            t.muted,
        );
        let stats_y = if wide { top + 16.0 } else { top + 61.0 };
        let score_x = if wide { right - 29.0 } else { right - 20.0 };
        let accuracy_x = if wide {
            score_x - 79.0
        } else {
            viewport.center().x
        };
        let hits_x = if wide { accuracy_x - 91.0 } else { left + 35.0 };
        if !tracking {
            counter(hits_x, stats_y, "Hits", &hits);
        }
        counter(
            accuracy_x,
            stats_y,
            if tracking {
                "Time on target"
            } else {
                "Accuracy"
            },
            &accuracy,
        );
        counter(score_x, stats_y, "Score", "—");
    }

    let height = 30.0;
    let edge_y = viewport.bottom() - height;
    if hud.captured && hud.input_source != "Scripted" {
        let stop = if hud.practicing {
            "Esc ends practice"
        } else {
            "Esc ends recording"
        };
        painter.text(
            pos2(left, edge_y - 9.0),
            Align2::LEFT_BOTTOM,
            stop,
            label.clone(),
            t.muted,
        );
    }
    let bottom = Rect::from_min_max(pos2(viewport.left(), edge_y), viewport.right_bottom());
    painter.rect_filled(bottom, 0, t.base);
    painter.hline(bottom.x_range(), edge_y, Stroke::new(1.0, t.line));
    let frame = ms(hud.interval_ms);
    let cpu = ms(hud.cpu_ms);
    let input = if arena_preview {
        "Idle"
    } else {
        hud.input_source
    };
    let column_width = bottom.width() / 4.0;
    for (index, (name, value)) in [
        ("Frame", frame.as_str()),
        ("CPU", cpu.as_str()),
        ("Input", input),
        ("Recording", hud.recording_state),
    ]
    .into_iter()
    .enumerate()
    {
        let x = bottom.left() + index as f32 * column_width;
        let y = bottom.center().y;
        let name_rect = painter.text(
            pos2(x + 10.0, y),
            Align2::LEFT_CENTER,
            name,
            label.clone(),
            t.muted,
        );
        painter.text(
            pos2(name_rect.right() + 8.0, y),
            Align2::LEFT_CENTER,
            value,
            FontId::monospace(11.0),
            if name == "Recording" && value == "On" {
                t.ice
            } else {
                t.text
            },
        );
    }
}
