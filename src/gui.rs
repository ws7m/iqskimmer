//! egui front end: vertical-frequency waterfall (time scrolls right-to-left, newest at the right),
//! frequency scale, spot labels aligned to each signal's frequency, and the selected decoder's text.

use crate::alerts::{AlertKind, Alerts};
use crate::partyhams::{self, Link, PartyHams};
use crate::engine::{DEFAULT_DECODER_SPACING_HZ, DEFAULT_HOLD_S, DecoderView, Engine, Settings, WF_DB_MIN, WF_DB_STEP, wf_db};
use crate::source::{SliceState, SourceConfig};
use crate::source::flex::{self, RadioInfo};
use crossbeam_channel::Receiver;
use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Rect, Sense, Stroke, TextureHandle, TextureOptions, pos2, vec2,
};
use std::collections::VecDeque;
use std::time::Duration;

const HISTORY_COLS: usize = 900;
const SCALE_W: f32 = 62.0;
const LINE_H: f32 = 15.0;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SrcKind {
    Flex,
    Wav,
    Synth,
}

const STORAGE_KEY: &str = "iqskimmer";
/// DAX IQ rates the radio offers; the default (96 kHz) covers a typical panadapter.
const FLEX_RATES: [u32; 4] = [24_000, 48_000, 96_000, 192_000];

/// Settings remembered between launches (an app started from the Dock has no command line).
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    kind: SrcKind,
    flex_addr: String,
    flex_channel: u8,
    flex_rate: u32,
    wav_path: String,
    wav_center_khz: f64,
    synth_rate: u32,
    synth_center_khz: f64,
    synth_stations: usize,
    synth_snr: f32,
    threshold_db: f32,
    swap_iq: bool,
    max_decoders: usize,
    decoder_spacing_hz: f64,
    hold_s: f64,
    log_text: bool,
    /// Comma-separated callsigns to raise alerts for.
    alert_calls: String,
    floor_db: f32,
    range_db: f32,
    /// A radio source was running at exit: reconnect on launch.
    was_running: bool,
    /// Party Hams Logger connection: show calls not yet worked on this band in green.
    ph_enabled: bool,
    ph_host: String,
    ph_port: u16,
}

impl Default for Saved {
    fn default() -> Self {
        let s = Settings::default();
        Self {
            kind: SrcKind::Synth,
            flex_addr: String::new(),
            flex_channel: 1,
            flex_rate: FLEX_RATES[2],
            wav_path: String::new(),
            wav_center_khz: 7025.0,
            synth_rate: 48_000,
            synth_center_khz: 7025.0,
            synth_stations: 20,
            synth_snr: 6.0,
            threshold_db: s.threshold_db,
            swap_iq: s.swap_iq,
            max_decoders: s.max_decoders,
            decoder_spacing_hz: s.decoder_spacing_hz,
            hold_s: s.hold_s,
            log_text: s.log_text,
            alert_calls: String::new(),
            floor_db: 2.0,
            range_db: 30.0,
            was_running: false,
            ph_enabled: false,
            ph_host: partyhams::DEFAULT_HOST.to_string(),
            ph_port: partyhams::DEFAULT_PORT,
        }
    }
}

pub struct App {
    started: std::time::Instant,
    screenshot_requested: bool,
    engine: Engine,
    settings: Settings,
    sent_settings: Settings,
    kind: SrcKind,
    flex_addr: String,
    flex_channel: u8,
    flex_rate: u32,
    wav_path: String,
    wav_center_khz: f64,
    synth_rate: u32,
    synth_center_khz: f64,
    synth_stations: usize,
    synth_snr: f32,
    discovery: Option<Receiver<Result<Vec<RadioInfo>, String>>>,
    radios: Vec<RadioInfo>,
    error: Option<String>,
    wf: Waterfall,
    view: (f64, f64),
    view_rate: u32,
    selected: Option<u64>,
    hovered: Option<u64>,
    /// Signal (decoder id, offset Hz) whose right-click menu is open.
    menu_target: Option<(u64, f64)>,
    /// Slice letter and offset (Hz from center) chosen in that menu, to tune the radio to.
    tune_request: Option<(char, f64)>,
    /// The radio's open slices on this panadapter, and the stream center, as of this frame.
    slices: Vec<SliceState>,
    center: f64,
    /// Dragging the frequency scale to move the radio's panadapter.
    pan_drag: Option<PanDrag>,
    alerts: Alerts,
    /// The alert watch list as typed, and whether its window is open.
    alert_calls: String,
    show_alert_window: bool,
    show_prefs: bool,
    last_alert_scan: std::time::Instant,
    floor_db: f32,
    range_db: f32,
    /// Party Hams Logger connection settings as edited in Preferences, and the live client.
    ph_enabled: bool,
    ph_host: String,
    ph_port: u16,
    partyhams: PartyHams,
}

impl App {
    /// `partyhams`: a Party Hams Logger to connect to, from the command line (overrides the
    /// saved preference).
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        autostart: Option<SourceConfig>,
        partyhams: Option<(String, u16)>,
    ) -> Self {
        // egui draws weak text (hints) and disabled widgets (source fields while running) by
        // blending halfway toward `noninteractive.weak_bg_fill`, which by default is nearly the
        // background, so they were hard to read. Blend toward mid gray instead, and give normal
        // text more contrast, in both themes.
        for (theme, text, fade) in [(egui::Theme::Dark, 200, 120), (egui::Theme::Light, 40, 120)] {
            cc.egui_ctx.style_mut_of(theme, |s| {
                s.visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(text);
                s.visuals.widgets.noninteractive.weak_bg_fill = Color32::from_gray(fade);
            });
        }
        let mut app = Self {
            started: std::time::Instant::now(),
            screenshot_requested: false,
            engine: Engine::new(settings.clone()),
            sent_settings: settings.clone(),
            settings,
            kind: SrcKind::Synth,
            flex_addr: String::new(),
            flex_channel: 1,
            flex_rate: FLEX_RATES[2],
            wav_path: String::new(),
            wav_center_khz: 7025.0,
            synth_rate: 48_000,
            synth_center_khz: 7025.0,
            synth_stations: 20,
            synth_snr: 6.0,
            discovery: None,
            radios: Vec::new(),
            error: None,
            wf: Waterfall::new(),
            view: (-1.0, 1.0),
            view_rate: 0,
            selected: None,
            hovered: None,
            menu_target: None,
            tune_request: None,
            slices: Vec::new(),
            center: 0.0,
            pan_drag: None,
            alerts: Alerts::default(),
            alert_calls: String::new(),
            show_alert_window: false,
            show_prefs: false,
            last_alert_scan: std::time::Instant::now(),
            floor_db: 2.0,
            range_db: 30.0,
            ph_enabled: false,
            ph_host: partyhams::DEFAULT_HOST.to_string(),
            ph_port: partyhams::DEFAULT_PORT,
            partyhams: PartyHams::default(),
        };
        // Command-line sources win; otherwise restore the last session.
        let saved = if autostart.is_none() { cc.storage.and_then(|s| eframe::get_value::<Saved>(s, STORAGE_KEY)) } else { None };
        if let Some(sv) = saved {
            app.kind = sv.kind;
            app.flex_addr = sv.flex_addr;
            app.flex_channel = sv.flex_channel;
            // 0 was the old "radio setting" choice, which left the radio at 48 kHz.
            app.flex_rate = if FLEX_RATES.contains(&sv.flex_rate) { sv.flex_rate } else { FLEX_RATES[2] };
            app.wav_path = sv.wav_path;
            app.wav_center_khz = sv.wav_center_khz;
            app.synth_rate = sv.synth_rate;
            app.synth_center_khz = sv.synth_center_khz;
            app.synth_stations = sv.synth_stations;
            app.synth_snr = sv.synth_snr;
            app.settings.threshold_db = sv.threshold_db;
            app.settings.swap_iq = sv.swap_iq;
            app.settings.max_decoders = sv.max_decoders;
            app.settings.decoder_spacing_hz = sv.decoder_spacing_hz;
            app.settings.hold_s = sv.hold_s;
            app.settings.log_text = sv.log_text;
            app.alerts.set_watch_list(&sv.alert_calls);
            app.alert_calls = sv.alert_calls;
            app.floor_db = sv.floor_db;
            app.range_db = sv.range_db;
            app.ph_enabled = sv.ph_enabled;
            app.ph_host = sv.ph_host;
            app.ph_port = sv.ph_port;
            if sv.was_running && app.kind == SrcKind::Flex {
                app.error = app.source_config().and_then(|cfg| app.engine.start(cfg)).err();
            }
        }
        if let Some((host, port)) = partyhams {
            app.ph_enabled = true;
            app.ph_host = host;
            app.ph_port = port;
        }
        if let Some(cfg) = autostart {
            match &cfg {
                SourceConfig::Flex { addr, daxiq_channel, rate } => {
                    app.kind = SrcKind::Flex;
                    app.flex_addr = addr.clone();
                    app.flex_channel = *daxiq_channel;
                    app.flex_rate = rate.unwrap_or(FLEX_RATES[2]);
                }
                SourceConfig::Wav { path, center_hz } => {
                    app.kind = SrcKind::Wav;
                    app.wav_path = path.display().to_string();
                    app.wav_center_khz = center_hz / 1e3;
                }
                SourceConfig::Synth { rate, center_hz, stations, min_snr_db } => {
                    app.kind = SrcKind::Synth;
                    app.synth_rate = *rate;
                    app.synth_center_khz = center_hz / 1e3;
                    app.synth_stations = *stations;
                    app.synth_snr = *min_snr_db;
                }
            }
            app.error = app.engine.start(cfg).err();
        }
        app
    }

    fn source_config(&self) -> Result<SourceConfig, String> {
        Ok(match self.kind {
            SrcKind::Flex => {
                if self.flex_addr.trim().is_empty() {
                    return Err("Enter the radio's IP address or press Discover".into());
                }
                SourceConfig::Flex {
                    addr: self.flex_addr.trim().to_string(),
                    daxiq_channel: self.flex_channel,
                    rate: Some(self.flex_rate),
                }
            }
            SrcKind::Wav => SourceConfig::Wav { path: self.wav_path.trim().into(), center_hz: self.wav_center_khz * 1e3 },
            SrcKind::Synth => SourceConfig::Synth {
                rate: self.synth_rate,
                center_hz: self.synth_center_khz * 1e3,
                stations: self.synth_stations,
                min_snr_db: self.synth_snr,
            },
        })
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let running = self.engine.is_running();
            ui.add_enabled_ui(!running, |ui| {
                egui::ComboBox::from_id_salt("src")
                    .selected_text(match self.kind {
                        SrcKind::Flex => "FlexRadio DAX IQ",
                        SrcKind::Wav => "I/Q WAV file",
                        SrcKind::Synth => "Synthetic test band",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.kind, SrcKind::Flex, "FlexRadio DAX IQ");
                        ui.selectable_value(&mut self.kind, SrcKind::Wav, "I/Q WAV file");
                        ui.selectable_value(&mut self.kind, SrcKind::Synth, "Synthetic test band");
                    });
                match self.kind {
                    SrcKind::Flex => {
                        ui.label("Radio IP");
                        ui.add(egui::TextEdit::singleline(&mut self.flex_addr).desired_width(110.0));
                        if ui.add_enabled(self.discovery.is_none(), egui::Button::new("Discover")).clicked() {
                            let (tx, rx) = crossbeam_channel::bounded(1);
                            std::thread::spawn(move || {
                                let _ = tx.send(flex::discover(Duration::from_secs(3)));
                            });
                            self.discovery = Some(rx);
                        }
                        if self.discovery.is_some() {
                            ui.spinner();
                        }
                        if !self.radios.is_empty() {
                            egui::ComboBox::from_id_salt("radios").selected_text("Radios…").show_ui(ui, |ui| {
                                for r in &self.radios {
                                    if ui.selectable_label(self.flex_addr == r.ip, r.describe()).clicked() {
                                        self.flex_addr = r.ip.clone();
                                    }
                                }
                            });
                        }
                        ui.label("DAX IQ ch");
                        ui.add(egui::DragValue::new(&mut self.flex_channel).range(1..=4));
                    }
                    SrcKind::Wav => {
                        ui.label("File");
                        ui.add(egui::TextEdit::singleline(&mut self.wav_path).desired_width(240.0).hint_text("drop a stereo I/Q .wav here"));
                        ui.label("Center kHz");
                        ui.add(egui::DragValue::new(&mut self.wav_center_khz).speed(1.0).max_decimals(3));
                    }
                    SrcKind::Synth => {
                        egui::ComboBox::from_id_salt("synthrate").selected_text(format!("{} kHz", self.synth_rate / 1000)).show_ui(ui, |ui| {
                            for r in [24_000, 48_000, 96_000, 192_000] {
                                ui.selectable_value(&mut self.synth_rate, r, format!("{} kHz", r / 1000));
                            }
                        });
                        ui.label("Stations");
                        ui.add(egui::DragValue::new(&mut self.synth_stations).range(1..=300));
                        ui.label("Min SNR");
                        ui.add(egui::DragValue::new(&mut self.synth_snr).range(-10.0..=40.0).suffix(" dB"));
                    }
                }
            });
            // The radio's I/Q rate can be changed while connected.
            if self.kind == SrcKind::Flex {
                let before = self.flex_rate;
                egui::ComboBox::from_id_salt("flexrate")
                    .selected_text(format!("{} kHz", self.flex_rate / 1000))
                    .show_ui(ui, |ui| {
                        for r in FLEX_RATES {
                            ui.selectable_value(&mut self.flex_rate, r, format!("{} kHz", r / 1000));
                        }
                    })
                    .response
                    .on_hover_text("DAX IQ sample rate = width of spectrum skimmed");
                if self.flex_rate != before && running {
                    self.engine.set_radio_rate(self.flex_rate);
                }
            }
            let label = if running { "■ Stop" } else { "▶ Start" };
            if ui.button(label).clicked() {
                if running {
                    self.engine.stop();
                } else {
                    self.error = self.source_config().and_then(|cfg| self.engine.start(cfg)).err();
                    self.selected = None;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            // Narrower than egui's default 100 points; the value box beside each gives precision.
            ui.spacing_mut().slider_width = 60.0;
            // Each label goes before its slider: egui's own slider text sits after it, which
            // reads as the label of the next slider in a row.
            let detect_tip = "Signals must be this many dB above the local noise level to get a \
                              decoder. Lower it to catch weaker signals (more false decodes). \
                              It does not change the waterfall.";
            ui.label("Detect ≥").on_hover_text(detect_tip);
            ui.add(egui::Slider::new(&mut self.settings.threshold_db, 4.0..=30.0).suffix(" dB"))
                .on_hover_text(detect_tip);
            ui.label("Max decoders");
            ui.add(egui::DragValue::new(&mut self.settings.max_decoders).range(1..=2000))
                .on_hover_text("Most decoders that can run at once");
            ui.separator();
            ui.label("Waterfall:");
            let black_tip = "Signal level, in dB above the noise, drawn as the dark background. \
                             Raise it to darken the waterfall and hide noise.";
            ui.label("Black level").on_hover_text(black_tip);
            ui.add(egui::Slider::new(&mut self.floor_db, -10.0..=20.0).suffix(" dB")).on_hover_text(black_tip);
            let contrast_tip = "dB from background to brightest color. Smaller means more contrast.";
            ui.label("Contrast").on_hover_text(contrast_tip);
            ui.add(egui::Slider::new(&mut self.range_db, 10.0..=50.0).suffix(" dB")).on_hover_text(contrast_tip);
            ui.separator();
            ui.checkbox(&mut self.settings.swap_iq, "Swap I/Q");
            if ui.button("Full span").clicked() {
                self.view_rate = 0;
            }
            ui.separator();
            let dir = crate::textlog::log_dir();
            let label = if self.settings.log_text { "Saving text" } else { "Save text" };
            ui.toggle_value(&mut self.settings.log_text, label).on_hover_text(format!(
                "Save each decoder's text to its own file (date_time_frequency.txt) in {}",
                dir.display()
            ));
            if ui.button("Open folder").on_hover_text(dir.display().to_string()).clicked() {
                let _ = std::fs::create_dir_all(&dir);
                open_folder(&dir);
            }
            ui.separator();
            let watched = crate::alerts::parse_watch_list(&self.alert_calls).len();
            let label = if watched > 0 { format!("Alerts ({watched})") } else { "Alerts…".to_string() };
            if ui.selectable_label(self.show_alert_window, label).on_hover_text("Callsigns to watch for").clicked() {
                self.show_alert_window = !self.show_alert_window;
            }
            if ui.selectable_label(self.show_prefs, "Preferences…").on_hover_text("Decoder settings (Cmd+, or Ctrl+,)").clicked() {
                self.show_prefs = !self.show_prefs;
            }
            // Slice readouts: A and B on the top line, C and D below.
            if !self.slices.is_empty() {
                ui.separator();
                ui.label("kHz").on_hover_text("Radio slices on this panadapter (frequency in kHz, mode)");
                egui::Grid::new("slices").num_columns(2).spacing([14.0, 2.0]).show(ui, |ui| {
                    for row in [['A', 'B'], ['C', 'D']] {
                        if !row.iter().any(|l| self.slices.iter().any(|s| s.letter == *l)) {
                            continue;
                        }
                        for letter in row {
                            match self.slices.iter().find(|s| s.letter == letter) {
                                Some(s) => {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(letter.to_string())
                                                .strong()
                                                .color(Color32::WHITE)
                                                .background_color(SLICE_RED),
                                        );
                                        ui.label(
                                            egui::RichText::new(format!("{:.3}  {}", s.hz / 1e3, s.mode))
                                                .monospace()
                                                .size(14.0)
                                                .strong(),
                                        );
                                    });
                                }
                                None => {
                                    ui.label("");
                                }
                            }
                        }
                        ui.end_row();
                    }
                });
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(Palette::of(ui).error, e);
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let saved = Saved {
            kind: self.kind,
            flex_addr: self.flex_addr.clone(),
            flex_channel: self.flex_channel,
            flex_rate: self.flex_rate,
            wav_path: self.wav_path.clone(),
            wav_center_khz: self.wav_center_khz,
            synth_rate: self.synth_rate,
            synth_center_khz: self.synth_center_khz,
            synth_stations: self.synth_stations,
            synth_snr: self.synth_snr,
            threshold_db: self.settings.threshold_db,
            swap_iq: self.settings.swap_iq,
            max_decoders: self.settings.max_decoders,
            decoder_spacing_hz: self.settings.decoder_spacing_hz,
            hold_s: self.settings.hold_s,
            log_text: self.settings.log_text,
            alert_calls: self.alert_calls.clone(),
            floor_db: self.floor_db,
            range_db: self.range_db,
            was_running: self.engine.is_running(),
            ph_enabled: self.ph_enabled,
            ph_host: self.ph_host.clone(),
            ph_port: self.ph_port,
        };
        eframe::set_value(storage, STORAGE_KEY, &saved);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(30));
        self.dev_screenshot(ctx);

        if let Some(rx) = &self.discovery {
            if let Ok(res) = rx.try_recv() {
                self.discovery = None;
                match res {
                    Ok(r) if r.is_empty() => self.error = Some("No FlexRadio found on the LAN".into()),
                    Ok(r) => {
                        if self.flex_addr.is_empty() {
                            self.flex_addr = r[0].ip.clone();
                        }
                        self.radios = r;
                        self.error = None;
                    }
                    Err(e) => self.error = Some(format!("Discovery failed: {e}")),
                }
            }
        }
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if let Some(p) = dropped.into_iter().next() {
            self.kind = SrcKind::Wav;
            self.wav_path = p.display().to_string();
        }
        self.partyhams.configure(self.ph_enabled, &self.ph_host, self.ph_port);
        if self.settings != self.sent_settings {
            self.engine.set_settings(self.settings.clone());
            self.sent_settings = self.settings.clone();
        }

        // Snapshot shared state.
        let (rate, center, bins, bin_hz, rows_per_s, decoders, status, load, new_rows, slices) = {
            let mut s = self.engine.shared.lock();
            (
                s.rate,
                s.center_hz,
                s.wf_bins,
                s.wf_bin_hz,
                s.wf_rows_per_s,
                s.decoders.clone(),
                s.status.clone(),
                s.load,
                std::mem::take(&mut s.new_rows),
                s.slices.clone(),
            )
        };
        // The engine turns logging off if it can't write; reflect that in the button.
        if std::mem::take(&mut self.engine.shared.lock().log_failed) {
            self.settings.log_text = false;
            self.sent_settings.log_text = false;
        }
        // Only Morse-like signals are shown; the rest are digital modes or noise.
        let total_signals = decoders.len();
        let decoders: Vec<DecoderView> = decoders.into_iter().filter(|d| d.cw).collect();
        if rate != self.view_rate && rate > 0 {
            self.view_rate = rate;
            let half = rate as f64 * 0.48;
            self.view = (-half, half);
        }
        // Keep the waterfall history in place on the band when the panadapter moves.
        if self.center != 0.0 && center != self.center && bin_hz > 0.0 {
            self.wf.shift_bins(((center - self.center) / bin_hz).round() as i64);
        }
        self.wf.push_rows(new_rows, bins);

        if let Some((letter, off)) = self.tune_request.take() {
            if !self.engine.tune_cw(letter, center + off) {
                self.error = Some("Tuning needs a FlexRadio source".into());
            }
        }

        // Look for watched callsigns in the text of signals decoding right now.
        let now = std::time::Instant::now();
        if now.duration_since(self.last_alert_scan) >= Duration::from_millis(500) {
            self.last_alert_scan = now;
            self.alerts.expire(now);
            let mut raised = 0;
            // Not while the watch list is being edited: a half-typed call like "W" would match
            // all over the band.
            let scanning = !self.show_alert_window;
            for d in decoders.iter().filter(|d| scanning && d.idle_s < 3.0) {
                raised += self.alerts.check(&d.text, center + d.offset_hz, now);
            }
            if self.partyhams.enabled() {
                // A station calling CQ whose call hasn't been worked on this band.
                for d in decoders.iter().filter(|d| d.idle_s < 3.0) {
                    let Some(call) = d.cq_call() else { continue };
                    let hz = center + d.offset_hz;
                    if self.partyhams.is_new(call, hz) {
                        self.alerts.not_worked(call, hz, now);
                    }
                }
            }
            // Once a call is logged (or the connection is off) its not-worked alerts go.
            let ph = &self.partyhams;
            self.alerts.retain_not_worked(|call, hz| ph.enabled() && ph.status(call, hz) != Some(partyhams::Worked::Worked));
            if raised > 0 {
                // Bounces the Dock icon / flashes the taskbar if the window isn't in front.
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
            }
        }

        self.slices = slices;
        self.center = center;
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ui));

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.monospace(format!(
                    "{:.3} kHz | {} kHz IQ | {} signals ({} CW) | DSP load {:.0}% | {}",
                    center / 1e3,
                    rate / 1000,
                    total_signals,
                    decoders.len(),
                    load * 100.0,
                    status
                ));
                match self.partyhams.link() {
                    Link::Off => {}
                    Link::Connecting(e) => {
                        let msg = if e.is_empty() { "Party Hams: connecting…".to_string() } else { format!("Party Hams: {e}") };
                        ui.colored_label(Palette::of(ui).error, msg);
                    }
                    Link::Connected(who) => {
                        ui.colored_label(Palette::of(ui).new_call, format!("Party Hams: {who}"));
                    }
                }
            });
        });

        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma)) {
            self.show_prefs = !self.show_prefs;
        }
        self.alert_window(ctx);
        self.prefs_window(ctx);
        if self.alerts.watching() || !self.alerts.list.is_empty() || self.partyhams.enabled() {
            egui::TopBottomPanel::bottom("alerts")
                .resizable(true)
                .default_height(96.0)
                .min_height(40.0)
                .show(ctx, |ui| self.alert_panel(ui, center));
        }

        egui::TopBottomPanel::bottom("decode").min_height(44.0).show(ctx, |ui| {
            let sel = self.selected.and_then(|id| decoders.iter().find(|d| d.id == id));
            match sel {
                Some(d) => {
                    ui.horizontal(|ui| {
                        ui.monospace(format!(
                            "{:.2} kHz  {:.0} WPM  {:.0} dB",
                            (center + d.offset_hz) / 1e3,
                            d.wpm,
                            d.snr_db
                        ));
                    });
                    let hz = center + d.offset_hz;
                    let cq = d.cq_call();
                    let is_new = |call: &str| cq == Some(call) && self.partyhams.is_new(call, hz);
                    ui.label(colored_text(tail_chars(&d.text, 160), FontId::monospace(15.0), &Palette::of(ui), &is_new));
                }
                None => {
                    ui.weak("Click a signal or spot to follow its decoded text. Right-click one to set a radio slice there in CW. Drag the frequency scale to move the radio's panadapter. Scroll to zoom, drag the waterfall to pan, double-click it for full span.");
                }
            }
        });

        egui::CentralPanel::default().frame(egui::Frame::none().fill(Color32::from_rgb(8, 20, 34))).show(ctx, |ui| {
            let full = ui.available_rect_before_wrap();
            if rate == 0 || bins == 0 {
                ui.painter().text(full.center(), Align2::CENTER_CENTER, "Choose a source and press Start", FontId::proportional(18.0), Color32::GRAY);
                return;
            }
            // Spot rows get a generous share of the width so they can show running text.
            let label_w = (full.width() * 0.36).clamp(240.0, 720.0);
            let pal = Palette::of(ui);
            let wf_rect = Rect::from_min_max(full.min, pos2(full.max.x - SCALE_W - label_w, full.max.y));
            let scale_rect = Rect::from_min_max(pos2(wf_rect.max.x, full.min.y), pos2(wf_rect.max.x + SCALE_W, full.max.y));
            let label_rect = Rect::from_min_max(pos2(scale_rect.max.x, full.min.y), full.max);

            self.handle_view_input(ui, wf_rect.union(scale_rect), rate, &decoders);

            let (lo, hi) = self.view;
            let f_to_y = |f: f64| -> f32 { wf_rect.top() + ((hi - f) / (hi - lo)) as f32 * wf_rect.height() };

            let tex = self.wf.texture(ctx, wf_rect.height().max(1.0) as usize, self.view, bin_hz, self.floor_db, self.range_db);
            let painter = ui.painter_at(full);
            self.wf.draw(&painter, wf_rect, &tex);

            // Time ruler: one tick per 5 s of history.
            if rows_per_s > 0.0 {
                let px_per_s = wf_rect.width() / HISTORY_COLS as f32 * rows_per_s;
                let mut x = wf_rect.right();
                let mut s = 0;
                while x > wf_rect.left() {
                    painter.line_segment([pos2(x, wf_rect.bottom() - 6.0), pos2(x, wf_rect.bottom())], Stroke::new(1.0_f32, Color32::GRAY));
                    if s > 0 {
                        painter.text(pos2(x, wf_rect.bottom() - 8.0), Align2::CENTER_BOTTOM, format!("-{s}s"), FontId::monospace(10.0), Color32::GRAY);
                    }
                    x -= px_per_s * 5.0;
                    s += 5;
                }
            }

            // Frequency scale.
            painter.rect_filled(scale_rect, 0.0, pal.scale_bg);
            let step = nice_step((hi - lo) / (scale_rect.height() as f64 / 50.0));
            let mut f = ((center + lo) / step).ceil() * step;
            while f <= center + hi {
                let y = f_to_y(f - center);
                painter.line_segment([pos2(scale_rect.left(), y), pos2(scale_rect.left() + 6.0, y)], Stroke::new(1.0_f32, pal.scale_fg));
                let txt = if step >= 1000.0 { format!("{:.0}", f / 1e3) } else if step >= 100.0 { format!("{:.1}", f / 1e3) } else { format!("{:.2}", f / 1e3) };
                painter.text(pos2(scale_rect.left() + 8.0, y), Align2::LEFT_CENTER, txt, FontId::monospace(11.0), pal.scale_fg);
                f += step;
            }

            // Radio slice markers: a line across the waterfall, tagged with the slice letter.
            for sl in &self.slices {
                let y = f_to_y(sl.hz - center);
                if (wf_rect.top()..=wf_rect.bottom()).contains(&y) {
                    painter.line_segment([pos2(wf_rect.left(), y), pos2(scale_rect.left(), y)], Stroke::new(1.0_f32, SLICE_RED.gamma_multiply(0.7)));
                    let tag = Rect::from_min_size(pos2(scale_rect.left() + 1.0, y - 7.0), vec2(14.0, 14.0));
                    painter.rect_filled(tag, 2.0, SLICE_RED);
                    painter.text(tag.center(), Align2::CENTER_CENTER, sl.letter.to_string(), FontId::monospace(11.0), Color32::WHITE);
                }
            }

            // Highlight selected / hovered signals across the waterfall.
            let band_px = ((60.0 / (hi - lo)) as f32 * wf_rect.height()).max(3.0);
            for (id, alpha) in [(self.hovered, 30u8), (self.selected, 55u8)] {
                if let Some(d) = id.and_then(|id| decoders.iter().find(|d| d.id == id)) {
                    let y = f_to_y(d.offset_hz);
                    if (wf_rect.top()..=wf_rect.bottom()).contains(&y) {
                        let r = Rect::from_center_size(pos2(wf_rect.center().x, y), vec2(wf_rect.width(), band_px * 2.0));
                        painter.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(60, 110, 230, alpha));
                        painter.rect_stroke(r, 0.0, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 160, 255, alpha * 3)));
                    }
                }
            }

            // Spot labels.
            painter.rect_filled(label_rect, 0.0, pal.list_bg);
            let mut items: Vec<(&DecoderView, f32)> = decoders
                .iter()
                .filter_map(|d| {
                    let y = f_to_y(d.offset_hz);
                    if !(wf_rect.top()..=wf_rect.bottom()).contains(&y) {
                        return None;
                    }
                    // Mark every tracked signal at the waterfall's leading edge.
                    let c = if d.key_down { pal.dot_keyed } else { pal.dot_idle };
                    painter.circle_filled(pos2(scale_rect.right() - 6.0, y), 3.0, c);
                    painter.line_segment([pos2(wf_rect.right() - 8.0, y), pos2(wf_rect.right(), y)], Stroke::new(2.0_f32, c));
                    // Listed until the hold time after the last decoded character.
                    if d.text.trim().is_empty() || d.idle_s as f64 > self.settings.hold_s {
                        return None;
                    }
                    Some((d, y))
                })
                .collect();
            let max_n = (label_rect.height() / LINE_H) as usize;
            if items.len() > max_n {
                items.sort_by(|a, b| priority(b.0).total_cmp(&priority(a.0)));
                items.truncate(max_n);
            }
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let mut placed: Vec<f32> = items.iter().map(|i| i.1).collect();
            for i in 1..placed.len() {
                placed[i] = placed[i].max(placed[i - 1] + LINE_H);
            }
            let bottom = label_rect.bottom() - LINE_H / 2.0;
            for i in (0..placed.len()).rev() {
                let lim = if i + 1 < placed.len() { placed[i + 1] - LINE_H } else { bottom };
                placed[i] = placed[i].min(lim).max(label_rect.top() + LINE_H / 2.0);
            }

            let label_resp = ui.interact(label_rect, ui.id().with("labels"), Sense::click());
            let pointer = label_resp.hover_pos();
            self.hovered = None;
            if label_resp.secondary_clicked() {
                self.menu_target = None;
            }
            let font = FontId::monospace(12.0);
            let char_w = ui.fonts(|f| f.glyph_width(&font, 'M'));
            for ((d, y), py) in items.iter().zip(&placed) {
                let x0 = label_rect.left() + 14.0;
                let row = Rect::from_min_max(pos2(x0 - 2.0, py - LINE_H / 2.0), pos2(label_rect.right() - 2.0, py + LINE_H / 2.0));
                let is_sel = self.selected == Some(d.id);
                let is_hover = pointer.is_some_and(|p| row.contains(p));
                if is_hover {
                    self.hovered = Some(d.id);
                    if label_resp.clicked() {
                        self.selected = Some(d.id);
                    }
                    if label_resp.secondary_clicked() {
                        self.selected = Some(d.id);
                        self.menu_target = Some((d.id, d.offset_hz));
                    }
                }
                painter.line_segment([pos2(scale_rect.right() - 4.0, *y), pos2(x0 - 4.0, *py)], Stroke::new(1.0_f32, pal.leader));
                if is_sel {
                    painter.rect_filled(row, 2.0, pal.selected_bg);
                } else if is_hover {
                    painter.rect_filled(row, 2.0, pal.hover_bg);
                }
                // CQ marker column, then as much of the running text as fits.
                if d.cq {
                    painter.add(egui::Shape::convex_polygon(
                        vec![pos2(x0, py - 5.0), pos2(x0 + 8.0, *py), pos2(x0, py + 5.0)],
                        pal.cq_marker,
                        Stroke::NONE,
                    ));
                }
                // Estimated speed, fixed width so the text columns line up: "(25) ", "( 8) ".
                painter.text(
                    pos2(x0 + 12.0, *py),
                    Align2::LEFT_CENTER,
                    format!("({:>2.0})", d.wpm.min(99.0)),
                    font.clone(),
                    pal.wpm,
                );
                let text_x = x0 + 12.0 + 5.0 * char_w;
                let max_chars = ((row.right() - text_x - 4.0) / char_w).max(1.0) as usize;
                let text = d.text.trim();
                let shown = if text.chars().count() > max_chars {
                    format!("…{}", tail_chars(text, max_chars - 1))
                } else {
                    text.to_string()
                };
                let hz = center + d.offset_hz;
                let cq = d.cq_call();
                let is_new = |call: &str| cq == Some(call) && self.partyhams.is_new(call, hz);
                let galley = painter.layout_job(colored_text(&shown, font.clone(), &pal, &is_new));
                painter.galley(pos2(text_x, py - galley.size().y / 2.0), galley, Color32::WHITE);
            }
            if self.menu_target.is_some() {
                label_resp.context_menu(|ui| self.slice_menu(ui));
            }
        });
    }
}

impl App {
    /// Dev aid: with IQSKIMMER_SCREENSHOT=<file.bmp>, save a screenshot after 15 s and exit.
    fn dev_screenshot(&mut self, ctx: &egui::Context) {
        let Ok(path) = std::env::var("IQSKIMMER_SCREENSHOT") else { return };
        if !self.screenshot_requested && self.started.elapsed() > Duration::from_secs(15) {
            self.screenshot_requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
        }
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let _ = write_bmp(&path, &img);
            std::process::exit(0);
        }
    }

    /// Window for editing the alert watch list.
    fn alert_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_alert_window;
        egui::Window::new("Callsign alerts").open(&mut open).collapsible(false).show(ctx, |ui| {
            ui.label("Callsigns to watch for, separated by commas:");
            let edit = egui::TextEdit::multiline(&mut self.alert_calls)
                .desired_rows(3)
                .desired_width(340.0)
                .hint_text("W1AW, K1ABC, VE3XYZ");
            if ui.add(edit).changed() {
                self.alert_calls = self.alert_calls.to_ascii_uppercase();
                self.alerts.set_watch_list(&self.alert_calls);
            }
            ui.weak(
                "When one is decoded, it's listed under the decoded text. Alerts clear after 5 \
                 minutes. Matching pauses while this window is open.",
            );
        });
        self.show_alert_window = open;
    }

    /// Window for the less often changed decoder settings.
    fn prefs_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_prefs;
        egui::Window::new("Preferences").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            egui::Grid::new("prefs").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Decoder spacing");
                ui.add(egui::Slider::new(&mut self.settings.decoder_spacing_hz, 20.0..=200.0).step_by(5.0).suffix(" Hz"))
                    .on_hover_text(
                        "Closest two decoders may be. Of two signals closer than this, only the \
                         stronger is decoded. Lower it to separate stations calling close together; \
                         raise it if one signal shows as two lines.",
                    );
                ui.end_row();
                ui.label("Hold text");
                ui.add(egui::Slider::new(&mut self.settings.hold_s, 5.0..=120.0).step_by(5.0).suffix(" s"))
                    .on_hover_text(
                        "How long a decoder's line stays up after its last character, so text \
                         isn't lost while a station pauses or listens.",
                    );
                ui.end_row();
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Defaults").clicked() {
                    self.settings.decoder_spacing_hz = DEFAULT_DECODER_SPACING_HZ;
                    self.settings.hold_s = DEFAULT_HOLD_S;
                }
                ui.weak(format!("spacing {DEFAULT_DECODER_SPACING_HZ:.0} Hz, hold {DEFAULT_HOLD_S:.0} s"));
            });
            ui.separator();
            ui.checkbox(&mut self.ph_enabled, "Party Hams connection").on_hover_text(
                "Ask Party Hams Logger whether each decoded call has been worked on this band in \
                 CW. Calls not yet worked show in bright green and are listed in the alerts. \
                 Turn on Logs → Skimmer API… in Party Hams Logger first.",
            );
            ui.add_enabled_ui(self.ph_enabled, |ui| {
                egui::Grid::new("partyhams").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("Logger address");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ph_host)
                            .desired_width(140.0)
                            .hint_text(partyhams::DEFAULT_HOST),
                    )
                    .on_hover_text("127.0.0.1 if Party Hams Logger runs on this computer, else its IP address");
                    ui.end_row();
                    ui.label("Port");
                    ui.add(egui::DragValue::new(&mut self.ph_port).range(1..=65535));
                    ui.end_row();
                });
                let pal = Palette::of(ui);
                match self.partyhams.link() {
                    Link::Off => {}
                    Link::Connecting(e) if e.is_empty() => {
                        ui.weak("Connecting…");
                    }
                    Link::Connecting(e) => {
                        ui.colored_label(pal.error, format!("Not connected: {e}"));
                    }
                    Link::Connected(who) => {
                        ui.colored_label(pal.new_call, format!("Connected: {who}"));
                    }
                }
            });
        });
        self.show_prefs = open;
    }

    /// The list of alerts, newest first. Double-click one to move slice A there.
    fn alert_panel(&mut self, ui: &mut egui::Ui, center: f64) {
        let pal = Palette::of(ui);
        ui.horizontal(|ui| {
            ui.strong("Alerts");
            ui.weak("double-click one to move slice A there");
            if !self.alerts.list.is_empty() && ui.small_button("Clear").clicked() {
                self.alerts.list.clear();
            }
        });
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if self.alerts.list.is_empty() {
                ui.weak("No alerts yet");
            }
            let font = FontId::monospace(13.0);
            let mut tune = None;
            for a in &self.alerts.list {
                let mut job = egui::text::LayoutJob::default();
                let plain = egui::TextFormat::simple(font.clone(), pal.text);
                job.append(&format!("{}  ", a.when.format("%Y-%m-%d %H:%M:%S")), 0.0, plain.clone());
                let call_color = if a.kind == AlertKind::NotWorked { pal.new_call } else { pal.call };
                job.append(&format!("{:<10}", a.call), 0.0, egui::TextFormat::simple(font.clone(), call_color));
                job.append(&format!(" {:>10.2} kHz  {}", a.hz / 1e3, a.mode), 0.0, plain);
                if a.kind == AlertKind::NotWorked {
                    let band = partyhams::band_for(a.hz).unwrap_or("");
                    job.append(
                        &format!("  NOT WORKED on {band} {}", a.mode),
                        0.0,
                        egui::TextFormat::simple(font.clone(), pal.new_call),
                    );
                }
                // A full-width clickable row rather than a label, which would select text on
                // double-click instead of reporting it.
                let galley = ui.painter().layout_job(job);
                let (rect, row) =
                    ui.allocate_exact_size(vec2(ui.available_width(), galley.size().y + 2.0), Sense::click());
                if row.hovered() {
                    ui.painter().rect_filled(rect, 2.0, pal.hover_bg);
                }
                ui.painter().galley(pos2(rect.left() + 2.0, rect.top() + 1.0), galley, pal.text);
                if row.on_hover_text("Double-click to move slice A here").double_clicked() {
                    tune = Some(a.hz);
                }
            }
            if let Some(hz) = tune {
                self.tune_request = Some(('A', hz - center));
            }
        });
    }

    /// Right-click menu for a signal: one entry per open radio slice.
    fn slice_menu(&mut self, ui: &mut egui::Ui) {
        let Some((_, off)) = self.menu_target else {
            ui.close_menu();
            return;
        };
        ui.label(egui::RichText::new(format!("{:.2} kHz", (self.center + off) / 1e3)).strong());
        ui.separator();
        if self.slices.is_empty() {
            ui.weak("No radio slices on this panadapter");
        }
        let letters: Vec<char> = self.slices.iter().map(|s| s.letter).collect();
        for letter in letters {
            if ui.button(format!("Set Slice {letter} here")).clicked() {
                self.tune_request = Some((letter, off));
                ui.close_menu();
            }
        }
    }

    fn handle_view_input(&mut self, ui: &mut egui::Ui, rect: Rect, rate: u32, decoders: &[DecoderView]) {
        let resp = ui.interact(rect, ui.id().with("wf"), Sense::click_and_drag());
        let (mut lo, mut hi) = self.view;
        let limit = rate as f64 / 2.0;
        let y_to_f = |y: f32, lo: f64, hi: f64| hi - ((y - rect.top()) / rect.height()) as f64 * (hi - lo);
        if resp.double_clicked() {
            self.view_rate = 0;
            return;
        }
        // Right-click on or near a signal (its trace or dot) opens the slice menu.
        if resp.secondary_clicked() {
            self.menu_target = resp.interact_pointer_pos().and_then(|p| {
                let f = y_to_f(p.y, lo, hi);
                let tol = ((hi - lo) / rect.height() as f64 * 10.0).max(60.0);
                decoders
                    .iter()
                    .filter(|d| (d.offset_hz - f).abs() < tol)
                    .min_by(|a, b| (a.offset_hz - f).abs().total_cmp(&(b.offset_hz - f).abs()))
                    .map(|d| (d.id, d.offset_hz))
            });
            if let Some((id, _)) = self.menu_target {
                self.selected = Some(id);
            }
        }
        if self.menu_target.is_some() {
            resp.context_menu(|ui| self.slice_menu(ui));
        }
        if let Some(p) = resp.hover_pos() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 {
                let f = y_to_f(p.y, lo, hi);
                let k = (-scroll as f64 * 0.003).exp();
                let span = ((hi - lo) * k).clamp(300.0, 2.0 * limit);
                let frac = (hi - f) / (hi - lo);
                hi = f + frac * span;
                lo = hi - span;
            }
        }
        // Dragging the frequency scale moves the radio's panadapter; the scale follows the
        // pointer like a grabbed map (drag down to go up in frequency).
        let scale_left = rect.right() - SCALE_W;
        if resp.hover_pos().is_some_and(|p| p.x >= scale_left) || self.pan_drag.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if resp.drag_started() && resp.interact_pointer_pos().is_some_and(|p| p.x >= scale_left) {
            self.pan_drag = Some(PanDrag { start_center: self.center, dy: 0.0, sent_hz: self.center, sent_at: None });
        }
        if let Some(pd) = &mut self.pan_drag {
            pd.dy += resp.drag_delta().y;
            let target = (pd.start_center + pd.dy as f64 / rect.height() as f64 * (hi - lo)).round();
            let released = !resp.dragged();
            let due = released || pd.sent_at.is_none_or(|t| t.elapsed() >= PAN_DRAG_INTERVAL);
            if due && (target - pd.sent_hz).abs() >= 1.0 {
                pd.sent_hz = target;
                pd.sent_at = Some(std::time::Instant::now());
                if !self.engine.set_radio_center(target) {
                    self.error = Some("Moving the panadapter needs a FlexRadio source".into());
                }
            }
            if released {
                self.pan_drag = None;
            }
        } else if resp.dragged() {
            let df = resp.drag_delta().y as f64 / rect.height() as f64 * (hi - lo);
            lo += df;
            hi += df;
        }
        let span = hi - lo;
        if lo < -limit {
            lo = -limit;
            hi = lo + span;
        }
        if hi > limit {
            hi = limit;
            lo = (hi - span).max(-limit);
        }
        self.view = (lo, hi);
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let f = y_to_f(p.y, lo, hi);
                let tol = (hi - lo) / rect.height() as f64 * 10.0;
                self.selected = decoders
                    .iter()
                    .filter(|d| (d.offset_hz - f).abs() < tol.max(60.0))
                    .min_by(|a, b| (a.offset_hz - f).abs().total_cmp(&(b.offset_hz - f).abs()))
                    .map(|d| d.id);
            }
        }
    }
}

/// Show a folder in Finder / Explorer / the desktop's file manager.
fn open_folder(dir: &std::path::Path) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(cmd).arg(dir).spawn();
}

fn priority(d: &DecoderView) -> f32 {
    let mut p = d.snr_db - d.idle_s;
    if d.cq {
        p += 30.0;
    }
    if !d.label.is_empty() {
        p += 20.0;
    }
    p
}

fn nice_step(raw: f64) -> f64 {
    for s in [10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1e3, 2e3, 5e3, 10e3, 20e3, 50e3] {
        if s >= raw {
            return s;
        }
    }
    100e3
}

fn tail_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    match s.char_indices().nth(count.saturating_sub(n)) {
        Some((i, _)) => &s[i..],
        None => s,
    }
}

/// How often a scale drag sends the radio a new panadapter center.
const PAN_DRAG_INTERVAL: Duration = Duration::from_millis(100);

struct PanDrag {
    /// Panadapter center (Hz) when the drag started.
    start_center: f64,
    /// Pointer movement since then, in points.
    dy: f32,
    /// Last center sent to the radio, and when.
    sent_hz: f64,
    sent_at: Option<std::time::Instant>,
}

/// Slice markers and readout tags (all slices look alike apart from their letter).
const SLICE_RED: Color32 = Color32::from_rgb(255, 70, 70);

/// Colors drawn by hand (decoded text, spot list, frequency scale), picked for the current
/// light or dark theme. The waterfall itself stays dark in both.
struct Palette {
    text: Color32,
    call: Color32,
    /// A call Party Hams Logger says hasn't been worked on this band and mode.
    new_call: Color32,
    keyword: Color32,
    wpm: Color32,
    error: Color32,
    list_bg: Color32,
    scale_bg: Color32,
    scale_fg: Color32,
    leader: Color32,
    selected_bg: Color32,
    hover_bg: Color32,
    dot_idle: Color32,
    dot_keyed: Color32,
    cq_marker: Color32,
}

impl Palette {
    fn of(ui: &egui::Ui) -> Self {
        if ui.visuals().dark_mode { Self::dark() } else { Self::light() }
    }

    fn dark() -> Self {
        Self {
            text: Color32::from_rgb(215, 220, 225),
            call: Color32::from_rgb(255, 95, 85),
            new_call: Color32::from_rgb(60, 255, 60),
            keyword: Color32::from_rgb(110, 150, 255),
            wpm: Color32::from_rgb(150, 160, 175),
            error: Color32::from_rgb(255, 120, 100),
            list_bg: Color32::from_rgb(14, 18, 24),
            scale_bg: Color32::from_rgb(20, 24, 30),
            scale_fg: Color32::LIGHT_GRAY,
            leader: Color32::from_gray(140),
            selected_bg: Color32::from_rgb(30, 55, 120),
            hover_bg: Color32::from_gray(50),
            dot_idle: Color32::from_rgb(230, 210, 60),
            dot_keyed: Color32::from_rgb(120, 255, 140),
            cq_marker: Color32::from_rgb(60, 200, 60),
        }
    }

    fn light() -> Self {
        Self {
            text: Color32::from_rgb(25, 28, 32),
            call: Color32::from_rgb(195, 25, 25),
            new_call: Color32::from_rgb(0, 160, 0),
            keyword: Color32::from_rgb(25, 75, 200),
            wpm: Color32::from_rgb(95, 100, 110),
            error: Color32::from_rgb(190, 30, 30),
            list_bg: Color32::from_rgb(246, 247, 249),
            scale_bg: Color32::from_rgb(230, 232, 236),
            scale_fg: Color32::from_gray(60),
            leader: Color32::from_gray(150),
            selected_bg: Color32::from_rgb(190, 210, 250),
            hover_bg: Color32::from_gray(222),
            dot_idle: Color32::from_rgb(205, 150, 0),
            dot_keyed: Color32::from_rgb(20, 165, 60),
            cq_marker: Color32::from_rgb(20, 150, 40),
        }
    }
}

/// Decoded text with callsigns in red and common CW words in blue, like CW Skimmer.
/// Callsigns for which `is_new` is true (the call a station is CQing with, which Party Hams
/// Logger says hasn't been worked on this band and mode) are bright green instead.
/// Words are runs of letters, digits and '/', so calls glued to punctuation or prosigns
/// (`VE2GDI+`, `<BK>N3MK`) still highlight.
fn colored_text(text: &str, font: FontId, pal: &Palette, is_new: &dyn Fn(&str) -> bool) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let fmt = |c: Color32| egui::TextFormat::simple(font.clone(), c);
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '/';
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let w = is_word(c);
        let end = rest.find(|ch: char| is_word(ch) != w).unwrap_or(rest.len());
        let (tok, tail) = rest.split_at(end);
        let color = if !w {
            pal.text
        } else if crate::dsp::callsign::is_callsign(tok) {
            if is_new(tok) { pal.new_call } else { pal.call }
        } else if matches!(tok, "CQ" | "TEST" | "TU" | "DE" | "QRZ" | "QRL" | "K" | "5NN" | "73") {
            pal.keyword
        } else {
            pal.text
        };
        job.append(tok, 0.0, fmt(color));
        rest = tail;
    }
    job
}

/// Waterfall history and its ring-buffer texture (one texture column per row of spectrum).
struct Waterfall {
    rows: VecDeque<Vec<u8>>,
    total: u64,
    bins: usize,
    tex: Option<TextureHandle>,
    key: Option<(usize, (f64, f64), f64, f32, f32)>,
    pix_bins: Vec<(usize, usize)>,
    lut: [Color32; 256],
    unrendered: usize,
}

impl Waterfall {
    fn new() -> Self {
        Self {
            rows: VecDeque::new(),
            total: 0,
            bins: 0,
            tex: None,
            key: None,
            pix_bins: Vec::new(),
            lut: [Color32::BLACK; 256],
            unrendered: 0,
        }
    }

    /// Move the history `shift` bins down the spectrum, for a panadapter center that moved up by
    /// that much, so signals stay at their frequency. Uncovered bins read as noise floor.
    fn shift_bins(&mut self, shift: i64) {
        if shift == 0 {
            return;
        }
        let floor = ((0.0 - WF_DB_MIN) / WF_DB_STEP) as u8;
        for row in &mut self.rows {
            let n = row.len() as i64;
            if shift.abs() >= n {
                row.fill(floor);
            } else if shift > 0 {
                row.copy_within(shift as usize.., 0);
                row[(n - shift) as usize..].fill(floor);
            } else {
                row.copy_within(..(n + shift) as usize, (-shift) as usize);
                row[..(-shift) as usize].fill(floor);
            }
        }
        self.key = None;
    }

    fn push_rows(&mut self, rows: Vec<Vec<u8>>, bins: usize) {
        if bins != self.bins {
            self.rows.clear();
            self.bins = bins;
            self.key = None;
        }
        for r in rows {
            if r.len() != bins {
                continue;
            }
            if self.rows.len() == HISTORY_COLS {
                self.rows.pop_front();
            }
            self.rows.push_back(r);
            self.total += 1;
            self.unrendered += 1;
        }
    }

    fn render_column(&self, row: &[u8], out: &mut [Color32]) {
        for (px, &(a, b)) in out.iter_mut().zip(&self.pix_bins) {
            let v = row[a..=b].iter().copied().max().unwrap_or(0);
            *px = self.lut[v as usize];
        }
    }

    fn texture(&mut self, ctx: &egui::Context, h: usize, view: (f64, f64), bin_hz: f64, floor: f32, range: f32) -> TextureHandle {
        let key = (h, view, bin_hz, floor, range);
        if self.key != Some(key) || self.tex.is_none() {
            self.key = Some(key);
            let n = self.bins;
            let (lo, hi) = view;
            let to_bin = |f: f64| ((f / bin_hz + n as f64 / 2.0).floor().max(0.0) as usize).min(n.saturating_sub(1));
            self.pix_bins = (0..h)
                .map(|y| {
                    let f_top = hi - y as f64 / h as f64 * (hi - lo);
                    let f_bot = hi - (y + 1) as f64 / h as f64 * (hi - lo);
                    let (a, b) = (to_bin(f_bot), to_bin(f_top));
                    (a.min(b), b.max(a))
                })
                .collect();
            for (q, c) in self.lut.iter_mut().enumerate() {
                *c = palette(((wf_db(q as u8) - floor) / range).clamp(0.0, 1.0));
            }
            let mut img = ColorImage::new([HISTORY_COLS, h], Color32::from_rgb(0, 12, 30));
            let mut col = vec![Color32::BLACK; h];
            let first = self.total - self.rows.len() as u64;
            for (i, r) in self.rows.iter().enumerate() {
                let x = ((first + i as u64) % HISTORY_COLS as u64) as usize;
                self.render_column(r, &mut col);
                for (y, c) in col.iter().enumerate() {
                    img.pixels[y * HISTORY_COLS + x] = *c;
                }
            }
            match &mut self.tex {
                Some(t) => t.set(img, TextureOptions::LINEAR),
                None => self.tex = Some(ctx.load_texture("waterfall", img, TextureOptions::LINEAR)),
            }
            self.unrendered = 0;
        } else if self.unrendered > 0 {
            let n_new = self.unrendered.min(self.rows.len());
            let mut col = vec![Color32::BLACK; h];
            for i in self.rows.len() - n_new..self.rows.len() {
                let seq = self.total - (self.rows.len() - i) as u64;
                self.render_column(&self.rows[i], &mut col);
                let img = ColorImage { size: [1, h], pixels: col.clone() };
                self.tex.as_mut().unwrap().set_partial([(seq % HISTORY_COLS as u64) as usize, 0], img, TextureOptions::LINEAR);
            }
            self.unrendered = 0;
        }
        self.tex.clone().unwrap()
    }

    fn draw(&self, painter: &egui::Painter, rect: Rect, tex: &TextureHandle) {
        // Newest column at the right edge.
        let head = (self.total % HISTORY_COLS as u64) as f32 / HISTORY_COLS as f32;
        let split = rect.left() + (1.0 - head) * rect.width();
        let uv = |a: f32, b: f32| Rect::from_min_max(pos2(a, 0.0), pos2(b, 1.0));
        painter.image(tex.id(), Rect::from_min_max(rect.min, pos2(split, rect.bottom())), uv(head, 1.0), Color32::WHITE);
        painter.image(tex.id(), Rect::from_min_max(pos2(split, rect.top()), rect.max), uv(0.0, head), Color32::WHITE);
    }
}

fn palette(t: f32) -> Color32 {
    const STOPS: [(f32, [f32; 3]); 5] = [
        (0.0, [0.0, 14.0, 34.0]),
        (0.3, [0.0, 60.0, 100.0]),
        (0.6, [30.0, 180.0, 210.0]),
        (0.85, [170.0, 240.0, 255.0]),
        (1.0, [255.0, 255.0, 255.0]),
    ];
    for w in STOPS.windows(2) {
        let ((t0, c0), (t1, c1)) = (w[0], w[1]);
        if t <= t1 {
            let f = ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
            let c = |i: usize| (c0[i] + (c1[i] - c0[i]) * f) as u8;
            return Color32::from_rgb(c(0), c(1), c(2));
        }
    }
    Color32::WHITE
}


fn write_bmp(path: &str, img: &ColorImage) -> std::io::Result<()> {
    let [w, h] = img.size;
    let size = 54 + 4 * w * h;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&[0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(-(h as i32)).to_le_bytes());
    b.extend_from_slice(&[1, 0, 32, 0]);
    b.extend_from_slice(&[0u8; 24]);
    for p in &img.pixels {
        b.extend_from_slice(&[p.b(), p.g(), p.r(), 255]);
    }
    std::fs::write(path, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifting_keeps_signals_at_their_frequency() {
        let mut wf = Waterfall::new();
        // One row of 10 bins with a "signal" in bin 6.
        let mut row = vec![0u8; 10];
        row[6] = 200;
        wf.push_rows(vec![row], 10);
        // Center moved up by 2 bins: the signal now sits 2 bins lower.
        wf.shift_bins(2);
        assert_eq!(wf.rows[0].iter().position(|&v| v == 200), Some(4));
        // And back down by 3: it moves 3 bins higher.
        wf.shift_bins(-3);
        assert_eq!(wf.rows[0].iter().position(|&v| v == 200), Some(7));
        // Moving it off the end loses it.
        wf.shift_bins(-5);
        assert!(!wf.rows[0].contains(&200));
    }
}
