// SPDX-FileCopyrightText: 2026 EON-DE Contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Resolves a rotating gallery of up to 20 studio-only, high-resolution Artist background
// posters for EON Music (strictly banning concert, live, stage, festival, and low-res images).
// Lookup order (100% open, zero API key required, persistent SHA-256 deduplicated disk cache):
//   1. Local studio/artist/portrait images in track or parent artist folder (shuffled)
//   2. Persistent studio cache ($XDG_CACHE_HOME/eon-music/artists-studio/<sha256>/0.img..19.img)
//   3. TheAudioDB public fanart (key 123: curated 16:9 promo fanart 1-4 + wide/thumb)
//   4. Deezer public artist search (official label studio portrait, picture_xl only)
//   5. Genius public artist search (artist portrait + non-banner header image)
//   6. Wikidata artist lookup (English alias, verified P18 portrait, P373 Commons category)
//   7. Wallhaven public API v1 (General + People, SFW, concert/illustration/logo filtered)
//   8. Wikipedia REST API (en/uk/de/fr/it/es lead images verified via Commons metadata)
//   9. Wikimedia Commons P373 category + safe filetype:bitmap search fallback
//  10. Graceful offline fallback to the song's cached cover art

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use log::debug;
use rand::prelude::*;
use sha2::{Digest, Sha256};

const USER_AGENT: &str = "EON-Music/2026.2 (https://github.com/Alkansius/EON-Music)";
const MISS_TTL_SECS: u64 = 12 * 3600;
const MAX_GALLERY_PHOTOS: usize = 20;
const COMPLETE_CACHE_COUNT: usize = 16;
const TARGET_CANDIDATE_COUNT: usize = 30;
const WALLHAVEN_CAP: usize = 16;
const MIN_FILE_BYTES: u64 = 30_000;
const MIN_IMG_W: i32 = 800;
const MIN_IMG_H: i32 = 600;
const COMMONS_MIN_W: u64 = 1000;
const COMMONS_MIN_H: u64 = 700;
const MIN_ASPECT: f64 = 0.65;
const MAX_ASPECT: f64 = 2.45;
const DONE_MARKER_NAME: &str = ".fetched-v4-studio20";

const BANNED_CONCERT_TOKENS: &[&str] = &[
    // Live / concert / stage (English)
    "concert",
    "live",
    "live_at",
    "live_in",
    "stage",
    "onstage",
    "on_stage",
    "on-stage",
    "festival",
    "tour",
    "gig",
    "gigs",
    "perform",
    "playing",
    "singing",
    "microphone",
    "mic_",
    "crowd",
    "audience",
    "arena",
    "stadium",
    "amphitheatre",
    "amphitheater",
    "o2_arena",
    "hollywood_bowl",
    "rose_bowl",
    "madison_square",
    "wembley",
    "olimpiyskiy",
    "acoustic",
    "unplugged",
    "rehearsal",
    "soundcheck",
    "backstage",
    "encore",
    "setlist",
    "coachella",
    "glastonbury",
    "lollapalooza",
    "rock_am_ring",
    "wacken",
    "sziget",
    "woodstock",
    "eurovision",
    "mtv_",
    "grammy",
    "awards",
    "red_carpet",
    "press_conference",
    "interview",
    "paparazzi",
    "candid",
    "selfie",
    // Multilingual live/concert terms (UK / RU / DE / FR / ES / PL / PT / IT)
    "концерт",
    "живий",
    "сцена",
    "фестивал",
    "виступ",
    "олімпійськ",
    "bühne",
    "konzert",
    "koncert",
    "scène",
    "en_direct",
    "escenario",
    "en_vivo",
    "ao_vivo",
    "dal_vivo",
    // Non-portrait / clutter / artwork / objects
    "album",
    "cover",
    "single",
    "cd_single",
    "vinyl",
    "flyer",
    "ticket",
    "merch",
    "cartoon",
    "drawing",
    "illustration",
    "painting",
    "statue",
    "sculpture",
    "figurine",
    "wax",
    "gravestone",
    "plaque",
    "walk_of_fame",
    "guitar",
    "instrument",
    "meme",
    "graffiti",
    "cosplay",
    "vending",
    "universal_studios",
    "youtube",
    "textlogo",
    "text_logo",
    "fan_art",
    "digital_art",
];

const MUSIC_DESC_TOKENS: &[&str] = &[
    "band",
    "singer",
    "musician",
    "rapper",
    "composer",
    "dj",
    "duo",
    "trio",
    "quartet",
    "music",
    "rock",
    "pop",
    "metal",
    "hip hop",
    "group",
    "artist",
    "vocalist",
    "songwriter",
    "гурт",
    "співак",
    "співачк",
    "музикант",
    "виконав",
];

#[derive(Default)]
struct WikidataArtistInfo {
    en_label: Option<String>,
    p18_file: Option<String>,
    commons_category: Option<String>,
}

fn cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".cache")
        });
    let dir = base.join("eon-music").join("artists-studio");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn primary_artist(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for sep in [
        " feat. ", " Feat. ", " FEAT. ", " ft. ", " Ft. ", " FT. ", " featuring ", " x ", " × ",
        ";", "/",
    ] {
        if let Some((head, _)) = s.split_once(sep) {
            s = head.trim().to_string();
        }
    }
    if let Some((head, _)) = s.split_once(',') {
        let h = head.trim();
        if h.len() >= 2 {
            s = h.to_string();
        }
    }
    s
}

fn normalize_match_key(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

fn artist_name_matches(query: &str, candidate: &str) -> bool {
    let q_norm = normalize_match_key(query);
    let c_norm = normalize_match_key(candidate);
    if q_norm.is_empty() || c_norm.is_empty() {
        return false;
    }
    if q_norm == c_norm {
        return true;
    }
    let q_chars = q_norm.chars().count();
    let c_chars = c_norm.chars().count();
    if q_chars >= 3 && c_chars >= 3 && (c_norm.contains(&q_norm) || q_norm.contains(&c_norm)) {
        return true;
    }
    let q_tokens: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|t| t.chars().count() >= 3)
        .collect();
    !q_tokens.is_empty() && q_tokens.iter().all(|tok| c_norm.contains(tok))
}

fn artist_hash(artist: &str) -> String {
    let mut h = Sha256::new();
    h.update(artist.to_ascii_lowercase().as_bytes());
    format!("{:x}", h.finalize())
}

fn file_sha256(path: &Path) -> Option<[u8; 32]> {
    let bytes = fs::read(path).ok()?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Some(h.finalize().into())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_banned_concert_text(text: &str) -> bool {
    let decoded = percent_decode(text).to_lowercase();
    for tok in BANNED_CONCERT_TOKENS {
        if decoded.contains(tok) {
            return true;
        }
    }
    false
}

fn validate_studio_image(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < MIN_FILE_BYTES {
        return false;
    }
    let Some((_, w, h)) = gdk_pixbuf::Pixbuf::file_info(path) else {
        return false;
    };
    if w < MIN_IMG_W || h < MIN_IMG_H {
        return false;
    }
    let aspect = w as f64 / h as f64;
    (MIN_ASPECT..=MAX_ASPECT).contains(&aspect)
}

fn curl_json(url: &str, saw_online: &mut bool) -> Option<serde_json::Value> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "6",
            "-A",
            USER_AGENT,
            "-H",
            "Accept: application/json",
            url,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    *saw_online = true;
    serde_json::from_slice(&out.stdout).ok()
}

fn curl_download_unique(url: &str, dest: &Path, seen_hashes: &mut HashSet<[u8; 32]>) -> bool {
    let tmp = dest.with_extension("tmp");
    let ok = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "10",
            "-A",
            USER_AGENT,
            "-o",
            &tmp.to_string_lossy(),
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok && validate_studio_image(&tmp) {
        if let Some(hash) = file_sha256(&tmp) {
            if !seen_hashes.contains(&hash) && fs::rename(&tmp, dest).is_ok() {
                seen_hashes.insert(hash);
                return true;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    false
}

fn is_good_photo_url(url: &str) -> bool {
    let lower = percent_decode(url).to_lowercase();
    if !lower.starts_with("http") {
        return false;
    }
    for bad in [
        ".svg",
        ".gif",
        ".ogg",
        ".ogv",
        ".webm",
        ".pdf",
        "disambig",
        "flag_of_",
        "commons-logo",
        "wiki-logo",
        "ambox",
        "question_book",
        "symbol_",
        "map_of_",
        "signature",
        "autograph",
        "logo",
        "wordmark",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    if is_banned_concert_text(&lower) {
        return false;
    }
    true
}

fn genius_url_dims_ok(url: &str) -> bool {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let Some(last) = base.rsplit('/').next() else {
        return true;
    };
    // Genius encodes dimensions as `<hash>.<W>x<H>x<frames>.<ext>`
    let parts: Vec<&str> = last.split('.').collect();
    if parts.len() >= 3 {
        let dims = parts[parts.len() - 2];
        let mut it = dims.split('x');
        if let (Some(w_s), Some(h_s)) = (it.next(), it.next()) {
            if let (Ok(w), Ok(h)) = (w_s.parse::<u64>(), h_s.parse::<u64>()) {
                if h == 0 || w < MIN_IMG_W as u64 || h < MIN_IMG_H as u64 {
                    return false;
                }
                let aspect = w as f64 / h as f64;
                return (MIN_ASPECT..=MAX_ASPECT).contains(&aspect);
            }
        }
    }
    true
}

fn strip_thumb_px_prefix(filename: &str) -> &str {
    if let Some(pos) = filename.find("px-") {
        if pos > 0 && filename[..pos].bytes().all(|b| b.is_ascii_digit()) {
            return &filename[pos + 3..];
        }
    }
    filename
}

fn commons_file_from_url(url: &str) -> Option<String> {
    if !url.contains("/wikipedia/commons/") {
        return None;
    }
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let raw_seg = clean.rsplit('/').next()?;
    let decoded = percent_decode(raw_seg);
    let stripped = strip_thumb_px_prefix(&decoded)
        .trim_start_matches("File:")
        .replace('_', " ");
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

fn find_local_artist_photos(song_path: Option<&Path>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Some(song_dir) = song_path.and_then(|p| p.parent()) else {
        return found;
    };
    let prefixes = [
        "artist", "fanart", "backdrop", "band", "photo", "studio", "promo", "portrait",
    ];
    let exts = ["jpg", "jpeg", "png", "webp"];
    for dir in [Some(song_dir), song_dir.parent()] {
        let Some(d) = dir else { continue };
        let Ok(rd) = fs::read_dir(d) else { continue };
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        for p in names {
            if !p.is_file() {
                continue;
            }
            let stem = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let ext = p
                .extension()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if exts.contains(&ext.as_str())
                && prefixes.iter().any(|pre| stem.starts_with(pre))
                && !is_banned_concert_text(&stem)
                && validate_studio_image(&p)
            {
                found.push(p);
                if found.len() >= MAX_GALLERY_PHOTOS {
                    return found;
                }
            }
        }
    }
    found
}

fn fetch_from_theaudiodb(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let q = percent_encode(artist);
    // Free public key `123` (legacy key `2` now returns HTTP 404).
    let url = format!(
        "https://www.theaudiodb.com/api/v1/json/123/search.php?s={}",
        q
    );
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(artists) = json.get("artists").and_then(|v| v.as_array()) else {
        return urls;
    };
    let Some(matched) = artists
        .iter()
        .find(|a| {
            a.get("strArtist")
                .and_then(|v| v.as_str())
                .map(|name| artist_name_matches(artist, name))
                .unwrap_or(false)
        })
        .or_else(|| {
            if artists.len() == 1 {
                artists
                    .first()
                    .filter(|a| a.get("strArtist").and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty()))
            } else {
                None
            }
        })
    else {
        return urls;
    };
    for field in [
        "strArtistFanart",
        "strArtistFanart2",
        "strArtistFanart3",
        "strArtistFanart4",
        "strArtistWideThumb",
        "strArtistThumb",
    ] {
        if let Some(u) = matched.get(field).and_then(|v| v.as_str()) {
            let trimmed = u.trim();
            if !trimmed.is_empty() && is_good_photo_url(trimmed) {
                urls.push(trimmed.to_string());
            }
        }
    }
    urls
}

fn fetch_from_deezer(artist: &str, saw_online: &mut bool) -> Option<String> {
    let q = percent_encode(artist);
    let url = format!("https://api.deezer.com/search/artist?q={}&limit=3", q);
    let json = curl_json(&url, saw_online)?;
    let data = json.get("data")?.as_array()?;
    let primary_tok = first_artist_token(artist);
    let selected = data
        .iter()
        .find(|entry| {
            entry
                .get("name")
                .and_then(|v| v.as_str())
                .map(|name| artist_name_matches(artist, name))
                .unwrap_or(false)
        })
        .or_else(|| {
            let tok = primary_tok.as_deref()?;
            data.first().filter(|entry| {
                entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|name| name.to_lowercase().contains(tok))
                    .unwrap_or(false)
            })
        })?;
    // Official label studio portrait at full 1000x1000 XL resolution only
    let pic = selected.get("picture_xl")?.as_str()?.trim();
    if !pic.is_empty() && !pic.contains("/images/artist//") && is_good_photo_url(pic) {
        return Some(pic.to_string());
    }
    None
}

fn fetch_from_genius(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let q = percent_encode(artist);
    let url = format!("https://genius.com/api/search/multi?q={}", q);
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(sections) = json
        .get("response")
        .and_then(|r| r.get("sections"))
        .and_then(|s| s.as_array())
    else {
        return urls;
    };
    for sec in sections {
        if sec.get("type").and_then(|v| v.as_str()) != Some("artist") {
            continue;
        }
        let Some(hits) = sec.get("hits").and_then(|h| h.as_array()) else {
            continue;
        };
        for hit in hits {
            let Some(res) = hit.get("result") else {
                continue;
            };
            let name = res.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !artist_name_matches(artist, name) {
                continue;
            }
            for field in ["image_url", "header_image_url"] {
                if let Some(u) = res.get(field).and_then(|v| v.as_str()) {
                    let trimmed = u.trim();
                    if !trimmed.is_empty()
                        && !trimmed.contains("default_avatar")
                        && !trimmed.contains("assets.genius.com")
                        && genius_url_dims_ok(trimmed)
                        && is_good_photo_url(trimmed)
                    {
                        urls.push(trimmed.to_string());
                    }
                }
            }
        }
    }
    urls
}

fn build_wallhaven_queries(artist: &str) -> Vec<String> {
    let neg = "-concert -live -stage -festival -tour -anime -drawing -illustration -logo -\"digital art\"";
    let clean = artist.trim();
    if clean.split_whitespace().count() >= 2 {
        vec![format!("\"{}\" {}", clean, neg)]
    } else {
        vec![
            format!("+{} +music {}", clean, neg),
            format!("+{} +band {}", clean, neg),
            format!("+{} +singer {}", clean, neg),
        ]
    }
}

fn fetch_from_wallhaven(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    for query in build_wallhaven_queries(artist) {
        if urls.len() >= 14 {
            break;
        }
        let encoded = percent_encode(&query);
        // categories=101 -> General + People (excludes Anime); purity=100 -> SFW only
        let url = format!(
            "https://wallhaven.cc/api/v1/search?q={}&categories=101&purity=100&sorting=relevance&atleast=1000x700",
            encoded
        );
        let Some(json) = curl_json(&url, saw_online) else {
            continue;
        };
        let Some(data) = json.get("data").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in data {
            if urls.len() >= WALLHAVEN_CAP {
                return urls;
            }
            let file_type = item.get("file_type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(file_type, "image/jpeg" | "image/png" | "image/webp") {
                continue;
            }
            let w = item.get("dimension_x").and_then(|v| v.as_u64()).unwrap_or(0);
            let h = item.get("dimension_y").and_then(|v| v.as_u64()).unwrap_or(0);
            if w < MIN_IMG_W as u64 || h < MIN_IMG_H as u64 {
                continue;
            }
            let aspect = w as f64 / h as f64;
            if !(MIN_ASPECT..=MAX_ASPECT).contains(&aspect) {
                continue;
            }
            let Some(path) = item.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            if is_good_photo_url(path) && seen.insert(path.to_string()) {
                urls.push(path.to_string());
            }
        }
    }
    urls
}

fn lookup_wikidata_artist(artist: &str, saw_online: &mut bool) -> WikidataArtistInfo {
    let q = percent_encode(artist);
    let mut hits: Vec<serde_json::Value> = Vec::new();
    for lang in ["en", "uk"] {
        let url = format!(
            "https://www.wikidata.org/w/api.php?action=wbsearchentities&search={}&language={}&format=json&limit=5",
            q, lang
        );
        if let Some(json) = curl_json(&url, saw_online) {
            if let Some(arr) = json.get("search").and_then(|v| v.as_array()) {
                if !arr.is_empty() {
                    hits = arr.clone();
                    break;
                }
            }
        }
    }
    if hits.is_empty() {
        return WikidataArtistInfo::default();
    }

    let picked = hits
        .iter()
        .find(|e| {
            let desc = e
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            MUSIC_DESC_TOKENS.iter().any(|tok| desc.contains(tok))
        })
        .or_else(|| {
            hits.first().filter(|e| {
                e.get("description")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            })
        })
        .or_else(|| hits.first());

    let Some(qid) = picked.and_then(|e| e.get("id")).and_then(|v| v.as_str()) else {
        return WikidataArtistInfo::default();
    };

    let ent_url = format!(
        "https://www.wikidata.org/wiki/Special:EntityData/{}.json",
        qid
    );
    let Some(ent_json) = curl_json(&ent_url, saw_online) else {
        return WikidataArtistInfo::default();
    };
    let Some(entity) = ent_json.get("entities").and_then(|e| e.get(qid)) else {
        return WikidataArtistInfo::default();
    };

    let en_label = entity
        .get("labels")
        .and_then(|l| l.get("en"))
        .and_then(|o| o.get("value"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let claims = entity.get("claims");
    let first_claim_str = |prop: &str| -> Option<String> {
        claims?
            .get(prop)?
            .as_array()?
            .first()?
            .get("mainsnak")?
            .get("datavalue")?
            .get("value")?
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    WikidataArtistInfo {
        en_label,
        p18_file: first_claim_str("P18"),
        commons_category: first_claim_str("P373"),
    }
}

fn fetch_from_wikipedia(
    artist: &str,
    alt_artist: Option<&str>,
    saw_online: &mut bool,
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut tried_queries = HashSet::new();
    let is_non_ascii = !artist.is_ascii();

    for lang in ["en", "uk", "de", "fr", "it", "es"] {
        if urls.len() >= 4 {
            break;
        }
        let mut titles = vec![artist];
        if is_non_ascii && lang != "uk" {
            if let Some(alt) = alt_artist {
                if !alt.eq_ignore_ascii_case(artist) {
                    titles.insert(0, alt);
                }
            }
        }
        for raw_title in titles {
            if urls.len() >= 4 {
                break;
            }
            let title_key = raw_title.replace(' ', "_");
            if !tried_queries.insert((lang, title_key.to_lowercase())) {
                continue;
            }
            let title = percent_encode(&title_key);
            let summary_url = format!(
                "https://{}.wikipedia.org/api/rest_v1/page/summary/{}",
                lang, title
            );
            let Some(json) = curl_json(&summary_url, saw_online) else {
                continue;
            };

            if let Some(orig) = json.get("originalimage").and_then(|v| v.as_object()) {
                let src = orig.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let w = orig.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                let h = orig.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(file_name) = commons_file_from_url(src) {
                    if let Some(verified) =
                        verify_commons_studio_file(artist, alt_artist, &file_name, saw_online)
                    {
                        if seen_urls.insert(verified.clone()) {
                            urls.push(verified);
                        }
                    }
                    // Never fall back to unverified thumbnail if Commons originalimage failed checks
                    break;
                }
                let dims_ok = (w == 0 && h == 0) || (w >= MIN_IMG_W as u64 && h >= MIN_IMG_H as u64);
                if dims_ok && is_good_photo_url(src) && seen_urls.insert(src.to_string()) {
                    urls.push(src.to_string());
                    break;
                }
                break;
            }

            if let Some(t) = json
                .get("thumbnail")
                .and_then(|o| o.get("source"))
                .and_then(|v| v.as_str())
            {
                if let Some(file_name) = commons_file_from_url(t) {
                    if let Some(verified) =
                        verify_commons_studio_file(artist, alt_artist, &file_name, saw_online)
                    {
                        if seen_urls.insert(verified.clone()) {
                            urls.push(verified);
                        }
                    }
                    break;
                }
                if is_good_photo_url(t) && seen_urls.insert(t.to_string()) {
                    urls.push(t.to_string());
                    break;
                }
            }
        }
    }
    urls
}

fn extmeta_str(info: &serde_json::Value, key: &str) -> String {
    info.get("extmetadata")
        .and_then(|m| m.get(key))
        .and_then(|o| o.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn first_artist_token(artist: &str) -> Option<String> {
    artist
        .split(|c: char| !c.is_alphanumeric())
        .map(|s| s.to_lowercase())
        .find(|s| s.chars().count() >= 3)
}

fn is_commons_studio_candidate(
    artist: &str,
    alt_artist: Option<&str>,
    page_title: &str,
    info: &serde_json::Value,
    min_w: u64,
    min_h: u64,
) -> Option<String> {
    let mime = info.get("mime").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(mime, "image/jpeg" | "image/png" | "image/webp") {
        return None;
    }
    let width = info.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
    let height = info.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
    if width < min_w || height < min_h {
        return None;
    }
    let aspect = width as f64 / height as f64;
    if !(MIN_ASPECT..=MAX_ASPECT).contains(&aspect) {
        return None;
    }

    let chosen = info
        .get("thumburl")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("url").and_then(|v| v.as_str()))
        .unwrap_or("");
    if !is_good_photo_url(chosen) {
        return None;
    }

    let desc = extmeta_str(info, "ImageDescription");
    let obj_name = extmeta_str(info, "ObjectName");
    let categories = extmeta_str(info, "Categories");

    let combined = format!(
        "{}\n{}\n{}\n{}\n{}",
        page_title, chosen, desc, obj_name, categories
    );
    if is_banned_concert_text(&combined) {
        return None;
    }

    let lower_combined = combined.to_lowercase();
    let tok_primary = first_artist_token(artist);
    let tok_alt = alt_artist.and_then(first_artist_token);
    if tok_primary.is_some() || tok_alt.is_some() {
        let matched = tok_primary
            .as_deref()
            .is_some_and(|t| lower_combined.contains(t))
            || tok_alt
                .as_deref()
                .is_some_and(|t| lower_combined.contains(t));
        if !matched {
            return None;
        }
    }

    Some(chosen.to_string())
}

fn fetch_from_commons_category(
    category: &str,
    artist: &str,
    alt_artist: Option<&str>,
    saw_online: &mut bool,
) -> Vec<String> {
    let mut urls = Vec::new();
    let cat_title = percent_encode(&format!("Category:{}", category.trim_start_matches("Category:")));
    let url = format!(
        "https://commons.wikimedia.org/w/api.php?action=query&generator=categorymembers&gcmtitle={}&gcmtype=file&gcmlimit=40&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=1280&format=json",
        cat_title
    );
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(pages) = json
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
    else {
        return urls;
    };

    for page in pages.values() {
        let title = page.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let Some(info) = page
            .get("imageinfo")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
        else {
            continue;
        };
        if let Some(chosen) =
            is_commons_studio_candidate(artist, alt_artist, title, info, COMMONS_MIN_W, COMMONS_MIN_H)
        {
            urls.push(chosen);
        }
    }
    urls
}

fn fetch_from_wikimedia_commons_search(
    search_name: &str,
    artist: &str,
    alt_artist: Option<&str>,
    saw_online: &mut bool,
) -> Vec<String> {
    let mut urls = Vec::new();
    // Safe syntax: avoid OR / multi-negation clauses that trigger Commons search errors.
    let query = format!("\"{}\" filetype:bitmap", search_name);
    let q = percent_encode(&query);
    let url = format!(
        "https://commons.wikimedia.org/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch={}&gsrlimit=35&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=1280&format=json",
        q
    );
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(pages) = json
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
    else {
        return urls;
    };

    for page in pages.values() {
        let title = page.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let Some(info) = page
            .get("imageinfo")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
        else {
            continue;
        };
        if let Some(chosen) =
            is_commons_studio_candidate(artist, alt_artist, title, info, COMMONS_MIN_W, COMMONS_MIN_H)
        {
            urls.push(chosen);
        }
    }
    urls
}

fn verify_commons_studio_file(
    artist: &str,
    alt_artist: Option<&str>,
    file_name: &str,
    saw_online: &mut bool,
) -> Option<String> {
    if is_banned_concert_text(file_name) {
        return None;
    }
    let normalized = file_name.trim_start_matches("File:").replace(' ', "_");
    let title_param = percent_encode(&format!("File:{}", normalized));
    let url = format!(
        "https://commons.wikimedia.org/w/api.php?action=query&titles={}&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=1280&format=json",
        title_param
    );
    let json = curl_json(&url, saw_online)?;
    let pages = json.get("query")?.get("pages")?.as_object()?;
    let page = pages.values().next()?;
    let title = page.get("title").and_then(|v| v.as_str()).unwrap_or(file_name);
    let info = page.get("imageinfo")?.as_array()?.first()?;
    is_commons_studio_candidate(
        artist,
        alt_artist,
        title,
        info,
        MIN_IMG_W as u64,
        MIN_IMG_H as u64,
    )
}

/// Streams up to 20 studio-only, high-resolution, SHA-256 deduplicated artist posters to
/// `on_photo(path, is_artist_photo)` in randomized order.
/// Concert/live/stage/low-resolution photos are strictly banned across local and remote sources.
pub fn resolve_artist_gallery<F>(
    artist_raw: &str,
    song_path: Option<&Path>,
    cover_fallback: Option<&Path>,
    mut on_photo: F,
) where
    F: FnMut(PathBuf, bool),
{
    let mut rng = rand::rng();

    // 1. Local studio artist images in track / artist folder
    let mut local = find_local_artist_photos(song_path);
    if !local.is_empty() {
        if local.len() > 1 {
            local.shuffle(&mut rng);
        }
        for p in local {
            on_photo(p, true);
        }
        return;
    }

    let artist = primary_artist(artist_raw);
    let lower = artist.to_ascii_lowercase();
    let usable_artist = !artist.is_empty()
        && !matches!(
            lower.as_str(),
            "unknown artist" | "various artists" | "unknown" | "невідомий виконавець"
        );

    if usable_artist {
        let base_dir = cache_dir();
        let hash = artist_hash(&artist);
        let gallery_dir = base_dir.join(&hash);
        let _ = fs::create_dir_all(&gallery_dir);

        // Emit any already-cached valid studio gallery photos immediately in random order
        let mut cached_paths = Vec::new();
        let mut occupied_slots: HashSet<usize> = HashSet::new();
        let mut seen_hashes: HashSet<[u8; 32]> = HashSet::new();
        for i in 0..MAX_GALLERY_PHOTOS {
            let p = gallery_dir.join(format!("{}.img", i));
            if p.is_file() {
                if validate_studio_image(&p) {
                    if let Some(h) = file_sha256(&p) {
                        if seen_hashes.insert(h) {
                            occupied_slots.insert(i);
                            cached_paths.push(p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    } else {
                        let _ = fs::remove_file(&p);
                    }
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }

        if cached_paths.len() > 1 {
            cached_paths.shuffle(&mut rng);
        }
        let cached_count = cached_paths.len();
        for p in cached_paths {
            on_photo(p, true);
        }

        if cached_count >= COMPLETE_CACHE_COUNT {
            return;
        }

        let done_marker = gallery_dir.join(DONE_MARKER_NAME);
        let recently_fetched = fs::metadata(&done_marker)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|age| age < Duration::from_secs(MISS_TTL_SECS))
            .unwrap_or(false);

        if !recently_fetched {
            debug!(
                "Fetching up to {} studio-only artist posters for '{}'",
                MAX_GALLERY_PHOTOS, artist
            );
            let mut saw_online = false;
            let mut seen_urls: HashSet<String> = HashSet::new();
            let mut candidates: Vec<String> = Vec::new();
            let push_unique = |u: String, seen: &mut HashSet<String>, out: &mut Vec<String>| {
                if is_good_photo_url(&u) && seen.insert(u.clone()) {
                    out.push(u);
                }
            };

            // Primary curated studio sources
            let tdb_urls = fetch_from_theaudiodb(&artist, &mut saw_online);
            let tdb_empty = tdb_urls.is_empty();
            for u in tdb_urls {
                push_unique(u, &mut seen_urls, &mut candidates);
            }

            let mut dz_found = false;
            if let Some(u) = fetch_from_deezer(&artist, &mut saw_online) {
                dz_found = true;
                push_unique(u, &mut seen_urls, &mut candidates);
            }

            for u in fetch_from_genius(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }

            let wd = lookup_wikidata_artist(&artist, &mut saw_online);
            let alt_artist = wd
                .en_label
                .as_deref()
                .filter(|lbl| !lbl.eq_ignore_ascii_case(&artist));

            // Retry TheAudioDB / Deezer with Wikidata English alias if original query missed
            if let Some(alt) = alt_artist {
                if tdb_empty {
                    for u in fetch_from_theaudiodb(alt, &mut saw_online) {
                        push_unique(u, &mut seen_urls, &mut candidates);
                    }
                }
                if !dz_found {
                    if let Some(u) = fetch_from_deezer(alt, &mut saw_online) {
                        push_unique(u, &mut seen_urls, &mut candidates);
                    }
                }
            }

            let search_name = alt_artist.unwrap_or(&artist);

            if candidates.len() < TARGET_CANDIDATE_COUNT {
                for u in fetch_from_wallhaven(search_name, &mut saw_online) {
                    push_unique(u, &mut seen_urls, &mut candidates);
                }
            }

            if candidates.len() < TARGET_CANDIDATE_COUNT {
                for u in fetch_from_wikipedia(&artist, alt_artist, &mut saw_online) {
                    push_unique(u, &mut seen_urls, &mut candidates);
                }
            }

            if candidates.len() < TARGET_CANDIDATE_COUNT {
                if let Some(ref p18) = wd.p18_file {
                    if let Some(u) =
                        verify_commons_studio_file(&artist, alt_artist, p18, &mut saw_online)
                    {
                        push_unique(u, &mut seen_urls, &mut candidates);
                    }
                }
            }

            if candidates.len() < 24 {
                if let Some(ref cat) = wd.commons_category {
                    for u in fetch_from_commons_category(cat, &artist, alt_artist, &mut saw_online)
                    {
                        push_unique(u, &mut seen_urls, &mut candidates);
                    }
                }
            }

            if candidates.len() < COMPLETE_CACHE_COUNT {
                for u in fetch_from_wikimedia_commons_search(
                    search_name,
                    &artist,
                    alt_artist,
                    &mut saw_online,
                ) {
                    push_unique(u, &mut seen_urls, &mut candidates);
                }
            }

            // Keep the first 2 official studio photos first on an empty cache for instant quality,
            // then shuffle the remainder so downloads span all sources evenly.
            let pinned_head = if cached_count == 0 {
                candidates.len().min(2)
            } else {
                0
            };
            if candidates.len() > pinned_head + 1 {
                candidates[pinned_head..].shuffle(&mut rng);
            }

            let free_slots: Vec<usize> = (0..MAX_GALLERY_PHOTOS)
                .filter(|i| !occupied_slots.contains(i))
                .collect();
            let mut slot_iter = free_slots.into_iter();
            let mut total = cached_count;

            for img_url in candidates {
                if total >= MAX_GALLERY_PHOTOS {
                    break;
                }
                let Some(slot_idx) = slot_iter.next() else {
                    break;
                };
                let dest = gallery_dir.join(format!("{}.img", slot_idx));
                if curl_download_unique(&img_url, &dest, &mut seen_hashes) {
                    on_photo(dest, true);
                    total += 1;
                } else {
                    // Reuse this slot index for the next candidate if download/validation failed
                    let mut next_free = vec![slot_idx];
                    next_free.extend(slot_iter);
                    slot_iter = next_free.into_iter();
                }
            }

            if saw_online {
                let _ = fs::write(&done_marker, b"ok");
            }
            if total > 0 {
                return;
            }
        } else if cached_count > 0 {
            return;
        }
    }

    // Graceful offline / no-studio-photo fallback: subtle blurred album cover
    if let Some(p) = cover_fallback.filter(|p| p.is_file()) {
        on_photo(p.to_path_buf(), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gallery_limits_target_twenty_studio_posters() {
        assert_eq!(MAX_GALLERY_PHOTOS, 20);
        assert_eq!(COMPLETE_CACHE_COUNT, 16);
    }

    #[test]
    fn rejects_concert_and_live_urls() {
        assert!(!is_good_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Band_live_at_Wacken_2019.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Singer_on_stage_concert.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Artist_%D0%BA%D0%BE%D0%BD%D1%86%D0%B5%D1%80%D1%82_Kyiv.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_festival_tour_2024.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_concert_poster_2025.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_tour_poster.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_album_cover.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_o2_arena_2025.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_olimpiyskiy.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_youtube_still.jpg"
        ));
        assert!(!is_good_photo_url("https://example.com/artist_meme.png"));
        assert!(!is_good_photo_url(
            "https://example.com/artist_graffiti.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_textlogo.png"
        ));
    }

    #[test]
    fn accepts_clean_studio_and_promo_urls() {
        assert!(is_good_photo_url(
            "https://www.theaudiodb.com/images/media/artist/fanart/promo123.jpg"
        ));
        assert!(is_good_photo_url(
            "https://r2.theaudiodb.com/images/media/artist/fanart/sxyutt1347996931.jpg"
        ));
        assert!(is_good_photo_url(
            "https://e-cdns-images.dzcdn.net/images/artist/abc/1000x1000-000000-80-0-0.jpg"
        ));
        assert!(is_good_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Artist_Name_Studio_Poster_2024.jpg"
        ));
    }

    #[test]
    fn matches_artist_names_accurately() {
        assert!(artist_name_matches("Linkin Park", "LINKIN PARK"));
        assert!(artist_name_matches("Depeche Mode", "Depeche-Mode"));
        assert!(artist_name_matches("Океан Ельзи", "Океан Ельзи (Okean Elzy)"));
        assert!(!artist_name_matches("Linkin Park", "Limp Bizkit"));
        assert!(!artist_name_matches("Muse", "Coldplay"));
    }

    #[test]
    fn builds_safe_wallhaven_queries() {
        let multi = build_wallhaven_queries("Linkin Park");
        assert_eq!(multi.len(), 1);
        assert!(multi[0].contains("\"Linkin Park\""));
        assert!(multi[0].contains("-concert"));
        assert!(multi[0].contains("-\"digital art\""));

        let single = build_wallhaven_queries("Queen");
        assert_eq!(single.len(), 3);
        assert!(single[0].contains("+Queen +music"));
        assert!(single[1].contains("+Queen +band"));
        assert!(single[2].contains("+Queen +singer"));
    }

    #[test]
    fn extracts_commons_filename_from_urls() {
        assert_eq!(
            commons_file_from_url(
                "https://thumb.wikimedia.org/wikipedia/commons/thumb/d/d8/Linkin_Park_Press.jpg/3840px-Linkin_Park_Press.jpg?utm_source=en.wikipedia.org"
            ),
            Some("Linkin Park Press.jpg".to_string())
        );
        assert_eq!(
            commons_file_from_url(
                "https://upload.wikimedia.org/wikipedia/commons/a/ab/Okean%20Elzy_2024.jpg"
            ),
            Some("Okean Elzy 2024.jpg".to_string())
        );
        assert_eq!(
            commons_file_from_url("https://images.genius.com/abc.1000x1000x1.png"),
            None
        );
    }

    #[test]
    fn rejects_concert_commons_metadata_even_with_clean_url() {
        let info = serde_json::json!({
            "mime": "image/jpeg",
            "width": 1600,
            "height": 1066,
            "url": "https://upload.wikimedia.org/wikipedia/commons/a/ab/Muse_2022.jpg",
            "extmetadata": {
                "ImageDescription": { "value": "Muse performing live at festival stage" },
                "ObjectName": { "value": "Muse 2022" },
                "Categories": { "value": "Muse (band)|Concerts in London" }
            }
        });
        assert!(
            is_commons_studio_candidate("Muse", None, "File:Muse_2022.jpg", &info, 1000, 700)
                .is_none()
        );
    }

    #[test]
    fn accepts_studio_commons_metadata_with_matching_artist() {
        let info = serde_json::json!({
            "mime": "image/jpeg",
            "width": 1600,
            "height": 1066,
            "url": "https://upload.wikimedia.org/wikipedia/commons/a/ab/Okean_Elzy_portrait_2024.jpg",
            "extmetadata": {
                "ImageDescription": { "value": "Studio promotional portrait of Okean Elzy" },
                "ObjectName": { "value": "Okean Elzy 2024" },
                "Categories": { "value": "Okean Elzy|Portrait photographs" }
            }
        });
        assert!(is_commons_studio_candidate(
            "Океан Ельзи",
            Some("Okean Elzy"),
            "File:Okean_Elzy_portrait_2024.jpg",
            &info,
            1000,
            700
        )
        .is_some());
    }

    #[test]
    #[ignore]
    fn live_smoke_studio_gallery_yield() {
        let tmp_cache = std::env::temp_dir().join(format!(
            "eon-music-smoke-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_cache);
        std::env::set_var("XDG_CACHE_HOME", &tmp_cache);

        for artist in ["Linkin Park", "Billie Eilish"] {
            let mut paths = Vec::new();
            let mut hashes = HashSet::new();
            resolve_artist_gallery(artist, None, None, |path, is_artist| {
                assert!(is_artist, "expected artist photo for {}", artist);
                assert!(
                    validate_studio_image(&path),
                    "invalid image downloaded: {:?}",
                    path
                );
                let h = file_sha256(&path).expect("hash");
                assert!(hashes.insert(h), "duplicate hash for {}", artist);
                paths.push(path);
            });
            println!(
                "LIVE SMOKE [{}]: {} unique studio posters downloaded",
                artist,
                paths.len()
            );
            assert!(
                paths.len() >= 12,
                "expected >= 12 studio posters for {}, got {}",
                artist,
                paths.len()
            );
        }

        let _ = fs::remove_dir_all(&tmp_cache);
    }
}
