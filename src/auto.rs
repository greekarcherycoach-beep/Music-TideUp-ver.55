//! One-click pipeline: for the files of the current view it fills what is missing with every available source, in
//! order: identification (AcoustID), release year (album → Discogs → MusicBrainz), cover (folder → Deezer /
//! iTunes / MusicBrainz / Discogs…), audio analysis (BPM, Key, energy, danceability, genre), genre cross-check and
//! the writing of everything. Each step only touches what is missing, every write goes through the safe tag writer and
//! is recorded in the undo journal. The state is shared with the UI (`Shared`) so that it can show what is running.
use crate::analysis::{self, Analysis, Cache, Engines};
use crate::config::Settings;
use crate::journal::{self, Op};
use crate::model::Track;
use crate::util::Cancel;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AutoOptions {
    pub ident: bool,
    pub year: bool,
    pub cover: bool,
    pub analysis: bool,
    pub verify: bool,
}

impl Default for AutoOptions {
    fn default() -> Self {
        Self { ident: true, year: true, cover: true, analysis: true, verify: true }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum St {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Stage {
    pub name: &'static str,
    pub what: &'static str,
    pub st: St,
    pub done: usize,
    pub total: usize,
    pub ok: usize,
    pub skipped: usize,
    pub errors: usize,
    pub note: String,
}

impl Stage {
    fn new(name: &'static str, what: &'static str) -> Self {
        Stage { name, what, st: St::Pending, done: 0, total: 0, ok: 0, skipped: 0, errors: 0, note: String::new() }
    }
}

#[derive(Default)]
pub struct Shared {
    pub stages: Vec<Stage>,
    pub current: Option<usize>,
    pub file: String,
    pub log: VecDeque<String>,
    pub finished: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    pub changed: Vec<PathBuf>,
    pub review: usize,
    pub started: Option<Instant>,
    pub refreshed: bool,
}

pub type Handle = Arc<Mutex<Shared>>;

fn with(h: &Handle, f: impl FnOnce(&mut Shared)) {
    f(&mut h.lock().unwrap());
}

fn log(h: &Handle, s: impl Into<String>) {
    let s = s.into();
    with(h, |g| {
        g.log.push_back(s);
        while g.log.len() > 60 {
            g.log.pop_front();
        }
    });
}

struct Run {
    h: Handle,
    cancel: Cancel,
    ctx: eframe::egui::Context,
    ops: Mutex<Vec<Op>>,
    changed: Mutex<Vec<PathBuf>>,
}

impl Run {
    fn stage(&self, i: usize, f: impl FnOnce(&mut Stage)) {
        with(&self.h, |g| f(&mut g.stages[i]));
        self.ctx.request_repaint();
    }
    fn begin(&self, i: usize, total: usize, note: &str) {
        with(&self.h, |g| {
            g.current = Some(i);
            let s = &mut g.stages[i];
            s.st = St::Running;
            s.total = total;
            s.done = 0;
            s.note = note.to_string();
        });
        self.ctx.request_repaint();
    }
    fn tick(&self, i: usize, file: &str, ok: bool, skipped: bool, err: bool) {
        with(&self.h, |g| {
            g.file = file.to_string();
            let s = &mut g.stages[i];
            s.done += 1;
            s.ok += ok as usize;
            s.skipped += skipped as usize;
            s.errors += err as usize;
        });
        self.ctx.request_repaint();
    }
    fn end(&self, i: usize, st: St, note: &str) {
        self.stage(i, |s| {
            s.st = st;
            if !note.is_empty() {
                s.note = note.to_string();
            }
        });
    }
    fn stopped(&self) -> bool {
        crate::jobs::wait();
        self.cancel.is_cancelled()
    }
    fn wrote(&self, ops: Vec<Op>, p: &PathBuf) {
        self.ops.lock().unwrap().extend(ops);
        let mut c = self.changed.lock().unwrap();
        if !c.contains(p) {
            c.push(p.clone());
        }
    }
}

/// Starts the pipeline on a background thread.
pub fn start(tracks: Vec<Track>, settings: Settings, o: AutoOptions, ctx: eframe::egui::Context) -> (Handle, Cancel) {
    let mut stages = vec![];
    stages.push(Stage::new("Αναγνώριση", "καλλιτέχνης / τίτλος από τον ήχο (AcoustID) — το όνομα αρχείου δεν χρησιμοποιείται, γιατί η σειρά Artist/Title είναι αμφίσημη"));
    stages.push(Stage::new("Έτος κυκλοφορίας", "άλλα κομμάτια του άλμπουμ → Discogs → MusicBrainz"));
    stages.push(Stage::new("Εξώφυλλα", "φάκελος → Deezer / iTunes / MusicBrainz / Discogs"));
    stages.push(Stage::new("Ανάλυση ήχου", "BPM · Key · Energy · Danceability · Genre (MAEST)"));
    stages.push(Stage::new("Διασταύρωση ειδών", "MAEST ↔ Discogs ↔ MusicBrainz ↔ άλμπουμ"));
    stages.push(Stage::new("Εγγραφή tags ανάλυσης", "ασφαλής εγγραφή BPM / Key / Energy / Danceability / Genre"));
    let h: Handle = Arc::new(Mutex::new(Shared { stages, started: Some(Instant::now()), ..Default::default() }));
    let cancel = Cancel::new();
    let run = Run { h: h.clone(), cancel: cancel.clone(), ctx, ops: Mutex::new(vec![]), changed: Mutex::new(vec![]) };
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pipeline(&run, tracks, &settings, &o)));
        let ops = std::mem::take(&mut *run.ops.lock().unwrap());
        if !ops.is_empty() {
            journal::record("Αυτόματη επεξεργασία", ops);
        }
        let changed = std::mem::take(&mut *run.changed.lock().unwrap());
        with(&run.h, |g| {
            g.changed = changed;
            g.finished = true;
            g.cancelled = run.cancel.is_cancelled();
            g.current = None;
            if r.is_err() {
                g.error = Some("εσωτερικό σφάλμα — ό,τι είχε γραφτεί έχει καταγραφεί και αναιρείται".into());
            }
            for s in g.stages.iter_mut() {
                if s.st == St::Running {
                    s.st = St::Failed;
                }
            }
        });
        run.ctx.request_repaint();
    });
    (h, cancel)
}

fn refresh(tracks: &mut [Track], by_path: &mut HashMap<PathBuf, usize>, p: &PathBuf) {
    if let Some(&i) = by_path.get(p) {
        tracks[i] = crate::tags::read_track(p);
    }
}

fn pipeline(r: &Run, mut tracks: Vec<Track>, s: &Settings, o: &AutoOptions) {
    let mut by_path: HashMap<PathBuf, usize> = tracks.iter().enumerate().map(|(i, t)| (t.path.clone(), i)).collect();
    let keep_bak = s.keep_bak;
    let readable = |t: &Track| t.readable();

    // ---- 0. identification
    if o.ident {
        let todo: Vec<usize> = (0..tracks.len()).filter(|&i| readable(&tracks[i]) && (tracks[i].artist.trim().is_empty() || tracks[i].title.trim().is_empty())).collect();
        r.begin(0, todo.len(), "");
        for i in todo {
            if r.stopped() {
                break;
            }
            let p = tracks[i].path.clone();
            let name = tracks[i].file_name();
            let mut did = false;
            let t = &tracks[i];
            if (t.artist.trim().is_empty() || t.title.trim().is_empty()) && !s.acoustid_key.trim().is_empty() {
                match crate::identify::lookup_audio(t, &s.acoustid_key, true) {
                    Ok(Some(c)) => match crate::ui::edit_tab::apply_one(&p, &c, keep_bak) {
                        Ok((ops, _)) => {
                            r.wrote(ops, &p);
                            did = true;
                            log(&r.h, format!("Αναγνώριση (AcoustID): {name}"));
                            refresh(&mut tracks, &mut by_path, &p);
                        }
                        Err(e) => log(&r.h, format!("✘ {name}: {e}")),
                    },
                    Ok(None) => {}
                    Err(e) => crate::diag::log("αυτόματο-αναγνώριση", &format!("{name}: {e:#}")),
                }
            }
            r.tick(0, &name, did, !did, false);
        }
        r.end(0, if r.cancel.is_cancelled() { St::Skipped } else { St::Done }, "");
    } else {
        r.end(0, St::Skipped, "απενεργοποιημένο");
    }
    if r.cancel.is_cancelled() {
        return;
    }

    // ---- 1. year
    if o.year {
        let mut yo = s.edit.year.clone();
        yo.overwrite = false;
        let albums = crate::year::album_years(&tracks);
        let todo: Vec<usize> = (0..tracks.len()).filter(|&i| readable(&tracks[i]) && crate::year::needs(&tracks[i], &yo, &albums)).collect();
        r.begin(1, todo.len(), "");
        for i in todo {
            if r.stopped() {
                break;
            }
            let (p, name) = (tracks[i].path.clone(), tracks[i].file_name());
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::year::lookup(&tracks[i], &yo, &s.discogs_token, &albums)));
            match res {
                Ok(Ok(Some(f))) => {
                    crate::diag::log("έτος-κυκλοφορίας", &format!("{} | {} | {} | {}", p.display(), f.year, f.source, f.note));
                    // two sources that disagree a lot are not written automatically (the Edit tab shows them for review)
                    if f.note.contains("διαφωνία") {
                        log(&r.h, format!("Έτος: παράλειψη (διαφωνία πηγών) {name}"));
                        r.tick(1, &name, false, true, false);
                        continue;
                    }
                    match crate::year::to_change(&tracks[i], &f) {
                        Some(c) => match crate::ui::edit_tab::apply_one(&p, &c, keep_bak) {
                            Ok((ops, _)) => {
                                r.wrote(ops, &p);
                                refresh(&mut tracks, &mut by_path, &p);
                                log(&r.h, format!("Έτος {} ({}): {name}", f.year, f.source));
                                r.tick(1, &name, true, false, false);
                            }
                            Err(e) => {
                                log(&r.h, format!("✘ έτος {name}: {e}"));
                                r.tick(1, &name, false, false, true);
                            }
                        },
                        None => r.tick(1, &name, false, true, false),
                    }
                }
                Ok(Ok(None)) => r.tick(1, &name, false, true, false),
                Ok(Err(e)) => {
                    crate::diag::log("αυτόματο-έτος", &format!("{name}: {e:#}"));
                    r.tick(1, &name, false, false, true);
                }
                Err(_) => r.tick(1, &name, false, false, true),
            }
        }
        r.end(1, St::Done, "");
    } else {
        r.end(1, St::Skipped, "απενεργοποιημένο");
    }
    if r.cancel.is_cancelled() {
        return;
    }

    // ---- 2. covers
    if o.cover {
        let co = s.covers.clone();
        let keys = crate::covers::Keys { discogs: s.discogs_token.clone(), lastfm: s.lastfm_key.clone() };
        // album groups (one search per album); tracks without usable album tags are searched one by one
        let mut groups: Vec<(String, Vec<usize>)> = vec![];
        let mut idx: HashMap<String, usize> = HashMap::new();
        for (i, t) in tracks.iter().enumerate().filter(|(_, t)| readable(t) && !t.has_cover && !t.artist.trim().is_empty()) {
            let key = match crate::genrecheck::album_key(t) {
                Some(k) => format!("a|{k}"),
                None => format!("t|{}", t.path.display()),
            };
            match idx.get(&key) {
                Some(&g) => groups[g].1.push(i),
                None => {
                    idx.insert(key.clone(), groups.len());
                    groups.push((key, vec![i]));
                }
            }
        }
        r.begin(2, groups.len(), "");
        for (_, members) in groups {
            if r.stopped() {
                break;
            }
            let first = tracks[members[0]].clone();
            let name = first.file_name();
            let res: anyhow::Result<Option<(Vec<u8>, String)>> = (|| {
                if co.folder {
                    if let Some(dir) = first.path.parent() {
                        if let Some(img) = crate::covers::folder_image(dir) {
                            if let Ok(b) = std::fs::read(&img) {
                                if crate::covers::dims(&b).map(|(w, h)| w.min(h) >= co.min_px).unwrap_or(false) {
                                    return Ok(Some((b, "εικόνα φακέλου".to_string())));
                                }
                            }
                        }
                    }
                }
                let album = if crate::genrecheck::album_key(&first).is_some() { first.album.clone() } else { String::new() };
                crate::covers::find_best(&first.artist, &album, &first.title, &co, &keys)
            })();
            match res {
                Ok(Some((data, src))) => match crate::covers::normalize_image(&data, co.max_px, co.jpeg_quality) {
                    Ok(img) => {
                        let mut n = 0;
                        for &i in &members {
                            let p = tracks[i].path.clone();
                            if crate::covers::embed(&p, &img, keep_bak).is_ok() {
                                r.ops.lock().unwrap().push(Op::Note { text: format!("εξώφυλλο προστέθηκε: {}", p.display()) });
                                let mut c = r.changed.lock().unwrap();
                                c.push(p);
                                n += 1;
                            }
                        }
                        log(&r.h, format!("Εξώφυλλο ({src}): {name} · {n} αρχεία"));
                        r.tick(2, &name, n > 0, false, n == 0);
                    }
                    Err(e) => {
                        crate::diag::log("αυτόματο-εξώφυλλο", &format!("{name}: {e:#}"));
                        r.tick(2, &name, false, false, true);
                    }
                },
                Ok(None) => r.tick(2, &name, false, true, false),
                Err(e) => {
                    crate::diag::log("αυτόματο-εξώφυλλο", &format!("{name}: {e:#}"));
                    r.tick(2, &name, false, false, true);
                }
            }
        }
        r.end(2, St::Done, "");
    } else {
        r.end(2, St::Skipped, "απενεργοποιημένο");
    }
    if r.cancel.is_cancelled() {
        return;
    }

    // ---- 3. analysis (+ 4. genre cross-check, 5. writing)
    if !o.analysis {
        for i in 3..6 {
            r.end(i, St::Skipped, "απενεργοποιημένο");
        }
        return;
    }
    let ao = s.analysis.clone();
    // the library copy of a track may be older than what was just written: use the fresh tags
    let todo: Vec<Track> = tracks.iter().filter(|t| readable(t) && !ao.is_complete(t)).cloned().collect();
    let missing = analysis::models::missing(&ao.needed_models());
    if !missing.is_empty() {
        r.end(3, St::Failed, "Λείπουν τα μοντέλα ανάλυσης — άνοιξε μία φορά το tab «Ανάλυση ήχου» για να κατέβουν");
        r.end(4, St::Skipped, "");
        r.end(5, St::Skipped, "");
        return;
    }
    r.begin(3, todo.len(), "");
    let mut cache = Cache::load();
    let results: Mutex<Vec<(Track, Analysis)>> = Mutex::new(vec![]);
    if !todo.is_empty() {
        match Engines::load(&ao) {
            Ok(eng) => {
                let eng = Arc::new(eng);
                let shared = Mutex::new(std::mem::take(&mut cache));
                let pool = rayon::ThreadPoolBuilder::new().num_threads(ao.threads.clamp(1, 8)).build().unwrap();
                pool.install(|| {
                    todo.par_iter().for_each(|t| {
                        crate::jobs::wait();
                        if r.cancel.is_cancelled() {
                            return;
                        }
                        let key = Cache::key(t, &ao);
                        let cached = if ao.use_cache { shared.lock().unwrap().lookup(t, &ao).cloned() } else { None };
                        let a = match cached {
                            Some(mut a) => {
                                // a choice of the user survives; everything else is checked again
                                a.verdict = a.verdict.filter(|v| v.status == crate::genrecheck::Status::Manual);
                                shared.lock().unwrap().map.insert(key, a.clone());
                                Ok(a)
                            }
                            None => {
                                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analysis::analyze_file(&eng, &t.path, &ao, &r.cancel)));
                                match res {
                                    Ok(Ok(a)) => {
                                        shared.lock().unwrap().map.insert(key, a.clone());
                                        Ok(a)
                                    }
                                    Ok(Err(e)) => Err(format!("{e:#}")),
                                    Err(_) => Err("εσωτερικό σφάλμα ανάλυσης".to_string()),
                                }
                            }
                        };
                        match a {
                            Ok(a) => {
                                results.lock().unwrap().push((t.clone(), a));
                                r.tick(3, &t.file_name(), true, false, false);
                            }
                            Err(e) => {
                                crate::diag::log("αυτόματο-ανάλυση", &format!("{}: {e}", t.path.display()));
                                r.tick(3, &t.file_name(), false, false, true);
                            }
                        }
                    });
                });
                cache = shared.into_inner().unwrap();
                cache.save();
            }
            Err(e) => {
                r.end(3, St::Failed, &format!("{e:#}"));
                r.end(4, St::Skipped, "");
                r.end(5, St::Skipped, "");
                return;
            }
        }
    }
    r.end(3, St::Done, "");
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    if r.cancel.is_cancelled() {
        r.end(4, St::Skipped, "");
        r.end(5, St::Skipped, "");
        return;
    }

    // genre cross-check
    let vo = &ao.verify;
    let sources = vo.discogs || vo.musicbrainz || vo.album || vo.artist || vo.restrict;
    if o.verify && ao.use_maest && ao.write_genre && sources && results.iter().any(|(_, a)| !a.top.is_empty()) {
        match analysis::maest::load_labels(&analysis::models::Model::MaestConfig.path()) {
            Ok(labels) => {
                let allowed = if vo.restrict { Some(crate::genrecheck::allowed_from_library(&tracks, vo.restrict_min)) } else { None };
                let ck = crate::genrecheck::Checker::new(&labels, &s.discogs_token, &s.acoustid_key, vo.clone(), allowed);
                let manual = |a: &Analysis| a.verdict.as_ref().map(|v| v.status == crate::genrecheck::Status::Manual).unwrap_or(false);
                let n = results.iter().filter(|(_, a)| !a.top.is_empty() && !manual(a)).count();
                r.begin(4, n, "");
                let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
                pool.install(|| {
                    results.par_iter_mut().for_each(|(t, a)| {
                        if a.top.is_empty() || manual(a) {
                            return;
                        }
                        crate::jobs::wait();
                        if r.cancel.is_cancelled() {
                            return;
                        }
                        let v = ck.verify(t, a);
                        a.verdict = Some(v);
                        r.tick(4, &t.file_name(), true, false, false);
                    });
                });
                let mut entries: Vec<(&Track, &mut Analysis)> = results.iter_mut().map(|(t, a)| (&*t, a)).collect();
                let fixed = crate::genrecheck::consistency(&mut entries, vo.album, vo.artist);
                let review = results.iter().filter(|(_, a)| a.verdict.as_ref().map(|v| v.status == crate::genrecheck::Status::Review).unwrap_or(false)).count();
                with(&r.h, |g| g.review = review);
                r.end(4, St::Done, &format!("διορθώθηκαν από συνέπεια: {fixed} · προς έλεγχο (δεν γράφεται genre): {review}"));
            }
            Err(e) => r.end(4, St::Failed, &format!("{e:#}")),
        }
    } else {
        r.end(4, St::Skipped, "μη απαραίτητο ή απενεργοποιημένο");
    }

    // writing
    // keep the cross-check for the review list, even if the writing is stopped
    for (t, a) in &results {
        cache.map.insert(Cache::key(t, &ao), a.clone());
    }
    cache.save();
    r.begin(5, results.len(), "");
    for (t, a) in &results {
        if r.stopped() {
            break;
        }
        let name = t.file_name();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analysis::write_tags(&t.path, a, &ao))) {
            Ok(Ok(Some(op))) => {
                r.wrote(vec![op], &t.path);
                // the file changed (size / mtime): keep its analysis under the new stamp
                if let Some((size, mtime)) = crate::db::stamp(&t.path) {
                    cache.map.insert(Cache::key_for(&t.path, size, mtime, &ao), a.clone());
                }
                r.tick(5, &name, true, false, false);
            }
            Ok(Ok(None)) => r.tick(5, &name, false, true, false),
            Ok(Err(e)) => {
                crate::diag::log("αυτόματο-εγγραφή", &format!("{}: {e:#}", t.path.display()));
                log(&r.h, format!("✘ εγγραφή {name}: {e:#}"));
                r.tick(5, &name, false, false, true);
            }
            Err(_) => r.tick(5, &name, false, false, true),
        }
    }
    cache.save();
    r.end(5, St::Done, "");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_to_everything_on() {
        let o = AutoOptions::default();
        assert!(o.ident && o.year && o.cover && o.analysis && o.verify);
    }

    #[test]
    fn empty_run_finishes_and_reports_stages() {
        let ctx = eframe::egui::Context::default();
        let mut s = Settings::default();
        s.analysis.use_maest = false;
        s.analysis.use_key = false;
        s.analysis.use_tempo = false;
        let (h, _c) = start(vec![], s, AutoOptions::default(), ctx);
        for _ in 0..100 {
            if h.lock().unwrap().finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let g = h.lock().unwrap();
        assert!(g.finished && g.error.is_none());
        assert_eq!(g.stages.len(), 6);
        assert!(g.stages.iter().all(|s| s.st != St::Running && s.st != St::Pending));
    }
}
