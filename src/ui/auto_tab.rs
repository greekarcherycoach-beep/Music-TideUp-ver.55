//! "Αυτόματο": one click runs every available way to fill what is missing (see `auto.rs`) with a live status.
use super::widgets::{card_full, progress, section};
use super::TabCtx;
use crate::auto::{self, Handle, St};
use crate::theme;
use crate::util::Cancel;
use eframe::egui::{self, RichText};

#[derive(Default)]
pub struct AutoTab {
    handle: Option<Handle>,
    cancel: Option<Cancel>,
    confirm: bool,
}

impl AutoTab {
    pub fn on_refresh(&mut self, _removed: &[std::path::PathBuf], _changed: &[std::path::PathBuf]) {}

    pub fn busy(&self) -> bool {
        self.handle.as_ref().map(|h| !h.lock().unwrap().finished).unwrap_or(false)
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut TabCtx) {
        let running = self.busy();
        let n = cx.lib.tracks.iter().filter(|t| t.readable()).count();
        let (no_year, no_cover, no_bpm, no_key, no_genre, no_artist) = {
            let t = || cx.lib.tracks.iter().filter(|t| t.readable());
            (t().filter(|t| t.year.is_none()).count(), t().filter(|t| !t.has_cover).count(), t().filter(|t| t.bpm.is_none()).count(), t().filter(|t| t.key.trim().is_empty()).count(), t().filter(|t| t.genres.is_empty()).count(), t().filter(|t| t.artist.trim().is_empty() || t.title.trim().is_empty()).count())
        };
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            card_full(ui, |ui| {
                section(ui, "⚡", "Αυτόματη επεξεργασία με ένα κλικ", theme::ACCENT);
                ui.label(RichText::new("Για τα αρχεία της τρέχουσας προβολής (ή όλη τη βιβλιοθήκη, αν δεν έχεις εστίαση) τρέχουν με σειρά όλα τα βήματα. Κάθε βήμα δοκιμάζει τις πηγές με τη σειρά και, όταν μία πετύχει, προχωράει στο επόμενο αρχείο. Συμπληρώνονται ΜΟΝΟ όσα λείπουν· οι εγγραφές είναι ασφαλείς (επαλήθευση + αναίρεση από το κουμπί «Αναίρεση»).").color(theme::TEXT_SOFT));
                ui.add_space(6.0);
                let o = &mut cx.settings.auto;
                ui.add_enabled_ui(!running, |ui| {
                    ui.checkbox(&mut o.ident, format!("Αναγνώριση — καλλιτέχνης/τίτλος από τον ήχο (AcoustID) ({no_artist} αρχεία)"));
                    ui.checkbox(&mut o.year, format!("Έτος κυκλοφορίας — άλμπουμ → Discogs → MusicBrainz ({no_year} χωρίς έτος)"));
                    ui.checkbox(&mut o.cover, format!("Εξώφυλλα — φάκελος → Deezer / iTunes / MusicBrainz / Discogs ({no_cover} χωρίς)"));
                    ui.checkbox(&mut o.analysis, format!("Ανάλυση ήχου — BPM ({no_bpm} χωρίς), Key ({no_key} χωρίς), Energy, Danceability, Genre ({no_genre} χωρίς)"));
                    ui.add_enabled(o.analysis, egui::Checkbox::new(&mut o.verify, "Διασταύρωση ειδών με Discogs / MusicBrainz / άλμπουμ (όσα μένουν αβέβαια δεν γράφουν genre)"));
                });
                ui.label(RichText::new("Οι λεπτομερείς ρυθμίσεις κάθε βήματος (πηγές, όρια, τι γράφεται) είναι αυτές των αντίστοιχων tabs: Εξώφυλλα, Ανάλυση ήχου, Επεξεργασία tags → Έτος.").small().color(theme::DIM));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if running {
                        if ui.add(theme::danger_btn("■ Διακοπή")).clicked() {
                            if let Some(c) = &self.cancel {
                                c.cancel();
                            }
                        }
                        let paused = crate::jobs::paused();
                        if ui.button(if paused { "▶ Συνέχεια" } else { "⏸ Παύση" }).clicked() {
                            crate::jobs::toggle_pause();
                        }
                    } else if ui.add_enabled(n > 0, theme::go_btn(format!("▶ Εκκίνηση ({n} αρχεία)"))).clicked() {
                        self.confirm = true;
                    }
                });
            });
            ui.add_space(10.0);

            let mut finish: Option<Vec<std::path::PathBuf>> = None;
            if let Some(h) = &self.handle {
                let mut g = h.lock().unwrap();
                card_full(ui, |ui| {
                    let title = if g.finished { if g.cancelled { "Διακόπηκε" } else { "Ολοκληρώθηκε" } } else { "Εκτελείται" };
                    section(ui, if g.finished { "✔" } else { "⏳" }, title, if g.finished { theme::OK } else { theme::WARN });
                    if let Some(e) = &g.error {
                        ui.label(RichText::new(e).color(theme::DANGER));
                    }
                    if let Some(i) = g.current {
                        let s = &g.stages[i];
                        ui.label(RichText::new(format!("Τρέχον βήμα: {} — {}", s.name, s.what)).strong().color(theme::TEXT));
                        progress(ui, s.done, s.total, &format!("Αυτόματο: {}", s.name));
                        if !g.file.is_empty() {
                            ui.label(RichText::new(format!("Τελευταίο αρχείο: {}", g.file)).small().color(theme::MUTED));
                        }
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                    }
                    ui.add_space(6.0);
                    for s in &g.stages {
                        let (icon, col) = match s.st {
                            St::Pending => ("○", theme::DIM),
                            St::Running => ("⏳", theme::WARN),
                            St::Done => ("✔", theme::OK),
                            St::Skipped => ("⏭", theme::MUTED),
                            St::Failed => ("✘", theme::DANGER),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(icon).color(col).size(18.0));
                            ui.label(RichText::new(s.name).strong().color(theme::TEXT));
                            if s.total > 0 || s.done > 0 {
                                ui.label(RichText::new(format!("{}/{} · γράφτηκαν {} · παραλείφθηκαν {} · σφάλματα {}", s.done, s.total, s.ok, s.skipped, s.errors)).color(theme::TEXT_SOFT));
                            }
                            if !s.note.is_empty() {
                                ui.label(RichText::new(&s.note).small().color(if s.st == St::Failed { theme::DANGER } else { theme::MUTED }));
                            }
                        });
                    }
                    if g.finished {
                        ui.add_space(6.0);
                        let secs = g.started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                        ui.label(RichText::new(format!("{} αρχεία άλλαξαν · διάρκεια {}:{:02}:{:02}", g.changed.len(), secs / 3600, secs / 60 % 60, secs % 60)).color(theme::TEXT));
                        if g.review > 0 {
                            ui.label(RichText::new(format!("⚠ {} κομμάτια έχουν αβέβαιο είδος και δεν γράφτηκε genre. Άνοιξε «Ανάλυση ήχου» → «⚠ Προς έλεγχο» για να τα αποφασίσεις (χωρίς νέα ανάλυση).", g.review)).color(theme::WARN));
                        }
                        ui.label(RichText::new("Αναίρεση: κουμπί «Αναίρεση» κάτω δεξιά (ένα βήμα για όλη την αυτόματη επεξεργασία).").small().color(theme::DIM));
                        if !g.refreshed {
                            g.refreshed = true;
                            finish = Some(g.changed.clone());
                        }
                    }
                    if !g.log.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new("Τελευταίες ενέργειες").small().color(theme::MUTED));
                        egui::ScrollArea::vertical().max_height(180.0).stick_to_bottom(true).show(ui, |ui| {
                            for l in g.log.iter() {
                                ui.label(RichText::new(l).small().color(theme::TEXT_SOFT));
                            }
                        });
                    }
                });
            }
            if let Some(ch) = finish {
                if !ch.is_empty() {
                    cx.refresh(vec![], ch);
                }
                cx.toast("Η αυτόματη επεξεργασία τελείωσε.");
            }
        });

        if self.confirm {
            let mut open = true;
            let mut go = false;
            egui::Window::new("Εκκίνηση αυτόματης επεξεργασίας").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).open(&mut open).show(cx.egui, |ui| {
                ui.set_width(520.0);
                ui.label(format!("Θα επεξεργαστούν {n} αρχεία: θα συμπληρωθούν μόνο όσα λείπουν (tags, εξώφυλλα, BPM/Key/Energy/Danceability/Genre). Τα tags γράφονται ασφαλώς, με επαλήθευση, και η ενέργεια αναιρείται με ένα κλικ. Μπορείς να κάνεις παύση ή διακοπή όποτε θέλεις."));
                ui.label(RichText::new("Με πολλά αρχεία η διαδικασία παίρνει ώρες (όρια αιτημάτων Discogs/MusicBrainz και ανάλυση ήχου)· προτείνεται να δουλεύεις σε παρτίδες με «εστίαση».").small().color(theme::MUTED));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::go_btn("▶ Ναι, ξεκίνα")).clicked() {
                        go = true;
                    }
                    if ui.button("Άκυρο").clicked() {
                        self.confirm = false;
                    }
                });
            });
            if !open {
                self.confirm = false;
            }
            if go {
                self.confirm = false;
                crate::jobs::resume();
                let tracks: Vec<crate::model::Track> = cx.lib.tracks.clone();
                let (h, c) = auto::start(tracks, cx.settings.clone(), cx.settings.auto.clone(), cx.egui.clone());
                self.handle = Some(h);
                self.cancel = Some(c);
            }
        }
    }
}
