//! The real connection history screen, sharing the native app's design tokens.
//! One bounded worker owns history queries, preference writes and cache lookups.
use super::{
    GREEN, ORANGE, card, duration, muted, state_color, state_label, status_text, timestamp,
};
use crate::{
    connections::*,
    i18n::{Language, message, tr},
    model::{Config, Sample},
    monitor::App,
    storage::Outage,
};
use egui::{RichText, Vec2};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

enum Command {
    Load(u64, ConnectionQuery),
    Configure(Preferences),
    Clear,
    Name(IpAddr),
}
struct Loaded {
    history: ConnectionHistory,
    quality: Vec<Sample>,
}
enum Reply {
    Loaded(u64, Result<Loaded, String>),
    Changed(Result<(), String>),
    Name(IpAddr, Result<Option<NameHint>, String>),
}
type NameResult = Result<Option<NameHint>, String>;
struct CachedName {
    at: Instant,
    ttl: Duration,
    result: NameResult,
}
pub(super) struct ConnectionView {
    sender: mpsc::SyncSender<Command>,
    receiver: mpsc::Receiver<Reply>,
    busy: bool,
    revision: u64,
    dirty: bool,
    last_scan: Option<f64>,
    debounce: Option<Instant>,
    preferences: Preferences,
    search: String,
    protocol: Option<Protocol>,
    state: Option<String>,
    history: Option<ConnectionHistory>,
    quality: Vec<Sample>,
    selected: Option<ConnectionRow>,
    pub incident: Option<Outage>,
    confirm_clear: bool,
    notice: Option<String>,
    name: Option<Result<Option<NameHint>, String>>,
    transition: Option<Instant>,
}
impl ConnectionView {
    pub fn new(app: &Arc<App>, ctx: &egui::Context) -> Self {
        let (sender, commands) = mpsc::sync_channel(1);
        let (responses, receiver) = mpsc::channel();
        let weak = Arc::downgrade(app);
        let context = ctx.clone();
        std::thread::spawn(move || {
            let mut names: HashMap<IpAddr, CachedName> = HashMap::new();
            while let Ok(command) = commands.recv() {
                let Some(app) = weak.upgrade() else {
                    break;
                };
                let reply = match command {
                    Command::Load(revision, query) => Reply::Loaded(
                        revision,
                        (|| {
                            let store = app.store.lock().expect("store");
                            let history = store.connections(&query).map_err(|e| e.to_string())?;
                            let quality = if query.incident.is_some() {
                                store
                                    .quality_evidence(query.start, query.end)
                                    .map_err(|e| e.to_string())?
                            } else {
                                Vec::new()
                            };
                            Ok(Loaded { history, quality })
                        })(),
                    ),
                    Command::Configure(preferences) => Reply::Changed(
                        app.set_connection_preferences(preferences)
                            .map_err(|e| e.to_string()),
                    ),
                    Command::Clear => {
                        Reply::Changed(app.clear_connection_history().map_err(|e| e.to_string()))
                    }
                    Command::Name(ip) => {
                        let result = if let Some(entry) = names
                            .get(&ip)
                            .filter(|entry| entry.at.elapsed() < entry.ttl)
                        {
                            entry.result.clone()
                        } else {
                            let value = if app.snapshot().demo {
                                Err("Cached names are unavailable in demo mode.".into())
                            } else {
                                cached_name(ip).map_err(|e| e.to_string())
                            };
                            let ttl = Duration::from_secs(match &value {
                                Ok(Some(hint)) => hint.ttl_seconds.clamp(1, 300) as u64,
                                _ => 60,
                            });
                            if names.len() >= 64
                                && let Some(oldest) =
                                    names.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| *k)
                            {
                                names.remove(&oldest);
                            }
                            names.insert(
                                ip,
                                CachedName {
                                    at: Instant::now(),
                                    ttl,
                                    result: value.clone(),
                                },
                            );
                            value
                        };
                        Reply::Name(ip, result)
                    }
                };
                if responses.send(reply).is_err() {
                    break;
                }
                if app.window_visible.load(Ordering::Acquire) {
                    context.request_repaint();
                }
            }
        });
        Self {
            sender,
            receiver,
            busy: false,
            revision: 0,
            dirty: true,
            last_scan: None,
            debounce: None,
            preferences: app.snapshot().config.connections,
            search: String::new(),
            protocol: None,
            state: None,
            history: None,
            quality: Vec::new(),
            selected: None,
            incident: None,
            confirm_clear: false,
            notice: None,
            name: None,
            transition: None,
        }
    }
    pub fn invalidate(&mut self) {
        self.revision += 1;
        self.dirty = true;
    }
    #[cfg(feature = "screenshots")]
    pub fn prepare_capture(&mut self, range: (f64, f64)) -> Result<(), String> {
        let mut query = if let Some(incident) = &self.incident {
            let end = incident.ended_at.unwrap_or(incident.last_seen_at);
            let mut query =
                ConnectionQuery::range((incident.started_at - 30.0).max(0.0), end + 30.0);
            query.incident = Some((incident.started_at, end));
            query
        } else {
            ConnectionQuery::range(range.0, range.1)
        };
        query.limit = 200;
        self.submit(Command::Load(self.revision, query));
        match self
            .receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("Connection capture preparation failed: {e}"))?
        {
            Reply::Loaded(_, result) => {
                let data = result?;
                self.history = Some(data.history);
                self.quality = data.quality;
                self.busy = false;
                self.dirty = false;
                Ok(())
            }
            _ => Err("Unexpected connection capture preparation response.".into()),
        }
    }
    pub fn select_incident(&mut self, incident: Outage) {
        self.incident = Some(incident);
        self.selected = None;
        self.search.clear();
        self.protocol = None;
        self.state = None;
        self.invalidate();
    }
    pub fn update_incident(&mut self, report: &crate::storage::Report) {
        if let Some(old) = &self.incident
            && let Some(current) = report.outages.iter().find(|e| e.id == old.id)
            && (current.last_seen_at != old.last_seen_at || current.status != old.status)
        {
            self.incident = Some(current.clone());
            self.invalidate();
        }
    }
    fn submit(&mut self, command: Command) {
        if self.busy {
            return;
        }
        match self.sender.try_send(command) {
            Ok(()) => {
                self.busy = true;
                self.notice = None;
            }
            Err(error) => self.notice = Some(error.to_string()),
        }
    }
    pub fn receive(&mut self, config: &mut Config, app: &App) {
        while let Ok(reply) = self.receiver.try_recv() {
            self.busy = false;
            match reply {
                Reply::Loaded(revision, Ok(data)) if revision == self.revision => {
                    if let Some(selected) = &self.selected {
                        self.selected = data
                            .history
                            .rows
                            .iter()
                            .find(|r| same_row(selected, r))
                            .cloned();
                    }
                    self.history = Some(data.history);
                    self.quality = data.quality;
                    self.transition = Some(Instant::now());
                }
                Reply::Loaded(revision, Err(error)) if revision == self.revision => {
                    self.notice = Some(error)
                }
                Reply::Loaded(..) => {}
                Reply::Changed(result) => {
                    if let Err(error) = result {
                        self.notice = Some(error);
                    }
                    config.connections = app.snapshot().config.connections;
                    self.preferences.enabled = config.connections.enabled;
                    self.selected = None;
                    self.name = None;
                    self.history = None;
                    self.invalidate();
                }
                Reply::Name(ip, result) => {
                    if self.selected.as_ref().and_then(remote_ip) == Some(ip) {
                        self.name = Some(result);
                    }
                }
            }
        }
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        app: &Arc<App>,
        config: &mut Config,
        range: (f64, f64),
    ) {
        self.receive(config, app);
        let language = config.language;
        let t = |key| tr(language, key);
        let collection = app.connections.lock().expect("connection status").clone();
        if collection.last_scan != self.last_scan {
            self.last_scan = collection.last_scan;
            self.invalidate();
        }
        if let Some(deadline) = self.debounce {
            if Instant::now() >= deadline {
                self.debounce = None;
                self.invalidate();
            } else {
                ui.ctx()
                    .request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }
        let demo = app.snapshot().demo;
        card(ui).show(ui,|ui| {
            ui.horizontal_wrapped(|ui| {
                let mut enabled=config.connections.enabled;
                if ui.add_enabled(!demo && !self.busy,egui::Checkbox::new(&mut enabled,t("Record application connections"))).changed() {
                    let mut preferences=config.connections.clone();preferences.enabled=enabled;
                    self.submit(Command::Configure(preferences));
                }
                let phase=if demo {Phase::Paused} else if !config.connections.enabled {Phase::Disabled} else {collection.phase};
                let amount=ui.ctx().animate_bool_with_time(ui.id().with("recording_status"),phase==Phase::Recording,if config.reduced_motion {0.0} else {0.14});
                let from=ui.visuals().weak_text_color();let to=status_text(ui,GREEN);
                let blend=|a:u8,b:u8|egui::lerp((a as f32)..=(b as f32),amount).round() as u8;
                let color=egui::Color32::from_rgb(blend(from.r(),to.r()),blend(from.g(),to.g()),blend(from.b(),to.b()));
                ui.colored_label(color,t(phase.label()));
            });
            muted(ui,t("Local history only. No packet contents, byte counts, or requested site names."));
            if let Some(at)=collection.last_scan {
                if matches!(collection.phase,Phase::Unavailable|Phase::Error) {muted(ui,message(language,"Last attempt: {}",&[timestamp(at)]));}
                else {muted(ui,message(language,"Last snapshot: {} · {} endpoints · {} ms",&[timestamp(at),collection.endpoints.to_string(),collection.duration_ms.to_string()]));}
            }
            if !collection.warnings.is_empty() {
                egui::CollapsingHeader::new(t("Collection details")).show(ui,|ui| {
                    for warning in &collection.warnings {ui.label(crate::i18n::diagnostic(language,warning));}
                });
            }
            egui::CollapsingHeader::new(t("Recording options")).show(ui,|ui| {
                ui.add_enabled_ui(!demo && !self.busy,|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(t("Snapshot interval"));ui.add(egui::DragValue::new(&mut self.preferences.interval_seconds).range(5..=300).suffix(t(" seconds")));
                        ui.label(t("Keep history for"));ui.add(egui::DragValue::new(&mut self.preferences.retention_days).range(1..=30).suffix(t(" days")));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(t("Maximum observations"));ui.add(egui::DragValue::new(&mut self.preferences.max_observations).range(5000..=100_000).speed(100.0));
                        if ui.button(t("Save recording options")).clicked() {self.submit(Command::Configure(self.preferences.clone()));}
                    });
                });
                muted(ui,t("The first limit reached removes the oldest snapshots. Short connections between snapshots can be missed."));
                ui.add_space(6.0);
                if !self.confirm_clear {
                    if ui.add_enabled(!demo && !self.busy,egui::Button::new(t("Clear connection history…"))).clicked() {self.confirm_clear=true;}
                } else {
                    ui.label(t("Delete recorded application connections? Network quality history and preferences are kept."));
                    muted(ui,t("New snapshots will continue if recording is on."));
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(!self.busy,egui::Button::new(t("Delete connection history"))).clicked() {self.confirm_clear=false;self.submit(Command::Clear);}
                        if ui.button(t("Cancel")).clicked() {self.confirm_clear=false;}
                    });
                }
            });
            egui::CollapsingHeader::new(t("What is measured?")).show(ui,|ui| {
                ui.label(t("TCP: local and remote addresses, ports, OS state, and process identity when permitted. UDP: local bound endpoint; remote peer is unavailable."));
                ui.label(t("First and last seen are sample times, not connection start or end. Matching activity does not establish the cause of an outage."));
                ui.label(t("Per-app bytes and packet loss require additional tracing that this app does not enable. ICMP latency belongs to the network checks, not an application."));
            });
        });
        ui.add_space(14.0);
        if let Some(incident) = self.incident.clone() {
            card(ui).show(ui,|ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(t("Incident context"));
                    if ui.small_button(t("All connections")).clicked() {self.incident=None;self.selected=None;self.invalidate();}
                });
                ui.label(format!("{} — {} · {}",timestamp(incident.started_at),timestamp(incident.ended_at.unwrap_or(incident.last_seen_at)),duration(incident.total_duration_seconds,language)));
                ui.label(crate::i18n::diagnostic(language,&incident.explanation));
                muted(ui,t("Includes 30 seconds before and after the observed incident. Nearby activity is context, not proof of a cause."));
                self.evidence_timeline(ui,&incident,language);
            });
            ui.add_space(14.0);
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text(t("Search app, PID, address or port"))
                        .desired_width(280.0)
                        .char_limit(160),
                )
                .changed()
            {
                self.selected = None;
                self.name = None;
                self.debounce = Some(Instant::now() + Duration::from_millis(180));
                ui.ctx().request_repaint_after(Duration::from_millis(180));
            }
            let previous = (self.protocol, self.state.clone());
            egui::ComboBox::from_id_salt("connection_protocol")
                .selected_text(
                    self.protocol
                        .map(|v| v.as_str())
                        .unwrap_or(t("All protocols")),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.protocol, None, t("All protocols"));
                    ui.selectable_value(&mut self.protocol, Some(Protocol::Tcp), "TCP");
                    ui.selectable_value(&mut self.protocol, Some(Protocol::Udp), "UDP");
                });
            egui::ComboBox::from_id_salt("connection_state")
                .selected_text(
                    self.state
                        .as_deref()
                        .map(|s| state_name(language, s))
                        .unwrap_or(t("All states")),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.state, None, t("All states"));
                    for state in [
                        "Established",
                        "Listening",
                        "Bound",
                        "Closed",
                        "SYN sent",
                        "SYN received",
                        "FIN wait 1",
                        "FIN wait 2",
                        "Close wait",
                        "Closing",
                        "Last ACK",
                        "Time wait",
                        "Delete TCB",
                        "Unknown",
                    ] {
                        ui.selectable_value(
                            &mut self.state,
                            Some(state.into()),
                            state_name(language, state),
                        );
                    }
                });
            if previous != (self.protocol, self.state.clone()) {
                self.selected = None;
                self.invalidate();
            }
            if ui
                .add_enabled(!self.busy, egui::Button::new(t("Refresh")))
                .clicked()
            {
                self.invalidate();
            }
        });
        if self.dirty && !self.busy && self.debounce.is_none() {
            let (start, end, incident) = if let Some(incident) = &self.incident {
                let end = incident.ended_at.unwrap_or(incident.last_seen_at);
                (
                    (incident.started_at - 30.0).max(0.0),
                    end + 30.0,
                    Some((incident.started_at, end)),
                )
            } else {
                (range.0, range.1, None)
            };
            let mut query = ConnectionQuery::range(start, end);
            query.search = self.search.clone();
            query.protocol = self.protocol;
            query.state = self.state.clone();
            query.incident = incident;
            self.dirty = false;
            self.submit(Command::Load(self.revision, query));
        }
        if self.busy {
            muted(ui, t("Loading connection evidence…"));
        }
        if let Some(notice) = &self.notice {
            ui.colored_label(
                status_text(ui, ORANGE),
                crate::i18n::diagnostic(language, notice),
            );
        }
        ui.add_space(8.0);
        let mut selection = None;
        if let Some(history) = &self.history {
            muted(
                ui,
                message(
                    language,
                    "{} retained observations · {} snapshots in this period",
                    &[
                        history.retained_observations.to_string(),
                        history.scan_count.to_string(),
                    ],
                ),
            );
            if let Some(at) = history.oldest_observation {
                muted(
                    ui,
                    message(
                        language,
                        "Oldest retained observation: {}",
                        &[timestamp(at)],
                    ),
                );
            }
            if history.rows.is_empty() {
                ui.add_space(12.0);
                ui.strong(t("No matching connection observations."));
                muted(
                    ui,
                    if !config.connections.enabled {
                        t(
                            "Turn on recording to collect future observations. Existing history remains available while recording is off.",
                        )
                    } else {
                        t(
                            "Try another filter or time period. No observations do not prove that an app was inactive.",
                        )
                    },
                );
            } else {
                // Bounded SQL output plus visible-row layout; long translations,
                // IPv6 endpoints and process paths truncate here, wrap in details.
                egui::ScrollArea::vertical()
                    .id_salt("connection_rows")
                    .max_height(330.0)
                    .auto_shrink([false, false])
                    .show_rows(ui, 62.0, history.rows.len(), |ui, range| {
                        for index in range {
                            let row = &history.rows[index];
                            let selected = self.selected.as_ref().is_some_and(|s| same_row(s, row));
                            let amount = ui.ctx().animate_bool_with_time(
                                ui.id().with(("connection_selection", index)),
                                selected,
                                if config.reduced_motion { 0.0 } else { 0.12 },
                            );
                            let background = if amount > 0.0 {
                                ui.visuals()
                                    .selection
                                    .bg_fill
                                    .gamma_multiply(0.35 + amount * 0.65)
                            } else {
                                ui.visuals().window_fill
                            };
                            let response = egui::Frame::new()
                                .fill(background)
                                .corner_radius(5)
                                .inner_margin(8)
                                .show(ui, |ui| {
                                    if let Some(start) = self.transition
                                        && !config.reduced_motion
                                    {
                                        ui.set_opacity(
                                            0.85 + 0.15
                                                * (start.elapsed().as_secs_f32() / 0.14).min(1.0),
                                        );
                                    }
                                    let width = ui.available_width();
                                    ui.horizontal(|ui| {
                                        ui.allocate_ui(Vec2::new(width * 0.30, 42.0), |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(
                                                        row.process.name.as_deref().unwrap_or(t(
                                                            "Process details unavailable",
                                                        )),
                                                    )
                                                    .strong(),
                                                )
                                                .truncate(),
                                            );
                                            muted(
                                                ui,
                                                format!(
                                                    "PID {} · {}",
                                                    row.process.pid, row.protocol
                                                ),
                                            );
                                        });
                                        ui.allocate_ui(Vec2::new(width * 0.40, 42.0), |ui| {
                                            let endpoint =
                                                row.remote.as_deref().unwrap_or(&row.local);
                                            ui.add(egui::Label::new(endpoint).truncate())
                                                .on_hover_text(endpoint);
                                            muted(ui, state_name(language, &row.state));
                                        });
                                        ui.vertical(|ui| {
                                            ui.label(
                                                timestamp(row.last_seen)
                                                    .split_once(' ')
                                                    .map(|(_, time)| time)
                                                    .unwrap_or_default(),
                                            );
                                            muted(
                                                ui,
                                                message(
                                                    language,
                                                    "{} samples",
                                                    &[row.observations.to_string()],
                                                ),
                                            );
                                        });
                                    });
                                })
                                .response
                                .interact(egui::Sense::click());
                            if response.clicked() {
                                selection = Some(row.clone());
                            }
                        }
                    });
                if history.truncated {
                    muted(
                        ui,
                        t(
                            "Showing the latest 200 groups. Narrow the search or time period for more detail.",
                        ),
                    );
                }
            }
        }
        if let Some(row) = selection {
            self.selected = Some(row);
            self.name = None;
            self.transition = Some(Instant::now());
        }
        if let Some(row) = self.selected.clone() {
            ui.add_space(12.0);
            self.details(ui, &row, language, demo);
        }
        if self.incident.is_some() {
            self.quality_details(ui, language);
        }
        // A short feedback transition ends. No timer survives settling or hiding.
        if let Some(start) = self.transition {
            if !config.reduced_motion && start.elapsed() < Duration::from_millis(140) {
                ui.ctx().request_repaint_after(Duration::from_millis(16));
            } else {
                self.transition = None;
            }
        }
    }
    fn details(&mut self, ui: &mut egui::Ui, row: &ConnectionRow, language: Language, demo: bool) {
        let t = |key| tr(language, key);
        card(ui).show(ui,|ui| {
            ui.strong(row.process.name.as_deref().unwrap_or(t("Process details unavailable")));
            ui.label(format!("PID {} · {} · {}",row.process.pid,row.protocol,state_name(language,&row.state)));
            if let Some(path)=&row.process.path {ui.add(egui::Label::new(path).wrap());}
            muted(ui,if let Some(created)=row.process.created_at() {message(language,"Process created: {}",&[timestamp(created)])} else {t("Process lifetime unavailable. This snapshot is not merged with other lifetimes.").into()});
            ui.label(format!("{}: {}",t("Local endpoint"),row.local));
            ui.label(format!("{}: {}",t("Remote endpoint"),row.remote.as_deref().unwrap_or(t("Unavailable for this endpoint"))));
            ui.label(message(language,"First seen: {} · Last seen: {}",&[timestamp(row.first_seen),timestamp(row.last_seen)]));
            if self.incident.is_some() {ui.label(message(language,"{} observations inside the incident · {} nearby",&[row.during_incident.to_string(),(row.observations-row.during_incident).to_string()]));}
            if let Some(ip)=remote_ip(row) {
                if ui.add_enabled(!self.busy && !demo,egui::Button::new(t("Look up cached name"))).clicked() {self.submit(Command::Name(ip));}
                if let Some(result)=&self.name {match result {
                    Ok(Some(hint))=>{ui.label(message(language,"Cached reverse DNS hint: {}",std::slice::from_ref(&hint.name)));}
                    Ok(None)=>{muted(ui,t("No cached reverse DNS name is available."));}
                    Err(error)=>{muted(ui,crate::i18n::diagnostic(language,error));}
                }}
                muted(ui,t("Uses only the current OS DNS cache, with no network request. A reverse name may differ from the site requested."));
            }
        });
    }
    fn evidence_timeline(&self, ui: &mut egui::Ui, incident: &Outage, language: Language) {
        let start = incident.started_at - 30.0;
        let end = incident.ended_at.unwrap_or(incident.last_seen_at) + 30.0;
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 58.0), egui::Sense::hover());
        let x = |time: f64| {
            rect.left()
                + ((time - start) / (end - start).max(1.0)).clamp(0.0, 1.0) as f32 * rect.width()
        };
        let band = egui::Rect::from_min_max(
            egui::pos2(x(incident.started_at), rect.top()),
            egui::pos2(
                x(end - 30.0).max(x(incident.started_at) + 1.0),
                rect.bottom(),
            ),
        );
        ui.painter()
            .rect_filled(band, 3.0, state_color(&incident.cause).gamma_multiply(0.2));
        for (label, y) in [
            (tr(language, "Network checks"), rect.top() + 13.0),
            (tr(language, "Connection snapshots"), rect.top() + 40.0),
        ] {
            ui.painter().hline(
                rect.x_range(),
                y,
                egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
            );
            // Hover legend keeps the narrow layout legible.
            ui.interact(
                egui::Rect::from_min_size(
                    egui::pos2(rect.left(), y - 6.0),
                    Vec2::new(rect.width(), 12.0),
                ),
                ui.id().with(label),
                egui::Sense::hover(),
            )
            .on_hover_text(label);
        }
        for sample in &self.quality {
            ui.painter().circle_filled(
                egui::pos2(x(sample.checked_at), rect.top() + 13.0),
                3.0,
                state_color(sample.state.as_str()),
            );
        }
        if let Some(history) = &self.history {
            for scan in &history.scans {
                let point = egui::pos2(x(scan.observed_at), rect.top() + 40.0);
                ui.painter()
                    .circle_filled(point, 3.0, if scan.complete { GREEN } else { ORANGE });
                ui.interact(
                    egui::Rect::from_center_size(point, Vec2::splat(12.0)),
                    ui.id().with(scan.observed_at.to_bits()),
                    egui::Sense::hover(),
                )
                .on_hover_text(message(
                    language,
                    "{} endpoints · {} ms · interval {}s",
                    &[
                        scan.endpoint_count.to_string(),
                        scan.duration_ms.to_string(),
                        scan.interval_seconds.to_string(),
                    ],
                ));
            }
        }
        muted(
            ui,
            format!(
                "{} · {}",
                tr(language, "Network checks"),
                tr(language, "Connection snapshots")
            ),
        );
        muted(
            ui,
            tr(
                language,
                "Timeline shows up to 120 latest checks and snapshots. Missing observations are not evidence of inactivity.",
            ),
        );
        if self.history.as_ref().is_some_and(|h| h.scan_count == 0) {
            muted(
                ui,
                tr(
                    language,
                    "No retained connection snapshots cover this window. Recording may have been off, paused, or expired.",
                ),
            );
        }
    }
    fn quality_details(&self, ui: &mut egui::Ui, language: Language) {
        let t = |key| tr(language, key);
        ui.add_space(12.0);
        egui::CollapsingHeader::new(t("Network evidence in this window")).show(ui,|ui| {
            muted(ui,t("Latest 12 retained checks. Router and public-target measurements remain separate from application activity."));
            for sample in self.quality.iter().take(12) {
                ui.separator();ui.label(format!("{} · {}",timestamp(sample.checked_at),state_label(language,sample.state.as_str())));
                let router=match sample.router.ok {Some(true)=>sample.router.latency_ms.map(|v|format!("{v:.1} ms")).unwrap_or(t("Responded").into()),Some(false)=>t("No reply").into(),None=>t("Unknown").into()};
                ui.label(format!("{}: {}",t("Router evidence"),router));
                for target in &sample.targets {
                    let result=match target.ok {Some(true)=>target.latency_ms.map(|v|format!("{v:.1} ms")).unwrap_or(t("Responded").into()),Some(false)=>t("No reply").into(),None=>t("Unknown").into()};
                    muted(ui,format!("{} · {} · {}",target.name.as_deref().unwrap_or_default(),target.address.as_deref().unwrap_or_default(),result));
                }
            }
            if self.quality.is_empty() {muted(ui,t("No retained network checks cover this window."));}
            if let Some(history)=&self.history {for scan in history.scans.iter().filter(|s|!s.complete).take(4) {muted(ui,format!("{} · {}",timestamp(scan.observed_at),scan.diagnostic));}}
        });
    }
}
fn same_row(a: &ConnectionRow, b: &ConnectionRow) -> bool {
    a.process == b.process
        && a.local == b.local
        && a.remote == b.remote
        && a.protocol == b.protocol
        && a.state == b.state
        && a.first_seen == b.first_seen
}
fn remote_ip(row: &ConnectionRow) -> Option<IpAddr> {
    row.remote
        .as_deref()?
        .parse::<SocketAddr>()
        .ok()
        .map(|v| v.ip())
}
fn state_name(language: Language, state: &str) -> &'static str {
    tr(
        language,
        match state {
            "Established" => "Established",
            "Listening" => "Listening",
            "Bound" => "Bound",
            "Closed" => "Closed",
            "SYN sent" => "SYN sent",
            "SYN received" => "SYN received",
            "FIN wait 1" => "FIN wait 1",
            "FIN wait 2" => "FIN wait 2",
            "Close wait" => "Close wait",
            "Closing" => "Closing",
            "Last ACK" => "Last ACK",
            "Time wait" => "Time wait",
            "Delete TCB" => "Delete TCB",
            _ => "Unknown",
        },
    )
}
