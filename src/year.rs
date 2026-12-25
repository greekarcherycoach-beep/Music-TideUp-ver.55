//! Release year lookup: fills the «Έτος» tag from other tracks of the same album, Discogs and MusicBrainz.
//! Only a *proposal* is made (shown in the preview of the Edit tab); nothing is written before the user applies it.
use crate::covers::{enc, get_json};
use crate::edit::{Change, Field};
use crate::genrecheck::{album_key, is_various, similar};
use crate::model::Track;
use anyhow::{anyhow, Result};
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct YearOptions {
    /// year of the other tracks of the same album (instant, no internet)
    pub from_album: bool,
    pub discogs: bool,
    pub musicbrainz: bool,
    /// true: year of the first release of the song (the earlier of the sources); false: year of this album
    pub original: bool,
    /// also replace years that are already written
    pub overwrite: bool,
}

impl Default for YearOptions {
    fn default() -> Self {
        Self { from_album: true, discogs: true, musicbrainz: true, original: true, overwrite: false }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub year: u32,
    pub source: String,
    pub note: String,
}

fn plausible(y: u32) -> bool {
    (1900..=chrono::Local::now().year() as u32 + 1).contains(&y)
}

pub fn year_of(v: &Value) -> Option<u32> {
    let y = match v {
        Value::String(s) => s.trim().get(0..4)?.parse().ok()?,
        Value::Number(n) => n.as_u64()? as u32,
        _ => return None,
    };
    plausible(y).then_some(y)
}

fn credit(r: &Value) -> String {
    r["artist-credit"].as_array().map(|a| a.iter().map(|c| c["name"].as_str().unwrap_or("")).collect::<Vec<_>>().join(" ")).unwrap_or_default()
}

/// First-release year of the best matching MusicBrainz recording.
pub fn mb_year(j: &Value, artist: &str, title: &str) -> Option<u32> {
    for r in j["recordings"].as_array()? {
        if r["score"].as_i64().unwrap_or(0) < 90 || !similar(r["title"].as_str().unwrap_or(""), title) {
            continue;
        }
        let who = credit(r);
        if !(is_various(artist) || similar(&who, artist) || who.to_lowercase().contains(&artist.to_lowercase())) {
            continue;
        }
        if let Some(y) = year_of(&r["first-release-date"]) {
            return Some(y);
        }
        let earliest = r["releases"].as_array().into_iter().flatten().filter(|x| x["status"].as_str().unwrap_or("Official") == "Official").filter_map(|x| year_of(&x["date"])).min();
        if earliest.is_some() {
            return earliest;
        }
    }
    None
}

/// Year of the Discogs results that really are the wanted album (or artist): the earliest one (= original release).
pub fn discogs_year(j: &Value, artist: &str, album: Option<&str>) -> Option<u32> {
    let mut years = vec![];
    for r in j["results"].as_array()?.iter().take(12) {
        let title = r["title"].as_str().unwrap_or("");
        let (a, b) = title.split_once(" - ").unwrap_or(("", title));
        if !is_various(artist) && !similar(a, artist) {
            continue;
        }
        if let Some(al) = album {
            if !similar(b, al) {
                continue;
            }
        }
        years.extend(year_of(&r["year"]));
    }
    years.into_iter().min()
}

/// Combines what the sources found.
pub fn combine(mb: Option<u32>, dg: Option<u32>, original: bool) -> Option<Found> {
    match (mb, dg) {
        (Some(m), Some(d)) => {
            let (lo, hi) = (m.min(d), m.max(d));
            let y = if original { lo } else { d };
            let note = if hi - lo > 2 { format!("⚠ διαφωνία πηγών: MusicBrainz {m} / Discogs {d}") } else { String::new() };
            Some(Found { year: y, source: if hi - lo <= 1 { "Discogs + MusicBrainz".into() } else if y == m { "MusicBrainz".into() } else { "Discogs".into() }, note })
        }
        (Some(m), None) => Some(Found { year: m, source: "MusicBrainz".into(), note: String::new() }),
        (None, Some(d)) => Some(Found { year: d, source: "Discogs".into(), note: String::new() }),
        _ => None,
    }
}

/// album key -> year, for albums where all known years agree.
pub fn album_years(tracks: &[Track]) -> HashMap<String, u32> {
    let mut m: HashMap<String, Option<u32>> = HashMap::new();
    for t in tracks {
        let (Some(k), Some(y)) = (album_key(t), t.year) else { continue };
        if !plausible(y) {
            continue;
        }
        m.entry(k).and_modify(|e| {
            if *e != Some(y) {
                *e = None;
            }
        }).or_insert(Some(y));
    }
    m.into_iter().filter_map(|(k, v)| v.map(|y| (k, y))).collect()
}

pub fn needs(t: &Track, o: &YearOptions, albums: &HashMap<String, u32>) -> bool {
    if !o.overwrite && t.year.is_some() {
        return false;
    }
    let by_album = o.from_album && album_key(t).map(|k| albums.contains_key(&k)).unwrap_or(false);
    by_album || (!t.artist.trim().is_empty() && !t.title.trim().is_empty() && (o.discogs || o.musicbrainz))
}

pub fn lookup(t: &Track, o: &YearOptions, token: &str, albums: &HashMap<String, u32>) -> Result<Option<Found>> {
    if o.from_album {
        if let Some(y) = album_key(t).and_then(|k| albums.get(&k).copied()) {
            return Ok(Some(Found { year: y, source: "άλλα κομμάτια του άλμπουμ".into(), note: String::new() }));
        }
    }
    let (mut dg, mut mb, mut err) = (None, None, None);
    let various = is_various(&t.artist) || is_various(&t.albumartist) && !t.albumartist.trim().is_empty();
    if o.discogs && !token.trim().is_empty() {
        let hdr = [("Authorization", format!("Discogs token={}", token.trim()))];
        let album = t.album.trim();
        let mut urls: Vec<(String, Option<String>)> = vec![];
        if !album.is_empty() && !various {
            let q = format!("artist={}&release_title={}&per_page=8", enc(&t.artist), enc(album));
            urls.push((format!("https://api.discogs.com/database/search?type=master&{q}"), Some(album.to_string())));
            urls.push((format!("https://api.discogs.com/database/search?type=release&{q}"), Some(album.to_string())));
        } else if !is_various(&t.artist) {
            urls.push((format!("https://api.discogs.com/database/search?type=release&artist={}&track={}&per_page=10", enc(&t.artist), enc(&t.title)), None));
        }
        for (u, al) in urls {
            match get_json(&u, &hdr) {
                Ok(j) => {
                    if let Some(y) = discogs_year(&j, &t.artist, al.as_deref()) {
                        dg = Some(y);
                        break;
                    }
                }
                Err(e) => {
                    err = Some(format!("Discogs: {e}"));
                    break;
                }
            }
        }
    }
    if o.musicbrainz && !t.artist.trim().is_empty() && !t.title.trim().is_empty() {
        let q = |s: &str| s.replace('"', " ");
        let query = format!("recording:\"{}\" AND artist:\"{}\"", q(&t.title), q(&t.artist));
        match get_json(&format!("https://musicbrainz.org/ws/2/recording/?query={}&fmt=json&limit=6", enc(&query)), &[]) {
            Ok(j) => mb = mb_year(&j, &t.artist, &t.title),
            Err(e) => err = Some(format!("MusicBrainz: {e}")),
        }
    }
    match combine(mb, dg, o.original) {
        Some(f) => Ok(Some(f)),
        None => match err {
            Some(e) => Err(anyhow!(e)),
            None => Ok(None),
        },
    }
}

pub fn to_change(t: &Track, f: &Found) -> Option<Change> {
    if t.year == Some(f.year) {
        return None;
    }
    let mut ch = Change::default();
    ch.fields.push((Field::Year, t.year.map(|y| y.to_string()).unwrap_or_default(), f.year.to_string()));
    ch.note = if f.note.is_empty() { format!("πηγή: {}", f.source) } else { format!("πηγή: {} · {}", f.source, f.note) };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn musicbrainz_first_release() {
        let j = json!({"recordings":[
            {"score":100,"title":"Africa","artist-credit":[{"name":"Toto"}],"first-release-date":"1982-04-08","releases":[{"date":"2007"}]},
            {"score":95,"title":"Africa","artist-credit":[{"name":"Other"}],"first-release-date":"1999"}]});
        assert_eq!(mb_year(&j, "Toto", "Africa"), Some(1982));
        assert_eq!(mb_year(&j, "Nobody", "Africa"), None);
        let k = json!({"recordings":[{"score":100,"title":"Africa","artist-credit":[{"name":"Toto"}],"releases":[{"date":"2007-01-01","status":"Official"},{"date":"1982-04","status":"Official"},{"date":"1970","status":"Bootleg"}]}]});
        assert_eq!(mb_year(&k, "Toto", "Africa"), Some(1982));
    }

    #[test]
    fn discogs_earliest_matching() {
        let j = json!({"results":[
            {"title":"Toto - Toto IV","year":"2013"},
            {"title":"Toto - Toto IV (Remastered)","year":1982},
            {"title":"Someone - Toto IV","year":"1950"},
            {"title":"Toto - Other","year":"1978"}]});
        assert_eq!(discogs_year(&j, "Toto", Some("Toto IV")), Some(1982));
        assert_eq!(discogs_year(&j, "Toto", None), Some(1978));
    }

    #[test]
    fn combining_sources() {
        let f = combine(Some(1982), Some(1983), true).unwrap();
        assert_eq!((f.year, f.note.is_empty()), (1982, true));
        // a best-of album (Discogs 1999) vs the original song (MusicBrainz 1982): original wins, flagged
        let f = combine(Some(1982), Some(1999), true).unwrap();
        assert_eq!(f.year, 1982);
        assert!(f.note.contains("διαφωνία"));
        // album mode follows the album
        assert_eq!(combine(Some(1982), Some(1999), false).unwrap().year, 1999);
        assert_eq!(combine(None, Some(1990), true).unwrap().source, "Discogs");
        assert!(combine(None, None, true).is_none());
        assert_eq!(year_of(&json!("2099-01-01")), None);
        assert_eq!(year_of(&json!("1985-06")), Some(1985));
    }

    #[test]
    fn album_propagation() {
        let mk = |album: &str, y: Option<u32>| Track { artist: "A".into(), title: "T".into(), album: album.into(), year: y, ..Default::default() };
        let lib = vec![mk("X", Some(1990)), mk("X", None), mk("Y", Some(1980)), mk("Y", Some(1981)), mk("Y", None)];
        let m = album_years(&lib);
        let o = YearOptions { discogs: false, musicbrainz: false, ..Default::default() };
        assert_eq!(lookup(&lib[1], &o, "", &m).unwrap().unwrap().year, 1990);
        assert!(needs(&lib[1], &o, &m));
        // album Y has two different years -> not propagated, and nothing else is enabled
        assert!(!needs(&lib[4], &o, &m));
        // already has a year
        assert!(!needs(&lib[0], &o, &m));
        let c = to_change(&lib[1], &Found { year: 1990, source: "x".into(), note: String::new() }).unwrap();
        assert_eq!(c.fields[0].2, "1990");
        assert!(to_change(&lib[0], &Found { year: 1990, source: "x".into(), note: String::new() }).is_none());
    }
}
