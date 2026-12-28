// SPDX-FileCopyrightText: 2026 EON-DE Contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Resolves a rotating gallery of up to 12 studio-only, high-resolution Artist background
// photos for EON Music (strictly banning concert, live, stage, festival, and low-res images).
// Lookup order (100% open, zero API key required, persistent disk cache):
//   1. Local studio/artist/portrait images in track or parent artist folder
//   2. Persistent studio cache ($XDG_CACHE_HOME/eon-music/artists-studio/<sha256>/0.img..11.img)
//   3. TheAudioDB public fanart (curated 16:9 promo fanart 1-4 + thumbs)
//   4. Deezer public artist search (official label studio portrait, picture_xl only)
//   5. Wikipedia REST API (en + uk page/summary lead portrait/originalimage only; no media-list)
//   6. Wikimedia Commons strict studio/portrait search (excluding concert/live/stage/tour/etc.)
//   7. MusicBrainz / Wikidata P18 verified via Commons metadata & dimensions
//   8. Graceful offline fallback to the song's cached cover art

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use log::debug;
use sha2::{Digest, Sha256};

const USER_AGENT: &str = "EON-Music/2026.2 (https://github.com/Alkansius/EON-Music)";
const MISS_TTL_SECS: u64 = 12 * 3600;
const MAX_GALLERY_PHOTOS: usize = 12;
const COMPLETE_CACHE_COUNT: usize = 6;
const MIN_FILE_BYTES: u64 = 30_000;
const MIN_IMG_W: i32 = 800;
const MIN_IMG_H: i32 = 600;
const COMMONS_MIN_W: u64 = 1000;
const COMMONS_MIN_H: u64 = 700;
const MIN_ASPECT: f64 = 0.75;
const MAX_ASPECT: f64 = 2.45;

const BANNED_CONCERT_TOKENS: &[&str] = &[
    // Live / concert / stage (English)
    "concert",
    "live",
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
    "bühne",
    "konzert",
    "koncert",
    "scène",
    "escenario",
    "en_vivo",
    "ao_vivo",
    "dal_vivo",
    // Non-portrait / clutter / artwork / objects
    "album",
    "cover",
    "single",
    "vinyl",
    "poster",
    "flyer",
    "ticket",
    "merch",
    "cartoon",
    "drawing",
    "illustration",
    "painting",
    "statue",
    "wax",
    "gravestone",
    "plaque",
    "walk_of_fame",
    "guitar",
    "instrument",
];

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

fn artist_hash(artist: &str) -> String {
    let mut h = Sha256::new();
    h.update(artist.to_ascii_lowercase().as_bytes());
    format!("{:x}", h.finalize())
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

fn curl_download(url: &str, dest: &Path) -> bool {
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

    if ok && validate_studio_image(&tmp) && fs::rename(&tmp, dest).is_ok() {
        return true;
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
    let url = format!("https://www.theaudiodb.com/api/v1/json/2/search.php?s={}", q);
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(first) = json.get("artists").and_then(|v| v.as_array()).and_then(|a| a.first()) else {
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
        if let Some(u) = first.get(field).and_then(|v| v.as_str()) {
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
    let url = format!("https://api.deezer.com/search/artist?q={}&limit=1", q);
    let json = curl_json(&url, saw_online)?;
    let first = json.get("data")?.as_array()?.first()?;
    // Official label studio portrait at full 1000x1000 XL resolution only
    let pic = first.get("picture_xl")?.as_str()?.trim();
    if !pic.is_empty() && !pic.contains("/images/artist//") && is_good_photo_url(pic) {
        return Some(pic.to_string());
    }
    None
}

fn fetch_from_wikipedia(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let title = percent_encode(&artist.replace(' ', "_"));
    for lang in ["en", "uk"] {
        let summary_url = format!(
            "https://{}.wikipedia.org/api/rest_v1/page/summary/{}",
            lang, title
        );
        let Some(json) = curl_json(&summary_url, saw_online) else {
            continue;
        };

        // Keep ONLY page/summary lead portrait/originalimage (never scrape media-list galleries,
        // which are dominated by concert/live photos).
        if let Some(orig) = json.get("originalimage").and_then(|v| v.as_object()) {
            let src = orig.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let w = orig.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
            let h = orig.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
            let dims_ok = (w == 0 && h == 0) || (w >= MIN_IMG_W as u64 && h >= MIN_IMG_H as u64);
            if dims_ok && is_good_photo_url(src) {
                urls.push(src.to_string());
            }
        }

        if let Some(t) = json
            .get("thumbnail")
            .and_then(|o| o.get("source"))
            .and_then(|v| v.as_str())
        {
            if is_good_photo_url(t) {
                if let Some(pos) = t.rfind('/') {
                    let (prefix, fname) = t.split_at(pos + 1);
                    if let Some(px_pos) = fname.find("px-") {
                        let upscaled = format!("{}1280px-{}", prefix, &fname[px_pos + 3..]);
                        if is_good_photo_url(&upscaled) {
                            urls.push(upscaled);
                        }
                    }
                } else {
                    urls.push(t.to_string());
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

    if let Some(tok) = first_artist_token(artist) {
        let lower_combined = combined.to_lowercase();
        if !lower_combined.contains(&tok) {
            return None;
        }
    }

    Some(chosen.to_string())
}

fn fetch_from_wikimedia_commons(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let query = format!(
        "\"{}\" (portrait OR studio OR promo OR photoshoot OR press) -concert -live -stage -festival -tour -performing -playing -singing -crowd",
        artist
    );
    let q = percent_encode(&query);
    let url = format!(
        "https://commons.wikimedia.org/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch={}&gsrlimit=25&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=1280&format=json",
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
            is_commons_studio_candidate(artist, title, info, COMMONS_MIN_W, COMMONS_MIN_H)
        {
            urls.push(chosen);
        }
    }
    urls
}

fn verify_commons_studio_file(
    artist: &str,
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
    is_commons_studio_candidate(artist, title, info, MIN_IMG_W as u64, MIN_IMG_H as u64)
}

fn fetch_from_musicbrainz_wikidata(artist: &str, saw_online: &mut bool) -> Option<String> {
    let q = percent_encode(&format!("artist:\"{}\"", artist));
    let search_url = format!(
        "https://musicbrainz.org/ws/2/artist/?query={}&fmt=json&limit=2",
        q
    );
    let data = curl_json(&search_url, saw_online)?;
    let mbid = data.get("artists")?.as_array()?.first()?.get("id")?.as_str()?;

    let rel_url = format!(
        "https://musicbrainz.org/ws/2/artist/{}?inc=url-rels&fmt=json",
        mbid
    );
    let detail = curl_json(&rel_url, saw_online)?;
    let rels = detail.get("relations")?.as_array()?;

    let mut wikidata_id: Option<String> = None;
    for rel in rels {
        let rtype = rel.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let res = rel
            .get("url")
            .and_then(|u| u.get("resource"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if rtype == "image" && is_good_photo_url(res) {
            return Some(res.to_string());
        }
        if rtype == "wikidata" {
            if let Some(qid) = res.rsplit('/').next() {
                if qid.starts_with('Q') {
                    wikidata_id = Some(qid.to_string());
                }
            }
        }
    }

    let qid = wikidata_id?;
    let wd_url = format!(
        "https://www.wikidata.org/wiki/Special:EntityData/{}.json",
        qid
    );
    let wd = curl_json(&wd_url, saw_online)?;
    let file_name = wd
        .get("entities")?
        .get(&qid)?
        .get("claims")?
        .get("P18")?
        .as_array()?
        .first()?
        .get("mainsnak")?
        .get("datavalue")?
        .get("value")?
        .as_str()?;

    verify_commons_studio_file(artist, file_name, saw_online)
}

/// Streams up to 12 studio-only, high-resolution artist photos to `on_photo(path, is_artist_photo)`.
/// Concert/live/stage/low-resolution photos are strictly banned across local and remote sources.
pub fn resolve_artist_gallery<F>(
    artist_raw: &str,
    song_path: Option<&Path>,
    cover_fallback: Option<&Path>,
    mut on_photo: F,
) where
    F: FnMut(PathBuf, bool),
{
    // 1. Local studio artist images in track / artist folder
    let local = find_local_artist_photos(song_path);
    if !local.is_empty() {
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

        // Emit any already-cached valid studio gallery photos immediately (zero latency, offline!)
        let mut cached_count = 0usize;
        for i in 0..MAX_GALLERY_PHOTOS {
            let p = gallery_dir.join(format!("{}.img", i));
            if p.is_file() {
                if validate_studio_image(&p) {
                    on_photo(p, true);
                    cached_count += 1;
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }

        if cached_count >= COMPLETE_CACHE_COUNT {
            return;
        }

        let done_marker = gallery_dir.join(".fetched-v3-studio");
        let recently_fetched = fs::metadata(&done_marker)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|age| age < Duration::from_secs(MISS_TTL_SECS))
            .unwrap_or(false);

        if !recently_fetched {
            debug!(
                "Fetching up to {} studio-only artist photos for '{}'",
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

            // Priority order: curated promo fanart -> official XL portrait -> Wikipedia lead ->
            // strict studio Wikimedia Commons -> verified Wikidata P18
            for u in fetch_from_theaudiodb(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            if let Some(u) = fetch_from_deezer(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            for u in fetch_from_wikipedia(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            for u in fetch_from_wikimedia_commons(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            if candidates.len() < COMPLETE_CACHE_COUNT {
                if let Some(u) = fetch_from_musicbrainz_wikidata(&artist, &mut saw_online) {
                    push_unique(u, &mut seen_urls, &mut candidates);
                }
            }

            let mut slot = cached_count;
            for img_url in candidates {
                if slot >= MAX_GALLERY_PHOTOS {
                    break;
                }
                let dest = gallery_dir.join(format!("{}.img", slot));
                if curl_download(&img_url, &dest) {
                    on_photo(dest, true);
                    slot += 1;
                }
            }

            if saw_online {
                let _ = fs::write(&done_marker, b"ok");
            }
            if slot > 0 {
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
            "https://example.com/artist_eurovision_performance.jpg"
        ));
        assert!(!is_good_photo_url(
            "https://example.com/artist_album_cover.jpg"
        ));
    }

    #[test]
    fn accepts_clean_studio_and_promo_urls() {
        assert!(is_good_photo_url(
            "https://www.theaudiodb.com/images/media/artist/fanart/promo123.jpg"
        ));
        assert!(is_good_photo_url(
            "https://e-cdns-images.dzcdn.net/images/artist/abc/1000x1000-000000-80-0-0.jpg"
        ));
        assert!(is_good_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Artist_Name_Studio_Portrait_2024.jpg"
        ));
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
            is_commons_studio_candidate("Muse", "File:Muse_2022.jpg", &info, 1000, 700).is_none()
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
            "Okean Elzy",
            "File:Okean_Elzy_portrait_2024.jpg",
            &info,
            1000,
            700
        )
        .is_some());
    }
}
